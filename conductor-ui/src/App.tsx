import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { JointCharts, type JointSample } from "./JointCharts";
import { MauriceRobotViewer } from "./MauriceRobotViewer";
import { playEmotionKeyframes } from "./emotionPlayback";
import {
  animationEmotions,
  emotionsYamlError,
  EMOTIONS,
  getArmPose6,
  lastArmPose6,
  pickRandomVoiceLine,
  poseEmotions,
  emotionByName,
} from "./emotionsConfig";
import {
  NECK_MOTIONS,
  neckMotionByTag,
  neckMotionYamlError,
} from "./neckMotionConfig";
import { playNeckMotionPreset } from "./neckMotionPlayback";
import { parseAudioTelemetryLine, pcm16MonoRms } from "./audioTelemetry";
import { IpcAudioSpeaker } from "./ipcAudioSpeaker";
import {
  SKILLS,
  configParseError,
  DEFAULT_PROFILE,
  listCharacterProfiles,
  loadCharacterProfile,
  profileConfigDir,
  type CharacterProfile,
} from "./personalityConfig";

type TelemetryLine = {
  channel: string;
  topic: string;
  msg: unknown;
};

/** Matches `brain_messages/msg/SkillInfo` / gateway `get_available_skills` payload. */
type SkillInfo = {
  id: string;
  name: string;
  type: string;
  directory?: string;
  episode_count?: number;
  guidelines?: string;
  guidelines_when_running?: string;
  inputs_json?: string;
  in_training?: boolean;
};

const JOINT_CTRL_DEFS = [
  { name: "joint1", min: -1.5708, max: 1.5708 },
  { name: "joint2", min: -1.5708, max: 1.22 },
  { name: "joint3", min: -1.5708, max: 1.7453 },
  { name: "joint4", min: -1.9199, max: 1.7453 },
  { name: "joint5", min: -1.5708, max: 1.5708 },
  { name: "joint6", min: -0.8727, max: 0.3491 },
] as const;

/** Skills palette — derived from config/skills.yaml at build time.
 *  Each entry maps to a quick-launch button in the UI.
 *  Single source of truth: config/skills.yaml → personalityConfig.ts → here. */
const SKILLS_PALETTE: SkillInfo[] = (SKILLS?.skills ?? []).map((sk) => ({
  id: sk.id,
  name: sk.name,
  type: sk.type,
  guidelines: sk.guidelines ?? "",
  inputs_json: sk.inputs ? JSON.stringify(sk.inputs) : "{}",
  in_training: sk.in_training ?? false,
  directory: sk.directory,
}));

/** The drawing skill ID — must match gateway INTERNAL_SKILL_ID_DRAW_IMAGE_WAYPOINTS
 *  and innate-os skills_action_server._compute_skill_id for arm_draw_image_as_waypoints.py. */
const DRAW_SKILL_ID = "innate-os/arm_draw_image_as_waypoints";

/** Group skills by category for the palette. */
const PALETTE_GROUPS: { label: string; filter: (s: SkillInfo) => boolean }[] = [
  { label: "Arm", filter: (s) => s.name.startsWith("arm_") },
  { label: "Nav", filter: (s) => s.name.startsWith("navigate") },
  { label: "Head", filter: (s) => s.name.startsWith("head_") },
  { label: "Email", filter: (s) => s.name.includes("email") || s.name.includes("picture_via") },
  { label: "Chess", filter: (s) => ["pick_up_piece_simple", "detect_opponent_move", "update_chess_state", "reset_chess_game", "record_position", "recalibrate_manual"].includes(s.name) },
  { label: "Other", filter: (s) => ["wave", "scan_for_objects", "hello_mars", "pick_socks"].includes(s.name) },
];

function parseAvailableSkillsReply(raw: string): SkillInfo[] | null {
  try {
    const j = JSON.parse(raw) as {
      ok?: boolean;
      msg?: { skills?: SkillInfo[] } | null;
    };
    if (j.ok && j.msg && Array.isArray(j.msg.skills)) {
      return j.msg.skills;
    }
  } catch {
    /* ignore */
  }
  return null;
}

function formatJsonMaybe(raw: string): string {
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch {
    return raw;
  }
}

// Migrate stale TCP/hostname addresses from localStorage to Unix socket defaults.
// Previous versions used TCP (e.g. "127.0.0.1:9842", "localhost:9842"); current
// telemetry + skills IPC uses Unix sockets.  Any value that doesn't look like an
// absolute file path is considered stale and removed so the default kicks in.
(function migrateIpcDefaults() {
  try {
    const sockDefaults: Record<string, string> = {
      conductor_ipc_telemetry: "/tmp/rg-telemetry.sock",
      conductor_ipc_skills: "/tmp/rg-skills.sock",
    };
    for (const [key] of Object.entries(sockDefaults)) {
      const v = localStorage.getItem(key)?.trim();
      if (v != null && !v.startsWith("/")) {
        localStorage.removeItem(key);
      }
    }
  } catch { /* ignore */ }
})();

function readStoredIpcTelemetryAddr(): string {
  try {
    const v = localStorage.getItem("conductor_ipc_telemetry");
    if (v != null && v.trim() !== "") return v.trim();
  } catch {
    /* ignore */
  }
  return "/tmp/rg-telemetry.sock";
}

function readStoredIpcSkillsAddr(): string {
  try {
    const v = localStorage.getItem("conductor_ipc_skills");
    if (v != null && v.trim() !== "") return v.trim();
  } catch {
    /* ignore */
  }
  return "/tmp/rg-skills.sock";
}

function readStoredIpcPlannerAddr(): string {
  try {
    const v = localStorage.getItem("conductor_ipc_planner");
    if (v != null && v.trim() !== "") return v.trim();
  } catch {
    /* ignore */
  }
  return "127.0.0.1:9845";
}

function readStoredGatewayNoPlanner(): boolean {
  try {
    const v = localStorage.getItem("conductor_gateway_no_planner");
    if (v === "1") return true;
    if (v === "0") return false;
  } catch {
    /* ignore */
  }
  return false;
}

/** NDJSON line for display: redact huge image/map payloads, pretty-print. */
function redactTelemetryForPreview(line: TelemetryLine): Record<string, unknown> {
  const raw = line as unknown as Record<string, unknown>;
  if (raw.channel === "audio") {
    const sr = typeof raw.sample_rate === "number" ? raw.sample_rate : "—";
    const d = raw.data;
    return {
      channel: "audio",
      sample_rate: sr,
      data: typeof d === "string" ? `[base64, ${d.length} chars]` : d,
    };
  }
  const out: Record<string, unknown> = {
    channel: line.channel,
    topic: line.topic,
  };
  if (line.msg == null) {
    out.msg = line.msg;
    return out;
  }
  if (typeof line.msg !== "object" || Array.isArray(line.msg)) {
    out.msg = line.msg;
    return out;
  }
  const m = { ...(line.msg as Record<string, unknown>) };
  if (line.channel === "image") {
    if (typeof m.data === "string") {
      m.data = `[base64, ${m.data.length} chars]`;
    } else if (Array.isArray(m.data)) {
      m.data = `[${m.data.length} bytes]`;
    }
  }
  if (line.channel === "map") {
    if (Array.isArray(m.data) && m.data.length > 48) {
      m.data = `[${m.data.length} occupancy values]`;
    } else if (typeof m.data === "string" && m.data.length > 120) {
      m.data = `[base64, ${m.data.length} chars]`;
    }
  }
  out.msg = m;
  return out;
}

function formatTelemetryLineForDisplay(payload: string, preParsed?: TelemetryLine | null): {
  meta: { channel: string; topic: string } | null;
  preview: string;
} {
  const trimmed = payload.trim();
  if (!trimmed && !preParsed) {
    return { meta: null, preview: "—" };
  }
  try {
    const parsed = preParsed ?? (JSON.parse(trimmed) as TelemetryLine);
    const ch = typeof parsed.channel === "string" ? parsed.channel : "";
    const topic = typeof parsed.topic === "string" ? parsed.topic : "";
    const meta =
      ch || topic
        ? { channel: ch || "—", topic: topic || "—" }
        : null;
    const preview = JSON.stringify(redactTelemetryForPreview(parsed), null, 2);
    return { meta, preview };
  } catch {
    return {
      meta: null,
      preview:
        trimmed.length > 600
          ? `${trimmed.slice(0, 600)}…\n(${trimmed.length} chars, not valid JSON)`
          : `${trimmed}\n(not valid JSON)`,
    };
  }
}

function readStoredRobotIp(): string {
  try {
    const v = localStorage.getItem("conductor_robot_ip");
    if (v != null && v.trim() !== "") return v.trim();
  } catch {
    /* ignore */
  }
  return "192.168.50.2";
}

function readStoredRosbridgePort(): number {
  try {
    const v = localStorage.getItem("conductor_rosbridge_port");
    if (v != null) {
      const n = Number.parseInt(v, 10);
      if (Number.isFinite(n) && n >= 1 && n <= 65535) return n;
    }
  } catch {
    /* ignore */
  }
  return 9090;
}

/** Quick-pick addresses for gateway + leader teleop (default first). */
const ROBOT_IP_PRESETS = ["192.168.50.2", "172.17.30.109"] as const;

function isRobotIpPreset(ip: string): boolean {
  return (ROBOT_IP_PRESETS as readonly string[]).includes(ip.trim());
}

function RobotIpSelect(props: {
  value: string;
  onChange: (ip: string) => void;
  disabled?: boolean;
}) {
  const sel = isRobotIpPreset(props.value) ? props.value.trim() : "__custom__";
  return (
    <div className="cc-robot-ip">
      <select
        className="cc-select"
        value={sel}
        onChange={(e) => {
          const v = e.target.value;
          if (v === "__custom__") props.onChange("");
          else props.onChange(v);
        }}
        disabled={props.disabled}
        aria-label="Robot IP preset"
      >
        {ROBOT_IP_PRESETS.map((ip) => (
          <option key={ip} value={ip}>
            {ip}
          </option>
        ))}
        <option value="__custom__">Custom…</option>
      </select>
      {sel === "__custom__" ? (
        <input
          type="text"
          value={props.value}
          onChange={(e) => props.onChange(e.target.value)}
          placeholder="e.g. 10.0.0.1"
          autoComplete="off"
          spellCheck={false}
          disabled={props.disabled}
          className="cc-robot-ip-custom"
        />
      ) : null}
    </div>
  );
}

/**
 * Build default JSON for `ExecuteSkill.goal.inputs` from `SkillInfo.inputs_json`
 * (object mapping param names to type hints: "str", "float", "int", "bool", "list[...]", etc.).
 */
function defaultInputsFromInputsJson(inputsJson: string | undefined): string {
  if (inputsJson == null || inputsJson.trim() === "") {
    return "{}";
  }
  let schema: Record<string, string>;
  try {
    const parsed = JSON.parse(inputsJson) as unknown;
    if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
      return "{}";
    }
    schema = parsed as Record<string, string>;
  } catch {
    return "{}";
  }

  const out: Record<string, unknown> = {};
  for (const [key, hint] of Object.entries(schema)) {
    const h = String(hint).toLowerCase();
    if (h.includes("bool")) {
      out[key] = false;
    } else if (h.includes("float")) {
      out[key] = 0;
    } else if (h.includes("int")) {
      out[key] = 0;
    } else if (h.includes("list")) {
      out[key] = [];
    } else if (h.includes("str")) {
      out[key] = "";
    } else {
      out[key] = null;
    }
  }

  try {
    return Object.keys(out).length === 0 ? "{}" : JSON.stringify(out, null, 2);
  } catch {
    return "{}";
  }
}

function bytesToImageSrc(data: unknown, format: string): string | null {
  if (data == null) return null;
  const fmt = format.toLowerCase();
  const mime = fmt.includes("png") ? "image/png" : "image/jpeg";
  if (typeof data === "string") {
    const enc = data.includes("base64") ? data.split(",").pop() ?? data : data;
    return `data:${mime};base64,${enc}`;
  }
  if (Array.isArray(data)) {
    const u8 = new Uint8Array(data as number[]);
    const blob = new Blob([u8], { type: mime });
    return URL.createObjectURL(blob);
  }
  return null;
}

/** Decode nav_msgs/OccupancyGrid `data`: JSON number[], or base64 of int8 cells (rosbridge). */
function decodeOccupancyData(
  raw: unknown,
  expectedCells: number,
): Int8Array | null {
  if (raw == null) return null;
  if (Array.isArray(raw)) {
    const arr = raw.map((x) => Number(x));
    if (arr.length === 0) return null;
    return Int8Array.from(arr);
  }
  if (typeof raw === "string") {
    try {
      const bin = atob(raw);
      const u8 = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) {
        u8[i] = bin.charCodeAt(i);
      }
      const int8 = new Int8Array(u8.buffer, u8.byteOffset, u8.byteLength);
      return int8.length >= expectedCells
        ? int8.subarray(0, expectedCells)
        : int8;
    } catch {
      return null;
    }
  }
  return null;
}

function cellGray(v: number): number {
  if (v < 0) return 100;
  if (v === 0) return 255;
  if (v >= 100) return 0;
  return 255 - Math.round((v / 100) * 255);
}

/** Extract yaw (radians) from a ROS quaternion. */
function quatToYaw(x: number, y: number, z: number, w: number): number {
  return Math.atan2(2 * (w * z + x * y), 1 - 2 * (y * y + z * z));
}

/**
 * Overlay the robot position + heading arrow on an already-drawn occupancy grid canvas.
 * Uses the map `info` block (resolution, origin, width, height) to convert world → pixel.
 * The ROS map has y+ pointing up; the canvas has y+ pointing down, so py is flipped.
 */
function drawRobotMarker(
  canvas: HTMLCanvasElement,
  info: Record<string, unknown>,
  worldX: number,
  worldY: number,
  yaw: number,
): void {
  const ctx = canvas.getContext("2d");
  if (!ctx) return;

  const height = Number(info.height) || 0;
  const resolution = Number(info.resolution) || 0.05;
  const origin = info.origin as Record<string, unknown> | undefined;
  const originPos = origin?.position as Record<string, unknown> | undefined;
  const originX = Number(originPos?.x ?? 0);
  const originY = Number(originPos?.y ?? 0);

  const px = (worldX - originX) / resolution;
  const py = height - (worldY - originY) / resolution;

  const r = Math.max(5, Math.min(14, height * 0.02));

  // Body circle
  ctx.beginPath();
  ctx.arc(px, py, r, 0, Math.PI * 2);
  ctx.fillStyle = "rgba(0, 180, 255, 0.85)";
  ctx.fill();
  ctx.strokeStyle = "rgba(255, 255, 255, 0.9)";
  ctx.lineWidth = 1.5;
  ctx.stroke();

  // Heading arrow shaft — canvas y+ is down so negate sin
  const arrowLen = r * 2.4;
  const ax = px + Math.cos(yaw) * arrowLen;
  const ay = py - Math.sin(yaw) * arrowLen;
  ctx.beginPath();
  ctx.moveTo(px, py);
  ctx.lineTo(ax, ay);
  ctx.strokeStyle = "rgba(255, 255, 255, 0.95)";
  ctx.lineWidth = 2.5;
  ctx.stroke();

  // Arrowhead barbs
  const bLen = r * 0.75;
  ctx.beginPath();
  ctx.moveTo(ax, ay);
  ctx.lineTo(ax + Math.cos(yaw + 2.5) * bLen, ay - Math.sin(yaw + 2.5) * bLen);
  ctx.moveTo(ax, ay);
  ctx.lineTo(ax + Math.cos(yaw - 2.5) * bLen, ay - Math.sin(yaw - 2.5) * bLen);
  ctx.strokeStyle = "rgba(255, 255, 255, 0.95)";
  ctx.lineWidth = 2.5;
  ctx.stroke();
}

function drawOccupancyGrid(
  canvas: HTMLCanvasElement,
  msg: Record<string, unknown>,
): string | null {
  const info = msg.info as Record<string, unknown> | undefined;
  if (!info) return "map msg missing info";

  const width = Number(info.width) || 0;
  const height = Number(info.height) || 0;
  if (width <= 0 || height <= 0) return `invalid size ${width}×${height}`;

  const expected = width * height;
  const data = decodeOccupancyData(msg.data, expected);
  if (!data || data.length === 0) return "map msg missing or undecodable data (need array or base64)";

  const n = Math.min(expected, data.length);
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) return "no 2d context";

  const img = ctx.createImageData(width, height);
  for (let i = 0; i < n; i++) {
    const v = data[i]!;
    const c = cellGray(v);
    const o = i * 4;
    img.data[o] = c;
    img.data[o + 1] = c;
    img.data[o + 2] = c;
    img.data[o + 3] = 255;
  }
  ctx.putImageData(img, 0, 0);
  return null;
}

// ── Nav overlay helpers ───────────────────────────────────────────────────────

/** World-frame → canvas pixel (accounts for ROS y-up vs canvas y-down). */
function worldToCanvas(
  worldX: number,
  worldY: number,
  info: Record<string, unknown>,
): { px: number; py: number } {
  const height = Number(info.height) || 0;
  const resolution = Number(info.resolution) || 0.05;
  const origin = info.origin as Record<string, unknown> | undefined;
  const originPos = origin?.position as Record<string, unknown> | undefined;
  return {
    px: (worldX - Number(originPos?.x ?? 0)) / resolution,
    py: height - (worldY - Number(originPos?.y ?? 0)) / resolution,
  };
}

/** Canvas pixel → world-frame. Inverse of `worldToCanvas`. */
function canvasToWorld(
  px: number,
  py: number,
  info: Record<string, unknown>,
): { worldX: number; worldY: number } {
  const height = Number(info.height) || 0;
  const resolution = Number(info.resolution) || 0.05;
  const origin = info.origin as Record<string, unknown> | undefined;
  const originPos = origin?.position as Record<string, unknown> | undefined;
  return {
    worldX: Number(originPos?.x ?? 0) + px * resolution,
    worldY: Number(originPos?.y ?? 0) + (height - py) * resolution,
  };
}

/**
 * Draw the planned nav path (dashed polyline + waypoint dots) and/or the
 * drive target ball on top of an already-drawn map canvas.
 */
function drawNavOverlay(
  canvas: HTMLCanvasElement,
  info: Record<string, unknown>,
  navPath: Array<{ x: number; y: number }> | null,
  navTarget: { worldX: number; worldY: number } | null,
): void {
  const ctx = canvas.getContext("2d");
  if (!ctx) return;

  const height = Number(info.height) || 0;

  // Planned-path polyline
  if (navPath && navPath.length > 1) {
    ctx.save();
    ctx.setLineDash([5, 4]);
    ctx.strokeStyle = "rgba(0, 255, 160, 0.85)";
    ctx.lineWidth = 2;
    ctx.lineJoin = "round";
    ctx.beginPath();
    navPath.forEach((wp, i) => {
      const { px, py } = worldToCanvas(wp.x, wp.y, info);
      if (i === 0) ctx.moveTo(px, py);
      else ctx.lineTo(px, py);
    });
    ctx.stroke();
    ctx.restore();

    // Small waypoint dots
    ctx.fillStyle = "rgba(0, 255, 160, 0.55)";
    for (const wp of navPath) {
      const { px, py } = worldToCanvas(wp.x, wp.y, info);
      ctx.beginPath();
      ctx.arc(px, py, 2, 0, Math.PI * 2);
      ctx.fill();
    }
  }

  // Target ball with crosshair
  if (navTarget) {
    const { px, py } = worldToCanvas(navTarget.worldX, navTarget.worldY, info);
    const r = Math.max(6, height * 0.015);

    // Outer pulse glow
    ctx.beginPath();
    ctx.arc(px, py, r + 5, 0, Math.PI * 2);
    ctx.fillStyle = "rgba(255, 90, 0, 0.18)";
    ctx.fill();

    // Ball body
    ctx.beginPath();
    ctx.arc(px, py, r, 0, Math.PI * 2);
    ctx.fillStyle = "rgba(255, 115, 0, 0.92)";
    ctx.fill();
    ctx.strokeStyle = "rgba(255, 255, 255, 0.95)";
    ctx.lineWidth = 1.8;
    ctx.stroke();

    // Crosshair lines
    ctx.beginPath();
    ctx.strokeStyle = "rgba(255, 255, 255, 0.9)";
    ctx.lineWidth = 1.5;
    ctx.moveTo(px - r - 5, py);
    ctx.lineTo(px + r + 5, py);
    ctx.moveTo(px, py - r - 5);
    ctx.lineTo(px, py + r + 5);
    ctx.stroke();
  }
}

function sniffExtFromImageBytes(buf: ArrayBuffer): string {
  const u = new Uint8Array(buf);
  if (u.length >= 2 && u[0] === 0xff && u[1] === 0xd8) return "jpg";
  if (u.length >= 4 && u[0] === 0x89 && u[1] === 0x50 && u[2] === 0x4e && u[3] === 0x47) return "png";
  if (
    u.length >= 6 &&
    u[0] === 0x47 &&
    u[1] === 0x49 &&
    u[2] === 0x46 &&
    u[3] === 0x38 &&
    (u[4] === 0x37 || u[4] === 0x39) &&
    u[5] === 0x61
  ) {
    return "gif";
  }
  if (
    u.length >= 12 &&
    u[0] === 0x52 &&
    u[1] === 0x49 &&
    u[2] === 0x46 &&
    u[3] === 0x46 &&
    u[8] === 0x57 &&
    u[9] === 0x45 &&
    u[10] === 0x42 &&
    u[11] === 0x50
  ) {
    return "webp";
  }
  return "bin";
}

function topicToFilenameStem(topic: string): string {
  const t = topic
    .trim()
    .replace(/[^a-zA-Z0-9_-]+/g, "_")
    .replace(/^_+|_+$/g, "");
  return t.length > 0 ? t.slice(0, 80) : "frame";
}

/* ═══════════════════════════════════════════════════════════════════════════
   Widget — draggable, resizable, collapsible overlay panel for the 3D stage.
   Each instance starts at a CSS-anchored position (via posClass) and switches
   to explicit top/left once the user drags it. Click brings to front.
   ═══════════════════════════════════════════════════════════════════════════ */
let _widgetZ = 100;

function Widget({
  title,
  titleExtra,
  defaultW,
  defaultH,
  minW = 120,
  minH = 60,
  defaultOpen = true,
  showResizeHandle = true,
  posClass,
  children,
  className,
}: {
  title: React.ReactNode;
  titleExtra?: React.ReactNode;
  defaultW: number;
  defaultH: number;
  minW?: number;
  minH?: number;
  defaultOpen?: boolean;
  /** When false, the panel has no corner resize grip (e.g. inner content is resizable instead). */
  showResizeHandle?: boolean;
  posClass?: string;
  children: React.ReactNode;
  className?: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(defaultOpen);
  const [freePos, setFreePos] = useState<{ x: number; y: number } | null>(null);
  const [size, setSize] = useState({ w: defaultW, h: defaultH });
  const [z, setZ] = useState(() => ++_widgetZ);
  const interaction = useRef<
    | { mode: "drag"; sx: number; sy: number; ox: number; oy: number }
    | { mode: "resize"; sx: number; sy: number; ow: number; oh: number }
    | null
  >(null);

  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      const d = interaction.current;
      if (!d) return;
      if (d.mode === "drag") {
        setFreePos({ x: d.ox + e.clientX - d.sx, y: d.oy + e.clientY - d.sy });
      } else {
        setSize({
          w: Math.max(minW, d.ow + e.clientX - d.sx),
          h: Math.max(minH, d.oh + e.clientY - d.sy),
        });
      }
    };
    const onUp = () => { interaction.current = null; };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, [minW, minH]);

  const bringToFront = () => setZ(++_widgetZ);

  const onHeaderDown = (e: React.MouseEvent) => {
    if ((e.target as HTMLElement).closest("button")) return;
    e.preventDefault();
    bringToFront();
    const el = ref.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const pr = (el.offsetParent as HTMLElement)?.getBoundingClientRect() ?? { left: 0, top: 0 };
    interaction.current = {
      mode: "drag",
      sx: e.clientX, sy: e.clientY,
      ox: rect.left - pr.left, oy: rect.top - pr.top,
    };
  };

  const onResizeDown = (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    bringToFront();
    interaction.current = {
      mode: "resize",
      sx: e.clientX, sy: e.clientY,
      ow: size.w, oh: size.h,
    };
  };

  const style: React.CSSProperties = { zIndex: z };
  if (freePos) { style.left = freePos.x; style.top = freePos.y; }
  if (open) { style.width = size.w; style.height = size.h; }

  return (
    <div
      ref={ref}
      className={`widget${freePos ? " widget--free" : ""}${open ? " widget--open" : ""} ${posClass ?? ""} ${className ?? ""}`}
      style={style}
      onMouseDown={bringToFront}
    >
      <div className="widget__header" onMouseDown={onHeaderDown}>
        <span className="widget__title">{title}</span>
        {titleExtra}
        <button type="button" className="widget__collapse" onClick={() => setOpen((o) => !o)}>
          {open ? "▼" : "▲"}
        </button>
      </div>
      {open && <div className="widget__body">{children}</div>}
      {open && showResizeHandle && <div className="widget__resize" onMouseDown={onResizeDown} />}
    </div>
  );
}

export default function App() {
  const [addr, setAddr] = useState(readStoredIpcTelemetryAddr);
  const [connected, setConnected] = useState(false);
  const [lastError, setLastError] = useState<string | null>(null);
  const [jointLive, setJointLive] = useState<{
    names: string[];
    position: number[];
    velocity: number[];
    effort: number[];
  } | null>(null);
  const [jointHistory, setJointHistory] = useState<JointSample[]>([]);
  /** Energy field fusing arm torque, wheel effort, and lidar proximity. */
  const [energyField, setEnergyField] = useState<{
    sectors: number[];
    arm_energy: number;
    wheel_energy: number;
    lidar_min: number[];
    total: number;
    level: string;
    impact_detected: boolean;
  } | null>(null);
  const energyFieldRef = useRef(energyField);
  /** When false, joint charts are hidden and history is not accumulated (saves CPU). */
  const [plottingEnabled, setPlottingEnabled] = useState(false);
  const plottingEnabledRef = useRef(false);
  /** topic → image src (data: or blob:) */
  const [cameraFeeds, setCameraFeeds] = useState<Record<string, string>>({});
  /** topic → measured update rate (Hz), rolling window */
  const [cameraHz, setCameraHz] = useState<Record<string, number>>({});
  const [cameraSaveBusy, setCameraSaveBusy] = useState<string | null>(null);
  const [cameraSaveToast, setCameraSaveToast] = useState<string | null>(null);
  const mapCanvasRef = useRef<HTMLCanvasElement>(null);
  /** Last received OccupancyGrid msg — retained so the robot marker can be redrawn on new poses. */
  const lastMapMsgRef = useRef<Record<string, unknown> | null>(null);
  /** Latest AMCL pose in world coordinates. */
  const robotPoseRef = useRef<{ worldX: number; worldY: number; yaw: number } | null>(null);
  /** Display string for the status bar — updated when pose arrives. */
  const [robotPoseDisplay, setRobotPoseDisplay] = useState<string | null>(null);
  /** Navigation target set by clicking the map (world frame, metres). */
  const navTargetRef = useRef<{ worldX: number; worldY: number } | null>(null);
  /** Planned trajectory waypoints received from robot-gateway (world frame). */
  const navPathRef = useRef<Array<{ x: number; y: number; speed?: number }> | null>(null);
  /** Display string shown in the map status bar when a drive target is active. */
  const [navTargetDisplay, setNavTargetDisplay] = useState<string | null>(null);
  const cameraBlobUrlsRef = useRef<Record<string, string>>({});
  const cameraFrameTimesRef = useRef<Record<string, number[]>>({});
  /** Pending frames buffered between IPC events and the next animation-frame flush. */
  const pendingCameraFrameRef = useRef<Record<string, string>>({});
  const pendingCameraHzRef = useRef<Record<string, number>>({});
  const cameraRafRef = useRef<number | null>(null);
  /** Pending joint data buffered between IPC events and the next animation-frame flush. */
  const pendingJointRef = useRef<{
    names: string[];
    position: number[];
    velocity: number[];
    effort: number[];
  } | null>(null);
  const jointRafRef = useRef<number | null>(null);
  /** cmd_vel: linear x (m/s), angular z (rad/s) — Twist uses SI units */
  const [linear, setLinear] = useState(0.28);
  const [angular, setAngular] = useState(0.85);
  const [ipcPreview, setIpcPreview] = useState("—");
  const [ipcMeta, setIpcMeta] = useState<{
    channel: string;
    topic: string;
  } | null>(null);
  const pendingPreviewRef = useRef<{ meta: { channel: string; topic: string } | null; preview: string } | null>(null);
  const previewRafRef = useRef<number | null>(null);
  const [ipcMsgCount, setIpcMsgCount] = useState(0);
  const [ipcHz, setIpcHz] = useState(0);
  const ipcHzWindowRef = useRef(0);
  /** Receive times for gateway `channel: "audio"` lines (robot mic PCM via IPC). */
  const audioChunkTimesRef = useRef<number[]>([]);
  const ipcSpeakerRef = useRef<IpcAudioSpeaker | null>(null);
  const playIpcOnSpeakerRef = useRef(false);
  const [playIpcOnSpeaker, setPlayIpcOnSpeaker] = useState(false);
  const [audioIpc, setAudioIpc] = useState<{
    chunks: number;
    hz: number | null;
    sampleRate: number;
    /** Normalized RMS (~0..1) of last chunk. */
    level: number;
  } | null>(null);
  const [skillsAddr, setSkillsAddr] = useState(readStoredIpcSkillsAddr);
  const [skillAction, setSkillAction] = useState("execute_skill");
  const [skillId, setSkillId] = useState("innate-os/arm_zero_position");
  /** String passed to ExecuteSkill.goal.inputs (often JSON object as a string). */
  const [skillInputs, setSkillInputs] = useState("{}");
  const [skillsReply, setSkillsReply] = useState("");
  /** Parsed from last successful “List available skills” response. */
  const [skillsCatalog, setSkillsCatalog] = useState<SkillInfo[] | null>(null);
  const [skillsFilter, setSkillsFilter] = useState("");
  const [discoveryReply, setDiscoveryReply] = useState("");
  const [skillsBusy, setSkillsBusy] = useState(false);
  /** Leader arm: `teleop` crate (`leader-arm-sender`) + robot `udp_leader_receiver`. */
  const [teleopBinaryPath, setTeleopBinaryPath] = useState("");
  const [teleopRobotIp, setTeleopRobotIp] = useState(readStoredRobotIp);
  const [teleopDevice, setTeleopDevice] = useState(
    "/dev/cu.usbmodem5ABA1283041",
  );
  const [teleopUdpPort, setTeleopUdpPort] = useState(9999);
  const [teleopBaud, setTeleopBaud] = useState(1_000_000);
  const [teleopFreq, setTeleopFreq] = useState(100);
  const [teleopServoIds, setTeleopServoIds] = useState("1,2,3,4,5,6");
  const [teleopDevices, setTeleopDevices] = useState<string[]>([]);
  const [teleopRunning, setTeleopRunning] = useState(false);
  const [teleopLastError, setTeleopLastError] = useState<string | null>(null);
  const [teleopReceiverReply, setTeleopReceiverReply] = useState("");
  const [cameraServiceReply, setCameraServiceReply] = useState("");
  const [mapStatus, setMapStatus] = useState<string>(
    "Waiting for /map (nav stack must publish OccupancyGrid)…",
  );
  /** Text published as std_msgs/String to `/brain/tts` (innate-os brain_client TTS). */
  const [brainTtsText, setBrainTtsText] = useState("");
  const [brainTtsStatus, setBrainTtsStatus] = useState<string | null>(null);
  /** Supervisor text injection → brain-rot via chat_in. */
  const [supervisorText, setSupervisorText] = useState("");
  const [supervisorLog, setSupervisorLog] = useState<{ ts: number; text: string; reward?: number }[]>([]);
  const supervisorMaxEntries = 50;
  /** Last reward value sent (-5..+5). */
  const [lastReward, setLastReward] = useState<number | null>(null);
  /** Supervisor panel drag position (offset from default). */
  const [supPos, setSupPos] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const supDragRef = useRef<{ startX: number; startY: number; originX: number; originY: number } | null>(null);
  const [armUtilsReply, setArmUtilsReply] = useState<string | null>(null);
  const [armRebooted, setArmRebooted] = useState(false);
  /** Manual joint slider positions (radians) for the Joint Controller panel. */
  const [jointSliders, setJointSliders] = useState<number[]>([0, 0, 0, 0, 0, 0]);

  /** Neck tilt in degrees: negative = look down, positive = look up. Range -25 to +30. */
  const [neckAngleDeg, setNeckAngleDeg] = useState(0);
  /** True while a nod or sweep animation is in progress. */
  const [neckBusy, setNeckBusy] = useState(false);

  /** True while an emotion arm animation is running. */
  const [armBusy, setArmBusy] = useState(false);
  /** Which emotion is actively playing (for button highlight). */
  const [activeEmotion, setActiveEmotion] = useState<string | null>(null);

  /** E-STOP overlay state. */
  const [estopBusy, setEstopBusy] = useState(false);
  const [estopResult, setEstopResult] = useState<"ok" | "err" | null>(null);
  const [estopErrHint, setEstopErrHint] = useState<string | null>(null);
  const estopResultTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  /** End-effector Cartesian target (URDF frame, metres). Orientation is fixed: pitch=0.5 (grip down). */
  const [eeTarget, setEeTarget] = useState({ x: 0.41, y: -0.06, z: 0.21 });
  const EE_FIXED_ROLL = 0.0;
  const EE_FIXED_PITCH = 0.5;
  const EE_FIXED_YAW = 0.0;
  /** When true, every eeTarget change auto-sends arm_cartesian (trajectory following). */
  const [eeSync, setEeSync] = useState(false);
  const eeAutoSendTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  /** Whole-body mode: EE target is in world frame; solver moves arm + base jointly. */
  const [wholeBodyMode, setWholeBodyMode] = useState(false);
  /** Base goal for the "drive to target" keypoint follower — world frame (metres). */
  const [baseTarget, setBaseTarget] = useState<{ worldX: number; worldY: number } | null>(null);
  /** Auto-drive loop handle. When running, sends cmd_vel at ~5 Hz until close enough. */
  const autoDriveRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const [isAutoDriving, setIsAutoDriving] = useState(false);

  /** When true, robot-gateway applies IPC `arm_joint_state` (brain-rot / Conductor stream). */
  const [selfActiveArm, setSelfActiveArm] = useState(() => {
    try {
      const v = localStorage.getItem("conductor_self_active_arm");
      if (v === "1") return true;
      if (v === "0") return false;
    } catch {
      /* ignore */
    }
    return false;
  });
  /** Optional ~20 Hz echo of measured joints (disable when brain-rot sends arm targets). */
  const [streamArmHold, setStreamArmHold] = useState(() => {
    try {
      const v = localStorage.getItem("conductor_stream_arm_hold");
      if (v === "1") return true;
      if (v === "0") return false;
    } catch {
      /* ignore */
    }
    return false;
  });
  const jointLiveRef = useRef(jointLive);
  /** `brain-rot` control req-rep socket (default <code className="mono">/tmp/br-control.sock</code>). */
  const [brainRotAddr, setBrainRotAddr] = useState("/tmp/br-control.sock");
  const [brainRotReply, setBrainRotReply] = useState<string | null>(null);
  /** When true, conductor may continue actuation without pausing for user prompts (e.g. confusion/paper handling). */
  const [freeWill, setFreeWill] = useState(() => {
    try {
      const v = localStorage.getItem("conductor_free_will");
      if (v === "1") return true;
      if (v === "0") return false;
    } catch {
      /* ignore */
    }
    return false;
  });

  // ── AI agent timeline (brain_trace channel from brain-rot → gateway) ──────
  type BrainTraceEntry = {
    ts: number;
    agent: string;
    event: string;
    elapsed_ms: number | null;
    model: string | null;
    detail: unknown;
  };
  const [brainTraceLog, setBrainTraceLog] = useState<BrainTraceEntry[]>([]);
  const brainTraceMaxEntries = 200;

  // ── Speech transcript log (channel:"transcript" from /brain/chat_in) ────────
  type TranscriptEntry = { ts: number; text: string };
  const [transcriptLog, setTranscriptLog] = useState<TranscriptEntry[]>([]);
  const transcriptMaxEntries = 100;

  // ── yap dictate (live macOS Speech.framework STT) ────────────────────────
  const [yapRunning, setYapRunning] = useState(false);
  const [yapAvailable, setYapAvailable] = useState<boolean | null>(null);

  // ── Voice stream (raw PCM → brain-rot via gateway audio_chunk) ─────────
  const [voiceStreaming, setVoiceStreaming] = useState(false);
  const voiceStreamRef = useRef<MediaStream | null>(null);
  const voiceContextRef = useRef<AudioContext | null>(null);
  const voiceProcessorRef = useRef<ScriptProcessorNode | null>(null);
  const VOICE_STREAM_SAMPLE_RATE = 24_000;

  // ── Mapping / Navigation status (from mode_manager topics) ───────────────
  const [navMode, setNavMode] = useState<string | null>(null);
  const [navAvailableMaps, setNavAvailableMaps] = useState<string[]>([]);
  const [navCurrentMap, setNavCurrentMap] = useState<string | null>(null);
  const [navSaveMapName, setNavSaveMapName] = useState("");
  const [navChangeMapTarget, setNavChangeMapTarget] = useState("");
  const [navDeleteMapTarget, setNavDeleteMapTarget] = useState("");
  const [navSvcBusy, setNavSvcBusy] = useState(false);
  const navSvcAbort = useRef<AbortController | null>(null);
  const [navSvcReply, setNavSvcReply] = useState<{ ok: boolean; message: string } | null>(null);

  /** Repo root path (display only). */
  const [workspaceRoot, setWorkspaceRoot] = useState("");
  const [rgRunning, setRgRunning] = useState(false);
  const [rpRunning, setRpRunning] = useState(false);
  const [brRunning, setBrRunning] = useState(false);
  const [rgConfig, setRgConfig] = useState("config/robot-gateway.yaml");
  /** Optional full `ws://…` — when set, overrides robot IP + port. */
  const [rgWsUrl, setRgWsUrl] = useState("");
  const [robotIp, setRobotIp] = useState(readStoredRobotIp);
  const [rosbridgePort, setRosbridgePort] = useState(readStoredRosbridgePort);
  const [rgIpcTel, setRgIpcTel] = useState("/tmp/rg-telemetry.sock");
  const [rgIpcSkills, setRgIpcSkills] = useState("/tmp/rg-skills.sock");
  const [rgIpcPlanner, setRgIpcPlanner] = useState(readStoredIpcPlannerAddr);
  /** When true, gateway does not bind planner TCP so standalone robot-planner can use the same address. */
  const [rgGatewayNoPlanner, setRgGatewayNoPlanner] = useState(readStoredGatewayNoPlanner);
  const [brIpc, setBrIpc] = useState("/tmp/rg-telemetry.sock");
  const [brCharacter, setBrCharacter] = useState("config/default/character.yaml");
  const [brSecrets, setBrSecrets] = useState("secret.env");

  // Character profile selection
  const [availableProfiles, setAvailableProfiles] = useState<string[]>(["default"]);
  const [selectedProfile, setSelectedProfile] = useState("default");
  const [activeProfile, setActiveProfile] = useState<CharacterProfile>(DEFAULT_PROFILE);
  const [profileLoading, setProfileLoading] = useState(false);
  const [serviceLogs, setServiceLogs] = useState<
    { id: number; service: string; stream: string; text: string }[]
  >([]);
  const serviceLogIdRef = useRef(0);
  const logViewportRef = useRef<HTMLDivElement>(null);
  const [logPanelOpen, setLogPanelOpen] = useState(true);
  const [logTab, setLogTab] = useState<
    "logs" | "timeline" | "personality" | "skills" | "purpose"
  >("logs");
  const [servicesBusy, setServicesBusy] = useState(false);
  /** When a service is running, left-panel cards can hide config fields; reset to open when it stops. */
  const [leftSvcDetailsOpen, setLeftSvcDetailsOpen] = useState({
    gateway: true,
    planner: true,
    brain: true,
    client: true,
  });
  /** Resizable panels: pixel widths with drag handles */
  const [leftWidth, setLeftWidth] = useState(290);
  const [leftCollapsed, setLeftCollapsed] = useState(false);
  const leftWidthBeforeCollapse = useRef(290);
  const [rightWidth, setRightWidth] = useState(310);
  const draggingRef = useRef<{ side: "left" | "right"; startX: number; startWidth: number } | null>(null);

  // ── Brain trace Gantt timeline data ───────────────────────────────────────
  type TimelineCycle = {
    startTs: number; endTs: number; inProgress: boolean;
    event: string; model: string | null; elapsedMs: number | null;
  };
  type TimelineLane = { agent: string; cycles: TimelineCycle[] };

  const timelineData = useMemo((): { lanes: TimelineLane[]; minTs: number; maxTs: number } | null => {
    if (brainTraceLog.length === 0) return null;
    const now = Date.now();
    const windowMs = 90_000;
    const entries = brainTraceLog.filter(e => e.ts >= now - windowMs);
    if (entries.length === 0) return null;

    const agentOrder = ["arm", "nav", "voice", "single"];
    const agentsInLog = [...new Set(entries.map(e => e.agent))];
    const agents = [
      ...agentOrder.filter(a => agentsInLog.includes(a)),
      ...agentsInLog.filter(a => !agentOrder.includes(a)),
    ];

    const lanesMap: Record<string, TimelineCycle[]> = {};
    for (const agent of agents) {
      lanesMap[agent] = [];
      let start: BrainTraceEntry | null = null;
      for (const e of entries.filter(e => e.agent === agent)) {
        if (e.event === "cycle_start") {
          start = e;
        } else if (start && (e.event === "response" || e.event === "parsed" || e.event.includes("error"))) {
          lanesMap[agent].push({ startTs: start.ts, endTs: e.ts, inProgress: false, event: e.event, model: e.model, elapsedMs: e.elapsed_ms });
          start = null;
        }
      }
      if (start) {
        lanesMap[agent].push({ startTs: start.ts, endTs: now, inProgress: true, event: "…", model: null, elapsedMs: null });
      }
    }

    const minTs = Math.min(...entries.map(e => e.ts));
    return { lanes: agents.map(a => ({ agent: a, cycles: lanesMap[a] })), minTs, maxTs: now };
  }, [brainTraceLog]);

  // ── Per-agent latency statistics (full log, not windowed) ─────────────────
  const agentStats = useMemo(() => {
    const VLM_AGENTS = ["arm", "nav", "voice"] as const;
    type AgentKey = typeof VLM_AGENTS[number];
    type Stat = { count: number; last: number | null; avg: number | null; min: number | null; max: number | null; p50: number | null };

    const result = {} as Record<AgentKey, Stat>;
    for (const agent of VLM_AGENTS) {
      const samples: number[] = [];
      let start: BrainTraceEntry | null = null;
      for (const e of brainTraceLog.filter(e => e.agent === agent)) {
        if (e.event === "cycle_start") { start = e; }
        else if (start && (e.event === "response" || e.event === "parsed") && e.elapsed_ms != null) {
          samples.push(e.elapsed_ms);
          start = null;
        }
      }
      if (samples.length === 0) {
        result[agent] = { count: 0, last: null, avg: null, min: null, max: null, p50: null };
      } else {
        const sorted = [...samples].sort((a, b) => a - b);
        result[agent] = {
          count: samples.length,
          last: samples[samples.length - 1]!,
          avg: samples.reduce((s, v) => s + v, 0) / samples.length,
          min: sorted[0]!,
          max: sorted[sorted.length - 1]!,
          p50: sorted[Math.floor(sorted.length / 2)]!,
        };
      }
    }
    return result;
  }, [brainTraceLog]);

  const effectiveRobotWsUrl = useMemo(() => {
    const manual = rgWsUrl.trim();
    if (manual.length > 0) return manual;
    const ip = robotIp.trim();
    if (ip.length === 0) return "";
    const p =
      Number.isFinite(rosbridgePort) && rosbridgePort >= 1 && rosbridgePort <= 65535
        ? rosbridgePort
        : 9090;
    return `ws://${ip}:${p}`;
  }, [robotIp, rosbridgePort, rgWsUrl]);


  useEffect(() => {
    try {
      localStorage.setItem("conductor_robot_ip", robotIp);
    } catch {
      /* ignore */
    }
  }, [robotIp]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_rosbridge_port", String(rosbridgePort));
    } catch {
      /* ignore */
    }
  }, [rosbridgePort]);

  useEffect(() => {
    if (rgRunning) {
      setLeftSvcDetailsOpen((s) => ({ ...s, gateway: false }));
    } else {
      setLeftSvcDetailsOpen((s) => ({ ...s, gateway: true }));
    }
  }, [rgRunning]);

  useEffect(() => {
    if (rpRunning) {
      setLeftSvcDetailsOpen((s) => ({ ...s, planner: false }));
    } else {
      setLeftSvcDetailsOpen((s) => ({ ...s, planner: true }));
    }
  }, [rpRunning]);

  useEffect(() => {
    if (brRunning) {
      setLeftSvcDetailsOpen((s) => ({ ...s, brain: false }));
      setLogTab("timeline");
      setLogPanelOpen(true);
    } else {
      setLeftSvcDetailsOpen((s) => ({ ...s, brain: true }));
    }
  }, [brRunning]);

  // Discover available character profiles on mount
  useEffect(() => {
    listCharacterProfiles()
      .then((profiles) => {
        setAvailableProfiles(profiles.length > 0 ? profiles : ["default"]);
      })
      .catch(() => setAvailableProfiles(["default"]));
  }, []);

  // Load character profile when selection changes
  useEffect(() => {
    let cancelled = false;
    setProfileLoading(true);
    loadCharacterProfile(selectedProfile)
      .then((profile) => {
        if (cancelled) return;
        setActiveProfile(profile);
        const dir = profileConfigDir(selectedProfile);
        setBrCharacter(`${dir}/character.yaml`);
      })
      .catch((e) => {
        if (cancelled) return;
        console.warn(`Failed to load profile "${selectedProfile}":`, e);
        setActiveProfile(DEFAULT_PROFILE);
        setBrCharacter("config/default/character.yaml");
      })
      .finally(() => {
        if (!cancelled) setProfileLoading(false);
      });
    return () => { cancelled = true; };
  }, [selectedProfile]);

  useEffect(() => {
    if (!connected) {
      setLeftSvcDetailsOpen((s) => ({ ...s, client: true }));
    }
  }, [connected]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_ipc_telemetry", addr.trim());
    } catch {
      /* ignore */
    }
  }, [addr]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_ipc_skills", skillsAddr.trim());
    } catch {
      /* ignore */
    }
  }, [skillsAddr]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_ipc_planner", rgIpcPlanner.trim());
    } catch {
      /* ignore */
    }
  }, [rgIpcPlanner]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_gateway_no_planner", rgGatewayNoPlanner ? "1" : "0");
    } catch {
      /* ignore */
    }
  }, [rgGatewayNoPlanner]);

  useEffect(() => {
    const id = window.setInterval(() => {
      const n = ipcHzWindowRef.current;
      ipcHzWindowRef.current = 0;
      setIpcHz(n);
    }, 1000);
    return () => window.clearInterval(id);
  }, []);

  const revokeTopicBlob = useCallback((topic: string) => {
    const u = cameraBlobUrlsRef.current[topic];
    if (u?.startsWith("blob:")) {
      URL.revokeObjectURL(u);
    }
    delete cameraBlobUrlsRef.current[topic];
  }, []);

  const clearAllCameras = useCallback(() => {
    if (cameraRafRef.current !== null) {
      cancelAnimationFrame(cameraRafRef.current);
      cameraRafRef.current = null;
    }
    pendingCameraFrameRef.current = {};
    pendingCameraHzRef.current = {};
    for (const t of Object.keys(cameraBlobUrlsRef.current)) {
      revokeTopicBlob(t);
    }
    cameraFrameTimesRef.current = {};
    setCameraFeeds({});
    setCameraHz({});
  }, [revokeTopicBlob]);

  const saveCameraImageToOutput = useCallback(async (topic: string, src: string) => {
    if (!src) return;
    setCameraSaveBusy(topic);
    setCameraSaveToast(null);
    try {
      const res = await fetch(src);
      const buf = await res.arrayBuffer();
      const bytes = Array.from(new Uint8Array(buf));
      try {
        const path = await invoke<string>("save_image_to_output", { bytes, topicHint: topic });
        setCameraSaveToast(`Saved: ${path}`);
      } catch {
        const ext = sniffExtFromImageBytes(buf);
        const a = document.createElement("a");
        a.href = src;
        a.download = `${topicToFilenameStem(topic)}_${Date.now()}.${ext}`;
        a.rel = "noopener";
        document.body.appendChild(a);
        a.click();
        a.remove();
        setCameraSaveToast("Download started (open the Conductor app to write under output/)");
      }
    } catch (e) {
      setCameraSaveToast(`Save failed: ${String(e)}`);
    } finally {
      setCameraSaveBusy(null);
      window.setTimeout(() => setCameraSaveToast(null), 4500);
    }
  }, []);

  useEffect(() => {
    plottingEnabledRef.current = plottingEnabled;
  }, [plottingEnabled]);

  useEffect(() => {
    if (jointLive) jointLiveRef.current = jointLive;
  }, [jointLive]);

  useEffect(() => {
    if (!selfActiveArm) setStreamArmHold(false);
  }, [selfActiveArm]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_self_active_arm", selfActiveArm ? "1" : "0");
    } catch {
      /* ignore */
    }
  }, [selfActiveArm]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_stream_arm_hold", streamArmHold ? "1" : "0");
    } catch {
      /* ignore */
    }
  }, [streamArmHold]);

  useEffect(() => {
    try {
      localStorage.setItem("conductor_free_will", freeWill ? "1" : "0");
    } catch {
      /* ignore */
    }
  }, [freeWill]);

  const sendSelfActiveArm = useCallback(async (enabled: boolean) => {
    const line = JSON.stringify({ op: "self_active_arm", enabled });
    try {
      await invoke("gateway_send", { line });
    } catch (e) {
      setLastError(String(e));
    }
  }, []);

  const sendJointSliders = useCallback(async (positions: number[]) => {
    const line = JSON.stringify({ op: "arm_joint_state", position: positions });
    try {
      await invoke("gateway_send", { line });
    } catch (e) {
      setLastError(String(e));
    }
  }, []);

  const sendNeckAngle = useCallback(async (angleDeg: number) => {
    const line = JSON.stringify({ op: "neck_joint_state", angle_deg: Math.round(angleDeg) });
    try {
      await invoke("gateway_send", { line });
    } catch (e) {
      setLastError(String(e));
    }
  }, []);

  const playNeckMotionByTag = useCallback(
    async (tag: string) => {
      if (neckBusy) return;
      const motion = neckMotionByTag.get(tag);
      if (!motion) return;
      setNeckBusy(true);
      try {
        const endDeg = await playNeckMotionPreset(motion, sendNeckAngle, neckAngleDeg);
        setNeckAngleDeg(endDeg);
      } finally {
        setNeckBusy(false);
      }
    },
    [neckBusy, neckAngleDeg, sendNeckAngle],
  );

  /**
   * Smoothly move the arm from the current measured position to a target pose.
   * Interpolates over ~700 ms at ~25 fps (18 steps). Does nothing if not connected or arm IPC is off.
   */
  const playEmotionPose = useCallback(async (name: string) => {
    if (armBusy) return;
    const target = getArmPose6(name);
    if (!target) return;
    setArmBusy(true);
    setActiveEmotion(name);
    const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
    const STEPS = 18;
    const STEP_MS = 40;
    try {
      // Snapshot current position (fall back to zeros if no live data)
      const live = jointLiveRef.current;
      const start = live && live.position.length >= 6
        ? live.position.slice(0, 6)
        : [0, 0, 0, 0, 0, 0];
      for (let s = 1; s <= STEPS; s++) {
        const t = s / STEPS;
        const ease = t < 0.5 ? 2 * t * t : -1 + (4 - 2 * t) * t; // ease-in-out
        const pos = start.map((sv, i) => sv + (target[i]! - sv) * ease);
        const line = JSON.stringify({ op: "arm_joint_state", position: pos });
        try { await invoke("gateway_send", { line }); } catch { /* ignore */ }
        await sleep(STEP_MS);
      }
      // Ensure we land exactly on target
      await invoke("gateway_send", {
        line: JSON.stringify({ op: "arm_joint_state", position: target }),
      }).catch(() => { /* ignore */ });
      setJointSliders(target.map((v) => +v.toFixed(4)));
    } finally {
      setArmBusy(false);
      setActiveEmotion(null);
    }
  }, [armBusy, jointLiveRef]);

  /** Multi-keyframe emotion from config/emotions.yaml (wave, fist_pump, look_around, …). */
  const playEmotionAnimation = useCallback(
    async (name: string) => {
      if (armBusy) return;
      const em = emotionByName.get(name);
      if (!em || em.keyframes.length < 2) return;
      setArmBusy(true);
      setActiveEmotion(name);
      const sendLine = async (line: string) => {
        try {
          await invoke("gateway_send", { line });
        } catch {
          /* ignore */
        }
      };
      try {
        await playEmotionKeyframes(em, sendLine);
        const last = lastArmPose6(em);
        if (last) setJointSliders(last.map((v) => +v.toFixed(4)));
      } finally {
        setArmBusy(false);
        setActiveEmotion(null);
      }
    },
    [armBusy],
  );

  const sendArmCartesian = useCallback(async (
    x: number, y: number, z: number,
    roll: number, pitch: number, yaw: number,
  ) => {
    if (wholeBodyMode && robotPoseRef.current) {
      const { worldX: bx, worldY: by, yaw: bt } = robotPoseRef.current;
      const line = JSON.stringify({
        op: "arm_cartesian_world", x, y, z,
        base_x: bx, base_y: by, base_theta: bt,
      });
      try { await invoke("gateway_send", { line }); }
      catch (e) { setLastError(String(e)); }
    } else {
      const line = JSON.stringify({ op: "arm_cartesian", x, y, z, roll, pitch, yaw });
      try { await invoke("gateway_send", { line }); }
      catch (e) { setLastError(String(e)); }
    }
  }, [wholeBodyMode, robotPoseRef]);

  /** Drive-to-base-target: sends a proportional cmd_vel toward baseTarget (world frame). */
  const sendBaseTargetCmdVel = useCallback(async () => {
    const pose = robotPoseRef.current;
    if (!baseTarget) return;
    if (!pose) {
      setLastError("Base target: no robot pose — waiting for AMCL / pose telemetry");
      return;
    }
    const dx = baseTarget.worldX - pose.worldX;
    const dy = baseTarget.worldY - pose.worldY;
    const dist = Math.sqrt(dx * dx + dy * dy);
    if (dist < 0.05) {
      // Close enough — stop
      try { await invoke("gateway_send", { line: JSON.stringify({ op: "cmd_vel", linear_x: 0, angular_z: 0 }) }); }
      catch { /* ignore */ }
      return;
    }
    // Body-frame components
    const cos = Math.cos(pose.yaw);
    const sin = Math.sin(pose.yaw);
    const fwd  =  cos * dx + sin * dy;
    const left = -sin * dx + cos * dy;
    const headingErr = Math.atan2(left, fwd);
    const KL = 0.4; // m/s per m
    const KA = 1.0; // rad/s per rad
    const linearX  = Math.max(-0.3, Math.min(0.3, fwd  * KL));
    const angularZ = Math.max(-1.2, Math.min(1.2, headingErr * KA));
    try {
      await invoke("gateway_send", { line: JSON.stringify({ op: "cmd_vel", linear_x: linearX, angular_z: angularZ }) });
    } catch (e) { setLastError(String(e)); }
  }, [robotPoseRef, baseTarget]);

  // Stable ref so the setInterval closure always calls the latest version
  // even when baseTarget or robotPoseRef.current change.
  const sendBaseTargetCmdVelRef = useRef(sendBaseTargetCmdVel);
  useEffect(() => { sendBaseTargetCmdVelRef.current = sendBaseTargetCmdVel; }, [sendBaseTargetCmdVel]);

  /** Start/stop automatic base-target following at 5 Hz. */
  const toggleAutoDrive = useCallback(() => {
    if (autoDriveRef.current !== null) {
      clearInterval(autoDriveRef.current);
      autoDriveRef.current = null;
      setIsAutoDriving(false);
      void invoke("gateway_send", { line: JSON.stringify({ op: "cmd_vel", linear_x: 0, angular_z: 0 }) }).catch(() => {});
    } else {
      autoDriveRef.current = setInterval(() => { void sendBaseTargetCmdVelRef.current(); }, 200);
      setIsAutoDriving(true);
    }
  }, []);

  /** Called from 3D viewer drag; updates x/y/z only, keeps orientation. */
  const handleEEDrag = useCallback((x: number, y: number, z: number) => {
    setEeTarget((prev) => ({ ...prev, x, y, z }));
  }, []);

  /**
   * Trajectory-follow effect: fires whenever eeTarget changes while Sync is on.
   * Debounced 80 ms so rapid drag/slider moves coalesce into one send per settle.
   */
  useEffect(() => {
    if (!eeSync || !connected || !selfActiveArm) return;
    if (eeAutoSendTimerRef.current) clearTimeout(eeAutoSendTimerRef.current);
    eeAutoSendTimerRef.current = setTimeout(() => {
      void sendArmCartesian(
        eeTarget.x, eeTarget.y, eeTarget.z,
        EE_FIXED_ROLL, EE_FIXED_PITCH, EE_FIXED_YAW,
      );
    }, 80);
    return () => {
      if (eeAutoSendTimerRef.current) clearTimeout(eeAutoSendTimerRef.current);
    };
  }, [eeTarget, eeSync, connected, selfActiveArm, sendArmCartesian]);

  useEffect(() => {
    if (!connected) return;
    void sendSelfActiveArm(selfActiveArm);
  }, [connected, selfActiveArm, sendSelfActiveArm]);

  useEffect(() => {
    if (!connected || !selfActiveArm || !streamArmHold || armBusy) return;
    const id = window.setInterval(() => {
      const j = jointLiveRef.current;
      if (!j || j.position.length < 6) return;
      const line = JSON.stringify({
        op: "arm_joint_state",
        position: j.position.slice(0, 6),
      });
      void invoke("gateway_send", { line });
    }, 50);
    return () => clearInterval(id);
  }, [connected, selfActiveArm, streamArmHold, armBusy]);

  const brainRotControl = useCallback(
    async (payload: Record<string, unknown>) => {
      setLastError(null);
      const line = JSON.stringify(payload);
      try {
        const r = await invoke<string>("brain_rot_control", {
          addr: brainRotAddr,
          line,
        });
        setBrainRotReply(formatJsonMaybe(r));
      } catch (e) {
        setLastError(String(e));
        setBrainRotReply(null);
      }
    },
    [brainRotAddr],
  );

  const sendCmdVel = useCallback(
    async (linearX: number, angularZ: number) => {
      const line = JSON.stringify({
        op: "cmd_vel",
        linear_x: linearX,
        angular_z: angularZ,
      });
      try {
        await invoke("gateway_send", { line });
      } catch (e) {
        setLastError(String(e));
      }
    },
    [],
  );

  const linearRef = useRef(linear);
  linearRef.current = linear;
  const angularRef = useRef(angular);
  angularRef.current = angular;

  useEffect(() => {
    const pressed = new Set<string>();

    const computeVel = () => {
      let lx = 0;
      let az = 0;
      if (pressed.has("ArrowUp")) lx += linearRef.current;
      if (pressed.has("ArrowDown")) lx -= linearRef.current;
      if (pressed.has("ArrowLeft")) az += angularRef.current;
      if (pressed.has("ArrowRight")) az -= angularRef.current;
      return { lx, az };
    };

    const onKeyDown = (e: KeyboardEvent) => {
      if (!["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(e.key)) return;
      if ((e.target as HTMLElement)?.tagName === "INPUT" || (e.target as HTMLElement)?.tagName === "TEXTAREA") return;
      e.preventDefault();
      if (pressed.has(e.key)) return;
      pressed.add(e.key);
      const { lx, az } = computeVel();
      void sendCmdVel(lx, az);
    };

    const onKeyUp = (e: KeyboardEvent) => {
      if (!pressed.has(e.key)) return;
      pressed.delete(e.key);
      const { lx, az } = computeVel();
      void sendCmdVel(lx, az);
    };

    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("keyup", onKeyUp);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("keyup", onKeyUp);
    };
  }, [sendCmdVel]);

  const sendBrainTts = useCallback(async () => {
    const text = brainTtsText.trim();
    if (!text) {
      setLastError("Brain TTS: text is empty");
      setBrainTtsStatus(null);
      return;
    }
    const line = JSON.stringify({ op: "brain_tts", text });
    setLastError(null);
    try {
      await invoke("gateway_send", { line });
      setBrainTtsStatus(
        "Queued to robot-gateway (telemetry IPC). If there is still no sound on the robot: " +
          "ensure brain_client is running, robot-gateway points at the robot’s rosbridge " +
          "(not only localhost), INNATE_PROXY_URL + INNATE_SERVICE_KEY are set on the robot, " +
          "and speaker volume / aplay works. Check brain_client logs for TTS skipped / Cartesia errors.",
      );
    } catch (e) {
      setLastError(String(e));
      setBrainTtsStatus(null);
    }
  }, [brainTtsText]);

  // ── Supervisor: text injection + reward RL ─────────────────────────────────

  const REWARD_SCALE: { value: number; emoji: string; label: string }[] = [
    { value: -5, emoji: "💀", label: "Terrible" },
    { value: -4, emoji: "😡", label: "Very bad" },
    { value: -3, emoji: "👎", label: "Bad" },
    { value: -2, emoji: "😒", label: "Not good" },
    { value: -1, emoji: "😕", label: "Meh" },
    { value:  0, emoji: "😐", label: "Neutral" },
    { value:  1, emoji: "🙂", label: "Okay" },
    { value:  2, emoji: "👍", label: "Good" },
    { value:  3, emoji: "😊", label: "Nice" },
    { value:  4, emoji: "🌟", label: "Great" },
    { value:  5, emoji: "🏆", label: "Excellent" },
  ];

  const sendSupervisorText = useCallback(async () => {
    const text = supervisorText.trim();
    if (!text) return;
    const line = JSON.stringify({ op: "chat_in", text: `[SUPERVISOR] ${text}` });
    try {
      await invoke("gateway_send", { line });
      setSupervisorLog((prev) => {
        const next = [...prev, { ts: Date.now(), text }];
        return next.length > supervisorMaxEntries ? next.slice(-supervisorMaxEntries) : next;
      });
      setSupervisorText("");
    } catch (e) {
      setLastError(String(e));
    }
  }, [supervisorText]);

  const sendReward = useCallback(async (value: number, emoji: string, label: string) => {
    const sign = value >= 0 ? "+" : "";
    const rewardText = `[SUPERVISOR REWARD: ${sign}${value}/5 ${emoji}] ${label}`;
    const line = JSON.stringify({ op: "chat_in", text: rewardText });
    try {
      await invoke("gateway_send", { line });
      setLastReward(value);
      setSupervisorLog((prev) => {
        const next = [...prev, { ts: Date.now(), text: `${emoji} ${sign}${value}/5 — ${label}`, reward: value }];
        return next.length > supervisorMaxEntries ? next.slice(-supervisorMaxEntries) : next;
      });
      setTimeout(() => setLastReward(null), 1500);
    } catch (e) {
      setLastError(String(e));
    }
  }, []);

  // ── Supervisor panel drag ──────────────────────────────────────────────────
  const onSupDragStart = useCallback((e: React.PointerEvent) => {
    e.preventDefault();
    e.stopPropagation();
    (e.target as HTMLElement).setPointerCapture(e.pointerId);
    supDragRef.current = { startX: e.clientX, startY: e.clientY, originX: supPos.x, originY: supPos.y };
  }, [supPos]);

  const onSupDragMove = useCallback((e: React.PointerEvent) => {
    if (!supDragRef.current) return;
    const dx = e.clientX - supDragRef.current.startX;
    const dy = e.clientY - supDragRef.current.startY;
    setSupPos({ x: supDragRef.current.originX + dx, y: supDragRef.current.originY + dy });
  }, []);

  const onSupDragEnd = useCallback(() => {
    supDragRef.current = null;
  }, []);

  // ── yap: check availability on mount ──────────────────────────────────────
  useEffect(() => {
    invoke<boolean>("yap_available")
      .then((ok) => setYapAvailable(ok))
      .catch(() => setYapAvailable(false));
  }, []);

  // ── yap dictate: start/stop ─────────────────────────────────────────────
  const startYap = useCallback(async () => {
    try {
      await invoke("yap_start");
      setYapRunning(true);
    } catch (e) {
      setLastError(`yap: ${String(e)}`);
    }
  }, []);

  const stopYap = useCallback(async () => {
    try { await invoke("yap_stop"); } catch { /* ignore */ }
    setYapRunning(false);
  }, []);

  const toggleYap = useCallback(() => {
    if (yapRunning) { void stopYap(); } else { void startYap(); }
  }, [yapRunning, startYap, stopYap]);

  // Listen for yap transcript events
  useEffect(() => {
    let cancelled = false;
    let unlistenTranscript: (() => void) | undefined;
    let unlistenStopped: (() => void) | undefined;
    (async () => {
      unlistenTranscript = await listen<string>("yap-transcript", (ev) => {
        if (cancelled) return;
        const text = ev.payload.trim();
        if (!text) return;
        console.log(`[yap] ${text}`);
        setTranscriptLog((prev) => {
          const next = [...prev, { ts: Date.now(), text: `[yap] ${text}` }];
          return next.length > transcriptMaxEntries ? next.slice(-transcriptMaxEntries) : next;
        });
        if (connected) {
          const line = JSON.stringify({ op: "chat_in", text });
          invoke("gateway_send", { line }).catch(() => {});
        }
      });
      unlistenStopped = await listen("yap-stopped", () => {
        if (!cancelled) setYapRunning(false);
      });
    })();
    return () => {
      cancelled = true;
      unlistenTranscript?.();
      unlistenStopped?.();
    };
  }, [connected, transcriptMaxEntries]);

  // Cleanup yap on unmount
  useEffect(() => () => { invoke("yap_stop").catch(() => {}); }, []);

  // ── Voice stream: raw PCM → brain-rot via gateway ──────────────────────
  const stopVoiceStreaming = useCallback(() => {
    voiceProcessorRef.current?.disconnect();
    voiceProcessorRef.current = null;
    voiceContextRef.current?.close();
    voiceContextRef.current = null;
    voiceStreamRef.current?.getTracks().forEach((t) => t.stop());
    voiceStreamRef.current = null;
    setVoiceStreaming(false);
  }, []);

  const startVoiceStreaming = useCallback(async () => {
    if (!connected) {
      setLastError("Connect to gateway telemetry first");
      return;
    }
    try {
      const stream = await navigator.mediaDevices.getUserMedia({
        audio: { sampleRate: VOICE_STREAM_SAMPLE_RATE, channelCount: 1, echoCancellation: true, noiseSuppression: true },
      });
      voiceStreamRef.current = stream;

      const ctx = new AudioContext({ sampleRate: VOICE_STREAM_SAMPLE_RATE });
      voiceContextRef.current = ctx;
      const source = ctx.createMediaStreamSource(stream);

      const processor = ctx.createScriptProcessor(4096, 1, 1);
      voiceProcessorRef.current = processor;

      processor.onaudioprocess = (e: AudioProcessingEvent) => {
        const data = e.inputBuffer.getChannelData(0);
        const pcm16 = new Int16Array(data.length);
        for (let i = 0; i < data.length; i++) {
          const s = Math.max(-1, Math.min(1, data[i]));
          pcm16[i] = s < 0 ? s * 0x8000 : s * 0x7FFF;
        }
        const bytes = new Uint8Array(pcm16.buffer);
        let bin = "";
        for (let j = 0; j < bytes.length; j++) bin += String.fromCharCode(bytes[j]);
        const b64 = btoa(bin);
        const line = JSON.stringify({ op: "audio_chunk", sample_rate: VOICE_STREAM_SAMPLE_RATE, data: b64 });
        invoke("gateway_send", { line }).catch(() => {});
      };

      source.connect(processor);
      processor.connect(ctx.destination);
      setVoiceStreaming(true);
    } catch (e) {
      setLastError(`Voice stream mic: ${String(e)}`);
    }
  }, [connected]);

  const toggleVoiceStreaming = useCallback(() => {
    if (voiceStreaming) {
      stopVoiceStreaming();
    } else {
      void startVoiceStreaming();
    }
  }, [voiceStreaming, stopVoiceStreaming, startVoiceStreaming]);

  useEffect(() => () => { stopVoiceStreaming(); }, [stopVoiceStreaming]);

  // Stop voice streaming when gateway disconnects
  useEffect(() => {
    if (!connected && voiceStreaming) stopVoiceStreaming();
  }, [connected, voiceStreaming, stopVoiceStreaming]);

  useEffect(() => {
    let cancelled = false;
    let unlistenTelemetry: (() => void) | undefined;
    let unlistenDisc: (() => void) | undefined;

    const setup = async () => {
      const fnTel = await listen<string>("telemetry", (ev) => {
        const payload = ev.payload;
        ipcHzWindowRef.current += 1;
        setIpcMsgCount((c) => c + 1);
        let parsed: TelemetryLine | null = null;
        try { parsed = JSON.parse(payload) as TelemetryLine; } catch { /* non-JSON line */ }
        if (parsed?.channel === "image") {
          pendingPreviewRef.current = {
            meta: { channel: "image", topic: parsed.topic ?? "—" },
            preview: "[camera frame]",
          };
        } else {
          const { meta, preview } = formatTelemetryLineForDisplay(payload, parsed);
          pendingPreviewRef.current = { meta, preview };
        }
        if (previewRafRef.current === null) {
          previewRafRef.current = requestAnimationFrame(() => {
            previewRafRef.current = null;
            const p = pendingPreviewRef.current;
            if (!p) return;
            pendingPreviewRef.current = null;
            setIpcMeta(p.meta);
            setIpcPreview(p.preview);
          });
        }
        if (parsed) {
          if (parsed.channel === "joints" && parsed.msg && typeof parsed.msg === "object") {
            const m = parsed.msg as Record<string, unknown>;
            const names = (m.name as string[]) ?? [];
            const pos = (m.position as number[]) ?? [];
            const vel = (m.velocity as number[]) ?? [];
            const eff = (m.effort as number[]) ?? [];
            const jd = { names, position: pos, velocity: vel, effort: eff };
            pendingJointRef.current = jd;
            jointLiveRef.current = jd;
            if (jointRafRef.current === null) {
              jointRafRef.current = requestAnimationFrame(() => {
                jointRafRef.current = null;
                const pending = pendingJointRef.current;
                if (!pending) return;
                pendingJointRef.current = null;
                setJointLive(pending);
                if (plottingEnabledRef.current) {
                  setJointHistory((h) => {
                    const sample: JointSample = {
                      t: Date.now(),
                      pos: [...pending.position],
                      vel: [...pending.velocity],
                      eff: [...pending.effort],
                    };
                    const next = [...h, sample];
                    return next.length > 400 ? next.slice(-400) : next;
                  });
                }
              });
            }
          }
          if (parsed.channel === "map" && parsed.msg && typeof parsed.msg === "object") {
            const mapMsg = parsed.msg as Record<string, unknown>;
            lastMapMsgRef.current = mapMsg;
            const canvas = mapCanvasRef.current;
            if (canvas) {
              const err = drawOccupancyGrid(canvas, mapMsg);
              const info = mapMsg.info as Record<string, unknown> | undefined;
              const w = info ? Number(info.width) : 0;
              const h = info ? Number(info.height) : 0;
              if (err) {
                setMapStatus(`${parsed.topic}: ${err}`);
              } else {
                setMapStatus(`${parsed.topic}: ${w}×${h} cells`);
              }
              if (info) {
                if (robotPoseRef.current) {
                  drawRobotMarker(canvas, info, robotPoseRef.current.worldX, robotPoseRef.current.worldY, robotPoseRef.current.yaw);
                }
                drawNavOverlay(canvas, info, navPathRef.current, navTargetRef.current);
              }
            }
          }
          if (parsed.channel === "pose" && parsed.msg && typeof parsed.msg === "object") {
            const poseMsg = parsed.msg as Record<string, unknown>;
            // PoseWithCovarianceStamped: msg.pose.pose.{position,orientation}
            const posePose = (poseMsg.pose as Record<string, unknown> | undefined)?.pose as Record<string, unknown> | undefined;
            const position = posePose?.position as Record<string, unknown> | undefined;
            const orientation = posePose?.orientation as Record<string, unknown> | undefined;
            if (position && orientation) {
              const worldX = Number(position.x ?? 0);
              const worldY = Number(position.y ?? 0);
              const yaw = quatToYaw(
                Number(orientation.x ?? 0),
                Number(orientation.y ?? 0),
                Number(orientation.z ?? 0),
                Number(orientation.w ?? 1),
              );
              robotPoseRef.current = { worldX, worldY, yaw };
              setRobotPoseDisplay(
                `x:${worldX.toFixed(2)} y:${worldY.toFixed(2)} yaw:${((yaw * 180) / Math.PI).toFixed(1)}°`,
              );
              // Redraw the marker on top of the existing map
              const canvas = mapCanvasRef.current;
              const mapInfo = lastMapMsgRef.current?.info as Record<string, unknown> | undefined;
              if (canvas && mapInfo) {
                drawRobotMarker(canvas, mapInfo, worldX, worldY, yaw);
                drawNavOverlay(canvas, mapInfo, navPathRef.current, navTargetRef.current);
              }
            }
          }
          if (parsed.channel === "nav_path" && parsed.msg && typeof parsed.msg === "object") {
            const pathMsg = parsed.msg as {
              waypoints?: Array<{ x: number; y: number; speed?: number }>;
              goal?: { x: number; y: number } | null;
            };
            navPathRef.current =
              Array.isArray(pathMsg.waypoints) && pathMsg.waypoints.length > 0
                ? pathMsg.waypoints
                : null;
            const canvas = mapCanvasRef.current;
            const mapInfo = lastMapMsgRef.current?.info as Record<string, unknown> | undefined;
            if (canvas && mapInfo) {
              if (robotPoseRef.current) {
                drawRobotMarker(canvas, mapInfo, robotPoseRef.current.worldX, robotPoseRef.current.worldY, robotPoseRef.current.yaw);
              }
              drawNavOverlay(canvas, mapInfo, navPathRef.current, navTargetRef.current);
            }
          }
          if (parsed.channel === "image" && parsed.msg && typeof parsed.msg === "object") {
            const topic = parsed.topic;
            const m = parsed.msg as Record<string, unknown>;
            const fmt = String(m.format ?? "jpeg").replace("jpeg", "jpeg");
            const data = m.data;
            // Revoke any previous pending blob for this topic (it will never be shown).
            const prevPending = pendingCameraFrameRef.current[topic];
            if (prevPending?.startsWith("blob:")) URL.revokeObjectURL(prevPending);
            revokeTopicBlob(topic);
            const src = bytesToImageSrc(data, fmt);
            if (src?.startsWith("blob:")) {
              cameraBlobUrlsRef.current[topic] = src;
            }
            // Buffer the latest frame; only the newest one per topic reaches the DOM.
            pendingCameraFrameRef.current[topic] = src ?? "";

            const now = performance.now();
            const arr = cameraFrameTimesRef.current[topic] ?? [];
            arr.push(now);
            if (arr.length > 80) arr.shift();
            cameraFrameTimesRef.current[topic] = arr;
            if (arr.length >= 2) {
              const dtSec = (arr[arr.length - 1]! - arr[0]!) / 1000;
              if (dtSec > 0) {
                pendingCameraHzRef.current[topic] = (arr.length - 1) / dtSec;
              }
            }

            // Schedule a single RAF flush that coalesces all frames that arrived
            // between two screen paints into one React state update.
            if (cameraRafRef.current === null) {
              cameraRafRef.current = requestAnimationFrame(() => {
                cameraRafRef.current = null;
                const frames = { ...pendingCameraFrameRef.current };
                const hzs = { ...pendingCameraHzRef.current };
                pendingCameraFrameRef.current = {};
                pendingCameraHzRef.current = {};
                setCameraFeeds((prev) => ({ ...prev, ...frames }));
                setCameraHz((h) => ({ ...h, ...hzs }));
              });
            }
          }
          if (parsed.channel === "audio") {
            const audio = parseAudioTelemetryLine(payload);
            if (audio) {
              const now = performance.now();
              const arr = audioChunkTimesRef.current;
              arr.push(now);
              if (arr.length > 80) arr.shift();
              let hz: number | null = null;
              if (arr.length >= 2) {
                const dtSec = (arr[arr.length - 1]! - arr[0]!) / 1000;
                if (dtSec > 0) hz = (arr.length - 1) / dtSec;
              }
              const level = pcm16MonoRms(audio.pcm);
              setAudioIpc((prev) => ({
                chunks: (prev?.chunks ?? 0) + 1,
                hz,
                sampleRate: audio.sampleRate,
                level,
              }));
              if (playIpcOnSpeakerRef.current) {
                ipcSpeakerRef.current ??= new IpcAudioSpeaker();
                ipcSpeakerRef.current.enqueue(audio.pcm, audio.sampleRate);
              }
            }
          }
          if (parsed.channel === "brain_trace" && parsed.msg && typeof parsed.msg === "object") {
            const m = parsed.msg as Record<string, unknown>;
            const entry: BrainTraceEntry = {
              ts: Date.now(),
              agent: String(m.agent ?? "?"),
              event: String(m.event ?? "?"),
              elapsed_ms: typeof m.elapsed_ms === "number" ? m.elapsed_ms : null,
              model: typeof m.model === "string" ? m.model : null,
              detail: m.detail ?? null,
            };
            setBrainTraceLog((prev) => {
              const next = [...prev, entry];
              return next.length > brainTraceMaxEntries
                ? next.slice(-brainTraceMaxEntries)
                : next;
            });
          }
          if (parsed.channel === "energy_field") {
            const ef = parsed as unknown as {
              sectors: number[];
              arm_energy: number;
              wheel_energy: number;
              lidar_min: number[];
              total: number;
              level: string;
              impact_detected: boolean;
            };
            const field = {
              sectors: ef.sectors,
              arm_energy: ef.arm_energy,
              wheel_energy: ef.wheel_energy,
              lidar_min: ef.lidar_min,
              total: ef.total,
              level: ef.level,
              impact_detected: ef.impact_detected,
            };
            energyFieldRef.current = field;
            setEnergyField(field);
          }
          if (parsed.channel === "transcript" && parsed.msg && typeof parsed.msg === "object") {
            const rawData = String((parsed.msg as Record<string, unknown>).data ?? "").trim();
            // input_manager_node.py serialises transcripts as JSON: {"text":"…","sender":"user",…}
            // Fall back to raw string if it isn't JSON or has no text field.
            let text = rawData;
            try {
              const inner = JSON.parse(rawData) as Record<string, unknown>;
              if (typeof inner.text === "string" && inner.text.trim()) {
                text = inner.text.trim();
              }
            } catch { /* plain string — use as-is */ }
            if (text) {
              setTranscriptLog((prev) => {
                const next = [...prev, { ts: Date.now(), text }];
                return next.length > transcriptMaxEntries ? next.slice(-transcriptMaxEntries) : next;
              });
            }
          }
          if (parsed.channel === "nav_mode" && parsed.msg && typeof parsed.msg === "object") {
            const mode = String((parsed.msg as Record<string, unknown>).data ?? "").trim();
            if (mode) setNavMode(mode);
          }
          if (parsed.channel === "nav_maps" && parsed.msg && typeof parsed.msg === "object") {
            const raw = String((parsed.msg as Record<string, unknown>).data ?? "");
            try {
              const obj = JSON.parse(raw) as { available_maps?: unknown };
              if (Array.isArray(obj.available_maps)) {
                setNavAvailableMaps(obj.available_maps.map(String));
              }
            } catch { /* ignore malformed */ }
          }
          if (parsed.channel === "nav_current_map" && parsed.msg && typeof parsed.msg === "object") {
            const map = String((parsed.msg as Record<string, unknown>).data ?? "").trim();
            setNavCurrentMap(map || null);
          }
        }
      });
      const fnDisc = await listen("gateway-disconnected", () => {
        setConnected(false);
        setJointLive(null);
        setJointHistory([]);
        pendingJointRef.current = null;
        if (jointRafRef.current !== null) { cancelAnimationFrame(jointRafRef.current); jointRafRef.current = null; }
        pendingPreviewRef.current = null;
        if (previewRafRef.current !== null) { cancelAnimationFrame(previewRafRef.current); previewRafRef.current = null; }
        clearAllCameras();
        setIpcMeta(null);
        setIpcPreview("—");
        audioChunkTimesRef.current = [];
        setAudioIpc(null);
        playIpcOnSpeakerRef.current = false;
        setPlayIpcOnSpeaker(false);
        ipcSpeakerRef.current?.close();
        ipcSpeakerRef.current = null;
        setNavMode(null);
        setNavAvailableMaps([]);
        setNavCurrentMap(null);
        setBrainTraceLog([]);
      });
      if (cancelled) {
        fnTel();
        fnDisc();
      } else {
        unlistenTelemetry = fnTel;
        unlistenDisc = fnDisc;
      }
    };
    void setup();
    return () => {
      cancelled = true;
      unlistenTelemetry?.();
      unlistenDisc?.();
    };
  }, [clearAllCameras, revokeTopicBlob]);

  useEffect(() => {
    return () => {
      if (cameraRafRef.current !== null) cancelAnimationFrame(cameraRafRef.current);
      for (const t of Object.keys(cameraBlobUrlsRef.current)) {
        const u = cameraBlobUrlsRef.current[t];
        if (u?.startsWith("blob:")) URL.revokeObjectURL(u);
      }
      ipcSpeakerRef.current?.close();
      ipcSpeakerRef.current = null;
    };
  }, []);

  const connect = async () => {
    setLastError(null);
    try {
      await invoke("gateway_connect", { addr });
      setConnected(true);
      setIpcMsgCount(0);
      ipcHzWindowRef.current = 0;
      setIpcHz(0);
      audioChunkTimesRef.current = [];
      setAudioIpc(null);
      playIpcOnSpeakerRef.current = false;
      setPlayIpcOnSpeaker(false);
      ipcSpeakerRef.current?.close();
      ipcSpeakerRef.current = null;
      setIpcMeta(null);
      setIpcPreview("Waiting for first NDJSON line…");
    } catch (e) {
      setConnected(false);
      setLastError(String(e));
    }
  };

  const disconnect = async () => {
    try {
      await invoke("gateway_disconnect");
    } catch (e) {
      setLastError(String(e));
    }
    setConnected(false);
    clearAllCameras();
    setIpcMeta(null);
    setIpcPreview("—");
    audioChunkTimesRef.current = [];
    setAudioIpc(null);
    playIpcOnSpeakerRef.current = false;
    setPlayIpcOnSpeaker(false);
    ipcSpeakerRef.current?.close();
    ipcSpeakerRef.current = null;
  };

  const syncIpcAddrsFromGatewayCard = useCallback(() => {
    setAddr(rgIpcTel.trim() || readStoredIpcTelemetryAddr());
    setSkillsAddr(rgIpcSkills.trim() || readStoredIpcSkillsAddr());
  }, [rgIpcTel, rgIpcSkills]);

  /** Click on the map canvas → compute world-frame target and send drive_to_target. */
  const handleMapClick = useCallback((e: React.MouseEvent<HTMLCanvasElement>) => {
    const canvas = mapCanvasRef.current;
    const mapInfo = lastMapMsgRef.current?.info as Record<string, unknown> | undefined;
    if (!canvas || !mapInfo) return;

    // Account for CSS scaling: canvas.width may differ from getBoundingClientRect().width
    const rect = canvas.getBoundingClientRect();
    const scaleX = canvas.width / (rect.width || 1);
    const scaleY = canvas.height / (rect.height || 1);
    const px = (e.clientX - rect.left) * scaleX;
    const py = (e.clientY - rect.top) * scaleY;

    const { worldX, worldY } = canvasToWorld(px, py, mapInfo);

    navTargetRef.current = { worldX, worldY };
    navPathRef.current = null; // clear stale path until new one arrives from gateway
    setNavTargetDisplay(`→ (${worldX.toFixed(2)}, ${worldY.toFixed(2)})`);

    void invoke("gateway_send", {
      line: JSON.stringify({ op: "drive_to_target", x: worldX, y: worldY }),
    });

    // Immediately show the target ball while waiting for gateway to plan + respond
    if (robotPoseRef.current) {
      drawRobotMarker(canvas, mapInfo, robotPoseRef.current.worldX, robotPoseRef.current.worldY, robotPoseRef.current.yaw);
    }
    drawNavOverlay(canvas, mapInfo, null, navTargetRef.current);
  }, []);

  /** Cancel the active drive task and clear all nav overlays. */
  const handleCancelDrive = useCallback(() => {
    navTargetRef.current = null;
    navPathRef.current = null;
    setNavTargetDisplay(null);
    void invoke("gateway_send", { line: JSON.stringify({ op: "cancel_drive" }) });

    // Re-render map without overlays
    const canvas = mapCanvasRef.current;
    const mapMsg = lastMapMsgRef.current;
    if (canvas && mapMsg) {
      drawOccupancyGrid(canvas, mapMsg);
      const mapInfo = mapMsg.info as Record<string, unknown> | undefined;
      if (mapInfo && robotPoseRef.current) {
        drawRobotMarker(canvas, mapInfo, robotPoseRef.current.worldX, robotPoseRef.current.worldY, robotPoseRef.current.yaw);
      }
    }
  }, []);

  /** Kidnap recovery: stop base, cancel nav, signal gateway to reset LiDAR / SLAM map state. */
  const handleLidarMapReset = useCallback(() => {
    navTargetRef.current = null;
    navPathRef.current = null;
    setNavTargetDisplay(null);
    void invoke("gateway_send", { line: JSON.stringify({ op: "lidar_map_reset" }) });
    const canvas = mapCanvasRef.current;
    const mapMsg = lastMapMsgRef.current;
    if (canvas && mapMsg) {
      drawOccupancyGrid(canvas, mapMsg);
      const mapInfo = mapMsg.info as Record<string, unknown> | undefined;
      if (mapInfo && robotPoseRef.current) {
        drawRobotMarker(canvas, mapInfo, robotPoseRef.current.worldX, robotPoseRef.current.worldY, robotPoseRef.current.yaw);
      }
    }
  }, []);

  const skillsInvoke = useCallback(
    async (line: string) => {
      setSkillsBusy(true);
      setLastError(null);
      try {
        const r = await invoke<string>("skills_invoke", { addr: skillsAddr, line });
        setSkillsReply(r);
        return r;
      } catch (e) {
        setLastError(String(e));
        setSkillsReply("");
        return null;
      } finally {
        setSkillsBusy(false);
      }
    },
    [skillsAddr],
  );

  const listAvailableSkills = useCallback(async () => {
    const line = JSON.stringify({ op: "get_available_skills", id: `ui-${Date.now()}` });
    const r = await skillsInvoke(line);
    if (r) {
      const parsed = parseAvailableSkillsReply(r);
      setSkillsCatalog(parsed ?? []);
    } else {
      setSkillsCatalog(null);
    }
  }, [skillsInvoke]);

  /** Call a ROS2 service via the skills IPC passthrough and update navSvcReply. */
  const callNavService = useCallback(
    async (service: string, srvType: string, args?: Record<string, unknown>) => {
      if (navSvcBusy) return;
      const abort = new AbortController();
      navSvcAbort.current = abort;
      setNavSvcBusy(true);
      setNavSvcReply(null);
      const line = JSON.stringify({
        op: "call_service",
        id: `nav-${Date.now()}`,
        service,
        type: srvType,
        args: args ?? {},
      });
      try {
        const raw = await invoke<string>("skills_invoke", { addr: skillsAddr, line });
        if (abort.signal.aborted) return;
        let parsed: { success?: boolean; ok?: boolean; message?: string; error?: string };
        try { parsed = JSON.parse(raw) as typeof parsed; } catch { parsed = {}; }
        const ok = parsed.success ?? parsed.ok ?? false;
        const message = parsed.message ?? parsed.error ?? (ok ? "OK" : "Failed");
        setNavSvcReply({ ok: Boolean(ok), message: String(message) });
      } catch (e) {
        if (!abort.signal.aborted) {
          setNavSvcReply({ ok: false, message: String(e) });
        }
      } finally {
        navSvcAbort.current = null;
        setNavSvcBusy(false);
      }
    },
    [navSvcBusy, skillsAddr],
  );

  const cancelNavService = useCallback(() => {
    navSvcAbort.current?.abort();
    navSvcAbort.current = null;
    setNavSvcBusy(false);
    setNavSvcReply({ ok: false, message: "Cancelled by user" });
  }, []);

  const runArmUtils = useCallback(
    async (command: "torque_on" | "torque_off" | "reboot_arm") => {
      setArmUtilsReply(null);
      if (command === "reboot_arm") {
        const line = JSON.stringify({
          op: "send_action_goal",
          id: `arm-reboot-${Date.now()}`,
          action: "execute_skill",
          type: "brain_messages/action/ExecuteSkill",
          goal: {
            skill_type: "local/arm_utils",
            inputs: JSON.stringify({ command: "reboot_arm" }),
          },
        });
        const r = await skillsInvoke(line);
        setArmUtilsReply(r ? formatJsonMaybe(r) : null);
        if (r) setArmRebooted(true);
        return;
      }
      const serviceMap: Record<string, string> = {
        torque_on: "/mars/arm/torque_on",
        torque_off: "/mars/arm/torque_off",
      };
      const line = JSON.stringify({
        op: "call_service",
        id: `arm-utils-${Date.now()}`,
        service: serviceMap[command],
        type: "std_srvs/srv/Trigger",
      });
      const r = await skillsInvoke(line);
      setArmUtilsReply(r ? formatJsonMaybe(r) : null);
      if (command === "torque_on") setArmRebooted(false);
    },
    [skillsInvoke],
  );

  const rosDiscovery = useCallback(
    (op: "list_topics" | "list_services" | "list_nodes") => {
      const line = JSON.stringify({ op, id: `ui-${Date.now()}` });
      setSkillsBusy(true);
      setLastError(null);
      void (async () => {
        try {
          const r = await invoke<string>("skills_invoke", { addr: skillsAddr, line });
          setDiscoveryReply(r);
        } catch (e) {
          setLastError(String(e));
          setDiscoveryReply("");
        } finally {
          setSkillsBusy(false);
        }
      })();
    },
    [skillsAddr],
  );

  const applySkillToRunner = useCallback((s: SkillInfo) => {
    setSkillId(s.id);
    setSkillInputs(defaultInputsFromInputsJson(s.inputs_json));
  }, []);

  const filteredSkills = useMemo(() => {
    if (!skillsCatalog) return [];
    const q = skillsFilter.trim().toLowerCase();
    if (!q) return skillsCatalog;
    return skillsCatalog.filter(
      (s) =>
        s.id.toLowerCase().includes(q) ||
        s.name.toLowerCase().includes(q) ||
        (s.guidelines ?? "").toLowerCase().includes(q),
    );
  }, [skillsCatalog, skillsFilter]);

  const runExecuteSkill = useCallback(() => {
    const line = JSON.stringify({
      op: "send_action_goal",
      id: `exec-${Date.now()}`,
      action: skillAction.replace(/^\//, ""),
      type: "brain_messages/action/ExecuteSkill",
      goal: {
        skill_type: skillId,
        inputs: skillInputs,
      },
    });
    return skillsInvoke(line);
  }, [skillAction, skillId, skillInputs, skillsInvoke]);

  const runDrawSkill = useCallback(() => {
    const line = JSON.stringify({
      op: "start_drawing_skill",
      id: `draw-${Date.now()}`,
    });
    return skillsInvoke(line);
  }, [skillsInvoke]);

  const callUdpReceiverService = useCallback(
    async (data: boolean) => {
      setSkillsBusy(true);
      setTeleopLastError(null);
      const line = JSON.stringify({
        op: "call_service",
        id: `udp-recv-${Date.now()}`,
        service: "/udp_leader_receiver/start",
        type: "std_srvs/srv/SetBool",
        args: { data },
      });
      try {
        const r = await invoke<string>("skills_invoke", { addr: skillsAddr, line });
        setTeleopReceiverReply(r);
      } catch (e) {
        setTeleopLastError(String(e));
        setTeleopReceiverReply("");
      } finally {
        setSkillsBusy(false);
      }
    },
    [skillsAddr],
  );

  const callCameraService = useCallback(
    async (start: boolean) => {
      setSkillsBusy(true);
      setLastError(null);
      const line = JSON.stringify({
        op: "call_service",
        id: `camera-${Date.now()}`,
        service: "/mars/camera/start",
        type: "std_srvs/srv/SetBool",
        args: { data: start },
      });
      try {
        const r = await invoke<string>("skills_invoke", { addr: skillsAddr, line });
        setCameraServiceReply(r);
      } catch (e) {
        setLastError(String(e));
        setCameraServiceReply("");
      } finally {
        setSkillsBusy(false);
      }
    },
    [skillsAddr],
  );

  const callEStop = useCallback(async () => {
    if (estopBusy) return;
    setEstopBusy(true);
    setEstopErrHint(null);
    if (estopResultTimerRef.current) clearTimeout(estopResultTimerRef.current);
    const line = JSON.stringify({
      op: "estop",
      id: `estop-${Date.now()}`,
    });
    try {
      const raw = await invoke<string>("skills_invoke", { addr: skillsAddr, line });
      let parsed: { ok?: boolean; error?: string };
      try {
        parsed = JSON.parse(raw) as { ok?: boolean; error?: string };
      } catch {
        setEstopResult("err");
        setEstopErrHint("bad response");
        return;
      }
      if (parsed.ok === true) {
        setEstopResult("ok");
      } else {
        setEstopResult("err");
        setEstopErrHint(parsed.error?.trim() || "gateway refused");
      }
    } catch (e) {
      setEstopResult("err");
      setEstopErrHint(String(e));
    } finally {
      setEstopBusy(false);
      estopResultTimerRef.current = setTimeout(() => {
        setEstopResult(null);
        setEstopErrHint(null);
      }, 2500);
    }
  }, [estopBusy, skillsAddr]);

  const refreshTeleopDevices = useCallback(async () => {
    try {
      const list = await invoke<string[]>("teleop_list_devices");
      setTeleopDevices(list);
      setTeleopDevice((prev) => {
        if (list.length === 0) return prev;
        return list.includes(prev) ? prev : list[0]!;
      });
      setTeleopLastError(null);
    } catch (e) {
      setTeleopLastError(String(e));
    }
  }, []);

  const pollTeleopStatus = useCallback(async () => {
    try {
      const s = await invoke<{ running: boolean }>("teleop_status");
      setTeleopRunning(s.running);
    } catch {
      /* ignore */
    }
  }, []);

  useEffect(() => {
    void (async () => {
      try {
        const p = await invoke<string>("teleop_default_binary_path");
        setTeleopBinaryPath(p);
      } catch {
        /* optional */
      }
      await refreshTeleopDevices();
    })();
  }, [refreshTeleopDevices]);

  useEffect(() => {
    void (async () => {
      try {
        setWorkspaceRoot(await invoke<string>("workspace_root_path"));
      } catch {
        /* optional */
      }
    })();
  }, []);

  const pollServiceProcesses = useCallback(async () => {
    try {
      const g = await invoke<{ running: boolean }>("robot_gateway_status");
      setRgRunning(g.running);
    } catch {
      setRgRunning(false);
    }
    try {
      const p = await invoke<{ running: boolean }>("robot_planner_status");
      setRpRunning(p.running);
    } catch {
      setRpRunning(false);
    }
    try {
      const b = await invoke<{ running: boolean }>("brain_rot_status");
      setBrRunning(b.running);
    } catch {
      setBrRunning(false);
    }
  }, []);

  useEffect(() => {
    void pollServiceProcesses();
    const id = window.setInterval(() => void pollServiceProcesses(), 2000);
    return () => window.clearInterval(id);
  }, [pollServiceProcesses]);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    void (async () => {
      const fn = await listen<{ service: string; stream: string; line: string }>(
        "service-log",
        (ev) => {
          const p = ev.payload;
          serviceLogIdRef.current += 1;
          const id = serviceLogIdRef.current;
          setServiceLogs((prev) => {
            const row = {
              id,
              service: p.service,
              stream: p.stream,
              text: p.line,
            };
            const next = [...prev, row];
            return next.length > 500 ? next.slice(-500) : next;
          });
        },
      );
      if (cancelled) {
        fn();
      } else {
        unlisten = fn;
      }
    })();
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    const el = logViewportRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [serviceLogs]);

  const startRobotGateway = useCallback(async () => {
    setLastError(null);
    setServicesBusy(true);
    try {
      await invoke("robot_gateway_start", {
        configPath: rgConfig.trim() || null,
        robotWsUrl: effectiveRobotWsUrl.trim() || null,
        ipcTelemetry: rgIpcTel.trim() || null,
        ipcSkills: rgIpcSkills.trim() || null,
        ipcPlanner: rgIpcPlanner.trim() || null,
        noPlanner: rgGatewayNoPlanner || null,
      });
      syncIpcAddrsFromGatewayCard();
      await pollServiceProcesses();
    } catch (e) {
      setLastError(String(e));
    } finally {
      setServicesBusy(false);
    }
  }, [
    rgConfig,
    effectiveRobotWsUrl,
    rgIpcTel,
    rgIpcSkills,
    rgIpcPlanner,
    rgGatewayNoPlanner,
    pollServiceProcesses,
    syncIpcAddrsFromGatewayCard,
  ]);

  const stopRobotGateway = useCallback(async () => {
    setLastError(null);
    setServicesBusy(true);
    try {
      await invoke("robot_gateway_stop");
      await pollServiceProcesses();
    } catch (e) {
      setLastError(String(e));
    } finally {
      setServicesBusy(false);
    }
  }, [pollServiceProcesses]);

  const startRobotPlanner = useCallback(async () => {
    setLastError(null);
    setServicesBusy(true);
    try {
      await invoke("robot_planner_start", {
        ipcPlanner: rgIpcPlanner.trim() || null,
      });
      await pollServiceProcesses();
    } catch (e) {
      let msg = String(e);
      try {
        const d = await invoke<{
          workspaceRoot: string;
          debugBinary: string;
          debugBinaryExists: boolean;
          cargoPath: string;
          cargoExists: boolean;
          currentExe: string | null;
          currentDir: string | null;
        }>("robot_planner_diagnostics");
        msg +=
          "\n\nDiagnostics:\n" +
          `  workspaceRoot: ${d.workspaceRoot}\n` +
          `  debugBinary: ${d.debugBinary} (exists: ${d.debugBinaryExists})\n` +
          `  cargo: ${d.cargoPath} (exists: ${d.cargoExists})\n` +
          `  currentExe: ${d.currentExe ?? "—"}\n` +
          `  currentDir: ${d.currentDir ?? "—"}`;
      } catch {
        /* ignore */
      }
      setLastError(msg);
    } finally {
      setServicesBusy(false);
    }
  }, [rgIpcPlanner, pollServiceProcesses]);

  const stopRobotPlanner = useCallback(async () => {
    setLastError(null);
    setServicesBusy(true);
    try {
      await invoke("robot_planner_stop");
      await pollServiceProcesses();
    } catch (e) {
      setLastError(String(e));
    } finally {
      setServicesBusy(false);
    }
  }, [pollServiceProcesses]);

  const startBrainRot = useCallback(async () => {
    setLastError(null);
    setServicesBusy(true);
    const dir = profileConfigDir(selectedProfile);
    try {
      await invoke("brain_rot_start", {
        ipc: brIpc.trim() || null,
        character: brCharacter.trim() || null,
        memory: `${dir}/memory.yaml`,
        purpose: `${dir}/purpose.yaml`,
        secretsFile: brSecrets.trim() || null,
      });
      await pollServiceProcesses();
    } catch (e) {
      setLastError(String(e));
    } finally {
      setServicesBusy(false);
    }
  }, [brIpc, brCharacter, brSecrets, selectedProfile, pollServiceProcesses]);

  const stopBrainRot = useCallback(async () => {
    setLastError(null);
    setServicesBusy(true);
    try {
      await invoke("brain_rot_stop");
      await pollServiceProcesses();
    } catch (e) {
      setLastError(String(e));
    } finally {
      setServicesBusy(false);
    }
  }, [pollServiceProcesses]);

  useEffect(() => {
    const id = window.setInterval(() => void pollTeleopStatus(), 2000);
    return () => window.clearInterval(id);
  }, [pollTeleopStatus]);

  const startLeaderArmTeleop = useCallback(async () => {
    setTeleopLastError(null);
    const raw = teleopServoIds.trim();
    let parsedServoIds: number[] | null = null;
    if (raw) {
      const parts = raw
        .split(/[,\s]+/)
        .map((s) => s.trim())
        .filter(Boolean)
        .map((s) => Number.parseInt(s, 10));
      if (
        parts.length !== 6 ||
        !parts.every((n) => Number.isFinite(n) && n >= 0 && n <= 255)
      ) {
        setTeleopLastError(
          "Servo IDs must be exactly six integers 0–255 (comma-separated), or clear the field for defaults.",
        );
        return;
      }
      parsedServoIds = parts;
    }
    try {
      // Tauri IPC expects camelCase keys for command arguments.
      await invoke("teleop_start", {
        binaryPath: teleopBinaryPath.trim() || null,
        robotIp: teleopRobotIp.trim(),
        device: teleopDevice.trim(),
        port: teleopUdpPort,
        baud: teleopBaud,
        freq: teleopFreq,
        servoIds: parsedServoIds,
      });
      await pollTeleopStatus();
    } catch (e) {
      setTeleopLastError(String(e));
    }
  }, [
    teleopBinaryPath,
    teleopRobotIp,
    teleopDevice,
    teleopUdpPort,
    teleopBaud,
    teleopFreq,
    teleopServoIds,
    pollTeleopStatus,
  ]);

  const stopLeaderArmTeleop = useCallback(async () => {
    setTeleopLastError(null);
    try {
      await invoke("teleop_stop");
      await pollTeleopStatus();
    } catch (e) {
      setTeleopLastError(String(e));
    }
  }, [pollTeleopStatus]);

  /** Panel resize — listen globally so dragging outside the handle still works */
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      const d = draggingRef.current;
      if (!d) return;
      const delta = e.clientX - d.startX;
      if (d.side === "left") {
        setLeftWidth(Math.max(180, Math.min(520, d.startWidth + delta)));
      } else {
        setRightWidth(Math.max(180, Math.min(520, d.startWidth - delta)));
      }
    };
    const onUp = () => {
      draggingRef.current = null;
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, []);

  return (
    <div className="app-shell">
      {/* ─── Slim top header ─── */}
      <header className="app-header">
        <div className="app-header__brand">
          <span className="app-header__eyebrow">Local stack</span>
          <h1 className="app-header__title">Conductor</h1>
        </div>
        {workspaceRoot ? (
          <code className="app-header__repo" title={workspaceRoot}>{workspaceRoot}</code>
        ) : null}
        <div className="app-header__pills">
          <span className={`pill pill--${connected ? "ok" : "bad"}`}>
            {connected ? "Live" : "Disconnected"}
          </span>
          {rgRunning && <span className="pill pill--ok">Gateway</span>}
          {rpRunning && <span className="pill pill--ok">Planner</span>}
          {brRunning && <span className="pill pill--ok">Brain-rot</span>}
        </div>
      </header>

      <div className="app-body">

      {/* ═══════════════════════════════════════════════════════════
           LEFT PANEL — connection interfaces
          ═══════════════════════════════════════════════════════════ */}
      <aside className={`col-left${leftCollapsed ? " col-left--collapsed" : ""}`} style={leftCollapsed ? {} : { width: leftWidth, minWidth: leftWidth, maxWidth: leftWidth }}>

        {/* Services */}
        <div className="side-section">
          <h3 className="side-section__title">Services</h3>
          <div className="cc-stack">

          <article
            className={`cc-card cc-card--gateway ${rgRunning ? "cc-card--live" : ""} ${
              rgRunning && !leftSvcDetailsOpen.gateway ? "cc-card--details-collapsed" : ""
            }`}
          >
            <div className="cc-card__top">
              <span className="cc-card__icon" aria-hidden>
                ◈
              </span>
              <div>
                <h2 className="cc-card__title">robot-gateway</h2>
                <p className="cc-card__desc">Rosbridge → TCP NDJSON (telemetry + skills)</p>
              </div>
              <span className={`cc-pulse ${rgRunning ? "cc-pulse--on" : ""}`} title={rgRunning ? "Running" : "Stopped"} />
            </div>
            <div className="cc-card__status">
              <span className={`pill pill--${rgRunning ? "ok" : "bad"}`}>
                {rgRunning ? "Running" : "Stopped"}
              </span>
              <span className="cc-card__hint" style={{ fontSize: "0.7rem" }}>cargo run -p robot-gateway</span>
            </div>
            {rgRunning ? (
              <button
                type="button"
                className="cc-card__details-toggle"
                onClick={() =>
                  setLeftSvcDetailsOpen((s) => ({ ...s, gateway: !s.gateway }))
                }
                aria-expanded={leftSvcDetailsOpen.gateway}
              >
                <span aria-hidden>{leftSvcDetailsOpen.gateway ? "▼" : "▶"}</span>
                {leftSvcDetailsOpen.gateway ? "Hide details" : "Show details"}
              </button>
            ) : null}
            {(!rgRunning || leftSvcDetailsOpen.gateway) && (
            <>
            <label className="cc-field">
              <span>Config path</span>
              <input
                type="text"
                value={rgConfig}
                onChange={(e) => setRgConfig(e.target.value)}
                spellCheck={false}
                disabled={servicesBusy}
              />
            </label>
            <div className="cc-field-row">
              <label className="cc-field">
                <span>Robot IP</span>
                <RobotIpSelect value={robotIp} onChange={setRobotIp} disabled={servicesBusy} />
              </label>
              <label className="cc-field">
                <span>Rosbridge port</span>
                <input
                  type="number"
                  min={1}
                  max={65535}
                  value={rosbridgePort}
                  onChange={(e) => {
                    const n = Number.parseInt(e.target.value, 10);
                    setRosbridgePort(Number.isFinite(n) ? n : 9090);
                  }}
                  disabled={servicesBusy}
                />
              </label>
            </div>
            <p className="cc-card__hint cc-card__hint--ws">
              {rgWsUrl.trim() ? (
                <>
                  Using override: <code className="app__code">{rgWsUrl.trim()}</code>
                </>
              ) : (
                <>
                  WebSocket for gateway:{" "}
                  <code className="app__code">
                    {effectiveRobotWsUrl || "— (set robot IP)"}
                  </code>
                </>
              )}
            </p>
            <label className="cc-field">
              <span>Full WebSocket URL (optional — overrides IP + port)</span>
              <input
                type="text"
                value={rgWsUrl}
                onChange={(e) => setRgWsUrl(e.target.value)}
                placeholder="Leave empty to use Robot IP × port"
                spellCheck={false}
                disabled={servicesBusy}
              />
            </label>
            <div className="cc-field-row">
              <label className="cc-field">
                <span>Telemetry bind</span>
                <input
                  type="text"
                  value={rgIpcTel}
                  onChange={(e) => setRgIpcTel(e.target.value)}
                  disabled={servicesBusy}
                />
              </label>
              <label className="cc-field">
                <span>Skills bind</span>
                <input
                  type="text"
                  value={rgIpcSkills}
                  onChange={(e) => setRgIpcSkills(e.target.value)}
                  disabled={servicesBusy}
                />
              </label>
            </div>
            <label className="cc-field" style={{ flexDirection: "row", alignItems: "center", gap: "0.5rem" }}>
              <input
                type="checkbox"
                checked={rgGatewayNoPlanner}
                onChange={(e) => setRgGatewayNoPlanner(e.target.checked)}
                disabled={servicesBusy || rgRunning}
              />
              <span style={{ flex: 1 }}>
                Disable planner IPC on gateway — frees the bind below for standalone robot-planner
              </span>
            </label>
            <label className="cc-field">
              <span>
                Planner IPC bind{" "}
                {rgGatewayNoPlanner
                  ? "(standalone process; gateway does not listen here)"
                  : "(FK/IK + nav on gateway)"}
              </span>
              <input
                type="text"
                value={rgIpcPlanner}
                onChange={(e) => setRgIpcPlanner(e.target.value)}
                spellCheck={false}
                disabled={servicesBusy}
              />
            </label>
            </>
            )}
            <div className="cc-card__actions">
              <button
                type="button"
                disabled={servicesBusy || rgRunning || (rpRunning && !rgGatewayNoPlanner)}
                onClick={() => void startRobotGateway()}
              >
                Start
              </button>
              <button
                type="button"
                className="secondary"
                disabled={servicesBusy || !rgRunning}
                onClick={() => void stopRobotGateway()}
              >
                Stop
              </button>
            </div>
          </article>

          <article
            className={`cc-card cc-card--planner ${rpRunning ? "cc-card--live" : ""} ${
              rpRunning && !leftSvcDetailsOpen.planner ? "cc-card--details-collapsed" : ""
            }`}
          >
            <div className="cc-card__top">
              <span className="cc-card__icon" aria-hidden>
                ◇
              </span>
              <div>
                <h2 className="cc-card__title">robot-planner</h2>
                <p className="cc-card__desc">
                  Standalone FK/IK TCP (no ROS). With gateway running, enable “Disable planner IPC” on the gateway card or stop gateway.
                </p>
              </div>
              <span className={`cc-pulse ${rpRunning ? "cc-pulse--on" : ""}`} title={rpRunning ? "Running" : "Stopped"} />
            </div>
            <div className="cc-card__status">
              <span className={`pill pill--${rpRunning ? "ok" : "bad"}`}>
                {rpRunning ? "Running" : "Stopped"}
              </span>
              <span className="cc-card__hint" style={{ fontSize: "0.7rem" }}>
                target/debug|release/robot-planner, else cargo
              </span>
            </div>
            {rpRunning ? (
              <button
                type="button"
                className="cc-card__details-toggle"
                onClick={() =>
                  setLeftSvcDetailsOpen((s) => ({ ...s, planner: !s.planner }))
                }
                aria-expanded={leftSvcDetailsOpen.planner}
              >
                <span aria-hidden>{leftSvcDetailsOpen.planner ? "▼" : "▶"}</span>
                {leftSvcDetailsOpen.planner ? "Hide details" : "Show details"}
              </button>
            ) : null}
            {(!rpRunning || leftSvcDetailsOpen.planner) && (
            <p className="cc-card__hint">
              Uses the <strong>Planner IPC bind</strong> field on the gateway card. The app locates the repo by walking from your process working directory (run <code className="app__code">npm run tauri dev</code> from <code className="app__code">conductor-ui/</code>). If Start still fails, set env{" "}
              <code className="app__code">NVIR_REPO_ROOT</code> to the <code className="app__code">not-very-intuitive-robot</code> path, then build:{" "}
              <code className="app__code">cargo build -p robot-planner</code>. For <code className="app__code">drive_to</code>, use{" "}
              <code className="app__code">robot-gateway</code>.
            </p>
            )}
            <div className="cc-card__actions">
              <button
                type="button"
                disabled={servicesBusy || rpRunning || (rgRunning && !rgGatewayNoPlanner)}
                title={
                  rgRunning && !rgGatewayNoPlanner
                    ? "Gateway already serves planner IPC on this port, or enable “Disable planner IPC” on the gateway card."
                    : undefined
                }
                onClick={() => void startRobotPlanner()}
              >
                Start
              </button>
              <button
                type="button"
                className="secondary"
                disabled={servicesBusy || !rpRunning}
                onClick={() => void stopRobotPlanner()}
              >
                Stop
              </button>
            </div>
          </article>

          <article
            className={`cc-card cc-card--client ${connected ? "cc-card--live" : ""} ${
              connected && !leftSvcDetailsOpen.client ? "cc-card--details-collapsed" : ""
            }`}
          >
            <div className="cc-card__top">
              <span className="cc-card__icon cc-card__icon--client" aria-hidden>
                ⎘
              </span>
              <div>
                <h2 className="cc-card__title">Conductor client</h2>
                <p className="cc-card__desc">TCP client to gateway telemetry stream</p>
              </div>
              <span className={`cc-pulse ${connected ? "cc-pulse--on" : ""}`} title={connected ? "Live" : "Idle"} />
            </div>
            <div className="cc-card__status">
              <span className={`pill pill--${connected ? "ok" : "bad"}`}>
                {connected ? "Streaming" : "Disconnected"}
              </span>
            </div>
            {connected ? (
              <button
                type="button"
                className="cc-card__details-toggle"
                onClick={() =>
                  setLeftSvcDetailsOpen((s) => ({ ...s, client: !s.client }))
                }
                aria-expanded={leftSvcDetailsOpen.client}
              >
                <span aria-hidden>{leftSvcDetailsOpen.client ? "▼" : "▶"}</span>
                {leftSvcDetailsOpen.client ? "Hide details" : "Show details"}
              </button>
            ) : null}
            {(!connected || leftSvcDetailsOpen.client) && (
            <>
            <label className="cc-field">
              <span>Gateway IPC (socket path)</span>
              <input
                type="text"
                value={addr}
                onChange={(e) => setAddr(e.target.value)}
                disabled={connected}
                autoComplete="off"
                spellCheck={false}
                placeholder="/tmp/rg-telemetry.sock"
              />
            </label>
            <p className="cc-card__hint">
              Start <code className="app__code">robot-gateway</code> first, then connect here.
              The address is auto-synced when you start the gateway.
            </p>
            </>
            )}
            <div className="cc-card__actions cc-card__actions--split">
              {!connected ? (
                <button type="button" onClick={() => void connect()}>
                  Connect
                </button>
              ) : (
                <button type="button" className="secondary" onClick={() => void disconnect()}>
                  Disconnect
                </button>
              )}
              <button
                type="button"
                className="secondary"
                disabled={connected}
                title="Set telemetry + skills addresses from robot-gateway IPC fields"
                onClick={() => syncIpcAddrsFromGatewayCard()}
              >
                Match gateway binds
              </button>
            </div>
            {lastError && (
              <p className="cc-card__error" title={lastError}>
                {lastError.length > 200 ? `${lastError.slice(0, 200)}…` : lastError}
              </p>
            )}
          </article>
          
          <article
            className={`cc-card cc-card--brain ${brRunning ? "cc-card--live" : ""} ${
              brRunning && !leftSvcDetailsOpen.brain ? "cc-card--details-collapsed" : ""
            }`}
          >
            <div className="cc-card__top">
              <span className="cc-card__icon cc-card__icon--brain" aria-hidden>
                ✦
              </span>
              <div>
                <h2 className="cc-card__title">brain-rot</h2>
                <p className="cc-card__desc">Camera IPC → Gemini → TTS / motion</p>
              </div>
              <span className={`cc-pulse ${brRunning ? "cc-pulse--on" : ""}`} title={brRunning ? "Running" : "Stopped"} />
            </div>
            <div className="cc-card__status">
              <span className={`pill pill--${brRunning ? "ok" : "bad"}`}>
                {brRunning ? "Running" : "Stopped"}
              </span>
              <span className="cc-card__hint" style={{ fontSize: "0.7rem" }}>cargo run -p brain-rot</span>
            </div>
            {brRunning ? (
              <button
                type="button"
                className="cc-card__details-toggle"
                onClick={() =>
                  setLeftSvcDetailsOpen((s) => ({ ...s, brain: !s.brain }))
                }
                aria-expanded={leftSvcDetailsOpen.brain}
              >
                <span aria-hidden>{leftSvcDetailsOpen.brain ? "▼" : "▶"}</span>
                {leftSvcDetailsOpen.brain ? "Hide details" : "Show details"}
              </button>
            ) : null}
            {(!brRunning || leftSvcDetailsOpen.brain) && (
            <>
            <label className="cc-field">
              <span>Telemetry IPC (must match gateway)</span>
              <input
                type="text"
                value={brIpc}
                onChange={(e) => setBrIpc(e.target.value)}
                disabled={servicesBusy}
              />
            </label>
            <label className="cc-field">
              <span>Character Profile</span>
              <select
                value={selectedProfile}
                onChange={(e) => setSelectedProfile(e.target.value)}
                disabled={servicesBusy || brRunning}
                style={{ padding: "0.35rem 0.5rem", borderRadius: 6 }}
              >
                {availableProfiles.map((p) => (
                  <option key={p} value={p}>{p}</option>
                ))}
              </select>
            </label>
            <label className="cc-field">
              <span>Character YAML</span>
              <input
                type="text"
                value={brCharacter}
                onChange={(e) => setBrCharacter(e.target.value)}
                disabled={servicesBusy}
              />
            </label>
            <label className="cc-field">
              <span>Secrets file</span>
              <input
                type="text"
                value={brSecrets}
                onChange={(e) => setBrSecrets(e.target.value)}
                disabled={servicesBusy}
              />
            </label>
            </>
            )}
            <div className="cc-card__actions">
              <button type="button" disabled={servicesBusy || brRunning} onClick={() => void startBrainRot()}>
                Start
              </button>
              <button
                type="button"
                className="secondary"
                disabled={servicesBusy || !brRunning}
                onClick={() => void stopBrainRot()}
              >
                Stop
              </button>
            </div>
          </article>

          <article className="cc-card cc-card--camera">
            <div className="cc-card__top">
              <span className="cc-card__icon cc-card__icon--camera" aria-hidden>
                📷
              </span>
              <div>
                <h2 className="cc-card__title">Camera</h2>
                <p className="cc-card__desc">Robot camera driver (ROS 2 service)</p>
              </div>
            </div>
            <p className="cc-card__hint" style={{ fontSize: "0.72rem", margin: "0.25rem 0" }}>
              Calls <code className="app__code">/mars/camera/start</code> (SetBool) via skills IPC.
              Ensure robot-gateway is running and the robot ROS stack is up.
            </p>
            <div className="cc-card__actions">
              <button
                type="button"
                disabled={skillsBusy || !connected}
                onClick={() => void callCameraService(true)}
              >
                Start camera
              </button>
              <button
                type="button"
                className="secondary"
                disabled={skillsBusy || !connected}
                onClick={() => void callCameraService(false)}
              >
                Stop camera
              </button>
            </div>
            {cameraServiceReply && (
              <pre className="skills-reply mono" style={{ fontSize: "0.72rem", margin: "0.35rem 0 0" }}>
                {cameraServiceReply}
              </pre>
            )}
          </article>

          </div>{/* end cc-stack */}
        </div>{/* end Services side-section */}

        {/* Telemetry IPC stream */}
        <div className="side-section">
          <div className="side-section__row">
            <h3 className="side-section__title">Telemetry stream</h3>
            <div className="ipc-telemetry__stats" aria-live="polite">
              <span className="ipc-telemetry__stat">
                <span className="ipc-telemetry__stat-label">Msgs</span>
                <span className="ipc-telemetry__stat-value">{ipcMsgCount}</span>
              </span>
              <span className="ipc-telemetry__stat">
                <span className="ipc-telemetry__stat-label">~Hz</span>
                <span className="ipc-telemetry__stat-value">{connected ? ipcHz : "—"}</span>
              </span>
            </div>
          </div>
          {ipcMeta ? (
            <dl className="ipc-telemetry__meta">
              <div><dt>Channel</dt><dd>{ipcMeta.channel}</dd></div>
              <div><dt>Topic</dt><dd title={ipcMeta.topic}>{ipcMeta.topic}</dd></div>
            </dl>
          ) : (
            <p className="ipc-telemetry__meta ipc-telemetry__meta--empty">
              {connected ? "No parsed frame yet." : "Connect to see channel / topic."}
            </p>
          )}
          <pre className="telemetry-preview telemetry-preview--ipc" tabIndex={0}>{ipcPreview}</pre>
          <div className="ipc-audio" aria-live="polite">
            <h4 className="ipc-audio__title">Mic stream (IPC)</h4>
            <p className="ipc-audio__hint">
              Raw PCM from <code>robot-gateway</code> when innate-os sends <code>audio_chunk</code> (same feed as{" "}
              <code>brain-rot</code>). Not your laptop microphone.
            </p>
            <div className="ipc-audio__actions">
              <button
                type="button"
                className={playIpcOnSpeaker ? "" : "secondary"}
                disabled={!connected}
                aria-pressed={playIpcOnSpeaker}
                title="Route incoming IPC mic chunks to this machine’s default audio output (Web Audio API)"
                onClick={async () => {
                  const next = !playIpcOnSpeakerRef.current;
                  playIpcOnSpeakerRef.current = next;
                  setPlayIpcOnSpeaker(next);
                  if (next) {
                    ipcSpeakerRef.current ??= new IpcAudioSpeaker();
                    await ipcSpeakerRef.current.resume();
                  } else {
                    ipcSpeakerRef.current?.stop();
                  }
                }}
              >
                {playIpcOnSpeaker ? "Stop speaker" : "Play on this speaker"}
              </button>
            </div>
            {!connected ? (
              <p className="ipc-audio__empty">Connect to telemetry to monitor.</p>
            ) : !audioIpc ? (
              <p className="ipc-audio__empty">No audio chunks yet — ensure mic input is running on the robot stack.</p>
            ) : (
              <dl className="ipc-audio__stats">
                <div>
                  <dt>Chunks</dt>
                  <dd>{audioIpc.chunks}</dd>
                </div>
                <div>
                  <dt>~Hz</dt>
                  <dd>{audioIpc.hz != null ? audioIpc.hz.toFixed(1) : "—"}</dd>
                </div>
                <div>
                  <dt>Sample rate</dt>
                  <dd>{audioIpc.sampleRate} Hz</dd>
                </div>
                <div>
                  <dt>Level (RMS)</dt>
                  <dd>{(audioIpc.level * 100).toFixed(1)}%</dd>
                </div>
              </dl>
            )}
          </div>
        </div>


      </aside>{/* end col-left */}

      {/* ── Left resize handle ── */}
      <div
        className="resize-handle"
        onMouseDown={(e) => {
          if (leftCollapsed) return;
          e.preventDefault();
          draggingRef.current = { side: "left", startX: e.clientX, startWidth: leftWidth };
        }}
        title={leftCollapsed ? "Click to expand left panel" : "Drag to resize"}
      >
        <button
          type="button"
          className="resize-handle__toggle"
          onClick={() => {
            if (leftCollapsed) {
              setLeftCollapsed(false);
            } else {
              leftWidthBeforeCollapse.current = leftWidth;
              setLeftCollapsed(true);
            }
          }}
          title={leftCollapsed ? "Expand left panel" : "Collapse left panel"}
        >
          {leftCollapsed ? "▶" : "◀"}
        </button>
      </div>

      {/* ═══════════════════════════════════════════════════════════
           CENTER STAGE — 3D model, cameras, map, joint state
          ═══════════════════════════════════════════════════════════ */}
      <main className="col-center">

        {/* ── Top log / timeline tabs ── */}
        <div className={`center-logs ${logPanelOpen ? "center-logs--open" : ""}`}>
          <div className="center-logs__tabs">
            <button
              type="button"
              className={`center-logs__tab${logTab === "logs" ? " center-logs__tab--active" : ""}`}
              onClick={() => {
                if (logTab === "logs" && logPanelOpen) { setLogPanelOpen(false); return; }
                setLogTab("logs"); setLogPanelOpen(true);
              }}
            >
              <span className="center-logs__title">Service Logs</span>
              <span className="center-logs__meta">{serviceLogs.length}</span>
            </button>
            <button
              type="button"
              className={`center-logs__tab${logTab === "timeline" ? " center-logs__tab--active" : ""}`}
              onClick={() => {
                if (logTab === "timeline" && logPanelOpen) { setLogPanelOpen(false); return; }
                setLogTab("timeline"); setLogPanelOpen(true);
              }}
            >
              <span className="center-logs__title">AI Agent Timeline</span>
              {brainTraceLog.length > 0 && (
                <span className="center-logs__meta">{brainTraceLog.length}</span>
              )}
            </button>
            <button
              type="button"
              className={`center-logs__tab${logTab === "personality" ? " center-logs__tab--active" : ""}`}
              onClick={() => {
                if (logTab === "personality" && logPanelOpen) { setLogPanelOpen(false); return; }
                setLogTab("personality"); setLogPanelOpen(true);
              }}
            >
              <span className="center-logs__title">Personality</span>
              {selectedProfile !== "default" && (
                <span className="center-logs__meta">{selectedProfile}</span>
              )}
            </button>
            <button
              type="button"
              className={`center-logs__tab${logTab === "skills" ? " center-logs__tab--active" : ""}`}
              onClick={() => {
                if (logTab === "skills" && logPanelOpen) { setLogPanelOpen(false); return; }
                setLogTab("skills"); setLogPanelOpen(true);
              }}
            >
              <span className="center-logs__title">Skills</span>
              {SKILLS?.skills && <span className="center-logs__meta">{SKILLS.skills.length}</span>}
            </button>
            <button
              type="button"
              className={`center-logs__tab${logTab === "purpose" ? " center-logs__tab--active" : ""}`}
              onClick={() => {
                if (logTab === "purpose" && logPanelOpen) { setLogPanelOpen(false); return; }
                setLogTab("purpose"); setLogPanelOpen(true);
              }}
            >
              <span className="center-logs__title">Purpose</span>
              {activeProfile.purpose?.priorities && (
                <span className="center-logs__meta">{activeProfile.purpose.priorities.length}</span>
              )}
            </button>
            <button
              type="button"
              className="center-logs__collapse"
              onClick={() => setLogPanelOpen(o => !o)}
              title={logPanelOpen ? "Collapse" : "Expand"}
            >
              {logPanelOpen ? "▼" : "▶"}
            </button>
          </div>

          {logPanelOpen && logTab === "logs" && (
            <div className="center-logs__body">
              <div ref={logViewportRef} className="center-logs__viewport" role="log">
                {serviceLogs.length === 0 ? (
                  <p className="command-center__log-empty">Start a service to stream stdout/stderr here.</p>
                ) : (
                  serviceLogs.map((row) => (
                    <div key={row.id} className="command-center__log-line">
                      <span className="command-center__log-svc">{row.service}</span>
                      <span className="command-center__log-stream">{row.stream}</span>
                      <span className="command-center__log-text">{row.text}</span>
                    </div>
                  ))
                )}
              </div>
              <div className="center-logs__actions">
                <button type="button" className="secondary" onClick={() => setServiceLogs([])}>Clear</button>
              </div>
            </div>
          )}

          {logPanelOpen && logTab === "timeline" && (
            <div className="center-logs__body center-logs__body--timeline">
              {brainTraceLog.length === 0 ? (
                <p className="brain-trace__empty" style={{ padding: "0.5rem 0.85rem" }}>
                  {connected
                    ? "No trace events yet — start brain-rot to see AI model stages."
                    : "Connect to telemetry to monitor."}
                </p>
              ) : (
                <div className="center-logs__tl-inner">
                  {/* stats */}
                  <div className="at-stats">
                    {(["arm", "nav", "voice"] as const).map(agent => {
                      const s = agentStats[agent];
                      const fmt = (ms: number | null) =>
                        ms == null ? "—" : ms < 1000 ? `${ms.toFixed(0)}ms` : `${(ms / 1000).toFixed(2)}s`;
                      return (
                        <div key={agent} className="at-stats__lane" data-agent={agent}>
                          <span className="at-stats__agent">{agent}</span>
                          {([["n", String(s.count || "—"), ""], ["last", fmt(s.last), ""], ["avg", fmt(s.avg), ""], ["p50", fmt(s.p50), ""], ["min", fmt(s.min), "at-stats__v--fast"], ["max", fmt(s.max), "at-stats__v--slow"]] as [string, string, string][]).map(([k, v, cls]) => (
                            <span key={k} className="at-stats__item">
                              <span className="at-stats__k">{k}</span>
                              <span className={`at-stats__v${cls ? ` ${cls}` : ""}`}>{v}</span>
                            </span>
                          ))}
                        </div>
                      );
                    })}
                  </div>
                  {/* gantt */}
                  {timelineData && (
                    <div className="tl-gantt">
                      {timelineData.lanes.map(lane => {
                        const span = Math.max(timelineData.maxTs - timelineData.minTs, 1);
                        return (
                          <div key={lane.agent} className="tl-gantt__lane">
                            <span className="tl-gantt__label" data-agent={lane.agent}>{lane.agent}</span>
                            <div className="tl-gantt__track">
                              {lane.cycles.map((c, ci) => {
                                const left = ((c.startTs - timelineData.minTs) / span) * 100;
                                const width = Math.max(((c.endTs - c.startTs) / span) * 100, 0.4);
                                const isErr = c.event.includes("error");
                                const label = c.elapsedMs != null
                                  ? c.elapsedMs < 1000 ? `${c.elapsedMs.toFixed(0)}ms` : `${(c.elapsedMs / 1000).toFixed(2)}s`
                                  : c.event;
                                return (
                                  <div
                                    key={ci}
                                    className={`tl-gantt__block${c.inProgress ? " tl-gantt__block--live" : ""}${isErr ? " tl-gantt__block--err" : ""}`}
                                    data-agent={lane.agent}
                                    style={{ left: `${left}%`, width: `${width}%` }}
                                    title={`${lane.agent} · ${c.event}${c.model ? ` · ${c.model}` : ""}${c.elapsedMs != null ? ` · ${label}` : ""}`}
                                  >
                                    {width > 6 && <span className="tl-gantt__block-label">{label}</span>}
                                  </div>
                                );
                              })}
                            </div>
                          </div>
                        );
                      })}
                      <div className="tl-gantt__axis">
                        {[0, 25, 50, 75, 100].map(pct => {
                          const ts = timelineData.minTs + (pct / 100) * (timelineData.maxTs - timelineData.minTs);
                          const ago = (timelineData.maxTs - ts) / 1000;
                          return (
                            <span key={pct} className="tl-gantt__tick" style={{ left: `${pct}%` }}>
                              {ago < 1 ? "now" : `${ago.toFixed(0)}s`}
                            </span>
                          );
                        })}
                      </div>
                    </div>
                  )}
                  {/* event log */}
                  <div className="brain-trace__scroll center-logs__tl-scroll">
                    {brainTraceLog.slice().reverse().map((e, i) => {
                      const isErr = e.event.includes("error");
                      const isStart = e.event === "cycle_start";
                      const isResponse = e.event === "response" || e.event === "parsed";
                      const cls = ["brain-trace__row", isErr && "brain-trace__row--err", isStart && "brain-trace__row--start", isResponse && "brain-trace__row--done"].filter(Boolean).join(" ");
                      const elapsed = e.elapsed_ms != null ? (e.elapsed_ms < 1000 ? `${e.elapsed_ms.toFixed(0)} ms` : `${(e.elapsed_ms / 1000).toFixed(2)} s`) : "";
                      const detailStr = e.detail != null ? (typeof e.detail === "string" ? e.detail : JSON.stringify(e.detail)) : "";
                      return (
                        <div key={brainTraceLog.length - i} className={cls}>
                          <span className="brain-trace__agent" data-agent={e.agent}>{e.agent}</span>
                          <span className="brain-trace__event">{e.event}</span>
                          {elapsed && <span className="brain-trace__elapsed">{elapsed}</span>}
                          {e.model && <span className="brain-trace__model">{e.model}</span>}
                          {detailStr && (
                            <span className="brain-trace__detail" title={detailStr.length > 120 ? detailStr : undefined}>
                              {detailStr.length > 80 ? `${detailStr.slice(0, 80)}…` : detailStr}
                            </span>
                          )}
                        </div>
                      );
                    })}
                  </div>
                  <div className="center-logs__actions">
                    <button type="button" className="secondary" onClick={() => setBrainTraceLog([])}>Clear</button>
                  </div>
                </div>
              )}
            </div>
          )}

          {logPanelOpen && logTab === "personality" && (
            <div className="center-logs__body personality-body">
              <div className="personality-scroll">
                {/* ── Profile selector ── */}
                <div style={{ display: "flex", alignItems: "center", gap: "0.5rem", padding: "0.5rem 0.75rem", borderBottom: "1px solid rgba(255,255,255,0.06)" }}>
                  <span style={{ fontSize: "0.75rem", opacity: 0.6 }}>Character:</span>
                  <select
                    value={selectedProfile}
                    onChange={(e) => setSelectedProfile(e.target.value)}
                    style={{ padding: "0.25rem 0.5rem", borderRadius: 6, fontSize: "0.8rem", background: "rgba(255,255,255,0.06)", color: "inherit", border: "1px solid rgba(255,255,255,0.12)" }}
                  >
                    {availableProfiles.map((p) => (
                      <option key={p} value={p}>{p}</option>
                    ))}
                  </select>
                  {profileLoading && <span style={{ fontSize: "0.7rem", opacity: 0.5 }}>loading...</span>}
                  <button
                    type="button"
                    className="secondary"
                    style={{ marginLeft: "auto", fontSize: "0.7rem", padding: "0.2rem 0.5rem" }}
                    onClick={() => {
                      listCharacterProfiles()
                        .then((profiles) => setAvailableProfiles(profiles.length > 0 ? profiles : ["default"]))
                        .catch(() => {});
                    }}
                  >
                    Refresh
                  </button>
                </div>
                {configParseError ? (
                  <p className="pill pill--error" style={{ margin: "0.75rem" }}>Config parse error: {configParseError}</p>
                ) : (
                  <>
                    {/* ── Identity hero ── */}
                    {activeProfile.rules?.personality && activeProfile.character?.robot && (
                      <div className="p-hero">
                        <div className="p-hero__avatar">
                          <span className="p-hero__icon">🤖</span>
                        </div>
                        <div className="p-hero__info">
                          <h3 className="p-hero__name">{activeProfile.character.robot.name}</h3>
                          <span className="p-hero__trait">{activeProfile.rules.personality.core_trait.replace(/_/g, " ")}</span>
                          <p className="p-hero__desc">{activeProfile.rules.personality.description}</p>
                        </div>
                      </div>
                    )}

                    <div className="p-grid">
                      {/* ── Principles ── */}
                      {activeProfile.rules?.personality?.principles && (
                        <div className="p-card p-card--principles">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">✦</span> Principles
                          </h4>
                          <ul className="p-list p-list--check">
                            {activeProfile.rules.personality.principles.map((p, i) => (
                              <li key={i}>{p}</li>
                            ))}
                          </ul>
                        </div>
                      )}

                      {/* ── Avoid ── */}
                      {activeProfile.rules?.personality?.avoid && (
                        <div className="p-card p-card--avoid">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">⊘</span> Avoid
                          </h4>
                          <ul className="p-list p-list--cross">
                            {activeProfile.rules.personality.avoid.map((a, i) => (
                              <li key={i}>{a}</li>
                            ))}
                          </ul>
                        </div>
                      )}

                      {/* ── Thinking Style ── */}
                      {activeProfile.rules?.personality?.thinking_style && (
                        <div className="p-card p-card--thinking">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">💭</span> Thinking Style
                          </h4>
                          <p className="p-card__text">{activeProfile.rules.personality.thinking_style}</p>
                        </div>
                      )}

                      {/* ── Agents ── */}
                      {activeProfile.character?.agents && (
                        <div className="p-card p-card--wide p-card--agents">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">⚡</span> Multi-Agent Architecture
                          </h4>
                          <div className="p-agents">
                            {Object.entries(activeProfile.character.agents).map(([name, agent]) => (
                              <div key={name} className={`p-agent p-agent--${name}`}>
                                <div className="p-agent__head">
                                  <span className="p-agent__name">{name}</span>
                                  <span className="p-agent__interval">{agent.interval_ms}ms</span>
                                </div>
                                <div className="p-agent__cameras">
                                  {agent.cameras.map(c => (
                                    <span key={c} className="p-agent__cam">{c}</span>
                                  ))}
                                </div>
                                <p className="p-agent__prompt">
                                  {agent.system_prompt.slice(0, 180).trim()}…
                                </p>
                              </div>
                            ))}
                          </div>
                        </div>
                      )}

                      {/* ── Skills ── */}
                      {SKILLS?.skills && (
                        <div className="p-card p-card--wide p-card--skills">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">🛠</span> Skills
                            <span className="p-card__count">{SKILLS.skills.length}</span>
                          </h4>
                          <div className="p-skills">
                            {SKILLS.skills.map(sk => (
                              <div key={sk.id} className="p-skill">
                                <div className="p-skill__head">
                                  <span className={`p-skill__type p-skill__type--${sk.type}`}>{sk.type}</span>
                                  <span className="p-skill__name">{sk.name}</span>
                                  {sk.in_training && <span className="p-skill__training">training</span>}
                                </div>
                                {sk.guidelines && (
                                  <p className="p-skill__guide">{sk.guidelines.length > 120 ? sk.guidelines.slice(0, 120) + "…" : sk.guidelines}</p>
                                )}
                                {sk.inputs && Object.keys(sk.inputs).length > 0 && (
                                  <div className="p-skill__inputs">
                                    {Object.entries(sk.inputs).map(([k, v]) => (
                                      <span key={k} className="p-skill__input">{k}: <em>{v}</em></span>
                                    ))}
                                  </div>
                                )}
                              </div>
                            ))}
                          </div>
                        </div>
                      )}

                      {/* ── Purpose ── */}
                      {activeProfile.purpose?.mission && activeProfile.purpose.priorities && (
                        <div className="p-card p-card--wide p-card--purpose">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">🎯</span> Mission &amp; priorities
                            <span className="p-card__count">{activeProfile.purpose.priorities.length}</span>
                          </h4>
                          <p className="p-purpose-mission">
                            {activeProfile.purpose.mission.statement.trim()}
                          </p>
                          <div className="p-purpose-goal">
                            <span className="p-purpose-goal__label">primary goal</span>
                            <code className="p-purpose-goal__id">{activeProfile.purpose.mission.primary_goal}</code>
                          </div>
                          <div className="p-purpose-priorities">
                            {activeProfile.purpose.priorities.map((pr, idx) => (
                              <div key={pr.id} className="p-purpose-priority">
                                <div className="p-purpose-priority__head">
                                  <span className="p-purpose-priority__order">{idx + 1}</span>
                                  <span className="p-purpose-priority__label">{pr.label}</span>
                                </div>
                                <p className="p-purpose-priority__desc">
                                  {pr.description.trim().length > 160
                                    ? `${pr.description.trim().slice(0, 160)}…`
                                    : pr.description.trim()}
                                </p>
                              </div>
                            ))}
                          </div>
                        </div>
                      )}

                      {/* ── Energy field reactions ── */}
                      {activeProfile.rules?.energy_field && (
                        <div className="p-card p-card--energy">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">⚡</span> Energy Field
                          </h4>
                          <p className="p-card__text p-card__text--sm">{activeProfile.rules.energy_field.description}</p>
                          <div className="p-energy-levels">
                            {Object.entries(activeProfile.rules.energy_field.reactions).map(([level, r]) => (
                              <div key={level} className={`p-energy-level p-energy-level--${level}`}>
                                <span className="p-energy-level__badge">{level}</span>
                                <span className="p-energy-level__desc">{r.description.length > 80 ? r.description.slice(0, 80) + "…" : r.description}</span>
                              </div>
                            ))}
                          </div>
                          <div className="p-thresholds">
                            {Object.entries(activeProfile.rules.energy_field.thresholds).map(([k, v]) => (
                              <div key={k} className="p-threshold">
                                <span className="p-threshold__k">{k.replace(/_/g, " ")}</span>
                                <span className="p-threshold__v">{v}</span>
                              </div>
                            ))}
                          </div>
                        </div>
                      )}

                      {/* ── Kinematics ── */}
                      {activeProfile.character?.kinematics?.arm && (
                        <div className="p-card p-card--kin">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">🦾</span> Kinematics
                          </h4>
                          <div className="p-joints">
                            {Object.entries(activeProfile.character.kinematics.arm.joints).map(([name, j]) => (
                              <div key={name} className="p-joint">
                                <span className="p-joint__name">{name}</span>
                                <span className="p-joint__axis">{j.axis}</span>
                                <span className="p-joint__limits">[{j.limits[0]}, {j.limits[1]}]</span>
                                <span className="p-joint__desc">{j.desc}</span>
                              </div>
                            ))}
                          </div>
                          {activeProfile.character.kinematics.arm.reference_poses && (
                            <div className="p-poses">
                              <span className="p-poses__label">Reference Poses</span>
                              <div className="p-poses__grid">
                                {Object.entries(activeProfile.character.kinematics.arm.reference_poses).map(([name, vals]) => (
                                  <div key={name} className="p-pose">
                                    <span className="p-pose__name">{name}</span>
                                    <span className="p-pose__vals">[{vals.map(v => v.toFixed(2)).join(", ")}]</span>
                                  </div>
                                ))}
                              </div>
                            </div>
                          )}
                        </div>
                      )}

                      {/* ── Memory ── */}
                      {activeProfile.memory?.entries && activeProfile.memory.entries.length > 0 && (
                        <div className="p-card p-card--memory">
                          <h4 className="p-card__title">
                            <span className="p-card__icon">🧠</span> Memory
                            <span className="p-card__count">{activeProfile.memory.entries.length}</span>
                          </h4>
                          <div className="p-memory-list">
                            {activeProfile.memory.entries.map((m, i) => (
                              <div key={i} className={`p-memory p-memory--${m.category}`}>
                                <div className="p-memory__head">
                                  <span className={`p-memory__cat p-memory__cat--${m.category}`}>{m.category}</span>
                                  <span className="p-memory__ts">{m.timestamp}</span>
                                </div>
                                <p className="p-memory__text">{m.text}</p>
                              </div>
                            ))}
                          </div>
                        </div>
                      )}
                    </div>
                  </>
                )}
              </div>
            </div>
          )}

          {logPanelOpen && logTab === "skills" && (
            <div className="center-logs__body personality-body">
              <div className="personality-scroll">
                {configParseError ? (
                  <p className="pill pill--error" style={{ margin: "0.75rem" }}>Config parse error: {configParseError}</p>
                ) : SKILLS?.skills ? (
                  <>
                    {/* ── Skills header ── */}
                    <div className="sk-header">
                      <div className="sk-header__info">
                        <h3 className="sk-header__title">Skills Catalog</h3>
                        <p className="sk-header__sub">
                          {SKILLS.skills.length} skills &middot;&nbsp;
                          {SKILLS.skills.filter(s => s.type === "code").length} code &middot;&nbsp;
                          {SKILLS.skills.filter(s => s.type === "replay").length} replay &middot;&nbsp;
                          {SKILLS.skills.filter(s => s.type === "learned").length} learned
                        </p>
                      </div>
                      <div className="sk-header__legend">
                        <span className="sk-legend sk-legend--code">code</span>
                        <span className="sk-legend sk-legend--replay">replay</span>
                        <span className="sk-legend sk-legend--learned">learned</span>
                      </div>
                    </div>

                    {/* ── Skills grid ── */}
                    <div className="sk-grid">
                      {SKILLS.skills.map(sk => {
                        const inputEntries = sk.inputs ? Object.entries(sk.inputs) : [];
                        return (
                          <div key={sk.id} className={`sk-card sk-card--${sk.type}`}>
                            <div className="sk-card__top">
                              <span className={`sk-card__type sk-card__type--${sk.type}`}>{sk.type}</span>
                              {sk.in_training && <span className="sk-card__badge">training</span>}
                              {sk.directory && <span className="sk-card__badge sk-card__badge--dir">on-device</span>}
                            </div>
                            <div className="sk-card__body">
                              <span className="sk-card__name">{sk.name}</span>
                              <span className="sk-card__id">{sk.id}</span>
                            </div>
                            {sk.guidelines && (
                              <p className="sk-card__guide">{sk.guidelines}</p>
                            )}
                            {inputEntries.length > 0 && (
                              <div className="sk-card__inputs">
                                <span className="sk-card__inputs-label">inputs</span>
                                <div className="sk-card__inputs-list">
                                  {inputEntries.map(([k, v]) => (
                                    <span key={k} className="sk-card__input">
                                      <span className="sk-card__input-k">{k}</span>
                                      <span className="sk-card__input-v">{v}</span>
                                    </span>
                                  ))}
                                </div>
                              </div>
                            )}
                            {inputEntries.length === 0 && (
                              <div className="sk-card__inputs">
                                <span className="sk-card__no-inputs">no parameters</span>
                              </div>
                            )}
                          </div>
                        );
                      })}
                    </div>
                  </>
                ) : (
                  <p style={{ color: "var(--text-dim)", fontSize: "0.75rem", padding: "0.75rem" }}>
                    No skills data found in config/skills.yaml
                  </p>
                )}
              </div>
            </div>
          )}

          {logPanelOpen && logTab === "purpose" && (
            <div className="center-logs__body personality-body">
              <div className="personality-scroll">
                {configParseError ? (
                  <p className="pill pill--error" style={{ margin: "0.75rem" }}>Config parse error: {configParseError}</p>
                ) : activeProfile.purpose?.mission && activeProfile.purpose.priorities ? (
                  <>
                    <div className="sk-header">
                      <div className="sk-header__info">
                        <h3 className="sk-header__title">Mission &amp; priorities</h3>
                        <p className="sk-header__sub">
                          {activeProfile.purpose.priorities.length} priorities (ordered) &middot;&nbsp;
                          primary goal <code className="app__code">{activeProfile.purpose.mission.primary_goal}</code>
                        </p>
                      </div>
                      <div className="sk-header__legend">
                        <span className="sk-legend sk-legend--purpose">ordered</span>
                      </div>
                    </div>

                    <div className="sk-mission">
                      <span className="sk-mission__label">Mission</span>
                      <p className="sk-mission__text">{activeProfile.purpose.mission.statement.trim()}</p>
                    </div>

                    <div className="sk-grid">
                      {activeProfile.purpose.priorities.map((pr, idx) => (
                        <div key={pr.id} className="sk-card sk-card--priority">
                          <div className="sk-card__top">
                            <span className="sk-card__type sk-card__type--priority">#{idx + 1}</span>
                            <span className="sk-card__badge sk-card__badge--id">{pr.id}</span>
                          </div>
                          <div className="sk-card__body">
                            <span className="sk-card__name">{pr.label}</span>
                          </div>
                          <p className="sk-card__guide">{pr.description.trim()}</p>
                        </div>
                      ))}
                    </div>
                  </>
                ) : (
                  <p style={{ color: "var(--text-dim)", fontSize: "0.75rem", padding: "0.75rem" }}>
                    No purpose data found in config/{selectedProfile}/purpose.yaml
                  </p>
                )}
              </div>
            </div>
          )}
        </div>
        <div className="center-3d">
          <div className="center-3d__bar">
            <span className="stage-label">Robot</span>
            <span className="stage-hint mono">
              <code>maurice.urdf</code> · pose from joint telemetry
            </span>
          </div>
          <div className="center-3d__viewer">
            <MauriceRobotViewer
              jointLiveRef={jointLiveRef}
              eeTarget={eeTarget}
              onEEDrag={handleEEDrag}
              mapMsgRef={lastMapMsgRef}
              robotPoseRef={robotPoseRef}
              baseTarget={(() => {
                if (!baseTarget) return null;
                const pose = robotPoseRef.current;
                if (!pose) return { fwd: baseTarget.worldX, left: baseTarget.worldY };
                const { worldX: bx, worldY: by, yaw } = pose;
                const dx = baseTarget.worldX - bx;
                const dy = baseTarget.worldY - by;
                const cos = Math.cos(yaw);
                const sin = Math.sin(yaw);
                return { fwd: cos * dx + sin * dy, left: -sin * dx + cos * dy };
              })()}
              onBaseDrag={(fwd, left) => {
                const pose = robotPoseRef.current;
                if (!pose) { setBaseTarget({ worldX: fwd, worldY: left }); return; }
                const cos = Math.cos(pose.yaw);
                const sin = Math.sin(pose.yaw);
                setBaseTarget({
                  worldX: pose.worldX + cos * fwd - sin * left,
                  worldY: pose.worldY + sin * fwd + cos * left,
                });
              }}
              navPathRef={navPathRef}
            />

            {/* ── Transcript subtitle overlay (center-bottom of 3D viewer) ── */}
            {transcriptLog.length > 0 && (
              <div className="transcript-subtitle-overlay">
                {transcriptLog.slice(-3).map((e, i) => {
                  const display = e.text.startsWith("[yap] ") ? e.text.slice(6)
                    : e.text.startsWith("[voice] ") ? e.text.slice(8)
                    : e.text.startsWith("[mac] ") ? e.text.slice(6)
                    : e.text;
                  return (
                  <div
                    key={e.ts}
                    className={`transcript-subtitle-line${i === transcriptLog.slice(-3).length - 1 ? " transcript-subtitle-line--latest" : ""}`}
                  >
                    {display}
                  </div>
                  );
                })}
              </div>
            )}

            {/* ── Supervisor overlay (draggable panel in 3D viewer) ── */}
            <div
              className="supervisor-overlay"
              style={{ transform: `translate(${supPos.x}px, ${supPos.y}px)` }}
            >
              <div
                className="supervisor-overlay__handle"
                onPointerDown={onSupDragStart}
                onPointerMove={onSupDragMove}
                onPointerUp={onSupDragEnd}
                onPointerCancel={onSupDragEnd}
              >
                <span className="supervisor-overlay__grip" />
                <span className="supervisor-overlay__title">Supervisor</span>
              </div>
              <div className="supervisor-overlay__body">
                <div className="supervisor-overlay__row">
                  <input
                    type="text"
                    className="supervisor-overlay__input"
                    value={supervisorText}
                    onChange={(e) => setSupervisorText(e.target.value)}
                    placeholder="Inject prompt…"
                    disabled={!connected}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") void sendSupervisorText();
                    }}
                  />
                  <button
                    type="button"
                    className="supervisor-overlay__send"
                    disabled={!connected || !supervisorText.trim()}
                    onClick={() => void sendSupervisorText()}
                  >
                    Send
                  </button>
                </div>
                <div className="supervisor-overlay__rewards">
                  {REWARD_SCALE.map((r) => (
                    <button
                      key={r.value}
                      type="button"
                      className={`reward-btn reward-btn--overlay${lastReward === r.value ? " reward-btn--active" : ""}${r.value < 0 ? " reward-btn--neg" : r.value > 0 ? " reward-btn--pos" : " reward-btn--zero"}`}
                      title={`${r.value >= 0 ? "+" : ""}${r.value}: ${r.label}`}
                      disabled={!connected}
                      onClick={() => void sendReward(r.value, r.emoji, r.label)}
                    >
                      <span className="reward-btn__emoji">{r.emoji}</span>
                      <span className="reward-btn__val">{r.value >= 0 ? "+" : ""}{r.value}</span>
                    </button>
                  ))}
                </div>
                {supervisorLog.length > 0 && (
                  <div className="supervisor-overlay__log">
                    {supervisorLog.slice(-4).reverse().map((entry, i) => (
                      <div key={i} className={`supervisor-overlay__log-row${entry.reward != null ? " supervisor-overlay__log-row--reward" : ""}`}>
                        <span className="supervisor-overlay__log-time">{new Date(entry.ts).toLocaleTimeString()}</span>
                        <span className="supervisor-overlay__log-text">{entry.text}</span>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>

            {/* ── E-STOP + Free Spirit (top-right) ── */}
            <div className="estop-overlay">
              <div className="estop-overlay__stack">
                <button
                  type="button"
                  className={`estop-btn${estopBusy ? " estop-btn--busy" : ""}${estopResult === "ok" ? " estop-btn--ok" : ""}${estopResult === "err" ? " estop-btn--err" : ""}`}
                  onClick={callEStop}
                  disabled={estopBusy}
                  title="Gateway estop: abort nav, zero cmd_vel (base stop), and fire /brain/estop (Trigger) when brain_client is running — does not torque off the arm"
                >
                  <span className="estop-btn__label">E-STOP</span>
                  {estopBusy && <span className="estop-btn__sub">sending…</span>}
                  {estopResult === "ok" && <span className="estop-btn__sub">sent ✓</span>}
                  {estopResult === "err" && (
                    <span className="estop-btn__sub" title={estopErrHint ?? undefined}>
                      {estopErrHint && estopErrHint.length > 48 ? `${estopErrHint.slice(0, 45)}…` : estopErrHint || "failed"}
                    </span>
                  )}
                </button>
                <button
                  type="button"
                  className={`free-will-btn${freeWill ? " free-will-btn--on" : ""}`}
                  aria-pressed={freeWill}
                  title={
                    freeWill
                      ? "Free Spirit on — conductor may continue without pausing for prompts when brain-rot signals ambiguity (when wired)."
                      : "Free Spirit off — prefer pausing conductor actuation for user input when brain-rot signals confusion or paper (when wired)."
                  }
                  onClick={() => setFreeWill((v) => !v)}
                >
                  <span className="free-will-btn__label">Free Spirit</span>
                  <span className="free-will-btn__sub">{freeWill ? "on" : "off"}</span>
                </button>
              </div>
            </div>

            {/* ── Speech widget (top-left) ── */}
            <Widget
              title="🎤 Speech"
              titleExtra={
                <>
                  {transcriptLog.length > 0 && <span className="widget__badge">{transcriptLog.length}</span>}
                  <button
                    type="button"
                    className={`voice-stream-btn${voiceStreaming ? " voice-stream-btn--active" : ""}`}
                    onClick={toggleVoiceStreaming}
                    title={voiceStreaming ? "Stop voice stream to brain-rot" : "Stream mic audio to brain-rot (Gemini voice)"}
                    disabled={!connected}
                  >
                    {voiceStreaming ? "⏹" : "🗣"}
                  </button>
                  <button
                    type="button"
                    className={`mac-mic-btn${yapRunning ? " mac-mic-btn--active" : ""}`}
                    onClick={toggleYap}
                    title={yapAvailable === false ? "yap not found (brew install yap)" : yapRunning ? "Stop yap dictate" : "Start yap dictate (live macOS STT)"}
                    disabled={yapAvailable === false}
                  >
                    {yapRunning ? "⏹" : "🎙"}
                  </button>
                </>
              }
              posClass="widget--pos-speech"
              defaultW={320}
              defaultH={260}
              defaultOpen={false}
            >
              {voiceStreaming && (
                <div className="voice-stream-status">
                  <span className="voice-stream-status__dot" />
                  Voice streaming to brain-rot (24 kHz PCM)
                </div>
              )}
              {yapRunning && (
                <div className="mac-mic-status">
                  <span className="mac-mic-status__dot" />
                  yap dictate (live macOS STT)
                </div>
              )}
              {transcriptLog.length === 0 && !yapRunning && !voiceStreaming ? (
                <p className="brain-trace__empty" style={{ padding: "0.4rem 0.55rem" }}>
                  {connected
                    ? "Click 🗣 to stream voice to brain-rot, or 🎙 for yap dictate."
                    : "Connect to telemetry to monitor."}
                </p>
              ) : (
                <>
                  {transcriptLog.length === 0 && (yapRunning || voiceStreaming) && (
                    <div className="speech-listening-hint">
                      <span className="speech-listening-hint__dot" />
                      <span>Listening…</span>
                      {voiceStreaming && !yapRunning && (
                        <span className="speech-listening-hint__sub">
                          Raw audio → brain-rot (no text transcript). Use 🎙 yap for live STT.
                        </span>
                      )}
                    </div>
                  )}
                  <div className="brain-trace__scroll" style={{ flex: 1, overflow: "auto" }}>
                    {transcriptLog.slice().reverse().map((e, i) => {
                      const tag = e.text.startsWith("[yap]") ? "yap"
                        : e.text.startsWith("[voice]") ? "voice"
                        : e.text.startsWith("[mac]") ? "mac"
                        : "user";
                      const display = e.text.startsWith("[yap] ") ? e.text.slice(6)
                        : e.text.startsWith("[voice] ") ? e.text.slice(8)
                        : e.text.startsWith("[mac] ") ? e.text.slice(6)
                        : e.text;
                      return (
                      <div key={transcriptLog.length - i} className="brain-trace__row brain-trace__row--done">
                        <span className="brain-trace__agent" data-agent={tag}>
                          {tag}
                        </span>
                        <span className="brain-trace__event" style={{ flex: 1 }}>
                          {display}
                        </span>
                        <span className="brain-trace__elapsed">
                          {new Date(e.ts).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" })}
                        </span>
                      </div>
                      );
                    })}
                  </div>
                  <div className="agent-timeline-overlay__actions">
                    <button type="button" className="agent-timeline-overlay__clear" onClick={() => setTranscriptLog([])}>Clear</button>
                  </div>
                </>
              )}
            </Widget>

            {/* ── Energy Field widget (right side) ── */}
            {energyField && (
              <Widget
                title="Energy Field"
                titleExtra={<span className={`energy-field__level energy-field__level--${energyField.level}`}>{energyField.level}</span>}
                posClass="widget--pos-energy"
                defaultW={200}
                defaultH={270}
                minW={150}
                minH={100}
              >
                <div style={{ display: "flex", flexDirection: "column", alignItems: "center", padding: "0.3rem" }}>
                  <svg className="energy-field__radar" viewBox="-120 -120 240 240" width="160" height="160">
                    <circle cx="0" cy="0" r="100" fill="none" stroke="rgba(255,255,255,0.08)" strokeWidth="1" />
                    <circle cx="0" cy="0" r="66" fill="none" stroke="rgba(255,255,255,0.06)" strokeWidth="0.5" />
                    <circle cx="0" cy="0" r="33" fill="none" stroke="rgba(255,255,255,0.06)" strokeWidth="0.5" />
                    <text x="0" y="-106" textAnchor="middle" fill="rgba(255,255,255,0.35)" fontSize="8">F</text>
                    <text x="106" y="4" textAnchor="middle" fill="rgba(255,255,255,0.35)" fontSize="8">R</text>
                    <text x="0" y="112" textAnchor="middle" fill="rgba(255,255,255,0.35)" fontSize="8">B</text>
                    <text x="-106" y="4" textAnchor="middle" fill="rgba(255,255,255,0.35)" fontSize="8">L</text>
                    {energyField.sectors.map((intensity, i) => {
                      const angle = (i * 45 - 90) * (Math.PI / 180);
                      const r = 20 + intensity * 80;
                      const a1 = angle - (22.5 * Math.PI) / 180;
                      const a2 = angle + (22.5 * Math.PI) / 180;
                      return (
                        <path
                          key={i}
                          d={`M0,0 L${(Math.cos(a1)*r).toFixed(1)},${(Math.sin(a1)*r).toFixed(1)} A${r.toFixed(1)},${r.toFixed(1)} 0 0,1 ${(Math.cos(a2)*r).toFixed(1)},${(Math.sin(a2)*r).toFixed(1)} Z`}
                          fill={intensity > 0.85 ? "rgba(255,60,60,0.7)" : intensity > 0.55 ? "rgba(255,160,30,0.6)" : intensity > 0.25 ? "rgba(255,220,50,0.5)" : "rgba(80,220,120,0.35)"}
                          stroke="rgba(255,255,255,0.15)" strokeWidth="0.5"
                        />
                      );
                    })}
                    <circle cx="0" cy="0" r="4" fill="rgba(255,255,255,0.8)" />
                    <line x1="0" y1="0" x2="0" y2="-16" stroke="rgba(255,255,255,0.6)" strokeWidth="1.5" />
                    {energyField.impact_detected && (
                      <circle cx="0" cy="0" r="100" fill="none" stroke="rgba(255,60,60,0.8)" strokeWidth="3" className="energy-field__impact-ring" />
                    )}
                  </svg>
                  <div className="energy-field__stats">
                    <span className="energy-field__stat">
                      <span className="energy-field__stat-k">arm</span>
                      <span
                        className={
                          "energy-field__stat-v" +
                          (Number((energyField.arm_energy * 100).toFixed(0)) >= 100 ? " energy-field__stat-v--full" : "")
                        }
                      >
                        {(energyField.arm_energy * 100).toFixed(0)}%
                      </span>
                    </span>
                    <span className="energy-field__stat">
                      <span className="energy-field__stat-k">whl</span>
                      <span
                        className={
                          "energy-field__stat-v" +
                          (Number((energyField.wheel_energy * 100).toFixed(0)) >= 100 ? " energy-field__stat-v--full" : "")
                        }
                      >
                        {(energyField.wheel_energy * 100).toFixed(0)}%
                      </span>
                    </span>
                    <span className="energy-field__stat">
                      <span className="energy-field__stat-k">tot</span>
                      <span
                        className={
                          "energy-field__stat-v" +
                          (Number((energyField.total * 100).toFixed(0)) >= 100 ? " energy-field__stat-v--full" : "")
                        }
                      >
                        {(energyField.total * 100).toFixed(0)}%
                      </span>
                    </span>
                  </div>
                </div>
              </Widget>
            )}

            {/* ── Joints widget (bottom-left, above cameras) ── */}
            <Widget
              title="Joints"
              titleExtra={
                jointLive && jointLive.position.length > 0
                  ? <span className="widget__badge">{jointLive.position.length}</span>
                  : <span className="widget__badge widget__badge--none">—</span>
              }
              posClass="widget--pos-joints"
              defaultW={240}
              defaultH={260}
              minW={180}
              minH={80}
            >
              <div style={{ padding: "0.3rem 0.4rem" }}>
                <table className="joint-overlay__table">
                  <colgroup>
                    <col className="joint-overlay__col--name" />
                    <col className="joint-overlay__col--num" />
                    <col className="joint-overlay__col--num" />
                    <col className="joint-overlay__col--num" />
                  </colgroup>
                  <thead>
                    <tr>
                      <th className="joint-overlay__th joint-overlay__th--name">Joint</th>
                      <th className="joint-overlay__th joint-overlay__th--num">Pos</th>
                      <th className="joint-overlay__th joint-overlay__th--num">Vel</th>
                      <th className="joint-overlay__th joint-overlay__th--num">Eff</th>
                    </tr>
                  </thead>
                  <tbody>
                    {jointLive && jointLive.position.length > 0 ? (
                      jointLive.position.map((p, i) => (
                        <tr key={i}>
                          <td className="joint-overlay__name">{jointLive.names[i] ?? `j${i}`}</td>
                          <td className="joint-overlay__val">{p.toFixed(3)}</td>
                          <td className="joint-overlay__vel">
                            {jointLive.velocity[i] !== undefined && jointLive.velocity[i] !== 0
                              ? jointLive.velocity[i]!.toFixed(3)
                              : <span className="joint-overlay__dim">—</span>}
                          </td>
                          <td className="joint-overlay__eff">
                            {jointLive.effort[i] !== undefined && jointLive.effort[i] !== 0
                              ? jointLive.effort[i]!.toFixed(2)
                              : <span className="joint-overlay__dim">—</span>}
                          </td>
                        </tr>
                      ))
                    ) : (
                      <tr><td colSpan={4} className="joint-overlay__empty-cell">No arm data</td></tr>
                    )}
                    <tr className="joint-overlay__neck-row">
                      <td className="joint-overlay__name">neck</td>
                      <td className="joint-overlay__val">{neckAngleDeg}<span className="joint-overlay__unit">°</span></td>
                      <td className="joint-overlay__vel"><span className="joint-overlay__dim">—</span></td>
                      <td className="joint-overlay__eff"><span className="joint-overlay__dim">—</span></td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </Widget>

            {/* ── Cameras widget (bottom-left) ── */}
            <Widget
              title="Cameras"
              titleExtra={<span className="widget__hint mono">Hz = arrival rate · Save → output/ · drag feed bottom edge to resize</span>}
              posClass="widget--pos-cameras"
              defaultW={420}
              defaultH={220}
              minW={200}
              minH={80}
              showResizeHandle={false}
            >
              <div className="camera-grid camera-grid--overlay">
                {cameraSaveToast && (
                  <div className="camera-save-toast mono" role="status">
                    {cameraSaveToast}
                  </div>
                )}
                {Object.keys(cameraFeeds).length === 0 ? (
                  <div className="camera camera--empty"><span className="placeholder">No frames yet</span></div>
                ) : (
                  Object.entries(cameraFeeds).map(([topic, src]) => (
                    <div key={topic} className="camera-card camera-card--feed">
                      <div className="camera-card__meta mono">
                        <span className="camera-card__topic" title={topic}>{topic}</span>
                        <span className="camera-card__hz">
                          {cameraHz[topic] != null && cameraHz[topic]! > 0
                            ? ` ~${cameraHz[topic]!.toFixed(1)} Hz` : " … Hz"}
                        </span>
                        <button
                          type="button"
                          className="camera-card__save"
                          disabled={!src || cameraSaveBusy === topic}
                          title="Save current frame to repo output/ (Conductor app)"
                          onClick={() => void saveCameraImageToOutput(topic, src)}
                        >
                          {cameraSaveBusy === topic ? "…" : "Save"}
                        </button>
                      </div>
                      <div className="camera-card__preview">
                        {src ? <img src={src} alt={topic} draggable={false} /> : <span className="placeholder">decode error</span>}
                      </div>
                    </div>
                  ))
                )}
              </div>
            </Widget>

            {/* ── Map widget (bottom-right) ── */}
            <Widget
              title="Map"
              titleExtra={
                <span className="widget__hint mono">
                  {mapStatus}
                  {robotPoseDisplay && <span className="map-pose-badge" title="/amcl_pose">{" · "}{robotPoseDisplay}</span>}
                </span>
              }
              posClass="widget--pos-map"
              defaultW={340}
              defaultH={260}
              minW={180}
              minH={80}
            >
              <div className="widget__map-content">
                <div className="viewer-overlay__map-bar">
                  {navTargetDisplay && <span className="map-nav-badge" title="Drive target">{navTargetDisplay}</span>}
                  <span className="viewer-overlay__map-actions">
                    {navTargetDisplay && (
                      <button type="button" className="map-cancel-btn" onClick={handleCancelDrive} title="Cancel navigation">✕ Cancel</button>
                    )}
                    <button type="button" className="map-kidnap-btn" onClick={handleLidarMapReset} disabled={!connected} title="Reset LiDAR map">Reset map</button>
                  </span>
                </div>
                <div className="map-wrap">
                  <canvas ref={mapCanvasRef} onClick={handleMapClick} className="map-canvas--interactive" title="Click to set drive target" />
                </div>
              </div>
            </Widget>
          </div>
        </div>

      </main>{/* end col-center */}

      {/* ── Right resize handle ── */}
      <div
        className="resize-handle"
        onMouseDown={(e) => {
          e.preventDefault();
          draggingRef.current = { side: "right", startX: e.clientX, startWidth: rightWidth };
        }}
        title="Drag to resize"
      />

      {/* ═══════════════════════════════════════════════════════════
           RIGHT PANEL — control interfaces
          ═══════════════════════════════════════════════════════════ */}
      <aside className="col-right" style={{ width: rightWidth, minWidth: rightWidth, maxWidth: rightWidth }}>

        {/* ── Self active arm ── */}
        <div className="side-section arm-ipc">
          <div className="arm-ipc__head">
          <div>
            <h2 className="arm-ipc__title">Arm Controller</h2>
            <p className="arm-ipc__lede">
              Telemetry IPC: gateway applies <code>arm_joint_state</code> only when arm is{" "}
              <strong>on</strong>. Use joint hold to re-send measured pose at ~20&nbsp;Hz — disable it when{" "}
              <code>brain-rot</code> streams its own targets.
            </p>
          </div>
        </div>

        <div className="arm-ipc__rows">
          <div className="arm-ipc__row">
            <div className="arm-ipc__row-label">
              <strong>IPC arm commands</strong>
              <p className="arm-ipc__row-hint">
                When off, <code>robot-gateway</code> drops incoming <code>arm_joint_state</code> (e.g. from
                brain-rot). Required before the arm follows IPC.
              </p>
            </div>
            <div
              className="segmented"
              role="group"
              aria-label="Apply IPC arm_joint_state"
            >
              <button
                type="button"
                className={`arm-ipc__seg--off ${!selfActiveArm ? "is-selected" : ""}`}
                disabled={!connected}
                aria-pressed={!selfActiveArm}
                onClick={() => setSelfActiveArm(false)}
              >
                Off
              </button>
              <button
                type="button"
                className={`arm-ipc__seg--on ${selfActiveArm ? "is-selected" : ""}`}
                disabled={!connected}
                aria-pressed={selfActiveArm}
                onClick={() => setSelfActiveArm(true)}
              >
                On
              </button>
            </div>
            <span
              className={`arm-ipc__pill ${!connected ? "arm-ipc__pill--muted" : selfActiveArm ? "arm-ipc__pill--ok" : "arm-ipc__pill--bad"}`}
            >
              {!connected ? "Disconnected" : selfActiveArm ? "IPC arm ON" : "IPC arm blocked"}
            </span>
          </div>

          <div className="arm-ipc__row">
            <div className="arm-ipc__row-label">
              <strong>Joint hold stream</strong>
              <p className="arm-ipc__row-hint">
                ~20&nbsp;Hz measured joints → gateway (same topic as brain-rot). Turn off if something else
                commands the arm.
              </p>
            </div>
            <div
              className="segmented"
              role="group"
              aria-label="Stream joint hold at ~20 Hz"
            >
              <button
                type="button"
                className={`arm-ipc__seg--off ${!streamArmHold ? "is-selected" : ""}`}
                disabled={!connected || !selfActiveArm}
                aria-pressed={!streamArmHold}
                onClick={() => setStreamArmHold(false)}
              >
                Off
              </button>
              <button
                type="button"
                className={`arm-ipc__seg--on ${streamArmHold ? "is-selected" : ""}`}
                disabled={!connected || !selfActiveArm}
                aria-pressed={streamArmHold}
                onClick={() => setStreamArmHold(true)}
              >
                ~20 Hz
              </button>
            </div>
            <span
              className={`arm-ipc__pill ${!connected || !selfActiveArm ? "arm-ipc__pill--muted" : streamArmHold ? "arm-ipc__pill--ok" : "arm-ipc__pill--bad"}`}
            >
              {!connected
                ? "Need connection"
                : !selfActiveArm
                  ? "Enable IPC arm first"
                  : streamArmHold
                    ? "Hold streaming"
                    : "Hold off"}
            </span>
          </div>
        </div>

        <details>
          <summary>Why two switches?</summary>
          <p style={{ margin: 0, lineHeight: 1.45 }}>
            <strong>IPC arm</strong> is the safety gate: nothing from telemetry IPC moves the arm until you
            opt in. <strong>Joint hold</strong> is optional feedback — it repeats the current measured pose so
            the controller keeps position; if <code>brain-rot</code> is already publishing targets, turn hold
            off to avoid competing streams.
          </p>
        </details>
        </div>{/* end side-section arm-ipc */}

        {/* ── End-Effector Cartesian controller ── */}
        <div className={`side-section ee-ctrl${eeSync ? " ee-ctrl--syncing" : ""}${wholeBodyMode ? " ee-ctrl--wholebody" : ""}`}>
          <div className="ee-ctrl__header-row">
            <h2 className="ee-ctrl__title">End-Effector</h2>
            <button
              type="button"
              className={`wb-mode-btn${wholeBodyMode ? " wb-mode-btn--on" : ""}`}
              title={wholeBodyMode
                ? "Whole-body mode ON — EE target is in world frame, base moves too. Click to disable."
                : "Arm-only mode — click to enable whole-body IK (arm + base, world-frame target)"}
              onClick={() => setWholeBodyMode((m) => !m)}
            >
              {wholeBodyMode ? "⬡ Whole body" : "⬡ Arm only"}
            </button>
          </div>
          <p className="ee-ctrl__lede">
            {wholeBodyMode
              ? <><span className="ee-ctrl__sync-live">⬡ whole-body</span> — target is in <strong>world frame</strong>; IK moves arm + drives base.</>
              : eeSync
                ? <><span className="ee-ctrl__sync-live">● live</span> — arm follows every change automatically.</>
                : <>Drag the <span className="ee-ctrl__accent">green sphere</span> in the 3D viewer, or adjust
                  sliders — then <strong>Send</strong>, or enable <strong>Sync</strong> to follow continuously.</>
            }
          </p>

          {/* Position group */}
          <div className="ee-ctrl__group">
            <span className="ee-ctrl__group-label">
              {wholeBodyMode ? "Position (metres · world frame)" : "Position (metres · base_link frame)"}
            </span>
            {(
              [
                { k: "x" as const, label: "X", hint: "0.08 – 0.45  (fwd+)", min: 0.08, max: 0.45, step: 0.005 },
                { k: "y" as const, label: "Y", hint: "−0.30 – +0.20  (left+)", min: -0.30, max: 0.20, step: 0.005 },
                { k: "z" as const, label: "Z", hint: "−0.05 – +0.40  (up+)", min: -0.05, max: 0.40, step: 0.005 },
              ] as const
            ).map(({ k, label, hint, min, max, step }) => (
              <div key={k} className="ee-ctrl__row">
                <span className="ee-ctrl__ax">{label}</span>
                <input
                  type="range"
                  className="ee-ctrl__slider"
                  min={min} max={max} step={step}
                  value={eeTarget[k]}
                  onChange={(e) => setEeTarget((p) => ({ ...p, [k]: +e.target.value }))}
                />
                <span className="ee-ctrl__num mono">{eeTarget[k].toFixed(3)}</span>
                <span className="ee-ctrl__hint">{hint}</span>
              </div>
            ))}
          </div>

          {/* Actions */}
          <div className="ee-ctrl__actions">
            <button
              type="button"
              className={`ee-ctrl__sync-btn${eeSync ? " ee-ctrl__sync-btn--on" : ""}`}
              disabled={!connected || !selfActiveArm}
              onClick={() => setEeSync((s) => !s)}
              title={eeSync ? "Sync ON — click to stop" : "Enable trajectory following (auto-send on every change)"}
            >
              {eeSync ? "⏹ Sync ON" : "▶ Sync"}
            </button>
            <button
              type="button"
              className="btn-primary ee-ctrl__send"
              disabled={!connected || !selfActiveArm || eeSync}
              title={eeSync ? "Sync mode is sending automatically" : "Send one arm_cartesian command"}
              onClick={() =>
                void sendArmCartesian(
                  eeTarget.x, eeTarget.y, eeTarget.z,
                  EE_FIXED_ROLL, EE_FIXED_PITCH, EE_FIXED_YAW,
                )
              }
            >
              Send
            </button>
            <button
              type="button"
              className="btn-ghost ee-ctrl__reset"
              onClick={() => {
                setEeSync(false);
                setEeTarget({ x: 0.41, y: -0.06, z: 0.21 });
              }}
            >
              Rest
            </button>
          </div>
          {!selfActiveArm && connected && (
            <p className="ee-ctrl__gate-warn">Enable <strong>IPC arm commands</strong> above first.</p>
          )}
        </div>{/* end ee-ctrl */}

        <div className="side-section joint-ctrl">
        <div className="joint-ctrl__head">
          <h2>Joint controller</h2>
          <div className="joint-ctrl__ipc-toggle">
            <span className="joint-ctrl__ipc-label">IPC arm commands</span>
            <div className="segmented" role="group" aria-label="Enable IPC arm commands">
              <button
                type="button"
                className={`arm-ipc__seg--off ${!selfActiveArm ? "is-selected" : ""}`}
                disabled={!connected}
                aria-pressed={!selfActiveArm}
                onClick={() => setSelfActiveArm(false)}
              >
                Off
              </button>
              <button
                type="button"
                className={`arm-ipc__seg--on ${selfActiveArm ? "is-selected" : ""}`}
                disabled={!connected}
                aria-pressed={selfActiveArm}
                onClick={() => setSelfActiveArm(true)}
              >
                On
              </button>
            </div>
            <span
              className={`arm-ipc__pill ${!connected ? "arm-ipc__pill--muted" : selfActiveArm ? "arm-ipc__pill--ok" : "arm-ipc__pill--bad"}`}
            >
              {!connected ? "Disconnected" : selfActiveArm ? "IPC arm ON" : "IPC arm blocked"}
            </span>
          </div>
        </div>
        <p className="panel__micro panel__micro--tight">
          Send <code className="app__code">arm_joint_state</code> via telemetry IPC ({" "}
          <code className="app__code">/mars/arm/commands</code>).
        </p>
        <div className="joint-ctrl__grid">
          {JOINT_CTRL_DEFS.map((jd, i) => (
            <div key={jd.name} className="joint-ctrl__row">
              <span className="joint-ctrl__name">{jd.name}</span>
              <input
                type="range"
                min={jd.min}
                max={jd.max}
                step={0.001}
                value={jointSliders[i] ?? 0}
                disabled={!connected || !selfActiveArm}
                onChange={(e) => {
                  const v = Number(e.target.value);
                  setJointSliders((prev) => {
                    const next = [...prev];
                    next[i] = v;
                    return next;
                  });
                }}
              />
              <span className="joint-ctrl__val mono">{(jointSliders[i] ?? 0).toFixed(3)}</span>
              <span className="joint-ctrl__range">
                [{jd.min.toFixed(2)},&nbsp;{jd.max.toFixed(2)}]
              </span>
            </div>
          ))}
        </div>
        <div className="joint-ctrl__actions">
          <button
            type="button"
            disabled={!connected || !selfActiveArm}
            onClick={() => void sendJointSliders(jointSliders)}
          >
            Send
          </button>
          <button
            type="button"
            className="secondary"
            disabled={!jointLive || jointLive.position.length < 6}
            onClick={() => {
              if (!jointLive || jointLive.position.length < 6) return;
              setJointSliders(jointLive.position.slice(0, 6).map((v) => +v.toFixed(4)));
            }}
          >
            Sync from live
          </button>
        </div>

        {/* ── Arm emotion poses (compact) ── */}
        <div className="joint-ctrl__emotions joint-ctrl__emotions--poses">
          <span className="joint-ctrl__emotions-label">Poses</span>
          {emotionsYamlError && (
            <span className="emotions-ctrl__warn" style={{ flex: "1 1 100%" }}>
              Failed to load emotions: {emotionsYamlError}
            </span>
          )}
          {poseEmotions.map((e) => (
            <button
              key={e.name}
              type="button"
              className={`secondary${activeEmotion === e.name && armBusy ? " emotion-btn--active" : ""}`}
              disabled={!connected || !selfActiveArm || armBusy || !!emotionsYamlError}
              title={e.description ?? e.label}
              onClick={() => void playEmotionPose(e.name)}
            >
              {armBusy && activeEmotion === e.name ? "…" : (
                <>
                  {e.icon != null && e.icon !== "" ? (
                    <span className="emotion-btn__icon" style={{ marginRight: "0.25rem" }}>{e.icon}</span>
                  ) : null}
                  <span>{e.label}</span>
                </>
              )}
            </button>
          ))}
        </div>

        {/* ── Arm emotion animations (compact) ── */}
        <div className="joint-ctrl__emotions joint-ctrl__emotions--anims">
          <span className="joint-ctrl__emotions-label">Animations</span>
          {animationEmotions.map((e) => (
            <button
              key={e.name}
              type="button"
              className={`secondary${activeEmotion === e.name && armBusy ? " emotion-btn--active" : ""}`}
              disabled={!connected || !selfActiveArm || armBusy || !!emotionsYamlError}
              title={e.description ?? e.label}
              onClick={() => void playEmotionAnimation(e.name)}
            >
              {armBusy && activeEmotion === e.name ? "…" : (
                <>
                  {e.icon != null && e.icon !== "" ? (
                    <span className="emotion-btn__icon" style={{ marginRight: "0.25rem" }}>{e.icon}</span>
                  ) : null}
                  <span>{e.label}</span>
                </>
              )}
            </button>
          ))}
        </div>
        {armBusy && (
          <p className="emotions-ctrl__status">
            <span className="emotions-ctrl__spinner" /> Playing…
          </p>
        )}
        {!selfActiveArm && connected && (
          <p className="emotions-ctrl__warn" style={{ marginTop: "0.4rem", fontSize: "0.7rem" }}>Enable IPC arm to use emotions.</p>
        )}
        </div>{/* end joint-ctrl side-section */}

        {/* ── Neck (head tilt) controller ── */}
        <div className="side-section neck-ctrl">
          <h2 className="neck-ctrl__title">Neck Controller</h2>
          <p className="neck-ctrl__lede">
            Sends <code>neck_joint_state</code> via telemetry IPC →{" "}
            <code>/mars/head/set_position</code> (<code>std_msgs/Int32</code>, degrees).
            Negative = look&nbsp;down, positive = look&nbsp;up. Action buttons load from{" "}
            <code>config/neck-motion.yaml</code> (same tags as brain-rot <code>neck_motion</code>).
          </p>
          <div className="neck-ctrl__row">
            <span className="neck-ctrl__label">Tilt</span>
            <input
              type="range"
              className="neck-ctrl__slider"
              min={-25}
              max={30}
              step={1}
              value={neckAngleDeg}
              disabled={!connected}
              onChange={(e) => setNeckAngleDeg(Number(e.target.value))}
            />
            <span className="neck-ctrl__val mono">{neckAngleDeg}&deg;</span>
          </div>
          <div className="neck-ctrl__marks">
            <span>-25° (down)</span>
            <span>0°</span>
            <span>+30° (up)</span>
          </div>
          <div className="neck-ctrl__actions">
            <button
              type="button"
              disabled={!connected || neckBusy}
              onClick={() => void sendNeckAngle(neckAngleDeg)}
            >
              Sync
            </button>
            <button
              type="button"
              className="secondary"
              disabled={!connected || neckBusy}
              onClick={() => {
                setNeckAngleDeg(0);
                void sendNeckAngle(0);
              }}
            >
              Default (0°)
            </button>
          </div>
          <div className="neck-ctrl__actions neck-ctrl__actions--motion">
            <span className="neck-ctrl__actions-label">Actions</span>
            {neckMotionYamlError && (
              <span className="emotions-ctrl__warn" style={{ flex: "1 1 100%" }}>
                Failed to load neck motions: {neckMotionYamlError}
              </span>
            )}
            {NECK_MOTIONS.map((m) => (
              <button
                key={m.tag}
                type="button"
                className="secondary"
                disabled={!connected || neckBusy || !!neckMotionYamlError}
                title={m.description ?? m.label}
                onClick={() => void playNeckMotionByTag(m.tag)}
              >
                {neckBusy ? "…" : (
                  <>
                    {m.icon != null && m.icon !== "" ? (
                      <span className="emotion-btn__icon" style={{ marginRight: "0.25rem" }}>{m.icon}</span>
                    ) : null}
                    <span>{m.label}</span>
                  </>
                )}
              </button>
            ))}
          </div>
        </div>{/* end neck-ctrl side-section */}

        {/* arm emotions moved into joint-ctrl above */}

        <div className="side-section">
          <h3 className="side-section__title">Arm utils (skills IPC)</h3>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          Torque on/off: ROS services via the skills port (9843) → rosbridge →{" "}
          <code>/mars/arm/torque_on</code> / <code>/mars/arm/torque_off</code>{" "}
          (<code>std_srvs/Trigger</code>).{" "}
          <strong>Reboot arm</strong> sends{" "}
          <code>brain_messages/action/ExecuteSkill</code> on <code>/execute_skill</code> with{" "}
          <code>skill_type: local/arm_utils</code> and{" "}
          <code>inputs: {`{"command":"reboot_arm"}`}</code> (same as{" "}
          <code className="mono">ros2 action send_goal /execute_skill …</code>).{" "}
          <code>reboot_arm</code> clears Dynamixel hardware errors.{" "}
          <code>torque_off</code> lets you reposition the arm by hand.
        </p>
        <div className="row" style={{ alignItems: "center", flexWrap: "wrap", gap: "0.5rem" }}>
          <button
            type="button"
            disabled={skillsBusy}
            onClick={() => void runArmUtils("torque_on")}
          >
            Torque on
          </button>
          <button
            type="button"
            className="secondary"
            disabled={skillsBusy}
            onClick={() => void runArmUtils("torque_off")}
          >
            Torque off
          </button>
          <button
            type="button"
            className="danger"
            disabled={skillsBusy}
            onClick={() => void runArmUtils("reboot_arm")}
          >
            Reboot arm
          </button>
        </div>
        {armUtilsReply && (
          <pre
            className="skills-reply mono"
            style={{ marginTop: "0.75rem" }}
          >
            {armUtilsReply}
          </pre>
        )}
        {armRebooted && (
          <div style={{ marginTop: "0.75rem" }}>
            <button
              type="button"
              className="start-arm-service-btn"
              disabled={skillsBusy}
              onClick={() => void runArmUtils("torque_on")}
            >
              Start Arm Service
            </button>
            <p
              className="mono"
              style={{ fontSize: "0.7rem", color: "#8a8aaa", marginTop: "0.35rem" }}
            >
              Arm rebooted — torque is off. Click to re-enable.
            </p>
          </div>
        )}
        </div>{/* end arm utils side-section */}

        <div className="side-section">
          <h3 className="side-section__title">brain-rot control</h3>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          Separate from robot-gateway. Run <code>brain-rot</code> with{" "}
          <code>BRAIN_ROT_CONTROL_BIND</code> (default <code>/tmp/br-control.sock</code>). One JSON line in, one line
          out: <code>ping</code>, <code>get_status</code>, <code>set_paused</code> (pauses Gemini + IPC
          dispatch).
        </p>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", gap: "0.5rem" }}>
          <label>
            Control (socket path)
            <input
              type="text"
              value={brainRotAddr}
              onChange={(e) => setBrainRotAddr(e.target.value)}
              placeholder="/tmp/br-control.sock"
            />
          </label>
          <button type="button" onClick={() => void brainRotControl({ op: "ping" })}>
            Ping
          </button>
          <button type="button" onClick={() => void brainRotControl({ op: "get_status" })}>
            Status
          </button>
          <button type="button" onClick={() => void brainRotControl({ op: "set_paused", paused: true })}>
            Pause
          </button>
          <button type="button" onClick={() => void brainRotControl({ op: "set_paused", paused: false })}>
            Resume
          </button>
        </div>
        {brainRotReply && (
          <pre
            className="mono"
            style={{
              fontSize: "0.72rem",
              color: "#a8a8c8",
              margin: "0.75rem 0 0",
              whiteSpace: "pre-wrap",
              wordBreak: "break-word",
            }}
          >
            {brainRotReply}
          </pre>
        )}
        </div>{/* end brain-rot control side-section */}

        <div className="side-section">
          <h3 className="side-section__title">Brain TTS</h3>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          Publishes <code>std_msgs/String</code> to <code>/brain/tts</code> (override in{" "}
          <code>config/robot-gateway.yaml</code> → <code>topics.brain_tts</code>). Uses the same{" "}
          <code>gateway_send</code> channel as <code>cmd_vel</code>. On the robot, <code>brain_client</code>{" "}
          turns this into Cartesia TTS via the Innate proxy — it is not local audio. You need{" "}
          <code>INNATE_PROXY_URL</code> and <code>INNATE_SERVICE_KEY</code> in the environment where{" "}
          <code>brain_client</code> runs (see <code>innate-os/.env.template</code>), and{" "}
          <code>robot_ws_url</code> in the gateway must point at the rosbridge on the machine that runs{" "}
          <code>brain_client</code> (often the Jetson), not only your laptop.
        </p>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", gap: "0.5rem" }}>
          <label style={{ flex: 1, minWidth: "12rem" }}>
            Spoken text
            <input
              type="text"
              value={brainTtsText}
              onChange={(e) => setBrainTtsText(e.target.value)}
              placeholder="Hello from Conductor"
              disabled={!connected}
              onKeyDown={(e) => {
                if (e.key === "Enter") void sendBrainTts();
              }}
            />
          </label>
          <button type="button" disabled={!connected} onClick={() => void sendBrainTts()}>
            Send to /brain/tts
          </button>
        </div>

        {/* Emotion vocal quick-pick */}
        <div className="tts-vocal-strip">
          <span className="tts-vocal-strip__label">Quick lines</span>
          <div className="tts-vocal-strip__buttons">
            {EMOTIONS.map((e) => (
              <button
                key={e.name}
                type="button"
                className="tts-vocal-btn"
                title={e.name}
                disabled={!connected}
                onClick={() => {
                  const line = pickRandomVoiceLine(e.name);
                  if (!line) return;
                  setBrainTtsText(line);
                  const ipc = JSON.stringify({ op: "brain_tts", text: line });
                  void invoke("gateway_send", { line: ipc }).catch(() => {});
                }}
              >
                {e.icon ?? "•"}
              </button>
            ))}
          </div>
        </div>
        {brainTtsStatus && (
          <p className="mono" style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0.5rem 0 0" }}>
            {brainTtsStatus}
          </p>
        )}
        </div>{/* end Brain TTS side-section */}

        {/* Supervisor moved to 3D viewer overlay */}

        {/* ── Mapping & Navigation ── */}
        <details className="side-section side-section--collapsible" open>
          <summary className="side-section__toggle">
            <h3 className="side-section__title" style={{ margin: 0 }}>Mapping &amp; Navigation</h3>
          </summary>

          {/* Status row */}
          <div className="nav-panel__status-row">
            <span className="nav-panel__label">Mode</span>
            {navMode ? (
              <span className={`nav-panel__mode-badge nav-panel__mode-badge--${navMode}`}>{navMode}</span>
            ) : (
              <span className="nav-panel__mode-badge nav-panel__mode-badge--unknown">—</span>
            )}
            <span className="nav-panel__label" style={{ marginLeft: "0.75rem" }}>Map</span>
            <span className="nav-panel__map-name">{navCurrentMap ?? "—"}</span>
          </div>

          {/* Mode switch */}
          <div className="nav-panel__group">
            <span className="nav-panel__group-label">Switch mode</span>
            <div className="segmented nav-panel__mode-seg" role="group" aria-label="Switch navigation mode">
              {(["navigation", "mapping", "mapfree"] as const).map((m) => (
                <button
                  key={m}
                  type="button"
                  className={navMode === m ? "is-selected" : ""}
                  disabled={!connected || navSvcBusy}
                  onClick={() =>
                    void callNavService("/nav/change_mode", "brain_messages/srv/ChangeNavigationMode", { mode: m })
                  }
                >
                  {m}
                </button>
              ))}
            </div>
          </div>

          {/* Localize + Calibrate */}
          <div className="nav-panel__group nav-panel__actions-row">
            <button
              type="button"
              className="nav-panel__action-btn"
              disabled={!connected || navSvcBusy || navMode !== "navigation"}
              title={navMode !== "navigation"
                ? "Switch to navigation mode first — grid_localizer is only active in navigation mode"
                : "Trigger grid scan-matcher to re-localize (std_srvs/Trigger → /navigation_grid_localizer/localize)"}
              onClick={() =>
                void callNavService("/navigation_grid_localizer/localize", "std_srvs/srv/Trigger")
              }
            >
              Localize
            </button>
            <button
              type="button"
              className="nav-panel__action-btn"
              disabled={!connected || navSvcBusy}
              title="Trigger IMU + wheel encoder calibration (std_srvs/Trigger → /calibrate)"
              onClick={() =>
                void callNavService("/calibrate", "std_srvs/srv/Trigger")
              }
            >
              Calibrate
            </button>
          </div>

          {/* Save map */}
          <div className="nav-panel__group">
            <span className="nav-panel__group-label">Save current map</span>
            <div className="nav-panel__inline-row">
              <input
                type="text"
                className="nav-panel__input"
                placeholder="map name (e.g. home)"
                value={navSaveMapName}
                onChange={(e) => setNavSaveMapName(e.target.value)}
                disabled={navSvcBusy}
              />
              <button
                type="button"
                disabled={!connected || navSvcBusy || !navSaveMapName.trim()}
                onClick={() =>
                  void callNavService("/nav/save_map", "brain_messages/srv/SaveMap", {
                    map_name: navSaveMapName.trim(),
                    overwrite: false,
                  })
                }
              >
                Save
              </button>
              <button
                type="button"
                disabled={!connected || navSvcBusy || !navSaveMapName.trim()}
                title="Overwrite existing map with this name"
                onClick={() =>
                  void callNavService("/nav/save_map", "brain_messages/srv/SaveMap", {
                    map_name: navSaveMapName.trim(),
                    overwrite: true,
                  })
                }
              >
                Overwrite
              </button>
            </div>
          </div>

          {/* Change navigation map */}
          <div className="nav-panel__group">
            <span className="nav-panel__group-label">Load navigation map</span>
            <div className="nav-panel__inline-row">
              <select
                className="nav-panel__select"
                value={navChangeMapTarget}
                onChange={(e) => setNavChangeMapTarget(e.target.value)}
                disabled={navSvcBusy}
              >
                <option value="">— select map —</option>
                {navAvailableMaps.map((m) => (
                  <option key={m} value={m}>{m}</option>
                ))}
              </select>
              <button
                type="button"
                disabled={!connected || navSvcBusy || !navChangeMapTarget}
                onClick={() =>
                  void callNavService("/nav/change_navigation_map", "brain_messages/srv/ChangeMap", {
                    map_name: navChangeMapTarget,
                  })
                }
              >
                Load
              </button>
            </div>
          </div>

          {/* Delete map */}
          <div className="nav-panel__group">
            <span className="nav-panel__group-label">Delete map</span>
            <div className="nav-panel__inline-row">
              <select
                className="nav-panel__select"
                value={navDeleteMapTarget}
                onChange={(e) => setNavDeleteMapTarget(e.target.value)}
                disabled={navSvcBusy}
              >
                <option value="">— select map —</option>
                {navAvailableMaps.map((m) => (
                  <option key={m} value={m}>{m}</option>
                ))}
              </select>
              <button
                type="button"
                className="nav-panel__delete-btn"
                disabled={!connected || navSvcBusy || !navDeleteMapTarget}
                onClick={() =>
                  void callNavService("/nav/delete_map", "brain_messages/srv/DeleteMap", {
                    map_name: navDeleteMapTarget,
                  })
                }
              >
                Delete
              </button>
            </div>
          </div>

          {/* Service reply */}
          {navSvcReply && (
            <p className={`nav-panel__reply ${navSvcReply.ok ? "nav-panel__reply--ok" : "nav-panel__reply--err"}`}>
              {navSvcReply.ok ? "✓" : "✗"} {navSvcReply.message}
            </p>
          )}
          {navSvcBusy && (
            <p className="nav-panel__reply nav-panel__reply--busy">
              Calling service…{" "}
              <button type="button" className="nav-panel__cancel-btn" onClick={cancelNavService}>
                Cancel
              </button>
            </p>
          )}
        </details>{/* end Mapping & Navigation */}

        <details className="side-section side-section--collapsible">
          <summary className="side-section__toggle"><h3 className="side-section__title" style={{ margin: 0 }}>Skills (IPC)</h3></summary>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          Uses the <strong>skills</strong> TCP port (request/reply), not telemetry. Requires{" "}
          <code>brain</code> / <code>skills_action_server</code> on the robot and matching action
          name (default <code>execute_skill</code>). ROS discovery uses <code>rosapi</code> (must run
          next to rosbridge).
        </p>
        <div
          className="row"
          style={{ alignItems: "flex-end", marginBottom: "0.75rem", flexWrap: "wrap" }}
        >
          <label>
            Skills IPC (socket path)
            <input
              type="text"
              value={skillsAddr}
              onChange={(e) => setSkillsAddr(e.target.value)}
              disabled={skillsBusy}
            />
          </label>
          <button type="button" disabled={skillsBusy} onClick={() => void listAvailableSkills()}>
            List available skills
          </button>
          <label>
            Filter
            <input
              type="text"
              value={skillsFilter}
              onChange={(e) => setSkillsFilter(e.target.value)}
              placeholder="id, name, guidelines…"
              disabled={!skillsCatalog?.length}
            />
          </label>
        </div>

        <div className="skills-catalog-wrap">
          {skillsCatalog == null ? (
            <p className="mono" style={{ fontSize: "0.8rem", color: "#666", margin: "0 0 0.5rem" }}>
              Load the catalog with <strong>List available skills</strong>.
            </p>
          ) : skillsCatalog.length === 0 ? (
            <p className="mono" style={{ fontSize: "0.8rem", color: "#666", margin: "0 0 0.5rem" }}>
              Last response had no skills (empty list or unparsed payload — see raw reply below).
            </p>
          ) : filteredSkills.length === 0 ? (
            <p className="mono" style={{ fontSize: "0.8rem", color: "#666", margin: "0 0 0.5rem" }}>
              No skills match the filter ({skillsCatalog.length} total).
            </p>
          ) : (
            <table className="skills-catalog">
              <thead>
                <tr>
                  <th>Name</th>
                  <th>ID</th>
                  <th>Type</th>
                  <th>Inputs</th>
                  <th>Notes</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                {filteredSkills.map((s) => (
                  <tr key={s.id}>
                    <td title={s.name}>{s.name}</td>
                    <td className="mono" title={s.id}>
                      {s.id}
                    </td>
                    <td>
                      <span className={`skill-type skill-type--${s.type}`}>{s.type}</span>
                      {s.in_training ? (
                        <span className="skill-badge" title="Training">
                          train
                        </span>
                      ) : null}
                    </td>
                    <td className="mono skill-inputs-hint" title={s.inputs_json ?? ""}>
                      {s.inputs_json && s.inputs_json.length > 48
                        ? `${s.inputs_json.slice(0, 48)}…`
                        : (s.inputs_json ?? "—")}
                    </td>
                    <td className="skill-guidelines" title={s.guidelines ?? ""}>
                      {s.guidelines
                        ? s.guidelines.length > 120
                          ? `${s.guidelines.slice(0, 120)}…`
                          : s.guidelines
                        : "—"}
                    </td>
                    <td>
                      <button
                        type="button"
                        className="secondary"
                        disabled={skillsBusy}
                        onClick={() => applySkillToRunner(s)}
                      >
                        Use
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>

        <h3 className="skills-subh">Quick launch</h3>
        <div className="skills-palette">
          {PALETTE_GROUPS.map((group) => {
            const items = SKILLS_PALETTE.filter(group.filter);
            if (items.length === 0) return null;
            return (
              <div key={group.label} className="skills-palette-group">
                <span className="skills-palette-group__label">{group.label}</span>
                <div className="skills-palette-group__btns">
                  {items.map((s) => (
                    <button
                      key={s.id}
                      type="button"
                      className={`skills-palette-btn skill-type--${s.type}`}
                      disabled={skillsBusy}
                      title={`${s.id}\n${s.guidelines ?? ""}`}
                      onClick={() => applySkillToRunner(s)}
                    >
                      {s.name.replace(/_/g, " ")}
                      {s.in_training ? <span className="skill-badge">train</span> : null}
                    </button>
                  ))}
                </div>
              </div>
            );
          })}
        </div>

        <h3 className="skills-subh">Test draw skill</h3>
        <p className="mono" style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0 0 0.5rem" }}>
          Sends <code>start_drawing_skill</code> to the gateway which dispatches{" "}
          <code>{DRAW_SKILL_ID}</code> via <code>execute_skill</code> action.
        </p>
        <button
          type="button"
          className="danger"
          disabled={skillsBusy}
          onClick={() => void runDrawSkill()}
        >
          Run draw skill
        </button>

        <h3 className="skills-subh">ROS graph (rosapi)</h3>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", marginBottom: "0.5rem" }}>
          <button
            type="button"
            disabled={skillsBusy}
            onClick={() => rosDiscovery("list_topics")}
          >
            List topics
          </button>
          <button
            type="button"
            disabled={skillsBusy}
            onClick={() => rosDiscovery("list_services")}
          >
            List services
          </button>
          <button
            type="button"
            disabled={skillsBusy}
            onClick={() => rosDiscovery("list_nodes")}
          >
            List nodes
          </button>
        </div>
        <p className="mono" style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0 0 0.35rem" }}>
          Discovery reply
        </p>
        <pre className="skills-reply mono">{discoveryReply ? formatJsonMaybe(discoveryReply) : "—"}</pre>

        <h3 className="skills-subh">Run skill</h3>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", marginBottom: "0.5rem" }}>
          <label>
            Action name
            <input
              type="text"
              value={skillAction}
              onChange={(e) => setSkillAction(e.target.value)}
              disabled={skillsBusy}
            />
          </label>
          <label>
            Skill ID (skill_type)
            <input
              type="text"
              value={skillId}
              onChange={(e) => setSkillId(e.target.value)}
              disabled={skillsBusy}
            />
          </label>
          <button type="button" className="danger" disabled={skillsBusy} onClick={() => void runExecuteSkill()}>
            Run skill
          </button>
        </div>
        <label style={{ width: "100%" }}>
          inputs (string sent to the robot — <strong>Use</strong> fills defaults from the skill’s{" "}
          <code>inputs_json</code> schema)
          <textarea
            value={skillInputs}
            onChange={(e) => setSkillInputs(e.target.value)}
            disabled={skillsBusy}
            spellCheck={false}
          />
        </label>
        <details className="skills-raw-details" style={{ marginTop: "0.75rem" }}>
          <summary className="mono" style={{ fontSize: "0.8rem", color: "#8a8aaa", cursor: "pointer" }}>
            Raw last skills IPC reply (execute / list)
          </summary>
          <pre className="skills-reply mono" style={{ marginTop: "0.5rem" }}>
            {skillsReply ? formatJsonMaybe(skillsReply) : "—"}
          </pre>
        </details>
        </details>{/* end Skills collapsible */}

        <details className="side-section side-section--collapsible">
          <summary className="side-section__toggle"><h3 className="side-section__title" style={{ margin: 0 }}>Leader arm teleop</h3></summary>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          Streams Dynamixel positions from a USB leader arm to the robot UDP port (default 9999). On the
          robot, <code>udp_leader_receiver</code> publishes to <code>/mars/arm/commands</code> and the arm
          switches to teleop gains when commands arrive. Build the sender from the repo root:{" "}
          <code className="mono">cargo build -p teleop</code> or{" "}
          <code className="mono">cargo build -p teleop --release</code> — installs{" "}
          <code className="mono">leader-arm-sender</code> under the repo{" "}
          <code className="mono">target/debug</code> or <code className="mono">target/release</code>.
        </p>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", marginBottom: "0.75rem" }}>
          <label className="teleop-robot-ip-label">
            Robot IP (Jetson)
            <RobotIpSelect value={teleopRobotIp} onChange={setTeleopRobotIp} />
          </label>
          <label>
            UDP port
            <input
              type="number"
              min={1}
              max={65535}
              value={teleopUdpPort}
              onChange={(e) => setTeleopUdpPort(Number(e.target.value) || 9999)}
            />
          </label>
          <label>
            leader-arm-sender path (optional)
            <input
              type="text"
              value={teleopBinaryPath}
              onChange={(e) => setTeleopBinaryPath(e.target.value)}
              placeholder="default: repo target/debug or target/release/…"
              spellCheck={false}
            />
          </label>
        </div>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", marginBottom: "0.75rem" }}>
          <label>
            USB device
            <input
              type="text"
              value={teleopDevice}
              onChange={(e) => setTeleopDevice(e.target.value)}
              spellCheck={false}
            />
          </label>
          <button type="button" onClick={() => void refreshTeleopDevices()}>
            List USB serial devices
          </button>
          {teleopDevices.length > 0 && (
            <label>
              Pick
              <select
                value={teleopDevice}
                onChange={(e) => setTeleopDevice(e.target.value)}
              >
                {teleopDevices.map((d) => (
                  <option key={d} value={d}>
                    {d}
                  </option>
                ))}
              </select>
            </label>
          )}
          <label>
            Baud
            <input
              type="number"
              min={9600}
              step={1000}
              value={teleopBaud}
              onChange={(e) => setTeleopBaud(Number(e.target.value) || 1_000_000)}
            />
          </label>
          <label>
            Rate (Hz)
            <input
              type="number"
              min={1}
              max={500}
              step={1}
              value={teleopFreq}
              onChange={(e) => setTeleopFreq(Number(e.target.value) || 100)}
            />
          </label>
        </div>
        <div className="row" style={{ alignItems: "flex-end", marginBottom: "0.75rem" }}>
          <label style={{ flex: 1, minWidth: "12rem" }}>
            Servo IDs (six values, or clear for 1–6)
            <input
              type="text"
              value={teleopServoIds}
              onChange={(e) => setTeleopServoIds(e.target.value)}
              spellCheck={false}
            />
          </label>
        </div>
        <div className="row" style={{ alignItems: "center", flexWrap: "wrap", gap: "0.5rem" }}>
          <span className={`status ${teleopRunning ? "ok" : "bad"}`}>
            Leader stream: {teleopRunning ? "running" : "stopped"}
          </span>
          {!teleopRunning ? (
            <button type="button" onClick={() => void startLeaderArmTeleop()}>
              Connect USB &amp; stream to robot
            </button>
          ) : (
            <button type="button" className="secondary" onClick={() => void stopLeaderArmTeleop()}>
              Stop stream
            </button>
          )}
          <button
            type="button"
            disabled={skillsBusy}
            onClick={() => void callUdpReceiverService(true)}
          >
            Enable receiver on robot
          </button>
          <button
            type="button"
            className="secondary"
            disabled={skillsBusy}
            onClick={() => void callUdpReceiverService(false)}
          >
            Disable receiver on robot
          </button>
        </div>
        <p className="mono" style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0.5rem 0 0.25rem" }}>
          Uses the skills IPC port to call <code>/udp_leader_receiver/start</code> (SetBool). Ensure
          robot-gateway is running and the robot ROS stack is up.
        </p>
        {teleopLastError && <span className="status bad">{teleopLastError}</span>}
        <p className="mono" style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0.35rem 0 0" }}>
          Last receiver service reply
        </p>
        <pre className="skills-reply mono">{teleopReceiverReply || "—"}</pre>
        </details>{/* end Leader arm collapsible */}

        {/* ── Base Target (keypoint follower) ── */}
        <div className="side-section base-target-section">
          <h3 className="side-section__title">Base Target</h3>
          <p className="side-section__hint">
            Drag the <span style={{ color: "#cc66ff" }}>purple disk</span> on the 3D viewer ground
            to set a 2D base goal, or enter world-frame coordinates.
            <br />
            <strong>Whole-body IK</strong> will also move the base when the EE target is out of arm reach.
          </p>

          {/* Enable button — places the disk when no target is set */}
          {!baseTarget && (
            <button
              type="button"
              className="secondary base-target__enable-btn"
              title="Place the purple goal disk in front of the robot so you can drag it"
              onClick={() => {
                const pose = robotPoseRef.current;
                if (pose) {
                  // 0.5 m in front of the robot's current heading
                  setBaseTarget({
                    worldX: pose.worldX + Math.cos(pose.yaw) * 0.5,
                    worldY: pose.worldY + Math.sin(pose.yaw) * 0.5,
                  });
                } else {
                  // No pose available — place 0.5 m in front of origin
                  setBaseTarget({ worldX: 0.5, worldY: 0 });
                }
              }}
            >
              ⬤ Enable base target
            </button>
          )}

          {/* World-frame position display */}
          <div className="base-target__coords">
            <span className="base-target__label">Target</span>
            {baseTarget
              ? <span className="base-target__val mono">
                  x: {baseTarget.worldX.toFixed(2)} m&ensp;
                  y: {baseTarget.worldY.toFixed(2)} m
                </span>
              : <span className="base-target__none">not set — drag purple disk ↓</span>
            }
          </div>

          {/* Orientation (heading toward target) */}
          {baseTarget && robotPoseRef.current && (() => {
            const dx = baseTarget.worldX - robotPoseRef.current!.worldX;
            const dy = baseTarget.worldY - robotPoseRef.current!.worldY;
            const dist = Math.sqrt(dx*dx + dy*dy);
            return (
              <div className="base-target__dist">
                dist: <span className="mono">{dist.toFixed(2)} m</span>
              </div>
            );
          })()}
          {baseTarget && !robotPoseRef.current && (
            <div className="base-target__dist" style={{ color: "#cc4444" }}>
              ⚠ No pose — connect robot + AMCL for Step / Auto drive
            </div>
          )}

          <div className="base-target__actions">
            <button
              type="button"
              disabled={!connected || !baseTarget || !robotPoseRef.current}
              onClick={() => void sendBaseTargetCmdVel()}
              title={!robotPoseRef.current ? "Needs robot pose (AMCL)" : "Send a single proportional cmd_vel toward the base target"}
            >
              Step →
            </button>
            <button
              type="button"
              className={isAutoDriving ? "secondary base-target__auto--on" : "secondary"}
              disabled={!connected || !baseTarget || !robotPoseRef.current}
              onClick={toggleAutoDrive}
              title={!robotPoseRef.current ? "Needs robot pose (AMCL)" : "Start/stop auto-driving to the base target at 5 Hz"}
            >
              {isAutoDriving ? "⏹ Stop auto" : "▶ Auto drive"}
            </button>
            <button
              type="button"
              className="secondary"
              onClick={() => {
                if (autoDriveRef.current) {
                  clearInterval(autoDriveRef.current);
                  autoDriveRef.current = null;
                  setIsAutoDriving(false);
                }
                setBaseTarget(null);
              }}
            >
              Clear
            </button>
          </div>
        </div>

        {/* ── Base teleop ── */}
        <div className="side-section">
          <h3 className="side-section__title">Base teleop</h3>
          <div className="teleop">
            <p className="side-section__hint">
              linear.x <strong>m/s</strong> · angular.z <strong>rad/s</strong>
            </p>
            <div className="slider-row">
              <label>
                Linear
                <input type="range" min={0} max={0.35} step={0.005} value={linear} onChange={(e) => setLinear(Number(e.target.value))} />
              </label>
              <span className="mono">{linear.toFixed(3)}</span>
            </div>
            <div className="slider-row">
              <label>
                Angular
                <input type="range" min={0} max={1.2} step={0.02} value={angular} onChange={(e) => setAngular(Number(e.target.value))} />
              </label>
              <span className="mono">{angular.toFixed(3)}</span>
            </div>
            <div className="pad">
              <span className="spacer" />
              <button type="button" onMouseDown={() => void sendCmdVel(linear, 0)} onMouseUp={() => void sendCmdVel(0, 0)} onMouseLeave={() => void sendCmdVel(0, 0)}>↑</button>
              <span className="spacer" />
              <button type="button" onMouseDown={() => void sendCmdVel(0, angular)} onMouseUp={() => void sendCmdVel(0, 0)} onMouseLeave={() => void sendCmdVel(0, 0)}>↺</button>
              <button type="button" onMouseDown={() => void sendCmdVel(0, 0)} onMouseUp={() => void sendCmdVel(0, 0)}>■</button>
              <button type="button" onMouseDown={() => void sendCmdVel(0, -angular)} onMouseUp={() => void sendCmdVel(0, 0)} onMouseLeave={() => void sendCmdVel(0, 0)}>↻</button>
              <span className="spacer" />
              <button type="button" onMouseDown={() => void sendCmdVel(-linear, 0)} onMouseUp={() => void sendCmdVel(0, 0)} onMouseLeave={() => void sendCmdVel(0, 0)}>↓</button>
              <span className="spacer" />
            </div>
          </div>
        </div>

        {/* ── Joint history ── */}
        <div className="side-section joint-history">
          <div className="joint-history__head">
            <div className="joint-history__intro">
              <h2 className="joint-history__title">Joint history</h2>
              <p className="joint-history__lede">
                Last 400 samples · velocity/effort may be flat.
                {!plottingEnabled && <span className="joint-history__hint"> Table still updates.</span>}
              </p>
            </div>
            <div className="joint-history__toolbar">
              <span className="joint-history__toolbar-label" id="joint-plot-label">Charts</span>
              <div className="segmented" role="group" aria-labelledby="joint-plot-label">
                <button
                  type="button"
                  className={`arm-ipc__seg--off ${!plottingEnabled ? "is-selected" : ""}`}
                  aria-pressed={!plottingEnabled}
                  onClick={() => { setPlottingEnabled((prev) => { if (prev) setJointHistory([]); return false; }); }}
                >Off</button>
                <button
                  type="button"
                  className={`arm-ipc__seg--on ${plottingEnabled ? "is-selected" : ""}`}
                  aria-pressed={plottingEnabled}
                  onClick={() => setPlottingEnabled(true)}
                >On</button>
              </div>
            </div>
          </div>
          {plottingEnabled ? (
            <JointCharts names={jointLive?.names ?? []} samples={jointHistory} />
          ) : (
            <p className="joint-history__empty">Plotting off — turn <strong>Charts</strong> on to record.</p>
          )}
        </div>

      </aside>{/* end col-right */}

      </div>{/* end app-body */}
    </div>
  );
}

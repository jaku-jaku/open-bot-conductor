import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { JointCharts, type JointSample } from "./JointCharts";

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

export default function App() {
  const [addr, setAddr] = useState("127.0.0.1:9842");
  const [connected, setConnected] = useState(false);
  const [lastError, setLastError] = useState<string | null>(null);
  const [jointLive, setJointLive] = useState<{
    names: string[];
    position: number[];
    velocity: number[];
    effort: number[];
  } | null>(null);
  const [jointHistory, setJointHistory] = useState<JointSample[]>([]);
  /** When false, joint charts are hidden and history is not accumulated (saves CPU). */
  const [plottingEnabled, setPlottingEnabled] = useState(true);
  const plottingEnabledRef = useRef(true);
  /** topic → image src (data: or blob:) */
  const [cameraFeeds, setCameraFeeds] = useState<Record<string, string>>({});
  /** topic → measured update rate (Hz), rolling window */
  const [cameraHz, setCameraHz] = useState<Record<string, number>>({});
  const mapCanvasRef = useRef<HTMLCanvasElement>(null);
  const cameraBlobUrlsRef = useRef<Record<string, string>>({});
  const cameraFrameTimesRef = useRef<Record<string, number[]>>({});
  /** cmd_vel: linear x (m/s), angular z (rad/s) — Twist uses SI units */
  const [linear, setLinear] = useState(0.08);
  const [angular, setAngular] = useState(0.35);
  const [rawLine, setRawLine] = useState("");
  const [skillsAddr, setSkillsAddr] = useState("127.0.0.1:9843");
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
  const [teleopRobotIp, setTeleopRobotIp] = useState("192.168.50.2");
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
  const [mapStatus, setMapStatus] = useState<string>(
    "Waiting for /map (nav stack must publish OccupancyGrid)…",
  );
  /** Text published as std_msgs/String to `/brain/tts` (innate-os brain_client TTS). */
  const [brainTtsText, setBrainTtsText] = useState("");
  const [brainTtsStatus, setBrainTtsStatus] = useState<string | null>(null);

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
  /** Optional high-rate echo of measured joints (disable when brain-rot commands arm targets). */
  const [streamArmHold, setStreamArmHold] = useState(false);
  const jointLiveRef = useRef(jointLive);
  /** `brain-rot` control req-rep TCP (default <code className="mono">127.0.0.1:9844</code>). */
  const [brainRotAddr, setBrainRotAddr] = useState("127.0.0.1:9844");
  const [brainRotReply, setBrainRotReply] = useState<string | null>(null);

  const revokeTopicBlob = useCallback((topic: string) => {
    const u = cameraBlobUrlsRef.current[topic];
    if (u?.startsWith("blob:")) {
      URL.revokeObjectURL(u);
    }
    delete cameraBlobUrlsRef.current[topic];
  }, []);

  const clearAllCameras = useCallback(() => {
    for (const t of Object.keys(cameraBlobUrlsRef.current)) {
      revokeTopicBlob(t);
    }
    cameraFrameTimesRef.current = {};
    setCameraFeeds({});
    setCameraHz({});
  }, [revokeTopicBlob]);

  useEffect(() => {
    plottingEnabledRef.current = plottingEnabled;
  }, [plottingEnabled]);

  useEffect(() => {
    jointLiveRef.current = jointLive;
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

  const sendSelfActiveArm = useCallback(async (enabled: boolean) => {
    const line = JSON.stringify({ op: "self_active_arm", enabled });
    try {
      await invoke("gateway_send", { line });
    } catch (e) {
      setLastError(String(e));
    }
  }, []);

  useEffect(() => {
    if (!connected) return;
    void sendSelfActiveArm(selfActiveArm);
  }, [connected, selfActiveArm, sendSelfActiveArm]);

  useEffect(() => {
    if (!connected || !selfActiveArm || !streamArmHold) return;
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
  }, [connected, selfActiveArm, streamArmHold]);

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

  useEffect(() => {
    let unlistenTelemetry: (() => void) | undefined;
    let unlistenDisc: (() => void) | undefined;

    const setup = async () => {
      unlistenTelemetry = await listen<string>("telemetry", (ev) => {
        const payload = ev.payload;
        setRawLine(payload.slice(0, 800));
        try {
          const parsed = JSON.parse(payload) as TelemetryLine;
          if (parsed.channel === "joints" && parsed.msg && typeof parsed.msg === "object") {
            const m = parsed.msg as Record<string, unknown>;
            const names = (m.name as string[]) ?? [];
            const pos = (m.position as number[]) ?? [];
            const vel = (m.velocity as number[]) ?? [];
            const eff = (m.effort as number[]) ?? [];
            setJointLive({
              names,
              position: pos,
              velocity: vel,
              effort: eff,
            });
            if (plottingEnabledRef.current) {
              setJointHistory((h) => {
                const sample: JointSample = {
                  t: Date.now(),
                  pos: [...pos],
                  vel: [...vel],
                  eff: [...eff],
                };
                const next = [...h, sample];
                return next.length > 400 ? next.slice(-400) : next;
              });
            }
          }
          if (parsed.channel === "map" && parsed.msg && typeof parsed.msg === "object") {
            const canvas = mapCanvasRef.current;
            if (canvas) {
              const err = drawOccupancyGrid(
                canvas,
                parsed.msg as Record<string, unknown>,
              );
              const info = (parsed.msg as Record<string, unknown>).info as
                | Record<string, unknown>
                | undefined;
              const w = info ? Number(info.width) : 0;
              const h = info ? Number(info.height) : 0;
              if (err) {
                setMapStatus(`${parsed.topic}: ${err}`);
              } else {
                setMapStatus(`${parsed.topic}: ${w}×${h} cells`);
              }
            }
          }
          if (parsed.channel === "image" && parsed.msg && typeof parsed.msg === "object") {
            const topic = parsed.topic;
            const m = parsed.msg as Record<string, unknown>;
            const fmt = String(m.format ?? "jpeg").replace("jpeg", "jpeg");
            const data = m.data;
            revokeTopicBlob(topic);
            const src = bytesToImageSrc(data, fmt);
            if (src?.startsWith("blob:")) {
              cameraBlobUrlsRef.current[topic] = src;
            }
            setCameraFeeds((prev) => ({ ...prev, [topic]: src ?? "" }));

            const now = performance.now();
            const arr = cameraFrameTimesRef.current[topic] ?? [];
            arr.push(now);
            if (arr.length > 80) arr.shift();
            cameraFrameTimesRef.current[topic] = arr;
            if (arr.length >= 2) {
              const dtSec = (arr[arr.length - 1]! - arr[0]!) / 1000;
              if (dtSec > 0) {
                const hz = (arr.length - 1) / dtSec;
                setCameraHz((h) => ({ ...h, [topic]: hz }));
              }
            }
          }
        } catch {
          /* ignore parse errors for partial lines */
        }
      });
      unlistenDisc = await listen("gateway-disconnected", () => {
        setConnected(false);
        setJointLive(null);
        setJointHistory([]);
        clearAllCameras();
      });
    };
    void setup();
    return () => {
      unlistenTelemetry?.();
      unlistenDisc?.();
    };
  }, [clearAllCameras, revokeTopicBlob]);

  useEffect(() => {
    return () => {
      for (const t of Object.keys(cameraBlobUrlsRef.current)) {
        const u = cameraBlobUrlsRef.current[t];
        if (u?.startsWith("blob:")) URL.revokeObjectURL(u);
      }
    };
  }, []);

  const connect = async () => {
    setLastError(null);
    try {
      await invoke("gateway_connect", { addr });
      setConnected(true);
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
  };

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

  return (
    <div className="app">
      <h1>Conductor</h1>
      <p style={{ fontSize: "0.85rem", color: "#888", marginTop: "-0.5rem" }}>
        Run{" "}
        <code className="mono" style={{ color: "#a5b4fc" }}>
          robot-gateway
        </code>{" "}
        first, then connect to its IPC address (default{" "}
        <code className="mono">127.0.0.1:9842</code>).
      </p>

      <div className="row">
        <label>
          Gateway IPC (host:port)
          <input
            type="text"
            value={addr}
            onChange={(e) => setAddr(e.target.value)}
            disabled={connected}
          />
        </label>
        {!connected ? (
          <button type="button" onClick={() => void connect()}>
            Connect
          </button>
        ) : (
          <button type="button" className="secondary" onClick={() => void disconnect()}>
            Disconnect
          </button>
        )}
        <span className={`status ${connected ? "ok" : "bad"}`}>
          {connected ? "Connected" : "Disconnected"}
        </span>
        {lastError && <span className="status bad">{lastError}</span>}
      </div>

      <div className="panel panel-wide" style={{ marginBottom: "1rem" }}>
        <h2>Self active arm (telemetry IPC)</h2>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          When <strong>off</strong>, <code>robot-gateway</code> ignores <code>arm_joint_state</code> lines from
          IPC (e.g. <code>brain-rot</code>). Turn <strong>on</strong> to allow autonomous / streamed arm
          commands. Optional <strong>joint hold stream</strong> re-publishes measured joints at ~20&nbsp;Hz —
          turn it off if <code>brain-rot</code> is sending targets so streams do not fight.
        </p>
        <div className="row" style={{ alignItems: "center", flexWrap: "wrap", gap: "0.75rem" }}>
          <label style={{ display: "flex", alignItems: "center", gap: "0.35rem", cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={selfActiveArm}
              disabled={!connected}
              onChange={(e) => setSelfActiveArm(e.target.checked)}
            />
            Enable self active arm (apply IPC <code>arm_joint_state</code>)
          </label>
          <span className={`status ${selfActiveArm ? "ok" : "bad"}`}>
            {selfActiveArm ? "IPC arm ON" : "IPC arm blocked"}
          </span>
        </div>
        <div className="row" style={{ alignItems: "center", marginTop: "0.5rem", flexWrap: "wrap", gap: "0.75rem" }}>
          <label style={{ display: "flex", alignItems: "center", gap: "0.35rem", cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={streamArmHold}
              disabled={!connected || !selfActiveArm}
              onChange={(e) => setStreamArmHold(e.target.checked)}
            />
            Stream joint hold (~20&nbsp;Hz, measured → gateway)
          </label>
        </div>
      </div>

      <div className="panel panel-wide" style={{ marginBottom: "1rem" }}>
        <h2>brain-rot control (req-rep TCP)</h2>
        <p
          className="mono"
          style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
        >
          Separate from robot-gateway. Run <code>brain-rot</code> with{" "}
          <code>BRAIN_ROT_CONTROL_BIND</code> (default <code>127.0.0.1:9844</code>). One JSON line in, one line
          out: <code>ping</code>, <code>get_status</code>, <code>set_paused</code> (pauses Gemini + IPC
          dispatch).
        </p>
        <div className="row" style={{ alignItems: "flex-end", flexWrap: "wrap", gap: "0.5rem" }}>
          <label>
            Control (host:port)
            <input
              type="text"
              value={brainRotAddr}
              onChange={(e) => setBrainRotAddr(e.target.value)}
              placeholder="127.0.0.1:9844"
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
      </div>

      <div className="panel panel-wide" style={{ marginBottom: "1rem" }}>
        <h2>Brain TTS (telemetry IPC)</h2>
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
        {brainTtsStatus && (
          <p className="mono" style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0.5rem 0 0" }}>
            {brainTtsStatus}
          </p>
        )}
      </div>

      <div className="panel panel-wide" style={{ marginBottom: "1rem" }}>
        <h2>Skills (robot-gateway IPC)</h2>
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
            Skills IPC (host:port)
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
      </div>

      <div className="panel panel-wide teleop-leader" style={{ marginBottom: "1rem" }}>
        <h2>Leader arm teleop (@teleop)</h2>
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
          <label>
            Robot IP (Jetson)
            <input
              type="text"
              value={teleopRobotIp}
              onChange={(e) => setTeleopRobotIp(e.target.value)}
              placeholder="192.168.x.x"
            />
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
      </div>

      <div className="grid">
        <div className="panel panel-cameras">
          <h2>Cameras</h2>
          <p
            className="mono"
            style={{ fontSize: "0.72rem", color: "#8a8aaa", margin: "0 0 0.5rem" }}
          >
            One card per topic from <code>robot-gateway</code> (default: main + arm compressed).
            Hz = rolling rate from frame arrivals.
          </p>
          <div className="camera-grid">
            {Object.keys(cameraFeeds).length === 0 ? (
              <div className="camera camera--empty">
                <span className="placeholder">No frames yet</span>
              </div>
            ) : (
              Object.entries(cameraFeeds).map(([topic, src]) => (
                <div key={topic} className="camera-card">
                  <div className="camera-card__meta mono">
                    <span className="camera-card__topic" title={topic}>
                      {topic}
                    </span>
                    <span className="camera-card__hz">
                      {cameraHz[topic] != null && cameraHz[topic]! > 0
                        ? ` ~${cameraHz[topic]!.toFixed(1)} Hz`
                        : " … Hz"}
                    </span>
                  </div>
                  <div className="camera">
                    {src ? (
                      <img src={src} alt={topic} />
                    ) : (
                      <span className="placeholder">decode error</span>
                    )}
                  </div>
                </div>
              ))
            )}
          </div>
        </div>

        <div className="panel">
          <h2>Map</h2>
          <p
            className="mono"
            style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.5rem" }}
          >
            {mapStatus}
          </p>
          <div className="map-wrap">
            <canvas ref={mapCanvasRef} />
          </div>
        </div>

        <div className="panel">
          <h2>Arm joints</h2>
          {jointLive && jointLive.position.length > 0 ? (
            <table className="joints">
              <thead>
                <tr>
                  <th>Joint</th>
                  <th>Position (rad)</th>
                  <th>Velocity</th>
                  <th>Effort</th>
                </tr>
              </thead>
              <tbody>
                {jointLive.position.map((p, i) => (
                  <tr key={i}>
                    <td>{jointLive.names[i] ?? `j${i}`}</td>
                    <td>{p.toFixed(4)}</td>
                    <td>
                      {jointLive.velocity[i] !== undefined
                        ? jointLive.velocity[i]!.toFixed(4)
                        : "—"}
                    </td>
                    <td>
                      {jointLive.effort[i] !== undefined
                        ? jointLive.effort[i]!.toFixed(4)
                        : "—"}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            <span className="placeholder" style={{ color: "#666" }}>
              No joint data
            </span>
          )}
          <details className="onboard">
            <summary>Other data on the robot (innate-os / Maurice)</summary>
            <ul>
              <li>
                <strong>Base:</strong> <code>/odom</code>, <code>/cmd_vel</code>, battery via
                bringup
              </li>
              <li>
                <strong>Arm:</strong> <code>/mars/arm/state</code>,{" "}
                <code>/mars/arm/commands2</code>, <code>/joint_states</code>, MoveIt services
              </li>
              <li>
                <strong>Cameras:</strong>{" "}
                <code>/mars/main_camera/left/image_raw/compressed</code>, arm camera
              </li>
              <li>
                <strong>Nav:</strong> <code>/map</code>, <code>/amcl_pose</code>, costmaps,
                <code>/nav/current_mode</code>
              </li>
              <li>
                <strong>Brain / cloud:</strong> separate WebSocket to agent (not this bridge); TTS
                via <code>/brain/tts</code> from this UI when gateway advertises that topic
              </li>
            </ul>
            <p style={{ margin: "0.5rem 0 0", color: "#666" }}>
              Gateway subscribes to a small set; add more in{" "}
              <code className="mono">robot-gateway</code> + ROS topics as needed.
            </p>
          </details>
        </div>

        <div className="panel teleop">
          <h2>Base teleop</h2>
          <p
            style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.5rem" }}
          >
            <code>geometry_msgs/Twist</code>: linear.x in <strong>m/s</strong>, angular.z in{" "}
            <strong>rad/s</strong>. Sliders set the max while you hold a direction.
          </p>
          <div className="slider-row">
            <label>
              Max linear (m/s)
              <input
                type="range"
                min={0}
                max={0.35}
                step={0.005}
                value={linear}
                onChange={(e) => setLinear(Number(e.target.value))}
              />
            </label>
            <span className="mono">{linear.toFixed(3)}</span>
          </div>
          <div className="slider-row">
            <label>
              Max angular (rad/s)
              <input
                type="range"
                min={0}
                max={1.2}
                step={0.02}
                value={angular}
                onChange={(e) => setAngular(Number(e.target.value))}
              />
            </label>
            <span className="mono">{angular.toFixed(3)}</span>
          </div>
          <div className="pad">
            <span className="spacer" />
            <button
              type="button"
              onMouseDown={() => void sendCmdVel(linear, 0)}
              onMouseUp={() => void sendCmdVel(0, 0)}
              onMouseLeave={() => void sendCmdVel(0, 0)}
            >
              ↑
            </button>
            <span className="spacer" />
            <button
              type="button"
              onMouseDown={() => void sendCmdVel(0, angular)}
              onMouseUp={() => void sendCmdVel(0, 0)}
              onMouseLeave={() => void sendCmdVel(0, 0)}
            >
              ↺
            </button>
            <button
              type="button"
              onMouseDown={() => void sendCmdVel(0, 0)}
              onMouseUp={() => void sendCmdVel(0, 0)}
            >
              ■
            </button>
            <button
              type="button"
              onMouseDown={() => void sendCmdVel(0, -angular)}
              onMouseUp={() => void sendCmdVel(0, 0)}
              onMouseLeave={() => void sendCmdVel(0, 0)}
            >
              ↻
            </button>
            <span className="spacer" />
            <button
              type="button"
              onMouseDown={() => void sendCmdVel(-linear, 0)}
              onMouseUp={() => void sendCmdVel(0, 0)}
              onMouseLeave={() => void sendCmdVel(0, 0)}
            >
              ↓
            </button>
            <span className="spacer" />
          </div>
        </div>

        <div className="panel panel-wide">
          <div
            className="row"
            style={{
              alignItems: "center",
              justifyContent: "space-between",
              marginBottom: "0.35rem",
            }}
          >
            <h2 style={{ margin: 0 }}>Joint history</h2>
            <button
              type="button"
              className={plottingEnabled ? "secondary" : undefined}
              onClick={() => {
                setPlottingEnabled((on) => {
                  if (on) setJointHistory([]);
                  return !on;
                });
              }}
            >
              {plottingEnabled ? "Disable plotting" : "Enable plotting"}
            </button>
          </div>
          <p
            className="mono"
            style={{ fontSize: "0.75rem", color: "#8a8aaa", margin: "0 0 0.75rem" }}
          >
            Last 400 samples from <code>/mars/arm/state</code> (or your{" "}
            <code>ROBOT_TOPIC_JOINTS</code> topic). Velocity/effort are flat if the driver
            publishes zeros or empty arrays.
            {!plottingEnabled && (
              <>
                {" "}
                <span style={{ color: "#a87878" }}>Plotting is off — live joint table above still updates.</span>
              </>
            )}
          </p>
          {plottingEnabled ? (
            <JointCharts names={jointLive?.names ?? []} samples={jointHistory} />
          ) : (
            <p className="mono" style={{ margin: 0, color: "#666", fontSize: "0.85rem" }}>
              Charts hidden; enable plotting to record and display history again.
            </p>
          )}
        </div>
      </div>

      <div className="panel" style={{ marginTop: "1rem" }}>
        <h2>Last telemetry (truncated)</h2>
        <div className="mono">{rawLine || "—"}</div>
      </div>
    </div>
  );
}

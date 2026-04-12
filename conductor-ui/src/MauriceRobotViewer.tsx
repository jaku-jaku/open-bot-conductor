import { useEffect, useRef } from "react";
import * as THREE from "three";
import { OrbitControls } from "three/addons/controls/OrbitControls.js";
import URDFLoader from "urdf-loader";

/** Matches `jointLive` / `jointLiveRef` in App (telemetry channel `joints`). */
export type JointLiveRefState = {
  names: string[];
  position: number[];
  velocity: number[];
  effort: number[];
} | null;

export type EeTarget = {
  x: number;
  y: number;
  z: number;
};

export type NavWaypoint = { x: number; y: number; speed?: number };

type RobotRoot = THREE.Object3D & {
  setJointValue: (name: string, angle: number) => boolean;
  setJointValues: (values: Record<string, number>) => boolean;
};

/** `/mars/arm/state` uses these six names; `/joint_states` can add `joint_head` (see maurice_arm). */
const DEFAULT_ARM_JOINTS = [
  "joint1",
  "joint2",
  "joint3",
  "joint4",
  "joint5",
  "joint6",
] as const;

// ── Workspace envelope (URDF / ROS frame, metres) ──────────────────────────
const WS_X: [number, number] = [0.08, 0.45];
const WS_Y: [number, number] = [-0.30, 0.20];
const WS_Z: [number, number] = [-0.05, 0.40];

// robot.rotation.x = -Math.PI/2 means URDF (x,y,z) → Three.js (x, z, -y)
function urdfToThree(ux: number, uy: number, uz: number): THREE.Vector3 {
  return new THREE.Vector3(ux, uz, -uy);
}
function threeToUrdf(tx: number, ty: number, tz: number): [number, number, number] {
  return [tx, -tz, ty];
}
function clampWorkspace(x: number, y: number, z: number): [number, number, number] {
  return [
    Math.max(WS_X[0], Math.min(WS_X[1], x)),
    Math.max(WS_Y[0], Math.min(WS_Y[1], y)),
    Math.max(WS_Z[0], Math.min(WS_Z[1], z)),
  ];
}

const URDF_URL = "/maurice/maurice.urdf";

/** URDF uses dark materials; override for visibility on the dark panel. */
const ROBOT_SURFACE_COLOR = 0xffffff;

function applyLightMaterialsForDarkBackground(root: THREE.Object3D) {
  const c = new THREE.Color(ROBOT_SURFACE_COLOR);
  root.traverse((obj) => {
    if (!(obj instanceof THREE.Mesh)) return;
    const list = Array.isArray(obj.material) ? obj.material : [obj.material];
    for (const mat of list) {
      if (!mat) continue;
      if ("color" in mat && (mat as THREE.MeshStandardMaterial).color) {
        (mat as THREE.MeshStandardMaterial).color.copy(c);
      }
      if ("emissive" in mat && (mat as THREE.MeshPhongMaterial).emissive) {
        (mat as THREE.MeshPhongMaterial).emissive.setHex(0x000000);
      }
    }
  });
}

/**
 * Map `sensor_msgs/JointState` fields to URDF joint names.
 */
function jointValuesFromFeedback(j: NonNullable<JointLiveRefState>): Record<string, number> | null {
  const pos = j.position;
  if (pos.length === 0) return null;

  const out: Record<string, number> = {};
  const names = j.names;

  if (names.length > 0) {
    const n = Math.min(names.length, pos.length);
    for (let i = 0; i < n; i++) {
      const name = names[i]?.trim();
      const p = pos[i];
      if (name && p !== undefined && Number.isFinite(p)) {
        out[name] = p;
      }
    }
  } else {
    for (let i = 0; i < Math.min(pos.length, DEFAULT_ARM_JOINTS.length); i++) {
      const p = pos[i];
      if (p !== undefined && Number.isFinite(p)) {
        out[DEFAULT_ARM_JOINTS[i]!] = p;
      }
    }
    if (pos.length >= 7) {
      const h = pos[6];
      if (h !== undefined && Number.isFinite(h)) {
        out.joint_head = h;
      }
    }
  }

  if (out.joint6 === undefined && out.joint6M !== undefined) {
    out.joint6 = -out.joint6M;
  }
  delete out.joint6M;

  return Object.keys(out).length > 0 ? out : null;
}

/** Raw nav_msgs/OccupancyGrid msg shape we care about. */
export type OccupancyGridMsg = Record<string, unknown>;

/** Robot pose in the ROS map frame (metres + radians). */
export type RobotPoseInMap = { worldX: number; worldY: number; yaw: number };

/**
 * Decode nav_msgs/OccupancyGrid `data`: JSON number[], or rosbridge base64-encoded int8 cells.
 * Returns Int8Array or null on failure.
 */
function decodeOccupancyDataLocal(raw: unknown, expected: number): Int8Array | null {
  if (raw == null) return null;
  if (Array.isArray(raw)) {
    const arr = raw.map((x) => Number(x));
    return arr.length === 0 ? null : Int8Array.from(arr);
  }
  if (typeof raw === "string") {
    try {
      const bin = atob(raw);
      const u8 = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
      const int8 = new Int8Array(u8.buffer, u8.byteOffset, u8.byteLength);
      return int8.length >= expected ? int8.subarray(0, expected) : int8;
    } catch { return null; }
  }
  return null;
}

// How many metres to show around the robot in the obstacle overlay.
const MAP_VIEW_RADIUS = 3.5; // metres
// Texture resolution (power of two).
const MAP_TEX_SIZE = 256;

type Props = {
  jointLiveRef: React.MutableRefObject<JointLiveRefState>;
  eeTarget?: EeTarget | null;
  onEEDrag?: (x: number, y: number, z: number) => void;
  /** Live OccupancyGrid message ref — updated externally, read in the render loop. */
  mapMsgRef?: React.MutableRefObject<OccupancyGridMsg | null>;
  /** AMCL pose ref — updated externally, read in the render loop. */
  robotPoseRef?: React.MutableRefObject<RobotPoseInMap | null>;
  /** Base goal in robot body frame (URDF convention: fwd=+x, left=+y). */
  baseTarget?: { fwd: number; left: number } | null;
  /** Called on drag-end; gives new base goal in robot body frame (fwd, left). */
  onBaseDrag?: (fwd: number, left: number) => void;
  /** Planned trajectory in world frame — rendered as a speed-colored path. */
  navPathRef?: React.MutableRefObject<NavWaypoint[] | null>;
};

export function MauriceRobotViewer({ jointLiveRef, eeTarget, onEEDrag, mapMsgRef, robotPoseRef, baseTarget, onBaseDrag, navPathRef }: Props) {
  const containerRef = useRef<HTMLDivElement>(null);
  // Refs so the Three.js loop can read latest values without re-mounting
  const eeTargetRef = useRef<EeTarget | null>(eeTarget ?? null);
  const onEEDragRef = useRef<((x: number, y: number, z: number) => void) | undefined>(onEEDrag);
  const baseTargetRef = useRef<{ fwd: number; left: number } | null>(baseTarget ?? null);
  const onBaseDragRef = useRef<((fwd: number, left: number) => void) | undefined>(onBaseDrag);

  useEffect(() => { eeTargetRef.current = eeTarget ?? null; }, [eeTarget]);
  useEffect(() => { onEEDragRef.current = onEEDrag; }, [onEEDrag]);
  useEffect(() => { baseTargetRef.current = baseTarget ?? null; }, [baseTarget]);
  useEffect(() => { onBaseDragRef.current = onBaseDrag; }, [onBaseDrag]);

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;

    // ── Scene ─────────────────────────────────────────────────────────────
    const scene = new THREE.Scene();
    scene.background = new THREE.Color(0x141418);

    const camera = new THREE.PerspectiveCamera(45, 1, 0.01, 50);
    camera.position.set(0.85, 0.45, 0.95);

    const renderer = new THREE.WebGLRenderer({ antialias: true, alpha: true });
    const dpr = typeof window !== "undefined" ? Math.min(window.devicePixelRatio, 2) : 1;
    renderer.setPixelRatio(dpr);
    renderer.shadowMap.enabled = true;
    renderer.shadowMap.type = THREE.PCFSoftShadowMap;
    renderer.setSize(container.clientWidth, container.clientHeight);
    container.appendChild(renderer.domElement);

    const controls = new OrbitControls(camera, renderer.domElement);
    controls.enableDamping = true;
    controls.target.set(0, 0.12, 0);

    // ── Lights ────────────────────────────────────────────────────────────
    scene.add(new THREE.AmbientLight(0xffffff, 0.6));
    const dir = new THREE.DirectionalLight(0xffffff, 1.1);
    dir.position.set(2.5, 4, 2.5);
    dir.castShadow = true;
    dir.shadow.camera.near = 0.1;
    dir.shadow.camera.far = 20;
    dir.shadow.camera.left = -2;
    dir.shadow.camera.right = 2;
    dir.shadow.camera.top = 2;
    dir.shadow.camera.bottom = -2;
    dir.shadow.mapSize.set(1024, 1024);
    scene.add(dir);
    const fill = new THREE.DirectionalLight(0x8899ff, 0.25);
    fill.position.set(-2, 1, -2);
    scene.add(fill);

    // ── Ground ────────────────────────────────────────────────────────────
    const groundGeo = new THREE.CircleGeometry(2.2, 64);
    const groundMat = new THREE.MeshStandardMaterial({ color: 0x0e0e16, roughness: 0.95, metalness: 0.05 });
    const ground = new THREE.Mesh(groundGeo, groundMat);
    ground.rotation.x = -Math.PI / 2;
    ground.position.y = -0.001;
    ground.receiveShadow = true;
    scene.add(ground);
    scene.add(new THREE.GridHelper(4, 40, 0x22223a, 0x1a1a2c));

    // Body-frame group: contains robot mesh + all overlays in robot body frame.
    // Rotated by yaw so the robot visually faces its heading on the north-up map.
    const bodyGroup = new THREE.Group();
    scene.add(bodyGroup);

    // ── Obstacle map overlay ──────────────────────────────────────────────
    // A robot-centred plane textured with a sampled slice of the OccupancyGrid.
    // Free cells → transparent, obstacles → orange/red heatmap, unknown → dim.
    const mapOffscreen = document.createElement("canvas");
    mapOffscreen.width = MAP_TEX_SIZE;
    mapOffscreen.height = MAP_TEX_SIZE;

    const mapTexture = new THREE.CanvasTexture(mapOffscreen);
    mapTexture.minFilter = THREE.LinearFilter;
    mapTexture.magFilter = THREE.NearestFilter;

    const mapPlaneMat = new THREE.MeshBasicMaterial({
      map: mapTexture,
      transparent: true,
      depthWrite: false,
      side: THREE.DoubleSide,
    });
    const mapPlane = new THREE.Mesh(
      new THREE.PlaneGeometry(1, 1),
      mapPlaneMat,
    );
    mapPlane.rotation.x = -Math.PI / 2;
    mapPlane.position.y = 0.003; // just above ground to avoid z-fighting
    mapPlane.scale.set(MAP_VIEW_RADIUS * 2, MAP_VIEW_RADIUS * 2, 1);
    mapPlane.visible = false;
    scene.add(mapPlane);

    // Refs to detect changes without adding extra React state.
    let lastMapMsg: OccupancyGridMsg | null = null;
    let lastRobotX = Number.NaN;
    let lastRobotY = Number.NaN;
    let lastRobotYaw = Number.NaN;
    let mapRebuildPending = false;

    // ── World-frame compass + heading arrow ───────────────────────────────
    // World convention: Three.js +x = ROS east, Three.js -z = ROS north.
    const R = MAP_VIEW_RADIUS * 0.88; // label radius

    /** Canvas-backed sprite for a single letter compass label. */
    function makeCompassLabel(letter: string, cssColor: string): THREE.Sprite {
      const cv = document.createElement("canvas");
      cv.width = 64; cv.height = 64;
      const cx = cv.getContext("2d")!;
      cx.font = "bold 50px sans-serif";
      cx.fillStyle = cssColor;
      cx.textAlign = "center";
      cx.textBaseline = "middle";
      cx.fillText(letter, 32, 32);
      const tex = new THREE.CanvasTexture(cv);
      const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
      const spr = new THREE.Sprite(mat);
      spr.scale.set(0.35, 0.35, 1);
      spr.renderOrder = 10; // always on top of map plane
      return spr;
    }

    // N = Three.js -z, E = +x, S = +z, W = -x  (world-aligned, never rotate)
    const compassN = makeCompassLabel("N", "#ffffff");
    compassN.position.set(0, 0.12, -R);
    scene.add(compassN);
    const compassE = makeCompassLabel("E", "#ff5555");
    compassE.position.set(R, 0.12, 0);
    scene.add(compassE);
    const compassS = makeCompassLabel("S", "#666688");
    compassS.position.set(0, 0.12, R);
    scene.add(compassS);
    const compassW = makeCompassLabel("W", "#5588ff");
    compassW.position.set(-R, 0.12, 0);
    scene.add(compassW);

    // Thin ring on the ground outlining the map view area
    const compassRingGeo = new THREE.RingGeometry(MAP_VIEW_RADIUS - 0.02, MAP_VIEW_RADIUS, 64);
    const compassRingMat = new THREE.MeshBasicMaterial({
      color: 0x333355,
      side: THREE.DoubleSide,
      transparent: true,
      opacity: 0.5,
      depthWrite: false,
    });
    const compassRing = new THREE.Mesh(compassRingGeo, compassRingMat);
    compassRing.rotation.x = -Math.PI / 2;
    compassRing.position.y = 0.004;
    scene.add(compassRing);

    // World axes indicator (small, at origin, always visible)
    const axesHelper = new THREE.AxesHelper(0.4);
    (axesHelper as THREE.AxesHelper).position.y = 0.005;
    scene.add(axesHelper);

    // Robot heading arrow — orange, flat on the ground, always faces ROS heading
    const headingArrow = new THREE.ArrowHelper(
      new THREE.Vector3(1, 0, 0), // direction updated in tick
      new THREE.Vector3(0, 0.006, 0),
      0.55,
      0xff6600,
      0.12,
      0.06,
    );
    headingArrow.visible = false;
    scene.add(headingArrow);

    // ── Workspace envelope (wireframe box) ────────────────────────────────
    // Three.js coords of the WS box: x=WS_X, y=WS_Z, z=-WS_Y
    const wsMinThree = urdfToThree(WS_X[0], WS_Y[0], WS_Z[0]);
    const wsMaxThree = urdfToThree(WS_X[1], WS_Y[1], WS_Z[1]);
    // BoxGeometry needs positive size; centre + half-extents
    const wsCx = (wsMinThree.x + wsMaxThree.x) / 2;
    const wsCy = (wsMinThree.y + wsMaxThree.y) / 2;
    const wsCz = (wsMinThree.z + wsMaxThree.z) / 2;
    const wsSx = Math.abs(wsMaxThree.x - wsMinThree.x);
    const wsSy = Math.abs(wsMaxThree.y - wsMinThree.y);
    const wsSz = Math.abs(wsMaxThree.z - wsMinThree.z);
    const wsEdges = new THREE.LineSegments(
      new THREE.EdgesGeometry(new THREE.BoxGeometry(wsSx, wsSy, wsSz)),
      new THREE.LineBasicMaterial({ color: 0x2244cc, transparent: true, opacity: 0.25 }),
    );
    wsEdges.position.set(wsCx, wsCy, wsCz);
    bodyGroup.add(wsEdges);

    // ── EE target sphere ─────────────────────────────────────────────────
    const eeGeom = new THREE.SphereGeometry(0.022, 20, 14);
    const eeMat = new THREE.MeshStandardMaterial({
      color: 0x00e87a,
      emissive: 0x003a20,
      roughness: 0.25,
      metalness: 0.1,
    });
    const eeSphere = new THREE.Mesh(eeGeom, eeMat);
    eeSphere.castShadow = false;
    bodyGroup.add(eeSphere);

    // Halo ring (child of sphere, always faces camera in tick)
    const haloGeo = new THREE.RingGeometry(0.030, 0.038, 36);
    const haloMat = new THREE.MeshBasicMaterial({
      color: 0x00ff88,
      side: THREE.DoubleSide,
      transparent: true,
      opacity: 0.45,
    });
    const haloMesh = new THREE.Mesh(haloGeo, haloMat);
    bodyGroup.add(haloMesh);

    // ── EE orientation gizmo (3 axes at sphere position) ─────────────────
    const AXIS_LEN = 0.07;
    const mkAxis = (dir: THREE.Vector3, color: number) =>
      new THREE.ArrowHelper(dir.normalize(), new THREE.Vector3(), AXIS_LEN, color, 0.015, 0.01);

    const gizmo = new THREE.Object3D();
    gizmo.add(mkAxis(new THREE.Vector3(1, 0, 0), 0xff3333)); // Three.js +X = URDF forward
    gizmo.add(mkAxis(new THREE.Vector3(0, 1, 0), 0x33ff66)); // Three.js +Y = URDF up
    gizmo.add(mkAxis(new THREE.Vector3(0, 0, -1), 0x3388ff)); // Three.js -Z = URDF left
    bodyGroup.add(gizmo);

    // Frame quaternion: robot.rotation.x = -π/2 → Q_FRAME
    const Q_FRAME = new THREE.Quaternion().setFromAxisAngle(new THREE.Vector3(1, 0, 0), -Math.PI / 2);

    // ── Base target (purple disk on ground) ──────────────────────────────
    // Shows where the mobile base should drive to (robot body frame).
    // URDF (fwd=x, left=y) → Three.js: x=fwd, z=-left, y=0 (ground level)
    const baseDiskGeo = new THREE.CylinderGeometry(0.12, 0.12, 0.012, 32);
    const baseDiskMat = new THREE.MeshStandardMaterial({
      color: 0x9922ee,
      emissive: 0x330066,
      roughness: 0.4,
      metalness: 0.1,
      transparent: true,
      opacity: 0.82,
    });
    const baseDisk = new THREE.Mesh(baseDiskGeo, baseDiskMat);
    baseDisk.position.y = 0.006; // just above ground
    baseDisk.visible = false;
    bodyGroup.add(baseDisk);

    // Arrow from origin to base target
    const baseArrow = new THREE.ArrowHelper(
      new THREE.Vector3(1, 0, 0), new THREE.Vector3(0, 0.02, 0), 0.5,
      0xaa44ff, 0.08, 0.04,
    );
    baseArrow.visible = false;
    bodyGroup.add(baseArrow);

    // Halo ring around the base target disk
    const baseHaloGeo = new THREE.RingGeometry(0.14, 0.18, 36);
    const baseHaloMat = new THREE.MeshBasicMaterial({
      color: 0xaa44ff, side: THREE.DoubleSide, transparent: true, opacity: 0.45,
    });
    const baseHaloMesh = new THREE.Mesh(baseHaloGeo, baseHaloMat);
    baseHaloMesh.rotation.x = -Math.PI / 2;
    baseHaloMesh.position.y = 0.008;
    baseHaloMesh.visible = false;
    bodyGroup.add(baseHaloMesh);

    // Downward-pointing pin arrow above the disk — signals "goal here"
    // Arrow starts 42 cm above ground (y=0.42) and points down; tip lands at y≈0.14
    const PIN_Y = 0.42;
    const basePinArrow = new THREE.ArrowHelper(
      new THREE.Vector3(0, -1, 0),
      new THREE.Vector3(0, PIN_Y, 0),
      0.28,
      0xcc66ff,
      0.10,
      0.055,
    );
    basePinArrow.visible = false;
    bodyGroup.add(basePinArrow);

    // ── Planned trajectory (nav_path from robot-gateway) ─────────────────
    // Speed-colored line + points + pure-pursuit lookahead ring.
    // Pure-pursuit default lookahead from planner.rs: 0.28 m
    const LOOKAHEAD_M = 0.28;

    const navLineMat = new THREE.LineBasicMaterial({
      vertexColors: true,
      transparent: true,
      opacity: 0.85,
      depthWrite: false,
    });
    const navLine = new THREE.Line(new THREE.BufferGeometry(), navLineMat);
    navLine.visible = false;
    navLine.renderOrder = 5;
    scene.add(navLine);

    // Glow halo behind the main line (wider, softer)
    const navGlowMat = new THREE.LineBasicMaterial({
      color: 0x00ccff,
      transparent: true,
      opacity: 0.18,
      depthWrite: false,
    });
    const navGlow = new THREE.Line(new THREE.BufferGeometry(), navGlowMat);
    navGlow.visible = false;
    navGlow.renderOrder = 4;
    scene.add(navGlow);

    const navDotsMat = new THREE.PointsMaterial({
      vertexColors: true,
      size: 0.04,
      sizeAttenuation: true,
      transparent: true,
      opacity: 0.9,
      depthWrite: false,
    });
    const navDots = new THREE.Points(new THREE.BufferGeometry(), navDotsMat);
    navDots.visible = false;
    navDots.renderOrder = 6;
    scene.add(navDots);

    // Lookahead ring — shown at robot origin when a path is active
    const lookaheadRingGeo = new THREE.RingGeometry(LOOKAHEAD_M - 0.015, LOOKAHEAD_M + 0.015, 48);
    const lookaheadRingMat = new THREE.MeshBasicMaterial({
      color: 0x00eeff,
      side: THREE.DoubleSide,
      transparent: true,
      opacity: 0.28,
      depthWrite: false,
    });
    const lookaheadRing = new THREE.Mesh(lookaheadRingGeo, lookaheadRingMat);
    lookaheadRing.rotation.x = -Math.PI / 2;
    lookaheadRing.position.y = 0.007;
    lookaheadRing.visible = false;
    scene.add(lookaheadRing);

    // Accel/decel energy blobs — a ring of sprites at each waypoint, sized by speed
    // Implemented via Points with size = f(speed); we rebuild geometry when path changes.
    let lastNavPath: NavWaypoint[] | null = null;
    let lastNavPoseX = Number.NaN;
    let lastNavPoseY = Number.NaN;
    let lastNavPoseYaw = Number.NaN;

    /** Transform world-frame waypoints to Three.js world-centred coords (north-up). */
    function waypointsToThree(
      wps: NavWaypoint[],
      poseX: number,
      poseY: number,
    ): { pts: THREE.Vector3[]; speeds: number[] } {
      const pts: THREE.Vector3[] = [];
      const speeds: number[] = [];
      for (const wp of wps) {
        const dx = wp.x - poseX;
        const dy = wp.y - poseY;
        // ROS (x=east, y=north) → Three.js (x=east, y=up, z=-north)
        pts.push(new THREE.Vector3(dx, 0.012, -dy));
        speeds.push(wp.speed ?? 0);
      }
      return { pts, speeds };
    }

    /** Speed → RGB: slow (0) = deep blue, mid = cyan, fast (1) = lime-green. */
    function speedColor(t: number): [number, number, number] {
      if (t < 0.5) {
        const s = t * 2;  // 0→1 maps blue→cyan
        return [0.05 * (1 - s), 0.5 * s + 0.1, 1.0];
      } else {
        const s = (t - 0.5) * 2; // 0→1 maps cyan→lime
        return [s * 0.2, 1.0, 1.0 - s * 0.8];
      }
    }

    function rebuildNavGeometry(pts: THREE.Vector3[], speeds: number[]) {
      const n = pts.length;
      const maxSpeed = Math.max(...speeds, 0.001);

      const positions = new Float32Array(n * 3);
      const colors = new Float32Array(n * 3);
      for (let i = 0; i < n; i++) {
        positions[i * 3]     = pts[i].x;
        positions[i * 3 + 1] = pts[i].y;
        positions[i * 3 + 2] = pts[i].z;
        const [r, g, b] = speedColor(speeds[i] / maxSpeed);
        colors[i * 3]     = r;
        colors[i * 3 + 1] = g;
        colors[i * 3 + 2] = b;
      }

      const geo = new THREE.BufferGeometry();
      geo.setAttribute("position", new THREE.BufferAttribute(positions, 3));
      geo.setAttribute("color", new THREE.BufferAttribute(colors, 3));

      navLine.geometry.dispose();
      navLine.geometry = geo;

      navGlow.geometry.dispose();
      navGlow.geometry = geo; // shared — safe for same-frame read

      navDots.geometry.dispose();
      navDots.geometry = geo;
    }

    const loader = new URDFLoader();
    loader.packages = { maurice_sim: "/maurice" };

    let robot: RobotRoot | null = null;
    let cancelled = false;

    void loader.loadAsync(URDF_URL)
      .then((r) => {
        if (cancelled) return;
        robot = r as RobotRoot;
        robot.rotation.x = -Math.PI / 2;
        applyLightMaterialsForDarkBackground(robot);
        robot.traverse((obj) => {
          if (obj instanceof THREE.Mesh) {
            obj.castShadow = true;
            obj.receiveShadow = true;
          }
        });
        bodyGroup.add(robot);
      })
      .catch((err) => console.error("MauriceRobotViewer: URDF load failed", err));

    // ── Drag state ────────────────────────────────────────────────────────
    const raycaster = new THREE.Raycaster();
    const dragPlane = new THREE.Plane();
    const dragPoint = new THREE.Vector3();
    let isDragging = false;
    let isDraggingBase = false;
    let lastDragThrottle = 0;

    const getMouseNDC = (e: PointerEvent) => {
      const rect = renderer.domElement.getBoundingClientRect();
      return new THREE.Vector2(
        ((e.clientX - rect.left) / rect.width) * 2 - 1,
        -((e.clientY - rect.top) / rect.height) * 2 + 1,
      );
    };

    const onPointerDown = (e: PointerEvent) => {
      if (e.button !== 0) return;
      const ndc = getMouseNDC(e);
      raycaster.setFromCamera(ndc, camera);

      // Check EE sphere first
      const eeHits = raycaster.intersectObjects([eeSphere, haloMesh]);
      if (eeHits.length > 0) {
        isDragging = true;
        controls.enabled = false;
        renderer.domElement.setPointerCapture(e.pointerId);
        const eeWorldPos = new THREE.Vector3();
        eeSphere.getWorldPosition(eeWorldPos);
        dragPlane.setFromNormalAndCoplanarPoint(
          camera.getWorldDirection(new THREE.Vector3()).negate(),
          eeWorldPos,
        );
        e.preventDefault();
        return;
      }

      // Check base target disk
      if (baseDisk.visible) {
        const baseHits = raycaster.intersectObjects([baseDisk, baseHaloMesh]);
        if (baseHits.length > 0) {
          isDraggingBase = true;
          controls.enabled = false;
          renderer.domElement.setPointerCapture(e.pointerId);
          const bdWorldPos = new THREE.Vector3();
          baseDisk.getWorldPosition(bdWorldPos);
          dragPlane.setFromNormalAndCoplanarPoint(
            new THREE.Vector3(0, 1, 0), bdWorldPos,
          );
          e.preventDefault();
          return;
        }
      }
    };

    const onPointerMove = (e: PointerEvent) => {
      if (!isDragging && !isDraggingBase) {
        // hover cursor
        const ndc = getMouseNDC(e);
        raycaster.setFromCamera(ndc, camera);
        const eeHits = raycaster.intersectObjects([eeSphere, haloMesh]);
        const baseHits = baseDisk.visible ? raycaster.intersectObjects([baseDisk, baseHaloMesh]) : [];
        renderer.domElement.style.cursor = (eeHits.length > 0 || baseHits.length > 0) ? "grab" : "";
        return;
      }
      renderer.domElement.style.cursor = "grabbing";
      const ndc = getMouseNDC(e);
      raycaster.setFromCamera(ndc, camera);
      if (!raycaster.ray.intersectPlane(dragPlane, dragPoint)) return;

      if (isDragging) {
        const localPt = bodyGroup.worldToLocal(dragPoint.clone());
        const [ux, uy, uz] = threeToUrdf(localPt.x, localPt.y, localPt.z);
        const [cx, cy, cz] = clampWorkspace(ux, uy, uz);
        eeSphere.position.copy(urdfToThree(cx, cy, cz));
        const now = Date.now();
        if (now - lastDragThrottle > 66) {
          lastDragThrottle = now;
          onEEDragRef.current?.(cx, cy, cz);
        }
      }

      if (isDraggingBase) {
        const localPt = bodyGroup.worldToLocal(dragPoint.clone());
        const fwd  =  localPt.x;
        const left = -localPt.z;
        baseDisk.position.set(fwd, 0.006, -left);
        baseHaloMesh.position.set(fwd, 0.008, -left);
        basePinArrow.position.set(fwd, PIN_Y, -left);
        const now = Date.now();
        if (now - lastDragThrottle > 66) {
          lastDragThrottle = now;
          onBaseDragRef.current?.(fwd, left);
        }
      }
    };

    const onPointerUp = (e: PointerEvent) => {
      if (!isDragging && !isDraggingBase) return;
      controls.enabled = true;
      renderer.domElement.releasePointerCapture(e.pointerId);
      renderer.domElement.style.cursor = "";

      if (isDragging) {
        isDragging = false;
        const [ux, uy, uz] = threeToUrdf(
          eeSphere.position.x, eeSphere.position.y, eeSphere.position.z,
        );
        onEEDragRef.current?.(ux, uy, uz);
      }

      if (isDraggingBase) {
        isDraggingBase = false;
        const fwd  =  baseDisk.position.x;
        const left = -baseDisk.position.z;
        onBaseDragRef.current?.(fwd, left);
      }
    };

    renderer.domElement.addEventListener("pointerdown", onPointerDown);
    renderer.domElement.addEventListener("pointermove", onPointerMove);
    renderer.domElement.addEventListener("pointerup", onPointerUp);
    renderer.domElement.addEventListener("pointercancel", onPointerUp);

    // ── Animation loop ────────────────────────────────────────────────────
    let rafId = 0;
    const _haloUp = new THREE.Vector3();

    const tick = () => {
      rafId = requestAnimationFrame(tick);

      // Apply joint telemetry to robot mesh
      if (robot) {
        const j = jointLiveRef.current;
        if (j) {
          const values = jointValuesFromFeedback(j);
          if (values) robot.setJointValues(values);
        }
      }

      // Sync EE sphere + gizmo from external state (when not dragging)
      const et = eeTargetRef.current;
      if (et) {
        if (!isDragging) {
          eeSphere.position.copy(urdfToThree(et.x, et.y, et.z));
        }
        gizmo.position.copy(eeSphere.position);
        // Fixed grip-down orientation (pitch=0.5)
        const qUrdf = new THREE.Quaternion().setFromEuler(new THREE.Euler(0, 0.5, 0, "XYZ"));
        gizmo.quaternion.copy(Q_FRAME.clone().multiply(qUrdf));

        // Billboard halo: face camera, compensating for bodyGroup rotation
        haloMesh.position.copy(eeSphere.position);
        camera.getWorldDirection(_haloUp);
        const _worldBillboard = new THREE.Quaternion().setFromUnitVectors(new THREE.Vector3(0, 0, 1), _haloUp);
        const _parentInv = bodyGroup.quaternion.clone().invert();
        haloMesh.quaternion.copy(_parentInv.multiply(_worldBillboard));
      }

      // ── Pose + heading (always runs — cheap) ─────────────────────────────
      const pose = robotPoseRef?.current ?? null;
      const robotX = pose?.worldX ?? 0;
      const robotY = pose?.worldY ?? 0;
      const robotYaw = pose?.yaw ?? 0;

      bodyGroup.rotation.y = robotYaw;

      // ── Obstacle map overlay update (throttled off the hot path) ─────────
      const mapMsg = mapMsgRef?.current ?? null;

      if (mapMsg) {
        const mapChanged = mapMsg !== lastMapMsg;
        const movedEnough =
          Math.abs(robotX - lastRobotX) > 0.05 || Math.abs(robotY - lastRobotY) > 0.05;
        const rotatedEnough =
          !Number.isNaN(lastRobotYaw) && Math.abs(robotYaw - lastRobotYaw) > 0.03;

        if ((mapChanged || movedEnough || rotatedEnough) && !mapRebuildPending) {
          mapRebuildPending = true;
          const snapX = robotX;
          const snapY = robotY;

          // Run heavy pixel work in a microtask so it doesn't block the
          // current animation frame — the robot mesh keeps rotating/moving
          // smoothly while the texture catches up one frame later.
          queueMicrotask(() => {
            const info = mapMsg.info as Record<string, unknown> | undefined;
            if (info) {
              const mapW = Number(info.width) || 0;
              const mapH = Number(info.height) || 0;
              const res = Number(info.resolution) || 0.05;
              const orig = info.origin as Record<string, unknown> | undefined;
              const origPos = orig?.position as Record<string, unknown> | undefined;
              const origX = Number(origPos?.x) || 0;
              const origY = Number(origPos?.y) || 0;

              if (mapW > 0 && mapH > 0) {
                const cellData = decodeOccupancyDataLocal(mapMsg.data, mapW * mapH);

                if (cellData) {
                  const ctx = mapOffscreen.getContext("2d")!;
                  const img = ctx.createImageData(MAP_TEX_SIZE, MAP_TEX_SIZE);
                  const invSize = 1 / MAP_TEX_SIZE;
                  const diameter = 2 * MAP_VIEW_RADIUS;
                  const invRes = 1 / res;

                  for (let py = 0; py < MAP_TEX_SIZE; py++) {
                    const wv = snapY + (0.5 - py * invSize) * diameter;
                    const row = Math.floor((wv - origY) * invRes);
                    const rowOfs = row * mapW;
                    for (let px = 0; px < MAP_TEX_SIZE; px++) {
                      const wu = snapX + (px * invSize - 0.5) * diameter;
                      const col = Math.floor((wu - origX) * invRes);
                      const idx = (py * MAP_TEX_SIZE + px) * 4;

                      if (col < 0 || col >= mapW || row < 0 || row >= mapH) {
                        img.data[idx + 3] = 0;
                      } else {
                        const cell = cellData[rowOfs + col]!;
                        if (cell < 0) {
                          img.data[idx] = 60; img.data[idx + 1] = 60; img.data[idx + 2] = 85; img.data[idx + 3] = 55;
                        } else if (cell === 0) {
                          img.data[idx + 3] = 0;
                        } else {
                          const t = Math.min(cell / 100, 1);
                          img.data[idx] = 255;
                          img.data[idx + 1] = Math.round(200 * (1 - t));
                          img.data[idx + 2] = 0;
                          img.data[idx + 3] = Math.round(160 + 95 * t);
                        }
                      }
                    }
                  }

                  ctx.putImageData(img, 0, 0);
                  mapTexture.needsUpdate = true;
                }
              }
            }
            mapRebuildPending = false;
          });

          lastMapMsg = mapMsg;
          lastRobotX = robotX;
          lastRobotY = robotY;
          lastRobotYaw = robotYaw;
          mapPlane.visible = true;
        }
      } else {
        mapPlane.visible = false;
      }

      // ── Robot heading arrow ───────────────────────────────────────────────
      if (pose) {
        // ROS yaw=0 → Three.js +x; yaw=π/2 → Three.js -z  (north)
        headingArrow.setDirection(
          new THREE.Vector3(Math.cos(robotYaw), 0, -Math.sin(robotYaw)).normalize(),
        );
        headingArrow.visible = true;
      } else {
        headingArrow.visible = false;
      }

      // Sync base target disk from external state (when not dragging base)
      const bt = baseTargetRef.current;
      if (bt) {
        // fwd → Three.js x, left → Three.js -z
        const tx = bt.fwd;
        const tz = -bt.left;
        if (!isDraggingBase) {
          baseDisk.position.set(tx, 0.006, tz);
          baseHaloMesh.position.set(tx, 0.008, tz);
        }
        baseDisk.visible = true;
        baseHaloMesh.visible = true;
        basePinArrow.position.set(tx, PIN_Y, tz);
        basePinArrow.visible = true;
        // Arrow from robot origin (0,0,0) to target
        const dir = new THREE.Vector3(tx, 0, tz).normalize();
        const len = Math.sqrt(tx * tx + tz * tz);
        baseArrow.position.set(0, 0.02, 0);
        baseArrow.setDirection(dir.length() > 0.01 ? dir : new THREE.Vector3(1, 0, 0));
        baseArrow.setLength(Math.max(0.05, len - 0.12), 0.08, 0.04);
        baseArrow.visible = len > 0.15;
      } else {
        baseDisk.visible = false;
        baseHaloMesh.visible = false;
        baseArrow.visible = false;
        basePinArrow.visible = false;
      }

      // ── Planned trajectory overlay ────────────────────────────────────────
      const navPath = navPathRef?.current ?? null;
      const navPose = robotPoseRef?.current ?? null;
      const navPX = navPose?.worldX ?? 0;
      const navPY = navPose?.worldY ?? 0;
      const navPYaw = navPose?.yaw ?? 0;

      const navPathChanged = navPath !== lastNavPath;
      const navPoseShifted =
        Math.abs(navPX - lastNavPoseX) > 0.01 ||
        Math.abs(navPY - lastNavPoseY) > 0.01 ||
        (!Number.isNaN(lastNavPoseYaw) && Math.abs(navPYaw - lastNavPoseYaw) > 0.005);

      if (navPathChanged || navPoseShifted) {
        lastNavPath = navPath;
        lastNavPoseX = navPX;
        lastNavPoseY = navPY;
        lastNavPoseYaw = navPYaw;

        if (navPath && navPath.length >= 2 && navPose) {
          const { pts, speeds } = waypointsToThree(navPath, navPX, navPY);
          rebuildNavGeometry(pts, speeds);
          navLine.visible = true;
          navGlow.visible = true;
          navDots.visible = true;
          lookaheadRing.visible = true;
        } else {
          navLine.visible = false;
          navGlow.visible = false;
          navDots.visible = false;
          lookaheadRing.visible = false;
        }
      }

      controls.update();
      renderer.render(scene, camera);
    };
    rafId = requestAnimationFrame(tick);

    // ── Resize ────────────────────────────────────────────────────────────
    const ro = new ResizeObserver(() => {
      const w = container.clientWidth;
      const h = container.clientHeight;
      if (w < 1 || h < 1) return;
      camera.aspect = w / h;
      camera.updateProjectionMatrix();
      renderer.setSize(w, h);
    });
    ro.observe(container);

    return () => {
      cancelled = true;
      cancelAnimationFrame(rafId);
      ro.disconnect();
      controls.dispose();
      renderer.domElement.removeEventListener("pointerdown", onPointerDown);
      renderer.domElement.removeEventListener("pointermove", onPointerMove);
      renderer.domElement.removeEventListener("pointerup", onPointerUp);
      renderer.domElement.removeEventListener("pointercancel", onPointerUp);
      renderer.dispose();
      mapTexture.dispose();
      mapPlaneMat.dispose();
      compassRingMat.dispose();
      navLineMat.dispose();
      navGlowMat.dispose();
      navDotsMat.dispose();
      lookaheadRingMat.dispose();
      lookaheadRingGeo.dispose();
      for (const spr of [compassN, compassE, compassS, compassW]) {
        (spr.material as THREE.SpriteMaterial).map?.dispose();
        (spr.material as THREE.SpriteMaterial).dispose();
      }
      if (renderer.domElement.parentElement === container) {
        container.removeChild(renderer.domElement);
      }
      scene.clear();
    };
  }, [jointLiveRef, mapMsgRef, robotPoseRef, navPathRef]);

  return <div ref={containerRef} className="maurice-viewer" />;
}

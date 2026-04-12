//! 2-D occupancy-grid path planner + pure-pursuit trajectory follower.
//!
//! Pipeline:
//!   1. Parse `nav_msgs/OccupancyGrid` JSON → `OccGrid`
//!   2. Inflate obstacles by `robot_radius` (metres)
//!   3. A* on 8-connected grid → cell path
//!   4. Convert cells → world coords, downsample, gradient-descent smooth
//!   5. Trapezoidal speed profile (accel-limited, energy-parsimonious)
//!   6. Pure-pursuit controller called at ~20 Hz → (linear_x, angular_z)
//!
//! IPC command (telemetry port 9842):
//!   `{"op":"drive_to_target","x":<m>,"y":<m>}`           — plan and execute
//!   `{"op":"drive_to_target","x":<m>,"y":<m>,"max_speed":<m/s>}` — with speed cap
//!   `{"op":"cancel_drive"}`                               — stop immediately

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

// ── Pose ──────────────────────────────────────────────────────────────────────

/// Robot pose in the map frame (metres + radians, CCW from +X).
#[derive(Clone, Copy, Debug)]
pub struct Pose2d {
    pub x: f64,
    pub y: f64,
    pub theta: f64,
}

impl Pose2d {
    /// Parse from `geometry_msgs/PoseWithCovarianceStamped` JSON (e.g. `/amcl_pose`).
    pub fn from_amcl(v: &Value) -> Option<Self> {
        let pos = v.pointer("/pose/pose/position")?;
        let q = v.pointer("/pose/pose/orientation")?;
        let x = pos["x"].as_f64()?;
        let y = pos["y"].as_f64()?;
        let qz = q["z"].as_f64().unwrap_or(0.0);
        let qw = q["w"].as_f64().unwrap_or(1.0);
        Some(Self {
            x,
            y,
            theta: 2.0 * qz.atan2(qw),
        })
    }
}

// ── Occupancy grid ────────────────────────────────────────────────────────────

/// Parsed + obstacle-inflated occupancy grid from a ROS `nav_msgs/OccupancyGrid`.
pub struct OccGrid {
    pub width: usize,
    pub height: usize,
    /// metres per cell
    pub resolution: f64,
    /// world-frame origin of cell (0,0) — bottom-left corner
    pub origin_x: f64,
    pub origin_y: f64,
    /// `true` = not safe to drive through (occupied or within robot radius)
    blocked: Vec<bool>,
}

impl OccGrid {
    /// Parse a `nav_msgs/OccupancyGrid` JSON value and inflate obstacles by
    /// `robot_radius` metres so path-planning keeps the robot clear of walls.
    pub fn from_ros(v: &Value, robot_radius: f64) -> Option<Self> {
        let info = v.get("info")?;
        let resolution = info["resolution"].as_f64()?;
        let width = info["width"].as_u64()? as usize;
        let height = info["height"].as_u64()? as usize;
        let origin_x = info.pointer("/origin/position/x")?.as_f64()?;
        let origin_y = info.pointer("/origin/position/y")?.as_f64()?;

        let raw_arr = v.get("data")?.as_array()?;
        if raw_arr.len() < width * height {
            return None;
        }

        // Occupied: value >= 50 (lethal) or -1 / unknown (treat as obstacle)
        let raw_blocked: Vec<bool> = raw_arr[..width * height]
            .iter()
            .map(|c| {
                let v = c.as_i64().unwrap_or(-1);
                v < 0 || v >= 50
            })
            .collect();

        // Minkowski inflation: mark every cell within inflate_cells radius of
        // an obstacle as blocked.  Uses a simple bounding-box sweep — fast
        // enough for typical indoor maps (≤ 1000×1000 cells in Rust).
        let inflate = ((robot_radius / resolution).ceil() as isize) + 1;
        let mut blocked = raw_blocked.clone();
        for cy in 0..height {
            for cx in 0..width {
                if !raw_blocked[cy * width + cx] {
                    continue;
                }
                for dy in -inflate..=inflate {
                    for dx in -inflate..=inflate {
                        let nx = cx as isize + dx;
                        let ny = cy as isize + dy;
                        if nx >= 0
                            && ny >= 0
                            && (nx as usize) < width
                            && (ny as usize) < height
                        {
                            blocked[ny as usize * width + nx as usize] = true;
                        }
                    }
                }
            }
        }

        Some(Self {
            width,
            height,
            resolution,
            origin_x,
            origin_y,
            blocked,
        })
    }

    #[inline]
    pub fn is_free(&self, cx: usize, cy: usize) -> bool {
        cx < self.width && cy < self.height && !self.blocked[cy * self.width + cx]
    }

    /// Map frame → cell indices; `None` if out of bounds.
    pub fn world_to_cell(&self, wx: f64, wy: f64) -> Option<(usize, usize)> {
        let cx = ((wx - self.origin_x) / self.resolution) as isize;
        let cy = ((wy - self.origin_y) / self.resolution) as isize;
        if cx >= 0 && cy >= 0 && (cx as usize) < self.width && (cy as usize) < self.height {
            Some((cx as usize, cy as usize))
        } else {
            None
        }
    }

    /// Cell centre → map frame world coordinates.
    #[inline]
    pub fn cell_to_world(&self, cx: usize, cy: usize) -> (f64, f64) {
        (
            self.origin_x + (cx as f64 + 0.5) * self.resolution,
            self.origin_y + (cy as f64 + 0.5) * self.resolution,
        )
    }
}

// ── A* on the inflated grid ───────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
struct Node {
    f: f64,
    g: f64,
    cx: usize,
    cy: usize,
}

impl Eq for Node {}

// Reverse ordering so BinaryHeap becomes a min-heap on `f`.
impl PartialOrd for Node {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        other.f.partial_cmp(&self.f)
    }
}

impl Ord for Node {
    fn cmp(&self, other: &Self) -> Ordering {
        self.partial_cmp(other).unwrap_or(Ordering::Equal)
    }
}

/// 8-connected A* returning a cell path from `start` to `goal`, or `None` if
/// unreachable.  The grid must already be inflated.
pub fn astar(
    grid: &OccGrid,
    start: (usize, usize),
    goal: (usize, usize),
) -> Option<Vec<(usize, usize)>> {
    let w = grid.width;
    let key = |x: usize, y: usize| y * w + x;

    let h = |cx: usize, cy: usize| {
        let dx = cx as f64 - goal.0 as f64;
        let dy = cy as f64 - goal.1 as f64;
        (dx * dx + dy * dy).sqrt()
    };

    let mut open: BinaryHeap<Node> = BinaryHeap::new();
    let mut g_score: HashMap<usize, f64> = HashMap::new();
    let mut came_from: HashMap<usize, usize> = HashMap::new();

    let sk = key(start.0, start.1);
    g_score.insert(sk, 0.0);
    open.push(Node {
        f: h(start.0, start.1),
        g: 0.0,
        cx: start.0,
        cy: start.1,
    });

    // (dx, dy, move_cost)
    const DIRS: [(isize, isize, f64); 8] = [
        (1, 0, 1.0),
        (-1, 0, 1.0),
        (0, 1, 1.0),
        (0, -1, 1.0),
        (1, 1, std::f64::consts::SQRT_2),
        (1, -1, std::f64::consts::SQRT_2),
        (-1, 1, std::f64::consts::SQRT_2),
        (-1, -1, std::f64::consts::SQRT_2),
    ];

    while let Some(node) = open.pop() {
        let ck = key(node.cx, node.cy);

        // Skip stale heap entries
        if node.g > *g_score.get(&ck).unwrap_or(&f64::INFINITY) + 1e-9 {
            continue;
        }

        if node.cx == goal.0 && node.cy == goal.1 {
            // Reconstruct path
            let mut path = vec![(goal.0, goal.1)];
            let mut cur = ck;
            while let Some(&prev) = came_from.get(&cur) {
                path.push((prev % w, prev / w));
                cur = prev;
            }
            path.reverse();
            return Some(path);
        }

        for &(dx, dy, cost) in &DIRS {
            let nx = node.cx as isize + dx;
            let ny = node.cy as isize + dy;
            if nx < 0 || ny < 0 || (nx as usize) >= w || (ny as usize) >= grid.height {
                continue;
            }
            let (nx, ny) = (nx as usize, ny as usize);
            if !grid.is_free(nx, ny) {
                continue;
            }
            let ng = node.g + cost;
            let nk = key(nx, ny);
            if ng < *g_score.get(&nk).unwrap_or(&f64::INFINITY) {
                g_score.insert(nk, ng);
                came_from.insert(nk, ck);
                open.push(Node {
                    f: ng + h(nx, ny),
                    g: ng,
                    cx: nx,
                    cy: ny,
                });
            }
        }
    }

    None
}

// ── Path smoothing ────────────────────────────────────────────────────────────

/// Gradient-descent path smoother (similar to the classic robotics approach).
///
/// `alpha`: data weight — how strongly each point is pulled toward its original
///   position (preserves topology, avoids obstacle penetration).
/// `beta`: smooth weight — how strongly each point is pulled toward the
///   midpoint of its neighbours (reduces curvature, lowers energy).
///
/// Typical values: `alpha=0.3`, `beta=0.6`, `iterations=100`.
pub fn smooth_path(
    path: &[(f64, f64)],
    alpha: f64,
    beta: f64,
    iterations: usize,
) -> Vec<(f64, f64)> {
    smooth_path_safe(path, alpha, beta, iterations, None)
}

/// Obstacle-aware variant: rejects smoothing updates that would move a point
/// into a blocked cell.  When `grid` is `None`, behaves identically to the
/// original unconstrained smoother.
pub fn smooth_path_safe(
    path: &[(f64, f64)],
    alpha: f64,
    beta: f64,
    iterations: usize,
    grid: Option<&OccGrid>,
) -> Vec<(f64, f64)> {
    if path.len() < 3 {
        return path.to_vec();
    }
    let mut p = path.to_vec();
    for _ in 0..iterations {
        for i in 1..p.len() - 1 {
            let (ox, oy) = path[i];
            let nx = p[i].0
                + alpha * (ox - p[i].0)
                + beta * (p[i - 1].0 + p[i + 1].0 - 2.0 * p[i].0);
            let ny = p[i].1
                + alpha * (oy - p[i].1)
                + beta * (p[i - 1].1 + p[i + 1].1 - 2.0 * p[i].1);
            // Only apply the update if the new position is free (or no grid given)
            let free = match grid {
                Some(g) => g.world_to_cell(nx, ny).map(|(cx, cy)| g.is_free(cx, cy)).unwrap_or(false),
                None => true,
            };
            if free {
                p[i] = (nx, ny);
            }
        }
    }
    p
}

// ── Velocity profile ──────────────────────────────────────────────────────────

/// Trapezoidal speed profile — accel-limited in both directions so the robot
/// arrives at the goal at zero velocity.
///
/// Returns one speed value per waypoint.
/// `max_speed` (m/s), `max_accel` (m/s²).
pub fn velocity_profile(path: &[(f64, f64)], max_speed: f64, max_accel: f64) -> Vec<f64> {
    let n = path.len();
    if n == 0 {
        return vec![];
    }
    if n == 1 {
        return vec![0.0];
    }

    // Cumulative arc length
    let mut arc = vec![0.0_f64; n];
    for i in 1..n {
        let dx = path[i].0 - path[i - 1].0;
        let dy = path[i].1 - path[i - 1].1;
        arc[i] = arc[i - 1] + (dx * dx + dy * dy).sqrt();
    }

    let mut speeds = vec![0.0_f64; n];

    // Forward pass: limited by acceleration from previous speed
    for i in 1..n {
        let ds = arc[i] - arc[i - 1];
        speeds[i] = (speeds[i - 1].powi(2) + 2.0 * max_accel * ds)
            .sqrt()
            .min(max_speed);
    }

    // Backward pass: limited by deceleration to reach 0 at goal
    speeds[n - 1] = 0.0;
    for i in (0..n - 1).rev() {
        let ds = arc[i + 1] - arc[i];
        let v_max_decel = (speeds[i + 1].powi(2) + 2.0 * max_accel * ds).sqrt();
        speeds[i] = speeds[i].min(v_max_decel);
    }

    speeds
}

// ── Pure-pursuit controller ───────────────────────────────────────────────────

/// Pure-pursuit path follower for a differential-drive robot.
pub struct PurePursuit {
    /// Look-ahead distance in metres.  Larger → smoother but less accurate.
    pub lookahead: f64,
    /// Maximum angular velocity in rad/s (saturation limit).
    pub max_angular: f64,
    /// Stop when the robot is within this distance of the final waypoint (m).
    pub goal_tolerance: f64,
}

impl Default for PurePursuit {
    fn default() -> Self {
        Self {
            lookahead: 0.28,
            max_angular: 0.9,
            goal_tolerance: 0.18,
        }
    }
}

impl PurePursuit {
    /// One control step.  Call at a fixed rate (e.g. 20 Hz).
    ///
    /// `progress` is maintained by the caller across calls — it is the index
    /// of the furthest path point the robot has already passed, used to avoid
    /// re-pursuing points behind the robot.
    ///
    /// Returns `(linear_x m/s, angular_z rad/s, done)`.
    pub fn control(
        &self,
        pose: &Pose2d,
        path: &[(f64, f64)],
        speeds: &[f64],
        progress: &mut usize,
    ) -> (f64, f64, bool) {
        if path.is_empty() {
            return (0.0, 0.0, true);
        }

        let goal = *path.last().unwrap();
        let to_goal_x = goal.0 - pose.x;
        let to_goal_y = goal.1 - pose.y;
        let dist_to_goal = (to_goal_x * to_goal_x + to_goal_y * to_goal_y).sqrt();

        if dist_to_goal < self.goal_tolerance {
            return (0.0, 0.0, true);
        }

        // Advance progress to the closest path point ahead of the robot so we
        // never pursue points we have already passed.
        let search_start = *progress;
        let mut best_idx = *progress;
        let mut best_dist = f64::INFINITY;
        for i in search_start..path.len() {
            let dx = path[i].0 - pose.x;
            let dy = path[i].1 - pose.y;
            let d = (dx * dx + dy * dy).sqrt();
            if d < best_dist {
                best_dist = d;
                best_idx = i;
            }
            // Stop early once we are far past the look-ahead window
            if d > self.lookahead * 3.0 && i > search_start {
                break;
            }
        }
        *progress = best_idx;

        // Find first path point at or beyond the lookahead distance
        let mut lookahead_pt = path[path.len() - 1];
        for i in *progress..path.len() {
            let dx = path[i].0 - pose.x;
            let dy = path[i].1 - pose.y;
            if (dx * dx + dy * dy).sqrt() >= self.lookahead {
                lookahead_pt = path[i];
                break;
            }
        }

        // Heading error in robot frame
        let angle_to_target = (lookahead_pt.1 - pose.y).atan2(lookahead_pt.0 - pose.x);
        let heading_err = normalize_angle(angle_to_target - pose.theta);

        // Target speed from profile — look one waypoint ahead so the robot
        // uses the speed it should reach at the NEXT waypoint, not the speed
        // it had at the waypoint it just passed.  This avoids the deadlock
        // where speeds[0] = 0 (start from rest) would keep the robot frozen
        // at progress=0 forever.
        let speed_idx = (*progress + 1).min(speeds.len().saturating_sub(1));
        // Slow down when heading error is large (reduces overshoot in tight turns)
        let cos_factor = heading_err.cos().max(0.0);
        let v = speeds[speed_idx] * cos_factor;

        // Pure-pursuit curvature κ = 2 sin(α) / L
        let kappa = 2.0 * heading_err.sin() / self.lookahead;
        let w = (v * kappa).clamp(-self.max_angular, self.max_angular);

        (v, w, false)
    }
}

#[inline]
fn normalize_angle(a: f64) -> f64 {
    let two_pi = std::f64::consts::TAU;
    let a = a % two_pi;
    if a > std::f64::consts::PI {
        a - two_pi
    } else if a < -std::f64::consts::PI {
        a + two_pi
    } else {
        a
    }
}

// ── Plan entry point ──────────────────────────────────────────────────────────

/// A path waypoint with a pre-computed speed target.
#[derive(Clone, Copy, Debug)]
pub struct Waypoint {
    pub x: f64,
    pub y: f64,
    pub speed: f64,
}

/// Full planning pipeline: A* → downsample → smooth → velocity profile.
///
/// Returns an ordered list of [`Waypoint`]s.  The last waypoint always has
/// `speed = 0` so the robot decelerates gracefully.
///
/// # Parameters
/// - `grid` – inflated occupancy grid
/// - `start_pose` – current robot pose
/// - `goal_x`, `goal_y` – desired destination in map frame (metres)
/// - `max_speed` – cruise speed cap (m/s); typically 0.2–0.5
/// - `max_accel` – acceleration limit (m/s²); typically 0.3–0.8
pub fn plan(
    grid: &OccGrid,
    start_pose: &Pose2d,
    goal_x: f64,
    goal_y: f64,
    max_speed: f64,
    max_accel: f64,
) -> Result<Vec<Waypoint>> {
    let sc = grid
        .world_to_cell(start_pose.x, start_pose.y)
        .ok_or_else(|| {
            anyhow!(
                "start ({:.2},{:.2}) is outside the map bounds",
                start_pose.x,
                start_pose.y
            )
        })?;

    let gc = grid.world_to_cell(goal_x, goal_y).ok_or_else(|| {
        anyhow!(
            "goal ({:.2},{:.2}) is outside the map bounds",
            goal_x,
            goal_y
        )
    })?;

    if !grid.is_free(sc.0, sc.1) {
        bail!(
            "start cell ({},{}) is blocked (robot may be inside an inflated obstacle boundary)",
            sc.0,
            sc.1
        );
    }

    if !grid.is_free(gc.0, gc.1) {
        bail!(
            "goal cell ({},{}) is blocked (occupied or too close to obstacle)",
            gc.0,
            gc.1
        );
    }

    let cell_path = astar(grid, sc, gc)
        .ok_or_else(|| anyhow!("A* found no path from {:?} to {:?}", sc, gc))?;

    // Convert cells → world coordinates
    let mut world: Vec<(f64, f64)> = cell_path
        .iter()
        .map(|&(cx, cy)| grid.cell_to_world(cx, cy))
        .collect();

    // Pin exact start/goal poses (removes grid quantisation at endpoints)
    if let Some(f) = world.first_mut() {
        *f = (start_pose.x, start_pose.y);
    }
    if let Some(l) = world.last_mut() {
        *l = (goal_x, goal_y);
    }

    // Downsample: keep every 4th cell + endpoints
    let world = downsample(&world, 4);

    // Obstacle-aware gradient-descent smoothing
    let smoothed = smooth_path_safe(&world, 0.3, 0.6, 120, Some(grid));

    // Trapezoidal speed profile
    let speeds = velocity_profile(&smoothed, max_speed, max_accel);

    Ok(smoothed
        .iter()
        .zip(speeds.iter())
        .map(|(&(x, y), &speed)| Waypoint { x, y, speed })
        .collect())
}

/// Keep every `step`-th point plus the first and last.
fn downsample(path: &[(f64, f64)], step: usize) -> Vec<(f64, f64)> {
    if path.len() <= 2 {
        return path.to_vec();
    }
    let mut out = Vec::with_capacity(path.len() / step + 2);
    for (i, &p) in path.iter().enumerate() {
        if i == 0 || i == path.len() - 1 || i % step == 0 {
            out.push(p);
        }
    }
    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_grid(width: usize, height: usize) -> OccGrid {
        OccGrid {
            width,
            height,
            resolution: 0.05,
            origin_x: 0.0,
            origin_y: 0.0,
            blocked: vec![false; width * height],
        }
    }

    #[test]
    fn astar_straight_line() {
        let g = flat_grid(50, 50);
        let path = astar(&g, (0, 0), (10, 0)).expect("path exists");
        assert_eq!(path[0], (0, 0));
        assert_eq!(*path.last().unwrap(), (10, 0));
    }

    #[test]
    fn astar_obstacle_detour() {
        let mut g = flat_grid(20, 20);
        // Wall from (5,0) to (5,8)
        for y in 0..9usize {
            g.blocked[y * 20 + 5] = true;
        }
        let path = astar(&g, (0, 5), (10, 5)).expect("path around obstacle");
        // Path must not pass through any blocked cell (wall column 5 for y <= 8)
        for &(cx, cy) in &path {
            if cy <= 8 {
                assert_ne!(cx, 5, "path passed through wall at ({cx},{cy})");
            }
        }
    }

    #[test]
    fn velocity_profile_starts_and_ends_at_zero() {
        let path: Vec<(f64, f64)> = (0..20).map(|i| (i as f64 * 0.1, 0.0)).collect();
        let speeds = velocity_profile(&path, 0.5, 0.4);
        assert!(speeds[0] < 1e-9, "should start at zero speed");
        assert!(
            speeds.last().unwrap() < &1e-9,
            "should end at zero speed"
        );
    }

    #[test]
    fn smooth_path_endpoints_unchanged() {
        let path: Vec<(f64, f64)> = (0..10).map(|i| (i as f64, 0.0)).collect();
        let smoothed = smooth_path(&path, 0.3, 0.6, 50);
        assert!((smoothed[0].0 - path[0].0).abs() < 1e-9);
        assert!((smoothed.last().unwrap().0 - path.last().unwrap().0).abs() < 1e-9);
    }

    #[test]
    fn plan_open_space() {
        let grid = flat_grid(200, 200);
        let start = Pose2d { x: 1.0, y: 1.0, theta: 0.0 };
        let wps = plan(&grid, &start, 5.0, 5.0, 0.3, 0.4).expect("plan succeeds");
        assert!(!wps.is_empty());
        assert!(wps.last().unwrap().speed < 1e-9, "last wp speed is zero");
    }
}

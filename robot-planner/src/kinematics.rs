//! FK and Jacobian IK for the Maurice 6-DOF arm.
//!
//! Chain:  base_link → joint1(z) → joint2(y) → joint3(y)
//!                   → joint4(y) → joint5(x) → joint6(-z) → ee_link
//!
//! FK at q=0 (all joints zero):
//!   ee_link ≈ (0.41, -0.06, 0.21) m  relative to base_link.
//!
//! ## IK modes
//! - **Arm-only** `ik_pos`: 3-DOF position (+ optional axis-up → 5 constraints).
//! - **Whole-body** `ik_whole_body`: combines the 6-DOF arm with a 3-DOF planar
//!   base (x, y, θ) for a 9-DOF solver.  The base contributes [Δx, Δy, Δθ] (world
//!   frame) needed to reach targets outside the arm workspace.
//!
//! Both use damped-least-squares (DLS) with a numerical Jacobian.

use anyhow::{anyhow, bail, Result};
use k::nalgebra::{DMatrix, DVector, Rotation3, Translation3, Unit, Vector3};

// ── chain builder ─────────────────────────────────────────────────────────────

fn build_chain() -> k::SerialChain<f64> {
    use k::{joint::Range, JointType, NodeBuilder};

    let rot = |ax: [f64; 3]| JointType::Rotational {
        axis: Unit::new_normalize(Vector3::new(ax[0], ax[1], ax[2])),
    };

    let root = NodeBuilder::new()
        .name("base_link")
        .joint_type(JointType::Fixed)
        .into_node();

    let j1 = NodeBuilder::new()
        .name("joint1")
        .joint_type(rot([0.0, 0.0, 1.0]))
        .translation(Translation3::new(0.086, -0.05285, 0.04025))
        .limits(Some(Range::new(-1.5708, 1.5708)))
        .into_node();

    let j2 = NodeBuilder::new()
        .name("joint2")
        .joint_type(rot([0.0, 1.0, 0.0]))
        .translation(Translation3::new(0.0, 0.0, 0.04425))
        .limits(Some(Range::new(-1.5708, 1.22)))
        .into_node();

    let j3 = NodeBuilder::new()
        .name("joint3")
        .joint_type(rot([0.0, 1.0, 0.0]))
        .translation(Translation3::new(0.02825, 0.0, 0.12125))
        .limits(Some(Range::new(-1.5708, 1.7453)))
        .into_node();

    let j4 = NodeBuilder::new()
        .name("joint4")
        .joint_type(rot([0.0, 1.0, 0.0]))
        .translation(Translation3::new(0.1375, 0.0, 0.0045))
        .limits(Some(Range::new(-1.9199, 1.7453)))
        .into_node();

    let j5 = NodeBuilder::new()
        .name("joint5")
        .joint_type(rot([1.0, 0.0, 0.0]))
        .translation(Translation3::new(0.019, 0.0, 0.0))
        .limits(Some(Range::new(-1.5708, 1.5708)))
        .into_node();

    let j6 = NodeBuilder::new()
        .name("joint6")
        .joint_type(rot([0.0, 0.0, -1.0]))
        .translation(Translation3::new(0.044, -0.0092, 0.0))
        .limits(Some(Range::new(-0.8727, 0.3491)))
        .into_node();

    let ee = NodeBuilder::new()
        .name("ee_link")
        .joint_type(JointType::Fixed)
        .translation(Translation3::new(0.091838, 0.0, 0.0))
        .into_node();

    j1.set_parent(&root);
    j2.set_parent(&j1);
    j3.set_parent(&j2);
    j4.set_parent(&j3);
    j5.set_parent(&j4);
    j6.set_parent(&j5);
    ee.set_parent(&j6);

    k::SerialChain::from_end(&ee)
}

// ── joint limits (same order as chain, rad) ───────────────────────────────────

const LIMITS: [[f64; 2]; 6] = [
    [-1.5708, 1.5708],
    [-1.5708, 1.22],
    [-1.5708, 1.7453],
    [-1.9199, 1.7453],
    [-1.5708, 1.5708],
    [-0.8727, 0.3491],
];

// ── UpAxis ────────────────────────────────────────────────────────────────────

/// Which end-effector body axis should point toward world +Z (up).
///
/// Combined with position constraints this gives a 5-constraint (4+1) task:
/// 3 position + 2 scalar axis-alignment constraints, leaving 1 null-space DOF
/// (spin around the up axis is free).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpAxis {
    X,
    Y,
    Z,
}

impl UpAxis {
    fn local_vec(self) -> Vector3<f64> {
        match self {
            UpAxis::X => Vector3::new(1.0, 0.0, 0.0),
            UpAxis::Y => Vector3::new(0.0, 1.0, 0.0),
            UpAxis::Z => Vector3::new(0.0, 0.0, 1.0),
        }
    }
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Read EE pose from chain (must call `update_transforms` first).
fn ee_pose(chain: &k::SerialChain<f64>) -> k::nalgebra::Isometry3<f64> {
    chain.end_transform()
}

/// Evaluate the task vector (outputs) and residual for current chain state.
///
/// Task layout:     [p_x, p_y, p_z, a_world_x, a_world_y]
/// Residual layout: [x-p_x, y-p_y, z-p_z, -a_world_x, -a_world_y]
///   (last 2 only when `up_axis` is Some; axis target is world +Z = [0,0,1])
fn task_and_residual(
    chain: &k::SerialChain<f64>,
    target: [f64; 3],
    up_axis: Option<UpAxis>,
) -> (DVector<f64>, DVector<f64>, f64) {
    chain.update_transforms();
    let iso = ee_pose(chain);
    let p = iso.translation.vector;
    let n = if up_axis.is_some() { 5 } else { 3 };

    let mut task = DVector::<f64>::zeros(n);
    let mut res = DVector::<f64>::zeros(n);

    task[0] = p.x;  res[0] = target[0] - p.x;
    task[1] = p.y;  res[1] = target[1] - p.y;
    task[2] = p.z;  res[2] = target[2] - p.z;

    if let Some(ax) = up_axis {
        // We want R_ee * ax_local = world +Z, so a_world.x = 0, a_world.y = 0
        let a = iso.rotation * ax.local_vec();
        task[3] = a.x;  res[3] = -a.x;
        task[4] = a.y;  res[4] = -a.y;
    }
    let pos_err = (res[0].powi(2) + res[1].powi(2) + res[2].powi(2)).sqrt();
    (task, res, pos_err)
}

/// Numerical Jacobian via forward differences (6 FK calls per column).
///
/// Returns J where J[r, i] = ∂task_r / ∂q_i  (Jacobian of *outputs*, not of residual).
fn numerical_jacobian(
    chain: &k::SerialChain<f64>,
    q_now: &[f64; 6],
    task0: &DVector<f64>,
    target: [f64; 3],
    up_axis: Option<UpAxis>,
) -> Result<DMatrix<f64>> {
    const EPS: f64 = 1e-6;
    let n = task0.len();
    let mut j = DMatrix::<f64>::zeros(n, 6);

    for i in 0..6 {
        let mut q_pert = *q_now;
        q_pert[i] = (q_pert[i] + EPS).clamp(LIMITS[i][0], LIMITS[i][1]);
        let mut actual_eps = q_pert[i] - q_now[i];
        // If forward perturbation is zero (at upper limit), try backward
        if actual_eps.abs() < 1e-14 {
            q_pert[i] = (q_now[i] - EPS).clamp(LIMITS[i][0], LIMITS[i][1]);
            actual_eps = q_pert[i] - q_now[i];
            if actual_eps.abs() < 1e-14 {
                continue;
            }
        }
        chain
            .set_joint_positions(&q_pert)
            .map_err(|e| anyhow!("jac perturb {i}: {e}"))?;
        let (task_pert, _, _) = task_and_residual(chain, target, up_axis);
        chain
            .set_joint_positions(q_now)
            .map_err(|e| anyhow!("jac restore {i}: {e}"))?;

        for r in 0..n {
            j[(r, i)] = (task_pert[r] - task0[r]) / actual_eps;
        }
    }
    Ok(j)
}

// ── public API ────────────────────────────────────────────────────────────────

/// Forward kinematics: 6 joint angles (rad) → ee_link pose relative to base_link.
///
/// Returns `([x, y, z] m, [roll, pitch, yaw] rad)`.
pub fn fk(joints: &[f64; 6]) -> Result<([f64; 3], [f64; 3])> {
    let chain = build_chain();
    chain
        .set_joint_positions(joints)
        .map_err(|e| anyhow!("FK set_joint_positions: {e}"))?;
    chain.update_transforms();
    let t = chain.end_transform();
    let p = t.translation.vector;
    let (r, pitch, y) = t.rotation.euler_angles();
    Ok(([p.x, p.y, p.z], [r, pitch, y]))
}

/// Position-only IK (3 constraints) with optional axis-up alignment (5 constraints).
///
/// - `target`: desired end-effector position (metres, relative to base_link).
/// - `up_axis`: if `Some`, keeps that body-frame axis pointing toward world +Z.
///   - `None`  → pure 3-DOF position following (3 null-space DOF).
///   - `Some(Z)` → gripper Z-axis points up, like holding a glass upright.
///   - `Some(X)` → gripper X-axis (forward/approach) points up.
///   - `Some(Y)` → gripper Y-axis points up.
/// - `seed`: initial joint angles; defaults to all zeros.
///
/// Solver: damped-least-squares Jacobian iteration, numerical Jacobian.
/// Converges to within 2 mm position error (and < 0.02 rad axis tilt when axis constraint active).
pub fn ik_pos(
    target: [f64; 3],
    up_axis: Option<UpAxis>,
    seed: Option<[f64; 6]>,
) -> Result<[f64; 6]> {
    const LAMBDA2: f64 = 0.01; // DLS damping²
    const ALPHA: f64 = 0.8;    // step size
    const MAX_ITER: usize = 200;
    const POS_TOL: f64 = 2e-3;   // 2 mm
    const AXIS_TOL: f64 = 0.02;  // ~1.1° (sin of angle between axes)

    let chain = build_chain();
    let mut q: [f64; 6] = seed.unwrap_or([0.0; 6]);
    chain
        .set_joint_positions(&q)
        .map_err(|e| anyhow!("IK seed: {e}"))?;

    let n_res = if up_axis.is_some() { 5 } else { 3 };

    for _iter in 0..MAX_ITER {
        let (task, e, pos_err) = task_and_residual(&chain, target, up_axis);

        let converged = if up_axis.is_some() {
            pos_err < POS_TOL && e[3].abs() < AXIS_TOL && e[4].abs() < AXIS_TOL
        } else {
            pos_err < POS_TOL
        };
        if converged {
            break;
        }

        let j = numerical_jacobian(&chain, &q, &task, target, up_axis)?;

        // DLS: Δq = Jᵀ (J Jᵀ + λ²I)⁻¹ e
        let jjt = &j * j.transpose()
            + DMatrix::<f64>::identity(n_res, n_res) * LAMBDA2;
        let v = jjt
            .lu()
            .solve(&e)
            .ok_or_else(|| anyhow!("IK linear solve failed"))?;
        let dq = j.transpose() * v;

        for i in 0..6 {
            q[i] = (q[i] + ALPHA * dq[i]).clamp(LIMITS[i][0], LIMITS[i][1]);
        }
        chain
            .set_joint_positions(&q)
            .map_err(|e| anyhow!("IK apply: {e}"))?;
    }

    // Final convergence check — position AND axis (when constrained)
    chain.update_transforms();
    let iso = chain.end_transform();
    let p = iso.translation.vector;
    let [tx, ty, tz] = target;
    let err = ((tx - p.x).powi(2) + (ty - p.y).powi(2) + (tz - p.z).powi(2)).sqrt();
    if err > 5e-3 {
        bail!(
            "IK not converged: pos_err={err:.4} m at ({tx:.3},{ty:.3},{tz:.3})"
        );
    }
    if let Some(ax) = up_axis {
        let a = iso.rotation * ax.local_vec();
        let axis_err = (a.x.powi(2) + a.y.powi(2)).sqrt();
        if axis_err > 0.05 {
            bail!(
                "IK axis not converged: axis_err={axis_err:.4} (pos_err={err:.4} m) at ({tx:.3},{ty:.3},{tz:.3})"
            );
        }
    }

    Ok(q)
}

/// Legacy full-pose IK — kept for API compatibility, delegates to `ik_pos`.
/// `roll`/`pitch`/`yaw` are accepted but ignored.
#[allow(dead_code)]
pub fn ik(
    x: f64, y: f64, z: f64,
    _roll: f64, _pitch: f64, _yaw: f64,
    seed: Option<[f64; 6]>,
) -> Result<[f64; 6]> {
    ik_pos([x, y, z], None, seed)
}

/// Log the FK result at q=0 as a startup sanity-check.
/// Expected output: pos≈[0.406, -0.062, 0.210] m.
pub fn log_rest_pose() {
    match fk(&[0.0; 6]) {
        Ok((pos, rpy)) => tracing::info!(
            "arm FK at q=0: pos=[{:.4}, {:.4}, {:.4}] m  rpy=[{:.4}, {:.4}, {:.4}] rad",
            pos[0], pos[1], pos[2],
            rpy[0], rpy[1], rpy[2],
        ),
        Err(e) => tracing::warn!("arm FK at q=0 failed: {e}"),
    }
}

// ── Whole-body IK ─────────────────────────────────────────────────────────────

/// Result of the whole-body IK solver.
///
/// In addition to arm joint angles, the solver produces the required change in
/// the mobile base pose (world frame).  Convert `base_delta` to cmd_vel with
/// [`base_delta_to_cmd_vel`].
#[derive(Debug, Clone)]
pub struct WholeBodySolution {
    pub arm_joints: [f64; 6],
    /// Required base displacement in the **world** frame: [Δx (m), Δy (m), Δθ (rad)].
    pub base_delta: [f64; 3],
}

/// Convert a world-frame base displacement to body-frame cmd_vel.
///
/// `base_theta`: current robot heading (radians, world frame).
/// Returns `(linear_x, angular_z)` — single-shot velocity command.
/// The caller should send a stop after `time_horizon_s` seconds.
pub fn base_delta_to_cmd_vel(
    base_delta: [f64; 3],
    base_theta: f64,
    time_horizon_s: f64,
) -> (f64, f64) {
    let [dx, dy, dtheta] = base_delta;
    let cos_th = base_theta.cos();
    let sin_th = base_theta.sin();
    let forward = cos_th * dx + sin_th * dy;
    let lateral = -sin_th * dx + cos_th * dy;
    // Use atan2 with the true forward magnitude (not clamped positive) so
    // backward-ish displacements produce the correct heading correction.
    let heading_adj = if forward.abs() < 1e-6 && lateral.abs() < 1e-6 {
        0.0
    } else {
        lateral.atan2(forward)
    };
    let angular_z = dtheta + heading_adj;

    let linear_x = (forward / time_horizon_s).clamp(-0.35, 0.35);
    let angular_z = (angular_z / time_horizon_s).clamp(-1.2, 1.2);
    (linear_x, angular_z)
}

/// Compute the task vector (EE pose in world frame) + residual given current arm
/// chain state, base delta increment, and initial base pose.
///
/// Task layout: [p_x, p_y, p_z, a_world_x, a_world_y]  (last 2 optional)
fn world_task(
    chain: &k::SerialChain<f64>,
    db: [f64; 3],
    base_pose: [f64; 3],
    target_world: [f64; 3],
    up_axis: Option<UpAxis>,
) -> (DVector<f64>, DVector<f64>, f64) {
    chain.update_transforms();
    let iso = chain.end_transform();

    let bth = base_pose[2] + db[2];
    let r_world = Rotation3::new(Vector3::new(0.0, 0.0, bth));
    let p_base = iso.translation.vector;
    let p_world = r_world * p_base + Vector3::new(base_pose[0] + db[0], base_pose[1] + db[1], 0.0);

    let n = if up_axis.is_some() { 5 } else { 3 };
    let mut task = DVector::<f64>::zeros(n);
    let mut res = DVector::<f64>::zeros(n);

    task[0] = p_world.x;  res[0] = target_world[0] - p_world.x;
    task[1] = p_world.y;  res[1] = target_world[1] - p_world.y;
    task[2] = p_world.z;  res[2] = target_world[2] - p_world.z;

    if let Some(ax) = up_axis {
        let a_world = r_world * (iso.rotation * ax.local_vec());
        task[3] = a_world.x;  res[3] = -a_world.x;
        task[4] = a_world.y;  res[4] = -a_world.y;
    }
    let pos_err = (res[0].powi(2) + res[1].powi(2) + res[2].powi(2)).sqrt();
    (task, res, pos_err)
}

/// Whole-body IK: solve for arm joints **and** a planar base displacement
/// (`[Δx, Δy, Δθ]` in world frame) so the EE reaches `target_world`.
///
/// The solver uses a 9-DOF numerical Jacobian (`[q1..q6, Δbx, Δby, Δbθ]`).
/// Base DOFs are regularised more heavily than arm DOFs (via `LAMBDA2_BASE`)
/// to keep base movement minimal unless the arm alone cannot reach the target.
///
/// `base_pose`: current base in world frame `[x, y, θ]`.
pub fn ik_whole_body(
    target_world: [f64; 3],
    base_pose: [f64; 3],
    up_axis: Option<UpAxis>,
    seed: Option<[f64; 6]>,
) -> Result<WholeBodySolution> {
    const LAMBDA2_ARM: f64 = 0.01;
    const LAMBDA2_BASE: f64 = 0.25;  // penalise base motion more
    const ALPHA: f64 = 0.7;
    const MAX_ITER: usize = 300;
    const POS_TOL: f64 = 2e-3;
    const AXIS_TOL: f64 = 0.02;
    const EPS: f64 = 1e-6;

    let chain = build_chain();
    let mut q: [f64; 6] = seed.unwrap_or([0.0; 6]);
    chain.set_joint_positions(&q).map_err(|e| anyhow!("WB seed: {e}"))?;

    let mut db = [0.0f64; 3];  // base delta [Δbx, Δby, Δbθ], starts at zero
    let n_res = if up_axis.is_some() { 5 } else { 3 };

    // Per-DOF DLS penalty: first 6 = arm, last 3 = base
    let lambda_per_dof: [f64; 9] = [
        LAMBDA2_ARM, LAMBDA2_ARM, LAMBDA2_ARM,
        LAMBDA2_ARM, LAMBDA2_ARM, LAMBDA2_ARM,
        LAMBDA2_BASE, LAMBDA2_BASE, LAMBDA2_BASE,
    ];

    for _iter in 0..MAX_ITER {
        let (task0, e, pos_err) = world_task(&chain, db, base_pose, target_world, up_axis);
        let converged = if up_axis.is_some() {
            pos_err < POS_TOL && e[3].abs() < AXIS_TOL && e[4].abs() < AXIS_TOL
        } else {
            pos_err < POS_TOL
        };
        if converged { break; }

        // Build 9-DOF Jacobian (n_res × 9)
        let mut j = DMatrix::<f64>::zeros(n_res, 9);

        // Arm columns 0..6 (perturb joint i)
        for i in 0..6 {
            let mut q_plus = q;
            q_plus[i] = (q_plus[i] + EPS).clamp(LIMITS[i][0], LIMITS[i][1]);
            let actual_eps = q_plus[i] - q[i];
            if actual_eps.abs() < 1e-14 { continue; }
            chain.set_joint_positions(&q_plus).map_err(|e| anyhow!("WB jac arm {i}: {e}"))?;
            let (t_plus, _, _) = world_task(&chain, db, base_pose, target_world, up_axis);
            chain.set_joint_positions(&q).map_err(|e| anyhow!("WB jac restore: {e}"))?;
            for r in 0..n_res { j[(r, i)] = (t_plus[r] - task0[r]) / actual_eps; }
        }

        // Base columns 6..9 (perturb Δbx, Δby, Δbθ analytically-friendly but kept numerical)
        let base_eps = [[EPS, 0.0, 0.0], [0.0, EPS, 0.0], [0.0, 0.0, EPS]];
        for (bi, eps_arr) in base_eps.iter().enumerate() {
            let db_plus = [db[0] + eps_arr[0], db[1] + eps_arr[1], db[2] + eps_arr[2]];
            let (t_plus, _, _) = world_task(&chain, db_plus, base_pose, target_world, up_axis);
            for r in 0..n_res { j[(r, 6 + bi)] = (t_plus[r] - task0[r]) / EPS; }
        }

        // DLS with per-DOF regularisation: (JᵀJ + diag(λ)) Δq = Jᵀe
        let jtj = j.transpose() * &j;
        let w = DMatrix::from_diagonal(&DVector::from_iterator(
            9, lambda_per_dof.iter().copied(),
        ));
        let lhs = jtj + w;
        let rhs = j.transpose() * &e;
        let dq_all = lhs.lu().solve(&rhs).ok_or_else(|| anyhow!("WB IK: solve failed"))?;

        for i in 0..6 {
            q[i] = (q[i] + ALPHA * dq_all[i]).clamp(LIMITS[i][0], LIMITS[i][1]);
        }
        for i in 0..3 { db[i] += ALPHA * dq_all[6 + i]; }
        chain.set_joint_positions(&q).map_err(|e| anyhow!("WB apply: {e}"))?;
    }

    // Final convergence check — position AND axis (when constrained)
    let (_, e_final, pos_err) = world_task(&chain, db, base_pose, target_world, up_axis);
    if pos_err > 5e-3 {
        bail!("WB IK not converged: pos_err={pos_err:.4} m");
    }
    if up_axis.is_some() {
        let axis_err = (e_final[3].powi(2) + e_final[4].powi(2)).sqrt();
        if axis_err > 0.05 {
            bail!("WB IK axis not converged: axis_err={axis_err:.4} (pos_err={pos_err:.4} m)");
        }
    }
    Ok(WholeBodySolution { arm_joints: q, base_delta: db })
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fk_rest_pose() {
        let (pos, _rpy) = fk(&[0.0; 6]).expect("FK at q=0");
        let expected = [0.4066, -0.0621, 0.2103];
        for i in 0..3 {
            assert!(
                (pos[i] - expected[i]).abs() < 1e-3,
                "FK[{i}]: got {:.4}, expected {:.4}",
                pos[i],
                expected[i]
            );
        }
    }

    #[test]
    fn ik_pos_only_round_trip() {
        let (tx, ty, tz) = (0.30, 0.0, 0.25);
        let joints = ik_pos([tx, ty, tz], None, None).expect("pos-only IK");
        let (pos, _) = fk(&joints).expect("FK after IK");
        let dist = ((pos[0]-tx).powi(2) + (pos[1]-ty).powi(2) + (pos[2]-tz).powi(2)).sqrt();
        assert!(dist < 5e-3, "pos-only round-trip error {dist:.4} m");
    }

    #[test]
    fn ik_axis_z_up() {
        let joints = ik_pos([0.30, 0.0, 0.25], Some(UpAxis::Z), None).expect("axis-Z IK");
        let (pos, _rpy) = fk(&joints).expect("FK after axis IK");
        // Position converged
        let dist = ((pos[0]-0.30f64).powi(2) + (pos[1]).powi(2) + (pos[2]-0.25f64).powi(2)).sqrt();
        assert!(dist < 5e-3, "axis-Z pos error {dist:.4} m");
        // Z-axis of EE should point up — check via FK chain
        let chain = build_chain();
        chain.set_joint_positions(&joints).unwrap();
        chain.update_transforms();
        let r = chain.end_transform().rotation;
        let z_world = r * Vector3::new(0.0, 0.0, 1.0);
        assert!(z_world.x.abs() < 0.05, "EE Z-axis x component too large: {:.3}", z_world.x);
        assert!(z_world.y.abs() < 0.05, "EE Z-axis y component too large: {:.3}", z_world.y);
    }

    #[test]
    fn ik_unreachable_returns_error() {
        let result = ik_pos([2.0, 2.0, 2.0], None, None);
        assert!(result.is_err(), "expected IK to fail for unreachable target");
    }

    /// config/emotions.yaml arm keyframes — ee z must stay above workspace floor (~ -0.05 m).
    #[test]
    fn emotion_arm_poses_clear_ground() {
        const MIN_Z: f64 = 0.06;
        let poses: &[[f64; 6]] = &[
            [-0.34, -0.78, 0.40, 0.29, 0.02, 0.10],
            [0.20, -0.19, 0.39, 0.24, 0.01, -0.08],
            [0.61, -1.24, 0.49, 0.39, 0.01, -0.34],
            [0.58, -0.39, 0.43, 0.27, 0.01, -0.21],
            [-0.02, -1.25, 0.49, 0.41, 0.02, -0.05],
            [-0.41, -0.74, 0.42, 0.31, 0.03, 0.12],
            [0.70, -0.76, 0.45, 0.30, 0.01, -0.28],
            [-0.86, -0.36, 0.21, 0.10, -0.01, 0.23],
            [0.08, -1.29, 0.68, 0.65, 0.02, -0.10],
            [0.30, -1.38, 0.75, 0.77, 0.01, -0.22],
            [0.18, -1.00, 0.45, 0.36, 0.01, -0.12],
            [0.18, -1.24, 0.63, 0.57, 0.02, -0.15],
            [0.09, -1.42, 0.67, 0.66, 0.02, -0.11],
        ];
        for q in poses {
            let (p, _) = fk(q).expect("FK");
            assert!(
                p[2] >= MIN_Z,
                "ee z={:.4} below {:.2} for q={q:?}",
                p[2],
                MIN_Z
            );
        }
    }
}

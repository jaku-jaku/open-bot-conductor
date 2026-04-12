//! Robot planner — FK/IK kinematics and 2-D path planning for the Maurice arm.
//!
//! ## Crates
//! - [`kinematics`] — Forward kinematics (FK) and Jacobian IK (arm-only + whole-body).
//! - [`planner`] — Occupancy-grid A* + pure-pursuit trajectory controller.

pub mod kinematics;
pub mod planner;

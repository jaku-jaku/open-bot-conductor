//! Leader Arm UDP Sender — reads Dynamixel Protocol 2.0 present positions from a
//! local leader arm and streams them to the robot's `udp_leader_receiver` node.
//!
//! Packet layout matches `udp_leader_receiver.cpp` (38 bytes little-endian).
//!
//! **Actuator order:** `sync_read_u32` returns values in `--servo-ids` order; those are
//! packed as **servo positions 1–6** in the UDP packet (bytes 14–37). The receiver
//! publishes `Float64MultiArray` on `/mars/arm/commands` with `data[0]..=data[5]` =
//! **joint_1..joint_6** on the follower (`arm_config.yaml`: `joint_1.servo_id` … `joint_6.servo_id`,
//! typically `1..=6`). Reorder `--servo-ids` if your leader’s physical chain does not match
//! follower joint numbering (e.g. `--servo-ids 2 1 3 4 5 6` to swap the first two).
//!
//! The follower arm node negates commanded radians for joints 2,3,4,6 **after** receive
//! (`applyLimitsAndConvertToEncoder` in `arm_control.cpp`); the leader does not apply that —
//! it forwards raw present positions so both arms should use the same encoder convention per joint.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use clap::Parser;
use dynamixel2::Bus;

const MAGIC_HEADER: u16 = 0xAA55;
const RESET_MAGIC_HEADER: u16 = 0xAA56;
const ADDR_PRESENT_POSITION: u16 = 132;

const DEFAULT_PORT: u16 = 9999;
const DEFAULT_DEVICE: &str = "/dev/ttyACM0";
const DEFAULT_BAUD: u32 = 1_000_000;
const DEFAULT_FREQ_HZ: f64 = 100.0;

#[derive(Parser, Debug)]
#[command(name = "leader-arm-sender")]
#[command(about = "Stream leader arm Dynamixel positions to the robot via UDP")]
struct Args {
    /// IP address of the robot (Jetson)
    #[arg(long = "robot-ip")]
    robot_ip: String,

    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,

    #[arg(long, default_value = DEFAULT_DEVICE)]
    device: String,

    #[arg(long, default_value_t = DEFAULT_BAUD)]
    baud: u32,

    /// Six Dynamixel IDs in packet order: slot i → follower joint_(i+1) on /mars/arm/commands
    #[arg(long, value_name = "ID", num_args = 6, default_values_t = [1u8, 2, 3, 4, 5, 6])]
    servo_ids: Vec<u8>,

    #[arg(long, default_value_t = DEFAULT_FREQ_HZ)]
    freq: f64,
}

fn build_packet(sequence: u32, positions: &[i32; 6]) -> [u8; 38] {
    let mut buf = [0u8; 38];
    buf[0..2].copy_from_slice(&MAGIC_HEADER.to_le_bytes());
    buf[2..6].copy_from_slice(&sequence.to_le_bytes());
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0;
    buf[6..14].copy_from_slice(&timestamp_ms.to_le_bytes());
    for i in 0..6 {
        buf[14 + i * 4..18 + i * 4].copy_from_slice(&positions[i].to_le_bytes());
    }
    buf
}

fn build_reset_packet(sequence: u32) -> [u8; 6] {
    let mut buf = [0u8; 6];
    buf[0..2].copy_from_slice(&RESET_MAGIC_HEADER.to_le_bytes());
    buf[2..6].copy_from_slice(&sequence.to_le_bytes());
    buf
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    if args.freq <= 0.0 {
        bail!("--freq must be positive");
    }

    let period = Duration::from_secs_f64(1.0 / args.freq);
    let target: SocketAddr = format!("{}:{}", args.robot_ip, args.port)
        .parse()
        .with_context(|| format!("invalid address {}:{}", args.robot_ip, args.port))?;

    eprintln!(
        "Connecting to leader arm on {} at {} baud...",
        args.device, args.baud
    );
    #[cfg(target_os = "macos")]
    if args.device.contains("/dev/tty.") {
        eprintln!(
            "Hint: on macOS prefer /dev/cu.* (call-out) for raw serial; if reads fail, try the matching cu device (replace `tty` with `cu`)."
        );
    }
    let mut bus = Bus::open_with_buffers(&args.device, args.baud, [0u8; 512], [0u8; 512])
        .with_context(|| format!("failed to open Dynamixel bus on {}", args.device))?;

    eprintln!(
        "Connected. Streaming to {} at {} Hz\nPress Ctrl+C to stop.\n",
        target, args.freq
    );
    eprintln!(
        "Actuator order: packet slots [0..5] → follower joint_1..joint_6; leader Dynamixel IDs: {:?}",
        args.servo_ids
    );

    let sock = UdpSocket::bind("0.0.0.0:0").context("UDP bind")?;
    sock.send_to(&build_reset_packet(0), target)
        .context("send reset packet")?;

    let running = Arc::new(AtomicBool::new(true));
    {
        let r = running.clone();
        ctrlc::set_handler(move || {
            r.store(false, Ordering::SeqCst);
        })
        .expect("set Ctrl+C handler");
    }

    let mut sequence: u32 = 1;
    let mut sent: u64 = 0;
    let mut errors: u64 = 0;
    let t_start = Instant::now();

    while running.load(Ordering::SeqCst) {
        let t_loop = Instant::now();

        match bus.sync_read_u32(&args.servo_ids, ADDR_PRESENT_POSITION) {
            Ok(responses) => {
                let positions: [i32; 6] = std::array::from_fn(|i| responses[i].data as i32);
                let packet = build_packet(sequence, &positions);
                sock.send_to(&packet, target)?;
                sequence = sequence.wrapping_add(1);
                sent += 1;

                if sent % 100 == 0 {
                    let elapsed = t_start.elapsed().as_secs_f64();
                    let actual_hz = sent as f64 / elapsed;
                    eprintln!(
                        "  sent={sent}  errors={errors}  actual={actual_hz:.1}Hz  pos={positions:?}"
                    );
                }
            }
            Err(e) => {
                errors += 1;
                if errors == 1 {
                    eprintln!(
                        "Dynamixel sync read failed (no packets will be sent until this succeeds): {e}"
                    );
                } else if errors % 100 == 0 {
                    eprintln!("Dynamixel read still failing: {e} (errors={errors}, sent={sent})");
                }
            }
        }

        if let Some(sleep) = period.checked_sub(t_loop.elapsed()) {
            std::thread::sleep(sleep);
        }
    }

    eprintln!("\nStopped. Sent {sent} packets, {errors} read errors.");
    Ok(())
}

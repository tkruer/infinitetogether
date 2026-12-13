//! fakepeer: a stand-alone fake co-op player for testing the mod's networking with one game.
//! It speaks the same protocol (it-net) and walks in a circle in the Clash in the Clouds hub.
//!
//! ```text
//!   fakepeer host [port]                  listen like a hosting player
//!   fakepeer join <ip> [port]             connect to a host (e.g. the game on this PC)
//!   options: --hash <sha256>  pretend to run a different exe (tests the rejection)
//!            --seconds <n>    quit after n seconds (default: run until Ctrl+C)
//!            --still          stand still instead of walking
//!            --tour           stand, walk, stand, run back, stand, sprint a circle (tests the
//!                             puppet's idle/walk/run/sprint clips and turning), repeating,
//!                             600 units in front of where the other player first looked
//!            --bind <ip>      host only: listen on this address (127.0.0.1 = this PC only)
//! ```

// The rounded constants (6.28318, 1.5708, 57.2958) are the ones the C++ tool used: the paths
// it walks stay exactly the same.
#![allow(clippy::approx_constant)]

use std::io::Write as _;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use it_net::{Phase, protocol};

#[allow(dead_code)] // only the version and the exe hash are needed here
#[path = "../../../src/version.rs"]
mod version;

fn usage() -> ExitCode {
    println!(
        "usage: fakepeer host [port]\n       fakepeer join <ip> [port]\n\
         options: --hash <sha256>  --seconds <n>  --still  --tour  --bind <ip> (host)"
    );
    ExitCode::from(2)
}

/// `atoi`: leading digits, anything else 0.
fn atoi(s: &str) -> i64 {
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or(0)
}

/// Yaw in UE units (65536 per turn) from radians.
fn yaw_units(rad: f32) -> i32 {
    ((rad / 6.28318_f32 * 65536.0) as i32) & 0xFFFF
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        return usage();
    }
    let mode = args[1].as_str();
    let mut ip = String::new();
    let mut port = it_net::DEFAULT_PORT;
    let mut hash = version::EXPECTED_EXE_SHA256.to_owned();
    let mut seconds: u64 = 0;
    let (mut still, mut tour) = (false, false);
    let mut bind = String::new(); // host only: "" = all interfaces

    let mut i = 2;
    match mode {
        "join" => {
            if args.len() < 3 {
                return usage();
            }
            ip.clone_from(&args[i]);
            i += 1;
        }
        "host" => {}
        _ => return usage(),
    }
    if i < args.len() && !args[i].starts_with('-') {
        port = atoi(&args[i]) as u16;
        i += 1;
    }
    while i < args.len() {
        let has_value = i + 1 < args.len();
        match args[i].as_str() {
            "--hash" if has_value => {
                i += 1;
                hash.clone_from(&args[i]);
            }
            "--bind" if has_value => {
                i += 1;
                bind.clone_from(&args[i]);
            }
            "--seconds" if has_value => {
                i += 1;
                seconds = u64::try_from(atoi(&args[i])).unwrap_or(0);
            }
            "--still" => still = true,
            "--tour" => tour = true,
            _ => return usage(),
        }
        i += 1;
    }

    let cfg = it_net::Config {
        mod_version: version::MOD_VERSION.to_owned(),
        exe_hash: hash,
    };
    if !it_net::start(cfg) {
        eprintln!("the network thread failed to start");
        return ExitCode::from(1);
    }
    if mode == "host" {
        it_net::host(port, &bind);
    } else {
        it_net::join(&ip, port);
    }

    // Walk a 400-unit circle around a point in the CitC hub, ~3.3 s per lap.
    let (mut cx, mut cy, mut cz) = (52119.2_f32, -18276.6_f32, 5380.5_f32);
    let r = 400.0_f32;
    let mut centred = false;
    let start = Instant::now();
    let mut next_print = 1000_u64;
    let mut exit_code = 0_u8;
    loop {
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let secs = elapsed_ms as f32 / 1000.0;
        let t = if still { 0.0 } else { secs * 1.9 };
        let mut s = protocol::State {
            has_pawn: true,
            map: "DLCA_Master_P".to_owned(),
            section: 0,
            time_ms: it_net::now_ms(),
            loc: [cx + r * t.cos(), cy + r * t.sin(), cz],
            ..Default::default()
        };
        // Face along the circle: yaw = angle + 90 deg, in UE units.
        s.rot[1] = yaw_units(t + 1.5708);
        if tour && !centred {
            let st0 = it_net::status();
            if st0.has_remote && st0.remote.has_pawn {
                let a = (st0.remote.rot[1] & 0xFFFF) as f32 / 65536.0 * 6.28318;
                cx = st0.remote.loc[0] + 600.0 * a.cos();
                cy = st0.remote.loc[1] + 600.0 * a.sin() + r; // the straight part runs through it
                cz = st0.remote.loc[2];
                centred = true;
                println!("tour centred at ({cx:.0}, {cy:.0}, {cz:.0})");
            }
        }
        if tour {
            // 2 s stand, 3 s walk +X at 180 u/s, 1 s stand, 1.2 s run -X at 450 u/s (back to the
            // start), 1 s stand, then one 400-unit circle at 750 u/s (3.35 s). Yaw = look direction.
            let tt = secs % 11.55;
            let (mut x, mut y) = (cx, cy - r);
            let mut yaw_deg = 90.0_f32;
            if tt < 2.0 {
            } else if tt < 5.0 {
                x += 180.0 * (tt - 2.0);
                yaw_deg = 0.0;
            } else if tt < 6.0 {
                x += 540.0;
                yaw_deg = 0.0;
            } else if tt < 7.2 {
                x += 540.0 - 450.0 * (tt - 6.0);
                yaw_deg = 180.0;
            } else if tt < 8.2 {
                yaw_deg = 180.0;
            } else {
                let a = -1.5708 + (tt - 8.2) * 750.0 / r; // start at (cx, cy - r)
                x = cx + r * a.cos();
                y = cy + r * a.sin();
                yaw_deg = a * 57.2958 + 90.0;
            }
            s.loc = [x - 270.0, y, cz]; // the straight part is centred on the point in front
            s.rot[1] = ((yaw_deg / 360.0 * 65536.0) as i32) & 0xFFFF;
        }
        s.health = 1600.0;
        s.health_max = 1600.0;
        it_net::set_local_state(&s);

        if elapsed_ms >= next_print {
            next_print += 1000;
            let st = it_net::status();
            let mut line = format!(
                "[{:5.1}s] {:<10} {} | ping {} ms | sent {} recv {}",
                elapsed_ms as f64 / 1000.0,
                st.phase.name(),
                st.detail,
                st.ping_ms,
                st.sent,
                st.received
            );
            if st.has_remote {
                let rm = &st.remote;
                line += &format!(
                    " | remote {} pos ({:.0}, {:.0}, {:.0}) yaw {:.0} hp {:.0}/{:.0} age {} ms",
                    rm.map,
                    rm.loc[0],
                    rm.loc[1],
                    rm.loc[2],
                    f64::from(rm.rot[1] & 0xFFFF) * 360.0 / 65536.0,
                    rm.health,
                    rm.health_max,
                    st.remote_age_ms
                );
            }
            println!("{line}");
            let _ = std::io::stdout().flush();
            if st.phase == Phase::Error && mode == "join" {
                exit_code = 3;
            }
        }
        if seconds != 0 && elapsed_ms >= seconds * 1000 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    it_net::shutdown();
    ExitCode::from(exit_code)
}

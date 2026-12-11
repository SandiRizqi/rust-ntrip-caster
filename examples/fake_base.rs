//! Simulated base station for trying a caster without a receiver.
//!
//!   cargo run --example fake_base -- <host:port> <mountpoint> <password> <lat> <lon> <height>
//!
//! Pushes with NTRIP 1 `SOURCE`: a 1005 position every 10 s and MSM7 headers
//! for GPS, GLONASS, Galileo and BeiDou every second. The observations are
//! empty but carry the real time (not usable for RTK); this only exercises the caster and status page.
//! Set FAKE_BASE_STOP_AFTER=<seconds> to stop sending (but stay connected).

use ntrip_caster::{geo, rtcm::testing};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// The epoch field of an MSM message measured at `unix`.
fn epoch(msg_type: u16, unix: i64) -> u64 {
    let gps = unix + 18 - 315_964_800;
    match msg_type {
        1087 => ((((unix + 10_800) / 86_400 + 4).rem_euclid(7) as u64) << 27) | ((unix + 10_800).rem_euclid(86_400) * 1000) as u64,
        1127 => ((gps - 14).rem_euclid(604_800) * 1000) as u64,
        _ => (gps.rem_euclid(604_800) * 1000) as u64,
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() != 6 {
        eprintln!("usage: fake_base <host:port> <mountpoint> <password> <lat> <lon> <height>");
        std::process::exit(2);
    }
    let (lat, lon, h): (f64, f64, f64) = (a[3].parse().unwrap(), a[4].parse().unwrap(), a[5].parse().unwrap());
    let stop_after = std::env::var("FAKE_BASE_STOP_AFTER").ok().and_then(|s| s.parse::<u64>().ok());
    let mut s = TcpStream::connect(&a[0]).expect("connect");
    write!(s, "SOURCE {} /{}\r\nSource-Agent: NTRIP fake_base\r\n\r\n", a[2], a[1]).unwrap();
    let mut reply = [0u8; 64];
    let n = s.read(&mut reply).unwrap_or(0);
    let reply = String::from_utf8_lossy(&reply[..n]);
    if !reply.starts_with("ICY 200 OK") {
        eprintln!("caster refused: {}", reply.trim());
        std::process::exit(1);
    }
    eprintln!("connected to {} as {}", a[0], a[1]);
    let ecef = geo::to_ecef(lat, lon, h);
    let started = Instant::now();
    for second in 0u64.. {
        if stop_after.is_some_and(|t| started.elapsed().as_secs() >= t) {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let now = ntrip_caster::state::unix_now() as i64;
        let mut out = Vec::new();
        if second % 10 == 0 {
            out.extend(testing::msg_1005(1, ecef));
        }
        for (t, n) in [(1077, 9), (1087, 6), (1097, 7), (1127, 10)] {
            out.extend(testing::msm_at(t, n, epoch(t, now)));
        }
        if s.write_all(&out).is_err() {
            eprintln!("caster closed the connection");
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

//! Simulated base station for trying a caster without a receiver.
//!
//!   cargo run --example fake_base -- <host:port> <mountpoint> <password> <lat> <lon> <height>
//!
//! Pushes with NTRIP 1 `SOURCE`: a 1005 position every 10 s and MSM7 headers
//! for GPS, GLONASS, Galileo and BeiDou every second. The observations are
//! empty (not usable for RTK); this only exercises the caster and status page.
//! Set FAKE_BASE_STOP_AFTER=<seconds> to stop sending (but stay connected).

use ntrip_caster::{geo, rtcm};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

struct Bits(Vec<u8>, usize);

impl Bits {
    fn put(&mut self, v: u64, len: usize) {
        for k in (0..len).rev() {
            if self.1.is_multiple_of(8) {
                self.0.push(0);
            }
            let last = self.0.len() - 1;
            self.0[last] |= (((v >> k) & 1) as u8) << (7 - self.1 % 8);
            self.1 += 1;
        }
    }
    fn put_signed(&mut self, v: i64, len: usize) {
        self.put(v as u64 & ((1u64 << len) - 1), len);
    }
}

fn msg_1005(ecef: [f64; 3]) -> Vec<u8> {
    let mut b = Bits(Vec::new(), 0);
    b.put(1005, 12);
    b.put(1, 12);
    b.put(0, 6);
    b.put(0b1110, 4);
    b.put_signed((ecef[0] * 1e4).round() as i64, 38);
    b.put(0, 2);
    b.put_signed((ecef[1] * 1e4).round() as i64, 38);
    b.put(0, 2);
    b.put_signed((ecef[2] * 1e4).round() as i64, 38);
    rtcm::frame(&b.0)
}

fn msm(msg_type: u16, sats: u32) -> Vec<u8> {
    let mut b = Bits(Vec::new(), 0);
    b.put(msg_type as u64, 12);
    b.put(1, 12);
    b.put(0, 30 + 1 + 3 + 7 + 2 + 2 + 1 + 3);
    b.put(u64::MAX << (64 - sats), 64);
    b.put(1 << 31, 32);
    for _ in 0..(sats as usize * 4) {
        b.put(0, 8);
    }
    rtcm::frame(&b.0)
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
        let mut out = Vec::new();
        if second % 10 == 0 {
            out.extend(msg_1005(ecef));
        }
        for (t, n) in [(1077, 9), (1087, 6), (1097, 7), (1127, 10)] {
            out.extend(msm(t, n));
        }
        if s.write_all(&out).is_err() {
            eprintln!("caster closed the connection");
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

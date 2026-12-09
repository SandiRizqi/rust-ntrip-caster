//! Real sockets: fake bases push RTCM, fake rovers (RTKLIB-style) pull it.

use base64::Engine;
use ntrip_caster::config::{hash_password, Config};
use ntrip_caster::rtcm;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

struct Caster {
    _rt: tokio::runtime::Runtime,
    ntrip: SocketAddr,
    web: SocketAddr,
}

fn start(name: &str) -> Caster {
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let text = format!(
        "[server]\nntrip_listen = \"127.0.0.1:0\"\nweb_listen = \"127.0.0.1:0\"\ndata_dir = {dir:?}\ncaster_name = \"Test RTK\"\n\
         [admin]\nusername = \"admin\"\npassword = \"{}\"\n\
         [[base]]\nmountpoint = \"KBN01\"\nname = \"Kebun Satu\"\nlat = -0.5\nlon = 117.1\npassword = \"{}\"\n\
         [[base]]\nmountpoint = \"KBN02\"\nlat = -1.5\nlon = 113.9\nusername = \"b2\"\npassword = \"{}\"\n\
         [[rover]]\nusername = \"andi\"\npassword = \"{}\"\n",
        hash_password("admin-pw"),
        hash_password("base1"),
        hash_password("base2"),
        hash_password("rover-pw"),
    );
    let config = Config::parse(&text).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let running = rt.block_on(ntrip_caster::start(config)).unwrap();
    Caster { ntrip: running.ntrip_addr, web: running.web_addr, _rt: rt }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s
}

fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

/// Reads until `pred` holds on the bytes so far (or 5 s pass).
fn read_until(s: &mut TcpStream, pred: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pred(&out) && Instant::now() < deadline {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn http_get(addr: SocketAddr, path: &str, auth: Option<&str>) -> String {
    let mut s = connect(addr);
    let auth = auth.map(|a| format!("Authorization: Basic {}\r\n", b64(a))).unwrap_or_default();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{auth}\r\n").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

fn sample_stream() -> Vec<u8> {
    let mut v = rtcm::frame(&[0x3E, 0xD0, 0x00, 0x01]); // type 1005-ish header only
    v.extend(rtcm::frame(&[0x43, 0x50, 0x12, 0x34, 0x56])); // type 1077 header bytes
    v
}

fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn ntrip1_base_to_rtklib_rover() {
    let c = start("v1");

    // Base: NTRIP 1 SOURCE.
    let mut base = connect(c.ntrip);
    base.write_all(b"SOURCE base1 /KBN01\r\nSource-Agent: NTRIP Emlid\r\n\r\n").unwrap();
    let reply = read_until(&mut base, |b| contains(b, b"\r\n\r\n"));
    assert!(reply.starts_with(b"ICY 200 OK"), "{}", String::from_utf8_lossy(&reply));

    // The sourcetable only lists bases that send data.
    base.write_all(&sample_stream()).unwrap();
    let table = wait_for(|| {
        let mut s = connect(c.ntrip);
        s.write_all(b"GET / HTTP/1.0\r\nUser-Agent: NTRIP Terestria/1.0\r\nNtrip-Version: Ntrip/1.0\r\n\r\n").unwrap();
        let t = String::from_utf8_lossy(&read_until(&mut s, |b| contains(b, b"ENDSOURCETABLE"))).into_owned();
        t.contains("STR;KBN01;").then_some(t)
    });
    assert!(table.starts_with("SOURCETABLE 200 OK"));
    assert!(table.contains("STR;KBN01;Kebun Satu;RTCM 3.2;"));
    assert!(table.contains(";-0.50;117.10;0;0;"));
    assert!(!table.contains("KBN02"), "offline base must not be listed");

    // Rover like RTKLIB: NTRIP 1 GET with Basic auth, sends GGA.
    let mut rover = connect(c.ntrip);
    write!(rover, "GET /KBN01 HTTP/1.0\r\nUser-Agent: NTRIP RTKLIB/2.4.3\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:rover-pw")).unwrap();
    let ok = read_until(&mut rover, |b| contains(b, b"\r\n\r\n"));
    assert_eq!(ok, b"ICY 200 OK\r\n\r\n");
    let gga = "GPGGA,010203.00,0036.000,S,11706.000,E,1,10,0.8,40.0,M,0.0,M,,";
    let sum = gga.bytes().fold(0u8, |a, b| a ^ b);
    write!(rover, "${gga}*{sum:02X}\r\n").unwrap();

    std::thread::sleep(Duration::from_millis(200));
    let payload = sample_stream();
    base.write_all(&payload).unwrap();
    let got = read_until(&mut rover, |b| b.len() >= payload.len());
    assert_eq!(got, payload, "rover must get the exact base bytes");

    // Status page: login required, then shows the base online with one rover.
    assert!(http_get(c.web, "/api/status", None).starts_with("HTTP/1.1 401"));
    assert!(http_get(c.web, "/api/status", Some("admin:wrong")).starts_with("HTTP/1.1 401"));
    assert!(http_get(c.web, "/healthz", None).ends_with("ok\n"));
    let status = wait_for(|| {
        let r = http_get(c.web, "/api/status", Some("admin:admin-pw"));
        let body = r.split("\r\n\r\n").nth(1)?.to_string();
        let v: serde_json::Value = serde_json::from_str(&body).ok()?;
        v["rovers"][0]["distance_km"].is_number().then_some(v)
    });
    let kbn01 = status["bases"].as_array().unwrap().iter().find(|b| b["mountpoint"] == "KBN01").unwrap();
    assert_eq!(kbn01["status"], "online");
    assert_eq!(kbn01["rovers"], 1);
    assert_eq!(status["rovers"][0]["username"], "andi");
    let d = status["rovers"][0]["distance_km"].as_f64().unwrap();
    assert!((d - 11.1).abs() < 0.5, "rover ~0.1° south of the base, got {d} km");
    let page = http_get(c.web, "/", Some("admin:admin-pw"));
    assert!(page.contains("RTK Base Status"));

    // Base leaves → rover is disconnected and the base shows offline.
    drop(base);
    let rest = read_until(&mut rover, |_| false);
    assert!(rest.is_empty());
    wait_for(|| {
        let r = http_get(c.web, "/api/status", Some("admin:admin-pw"));
        r.contains("\"status\":\"offline\"").then_some(())
    });
}

#[test]
fn ntrip2_chunked_base_to_ntrip2_rover() {
    let c = start("v2");
    let mut base = connect(c.ntrip);
    write!(
        base,
        "POST /KBN02 HTTP/1.1\r\nHost: x\r\nNtrip-Version: Ntrip/2.0\r\nAuthorization: Basic {}\r\nTransfer-Encoding: chunked\r\n\r\n",
        b64("b2:base2")
    )
    .unwrap();
    let reply = read_until(&mut base, |b| contains(b, b"\r\n\r\n"));
    assert!(reply.starts_with(b"HTTP/1.1 200 OK"), "{}", String::from_utf8_lossy(&reply));

    let mut rover = connect(c.ntrip);
    // Before the base sends anything the mountpoint is already open.
    write!(rover, "GET /KBN02 HTTP/1.1\r\nNtrip-Version: Ntrip/2.0\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:rover-pw")).unwrap();
    let head = read_until(&mut rover, |b| contains(b, b"\r\n\r\n"));
    let head = String::from_utf8_lossy(&head).into_owned();
    assert!(head.starts_with("HTTP/1.1 200 OK") && head.contains("Transfer-Encoding: chunked"), "{head}");

    std::thread::sleep(Duration::from_millis(200));
    let payload = sample_stream();
    let mut body = format!("{:x}\r\n", payload.len()).into_bytes();
    body.extend_from_slice(&payload);
    body.extend_from_slice(b"\r\n");
    // Split the chunked body across writes.
    base.write_all(&body[..3]).unwrap();
    base.flush().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    base.write_all(&body[3..]).unwrap();

    let got = read_until(&mut rover, |b| contains(b, &payload));
    assert!(contains(&got, &payload), "rover chunk must carry the payload");
    assert!(got.starts_with(format!("{:X}\r\n", payload.len()).as_bytes()));
}

#[test]
fn wrong_passwords_are_refused() {
    let c = start("auth");
    let mut base = connect(c.ntrip);
    base.write_all(b"SOURCE nope /KBN01\r\n\r\n").unwrap();
    assert_eq!(read_until(&mut base, |b| b.ends_with(b"\r\n")), b"ERROR - Bad Password\r\n");

    let mut v2 = connect(c.ntrip);
    write!(v2, "POST /KBN02 HTTP/1.1\r\nNtrip-Version: Ntrip/2.0\r\nAuthorization: Basic {}\r\n\r\n", b64("other:base2")).unwrap();
    assert!(read_until(&mut v2, |b| contains(b, b"\r\n\r\n")).starts_with(b"HTTP/1.1 401"));

    let mut ok_base = connect(c.ntrip);
    ok_base.write_all(b"SOURCE base1 /KBN01\r\n\r\n").unwrap();
    read_until(&mut ok_base, |b| contains(b, b"\r\n\r\n"));

    let mut rover = connect(c.ntrip);
    write!(rover, "GET /KBN01 HTTP/1.0\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:bad")).unwrap();
    assert!(read_until(&mut rover, |b| contains(b, b"\r\n\r\n")).starts_with(b"HTTP/1.0 401"));

    let mut anon = connect(c.ntrip);
    anon.write_all(b"GET /KBN01 HTTP/1.0\r\n\r\n").unwrap();
    assert!(read_until(&mut anon, |b| contains(b, b"\r\n\r\n")).starts_with(b"HTTP/1.0 401"));
}

#[test]
fn reconnecting_base_replaces_the_old_connection() {
    let c = start("replace");
    let mut first = connect(c.ntrip);
    first.write_all(b"SOURCE base1 /KBN01\r\n\r\n").unwrap();
    read_until(&mut first, |b| contains(b, b"\r\n\r\n"));

    let mut rover = connect(c.ntrip);
    write!(rover, "GET /KBN01 HTTP/1.0\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:rover-pw")).unwrap();
    read_until(&mut rover, |b| contains(b, b"\r\n\r\n"));

    // The old connection stays open (half-open link) while a new one arrives.
    let mut second = connect(c.ntrip);
    second.write_all(b"SOURCE base1 /KBN01\r\n\r\n").unwrap();
    assert!(read_until(&mut second, |b| contains(b, b"\r\n\r\n")).starts_with(b"ICY 200 OK"));

    // The rover of the old stream is dropped within a few seconds and can reconnect.
    let start = Instant::now();
    let rest = read_until(&mut rover, |_| false);
    assert!(rest.is_empty());
    assert!(start.elapsed() < Duration::from_secs(4), "old stream closed after {:?}", start.elapsed());

    let mut again = connect(c.ntrip);
    write!(again, "GET /KBN01 HTTP/1.0\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:rover-pw")).unwrap();
    read_until(&mut again, |b| contains(b, b"\r\n\r\n"));
    std::thread::sleep(Duration::from_millis(200));
    let payload = sample_stream();
    second.write_all(&payload).unwrap();
    assert_eq!(read_until(&mut again, |b| b.len() >= payload.len()), payload);
}

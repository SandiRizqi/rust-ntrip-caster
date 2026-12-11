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
    running: ntrip_caster::Running,
}

fn start(name: &str) -> Caster {
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    start_in(&dir)
}

fn start_in(dir: &std::path::Path) -> Caster {
    start_with(dir, |_| {})
}

fn start_with(dir: &std::path::Path, adjust: impl FnOnce(&mut Config)) -> Caster {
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
    let mut config = Config::parse(&text).unwrap();
    adjust(&mut config);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let running = rt.block_on(ntrip_caster::start(config)).unwrap();
    Caster { ntrip: running.ntrip_addrs[0], web: running.web_addr, running, _rt: rt }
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
    assert!(page.contains("RTK Base Status") && page.contains("Download a time range"));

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

fn status(c: &Caster) -> serde_json::Value {
    let r = http_get(c.web, "/api/status", Some("admin:admin-pw"));
    serde_json::from_str(r.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

fn http_body(addr: SocketAddr, path: &str) -> (String, Vec<u8>) {
    let mut s = connect(addr);
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {}\r\n\r\n", b64("admin:admin-pw")).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    (String::from_utf8_lossy(&out[..end]).into_owned(), out[end..].to_vec())
}

#[test]
fn records_raw_rtcm_and_keeps_history_across_restart() {
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c = start_in(&dir);

    let mut base = connect(c.ntrip);
    base.write_all(b"SOURCE base1 /KBN01\r\n\r\n").unwrap();
    read_until(&mut base, |b| contains(b, b"\r\n\r\n"));
    let payload = sample_stream();
    base.write_all(&payload).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    base.write_all(&payload).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    drop(base); // the recorder flushes and reports the final size

    let want = payload.len() * 2;
    let listing = wait_for(|| {
        let (_, body) = http_body(c.web, "/api/raw?mount=KBN01");
        let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
        (v["days"][0]["bytes"].as_u64() == Some(want as u64)).then_some(v)
    });
    let day = listing["days"][0]["day"].as_str().unwrap().to_string();
    let hour = listing["days"][0]["hours"][0]["hour"].as_i64().unwrap();

    let (head, body) = http_body(c.web, &format!("/raw/KBN01/{day}.rtcm3"));
    assert!(head.starts_with("HTTP/1.1 200") && head.contains("attachment; filename=\"KBN01_"), "{head}");
    assert_eq!(body, [payload.clone(), payload.clone()].concat(), "download is the exact stream");
    let (_, hour_body) = http_body(c.web, &format!("/raw/KBN01/{day}/{hour:02}.rtcm3"));
    assert_eq!(hour_body.len(), want);
    assert!(http_body(c.web, "/raw/KBN02/2026-01-01.rtcm3").0.starts_with("HTTP/1.1 404"));
    assert!(http_body(c.web, "/raw/NOPE/2026-01-01.rtcm3").0.starts_with("HTTP/1.1 404"));
    assert!(http_get(c.web, &format!("/raw/KBN01/{day}.rtcm3"), None).starts_with("HTTP/1.1 401"));
    wait_for(|| (status(&c)["bases"][0]["status"] == "offline").then_some(()));

    // Rover session is stored when it ends.
    let mut base = connect(c.ntrip);
    base.write_all(b"SOURCE base1 /KBN01\r\n\r\n").unwrap();
    read_until(&mut base, |b| contains(b, b"\r\n\r\n"));
    let mut rover = connect(c.ntrip);
    write!(rover, "GET /KBN01 HTTP/1.0\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:rover-pw")).unwrap();
    read_until(&mut rover, |b| contains(b, b"\r\n\r\n"));
    drop(rover);
    let sessions = wait_for(|| {
        let (_, body) = http_body(c.web, "/api/rover-sessions");
        let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
        (v.as_array()?.len() == 1).then_some(v)
    });
    assert_eq!(sessions[0]["username"], "andi");
    drop(base);
    wait_for(|| (status(&c)["bases"][0]["status"] == "offline").then_some(()));
    std::thread::sleep(Duration::from_millis(300)); // let the writer commit
    drop(c);

    // Restart on the same data folder.
    let c = start_in(&dir);
    let s = status(&c);
    let kbn01 = s["bases"].as_array().unwrap().iter().find(|b| b["mountpoint"] == "KBN01").unwrap();
    assert_eq!(kbn01["status"], "offline", "known base, not \"never connected\"");
    assert!(kbn01["last_seen"].is_number());
    let kinds: Vec<&str> = s["events"].as_array().unwrap().iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"base_disconnected") && kinds.iter().filter(|k| **k == "caster_started").count() == 2, "{kinds:?}");
    let (_, body) = http_body(c.web, "/api/raw?mount=KBN01");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["days"][0]["bytes"].as_u64(), Some(want as u64));
    let (_, body) = http_body(c.web, "/api/rover-sessions");
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()[0]["username"], "andi");
}

type Objects = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>;

/// Minimal S3: stores PUT bodies, serves GETs; refuses unsigned requests and
/// everything while `down`.
fn fake_s3(down: std::sync::Arc<std::sync::atomic::AtomicBool>) -> (SocketAddr, Objects) {
    let objects = Objects::default();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let store = objects.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (mut buf, mut b) = (Vec::new(), [0u8; 4096]);
            let head_end = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                match s.read(&mut b) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&b[..n]),
                    _ => break 0,
                }
            };
            if head_end == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
            let path = String::from_utf8_lossy(&buf[..head_end]).split(' ').nth(1).unwrap().to_string();
            let len: usize = head.split("content-length: ").nth(1).and_then(|t| t.split('\r').next()).map_or(0, |n| n.parse().unwrap());
            while buf.len() < head_end + len {
                let n = s.read(&mut b).unwrap();
                buf.extend_from_slice(&b[..n]);
            }
            let signed = head.contains("authorization: aws4-hmac-sha256 credential=testkey/");
            let (status, body) = if down.load(std::sync::atomic::Ordering::SeqCst) || !signed {
                ("403 Forbidden", b"<Error><Code>AccessDenied</Code></Error>".to_vec())
            } else if head.starts_with("put ") {
                store.lock().unwrap().insert(path, buf[head_end..].to_vec());
                ("200 OK", Vec::new())
            } else {
                match store.lock().unwrap().get(&path) {
                    Some(v) => ("200 OK", v.clone()),
                    None => ("404 Not Found", Vec::new()),
                }
            };
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(&body);
        }
    });
    (addr, objects)
}

#[test]
fn archives_closed_hours_to_s3_and_downloads_them_back() {
    use ntrip_caster::db::{DbOp, RawFile};
    use std::sync::atomic::{AtomicBool, Ordering};
    std::env::set_var("AWS_ACCESS_KEY_ID", "TESTKEY");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "test-secret");
    let down = std::sync::Arc::new(AtomicBool::new(true));
    let (s3, objects) = fake_s3(down.clone());
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-s3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Set after parsing: the config file refuses local endpoints (SSRF check).
    let c = start_with(&dir, |cfg| {
        cfg.s3 = Some(ntrip_caster::config::S3 {
            bucket: "rtk".into(),
            region: "ap-southeast-3".into(),
            prefix: "raw/".into(),
            endpoint: Some(format!("http://{s3}")),
            local_retention_days: 7,
            retention_days: 1825,
        })
    });
    let (hub, db) = (c.running.hub.clone(), c.running.db.clone());
    let client = hub.s3.clone().unwrap();

    // 2026-01-05 03:00 and 04:00 UTC: long past the 7 days kept on the server.
    let day = ntrip_caster::timeutil::parse_day("2026-01-05").unwrap() / 3600;
    let contents: [Vec<u8>; 2] = [b"hour three ".repeat(9000), b"hour four".to_vec()];
    let mut ops = Vec::new();
    for (i, data) in contents.iter().enumerate() {
        let hour = day + 3 + i as i64;
        let rel = ntrip_caster::recorder::relative_path("KBN01", hour);
        let abs = dir.join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, data).unwrap();
        ops.push(DbOp::RawFile(RawFile::recording("KBN01", hour, rel, data.len() as u64)));
    }
    c._rt.block_on(db.apply(ops)).unwrap();
    let local = dir.join("raw/KBN01/2026-01-05");

    // S3 refuses: nothing may be deleted from this server.
    c._rt.block_on(ntrip_caster::s3::upload_pass(&hub, &db, &client));
    assert_eq!(std::fs::read_dir(&local).unwrap().count(), 2);
    let st = http_get(c.web, "/api/status", Some("admin:admin-pw"));
    assert!(st.contains("AccessDenied"), "{st}");
    assert!(st.contains("\"pending\":2"), "{st}");

    // S3 is back: uploaded, then removed here.
    down.store(false, Ordering::SeqCst);
    c._rt.block_on(ntrip_caster::s3::upload_pass(&hub, &db, &client));
    assert_eq!(objects.lock().unwrap().get("/rtk/raw/KBN01/2026-01-05/KBN01_20260105_0300.rtcm3"), Some(&contents[0]));
    assert_eq!(objects.lock().unwrap().len(), 2);
    assert!(!local.exists());

    // Still listed, and the day download is the same bytes, now from S3.
    let list = http_get(c.web, "/api/raw?mount=KBN01", Some("admin:admin-pw"));
    assert!(list.contains("2026-01-05") && list.contains("\"in_s3\":2"), "{list}");
    let got = http_get(c.web, "/raw/KBN01/2026-01-05.rtcm3", Some("admin:admin-pw"));
    let body = got.split_once("\r\n\r\n").unwrap().1;
    assert_eq!(body.as_bytes(), contents.concat());

    // Archive unreachable: a clear error, not a truncated file.
    down.store(true, Ordering::SeqCst);
    assert!(http_get(c.web, "/raw/KBN01/2026-01-05.rtcm3", Some("admin:admin-pw")).starts_with("HTTP/1.1 502"));
}

type Logins = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// Stand-in for `POST /mobile/loginldap/` on gis-backend: "siti"/"p@ss:word"
/// is the only account. While `down` it answers 500, like an LDAP outage.
fn fake_django(down: std::sync::Arc<std::sync::atomic::AtomicBool>) -> (String, Logins) {
    let seen = Logins::default();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mobile/loginldap/", l.local_addr().unwrap());
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 4096];
            let body = loop {
                let n = s.read(&mut b).unwrap_or(0);
                buf.extend_from_slice(&b[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if n == 0 || text.split_once("\r\n\r\n").is_some_and(|(_, b)| b.ends_with('}')) {
                    break text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
                }
            };
            let head = String::from_utf8_lossy(&buf).to_lowercase();
            assert!(head.starts_with("post /mobile/loginldap/ ") && head.contains("content-type: application/json"), "{head}");
            log.lock().unwrap().push(body.clone());
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            let (status, reply) = if down.load(std::sync::atomic::Ordering::SeqCst) {
                ("500 Internal Server Error", r#"{"message":"LDAP error: socket"}"#)
            } else if v["username"] == "siti" && v["password"] == "p@ss:word" {
                ("200 OK", r#"{"message":"Login successful","username":"siti","scope":[1],"token":"abc"}"#)
            } else {
                ("401 Unauthorized", r#"{"message":"Invalid credentials"}"#)
            };
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
        }
    });
    (url, seen)
}

fn rover_status(addr: SocketAddr, mount: &str, account: &str) -> String {
    let mut s = connect(addr);
    write!(s, "GET /{mount} HTTP/1.0\r\nUser-Agent: NTRIP RTKLIB/2.4.3\r\nAuthorization: Basic {}\r\n\r\n", b64(account)).unwrap();
    let got = read_until(&mut s, |b| contains(b, b"\r\n"));
    String::from_utf8_lossy(&got).lines().next().unwrap_or("").to_string()
}

#[test]
fn rovers_log_in_with_their_terestria_account() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let down = std::sync::Arc::new(AtomicBool::new(false));
    let (url, seen) = fake_django(down.clone());
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-django-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c = start_with(&dir, |cfg| cfg.django = Some(ntrip_caster::config::Django { login_url: url }));
    let mut base = connect(c.ntrip);
    base.write_all(b"SOURCE base1 /KBN01\r\n\r\n").unwrap();
    read_until(&mut base, |b| contains(b, b"\r\n\r\n"));

    // Same normalisation as the Terestria login: the name is not case sensitive.
    assert_eq!(rover_status(c.ntrip, "KBN01", "Siti:p@ss:word"), "ICY 200 OK");
    assert_eq!(rover_status(c.ntrip, "KBN01", "siti:p@ss:word"), "ICY 200 OK");
    assert_eq!(seen.lock().unwrap().len(), 1, "a known account is not asked again");

    // RTKLIB reconnects with the same wrong password over and over; the office
    // account must not be locked by that.
    for _ in 0..15 {
        assert_eq!(rover_status(c.ntrip, "KBN01", "budi:salah"), "HTTP/1.0 401 Unauthorized");
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    // ...and others behind the same address still get in.
    assert_eq!(rover_status(c.ntrip, "KBN01", "siti:p@ss:word"), "ICY 200 OK");

    // Login service down: known accounts keep working, unknown ones are told
    // the service is the problem, not their password.
    down.store(true, Ordering::SeqCst);
    assert_eq!(rover_status(c.ntrip, "KBN01", "siti:p@ss:word"), "ICY 200 OK");
    assert!(rover_status(c.ntrip, "KBN01", "ani:rahasia").starts_with("HTTP/1.0 503"));
    let st = status(&c);
    assert_eq!(st["login"]["django"], true);
    assert!(st["login"]["last_error"]["error"].as_str().unwrap().contains("500"), "{}", st["login"]);

    // Terestria accounts never open the status page; nothing is written to disk.
    assert!(http_get(c.web, "/", Some("siti:p@ss:word")).starts_with("HTTP/1.1 401"));
    assert!(!dir.join("users-cache.json").exists());
    assert!(!st.to_string().contains("p@ss"));
}

fn gga(lat: f64, lon: f64) -> String {
    let dm = |v: f64, w: usize| format!("{:0w$}{:07.4}", v.abs() as u32, v.abs().fract() * 60.0);
    let body = format!(
        "GPGGA,010203.00,{},{},{},{},1,08,1.0,50.0,M,0.0,M,,",
        dm(lat, 2), if lat < 0.0 { "S" } else { "N" }, dm(lon, 3), if lon < 0.0 { "W" } else { "E" }
    );
    format!("${body}*{:02X}\r\n", body.bytes().fold(0u8, |a, b| a ^ b))
}

/// A base that sends its position and one observation every 100 ms until dropped.
struct Base(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Base {
    fn start(addr: SocketAddr, mount: &str, password: &str, station: u16, lat: f64, lon: f64) -> Base {
        let mut s = connect(addr);
        write!(s, "SOURCE {password} /{mount}\r\n\r\n").unwrap();
        assert!(read_until(&mut s, |b| contains(b, b"\r\n\r\n")).starts_with(b"ICY 200 OK"));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            // The position only once, like a base that sends it every 30 s.
            let _ = s.write_all(&rtcm::testing::msg_1005(station, ntrip_caster::geo::to_ecef(lat, lon, 50.0)));
            while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = s.write_all(&rtcm::testing::msm(1077, station as u32));
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        Base(stop)
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn nearest_mountpoint_follows_the_rover_and_survives_a_lost_base() {
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-nearest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c = start_with(&dir, |cfg| cfg.server.nearest_hold_secs = 1);

    // Listed even while no base is online, in the form Terestria recognises.
    let mut s = connect(c.ntrip);
    s.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    let table = String::from_utf8_lossy(&read_until(&mut s, |b| contains(b, b"ENDSOURCETABLE"))).into_owned();
    let line = table.lines().find(|l| l.starts_with("STR;Nearest-rtcm3;")).unwrap();
    let f: Vec<&str> = line.split(';').collect();
    assert!(f[3].starts_with("RTCM 3") && f[11] == "1" && f[12] == "0", "{line}");

    assert_eq!(rover_status(c.ntrip, "Nearest-rtcm3", "andi:bad"), "HTTP/1.0 401 Unauthorized");
    assert_eq!(rover_status(c.ntrip, "KBN01", "andi:bad"), "HTTP/1.0 401 Unauthorized", "also while the base is offline");
    assert!(rover_status(c.ntrip, "KBN01", "andi:rover-pw").starts_with("SOURCETABLE"));

    // Accepted before any base is online; nothing is sent until the GGA.
    let mut rover = connect(c.ntrip);
    write!(rover, "GET /Nearest-rtcm3 HTTP/1.0\r\nAuthorization: Basic {}\r\n\r\n", b64("andi:rover-pw")).unwrap();
    assert_eq!(read_until(&mut rover, |b| contains(b, b"\r\n\r\n")), b"ICY 200 OK\r\n\r\n");
    let far = Base::start(c.ntrip, "KBN02", "base2", 2, -1.5, 113.9);
    let near = Base::start(c.ntrip, "KBN01", "base1", 1, -0.5, 117.1);
    let online = |m: &str| {
        let s = status(&c);
        s["bases"].as_array().unwrap().iter().any(|b| b["mountpoint"] == m && b["status"] == "online" && b["position"].is_object())
    };
    wait_for(|| (online("KBN01") && online("KBN02")).then_some(()));
    rover.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
    assert!(read_until(&mut rover, |b| !b.is_empty()).is_empty(), "no position yet, so no base");
    rover.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    rover.write_all(gga(-0.6, 117.0).as_bytes()).unwrap();
    let mut scanner = rtcm::Scanner::default();
    let mut frames = scanner.push(&read_until(&mut rover, |b| b.len() > 200));
    assert_eq!(frames[0].msg_type, 1005, "the station position comes before any observation");
    let at = |f: &rtcm::Frame| rtcm::station_position(f).map(|p| p.station_id);
    assert_eq!(at(&frames[0]), Some(1));
    assert!(frames.len() > 2 && frames[1..].iter().all(|f| f.msg_type == 1077));
    let s = status(&c);
    assert_eq!((&s["rovers"][0]["mountpoint"], &s["rovers"][0]["nearest"]), (&"KBN01".into(), &true.into()));

    // Its base goes away: the same connection carries on with the other one.
    drop(near);
    frames.clear();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !frames.iter().any(|f| at(f) == Some(2)) {
        frames.extend(scanner.push(&read_until(&mut rover, |b| !b.is_empty())));
    }
    let i = frames.iter().position(|f| at(f) == Some(2)).expect("moved to the other base");
    let sats = |f: &rtcm::Frame| rtcm::msm_satellites(f).map(|(n, _)| n);
    assert!(frames[..i].iter().all(|f| sats(f) != Some(2)), "no observation of the new base before its position");
    assert_eq!(status(&c)["rovers"][0]["mountpoint"], "KBN02");
    drop(far);
}

/// Joins a chunked HTTP body; `None` when the final chunk is missing.
fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let n = usize::from_str_radix(std::str::from_utf8(&b[..eol]).ok()?, 16).ok()?;
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(eol + 2..eol + 2 + n)?);
        b = &b[eol + 2 + n + 2..];
    }
}

fn get_as(addr: SocketAddr, path: &str, account: &str) -> (String, Vec<u8>) {
    let mut s = connect(addr);
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {}\r\n\r\n", b64(account)).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    (String::from_utf8_lossy(&out[..end]).into_owned(), out[end..].to_vec())
}

#[test]
fn base_data_by_time_range_for_rovers_and_admin() {
    use ntrip_caster::db::{DbOp, Minute, RawFile};
    let dir = std::env::temp_dir().join(format!("ntrip-e2e-range-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c = start_in(&dir);
    // 04:40–05:20 UTC, one observation per second, over two hourly files.
    let turn = ntrip_caster::timeutil::parse_iso_utc("2026-01-05T05:00:00Z").unwrap();
    let gps_ms = |t: i64| ((t + 18 - 315_964_800).rem_euclid(604_800) * 1000) as u64;
    let mut files = [rtcm::testing::msg_1005(9, [1.0e6, 2.0e6, 3.0e6]), Vec::new()];
    for t in turn - 1200..turn + 1200 {
        files[(t >= turn) as usize].extend(rtcm::testing::msm_at(1077, 8, gps_ms(t)));
    }
    let mut ops = Vec::new();
    for (i, data) in files.iter().enumerate() {
        let hour = turn / 3600 - 1 + i as i64;
        let rel = ntrip_caster::recorder::relative_path("KBN01", hour);
        std::fs::create_dir_all(dir.join(&rel).parent().unwrap()).unwrap();
        std::fs::write(dir.join(&rel), data).unwrap();
        ops.push(DbOp::RawFile(RawFile::recording("KBN01", hour, rel, data.len() as u64)));
    }
    ops.push(DbOp::Minutes(
        (turn / 60 - 20..turn / 60 + 20)
            .map(|minute| Minute { mountpoint: "KBN01".into(), minute, state: 1, bytes: 1, satellites: Some(8), h_offset: None })
            .collect(),
    ));
    c._rt.block_on(c.running.db.apply(ops)).unwrap();

    let range = "from=2026-01-05T04:50:00Z&to=2026-01-05T05:05:00Z";
    let (head, body) = get_as(c.web, &format!("/rover/raw/KBN01.rtcm3?{range}"), "andi:rover-pw");
    assert!(head.starts_with("HTTP/1.1 200") && head.contains("KBN01_20260105T045000Z_20260105T050500Z.rtcm3"), "{head}");
    let body = dechunk(&body).expect("complete body");
    let frames = rtcm::Scanner::default().push(&body);
    assert_eq!(frames[0].msg_type, 1005);
    assert_eq!(frames.len(), 1 + 900, "15 minutes, not 2 hours");
    // The admin gets the same from the status page.
    let (head, admin) = get_as(c.web, &format!("/raw/KBN01.rtcm3?{range}"), "admin:admin-pw");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(dechunk(&admin).unwrap(), body);

    let (head, list) = get_as(c.web, "/rover/bases?from=2026-01-05T04:50:00Z&to=2026-01-05T06:00:00Z", "andi:rover-pw");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let v: serde_json::Value = serde_json::from_slice(&list).unwrap();
    assert_eq!(v["bases"][0]["mountpoint"], "KBN01");
    assert_eq!(v["bases"][0]["available"], serde_json::json!([{"from": turn - 600, "to": turn + 1200}]));
    assert_eq!(v["bases"][1]["available"], serde_json::json!([]));

    let code = |path: &str, account: &str| get_as(c.web, path, account).0[9..12].to_string();
    assert_eq!(code("/rover/raw/KBN01.rtcm3?from=2026-01-06T00:00:00Z&to=2026-01-06T01:00:00Z", "andi:rover-pw"), "404");
    assert_eq!(code("/rover/raw/KBN01.rtcm3?from=2026-01-05T00:00:00Z&to=2026-01-06T00:00:01Z", "andi:rover-pw"), "400");
    assert_eq!(code(&format!("/rover/raw/NOPE.rtcm3?{range}"), "andi:rover-pw"), "404");
    assert_eq!(code(&format!("/rover/raw/..%2Fcaster.db?{range}"), "andi:rover-pw"), "404");
    // Each login opens only its own side.
    assert_eq!(code(&format!("/rover/raw/KBN01.rtcm3?{range}"), "andi:wrong"), "401");
    assert_eq!(code(&format!("/raw/KBN01.rtcm3?{range}"), "andi:rover-pw"), "401");
    assert_eq!(code("/api/status", "andi:rover-pw"), "401");
}

//! Status page and API. Meant to sit behind an HTTPS
//! reverse proxy (Caddy).
//!
//! - `GET /`                                  page
//! - `GET /api/status`                        live status (JSON)
//! - `GET /api/rover-sessions`                last 200 finished rover sessions
//! - `GET /api/raw?mount=KBN01`               recorded RTCM per day / hour
//! - `GET /raw/KBN01/2026-12-09.rtcm3`        one UTC day of RTCM (hours joined)
//! - `GET /raw/KBN01/2026-12-09/13.rtcm3`     one hour
//! - `GET /api/coverage?from=…&to=…`         parts of a time range each base has
//! - `GET /raw/KBN01.rtcm3?from=…&to=…`       any time range, cut and joined
//! - `GET /healthz`                           no login
//!
//! Everything above is for the admin account only. Rover accounts (the same
//! login as for corrections) can only read base data:
//! - `GET /rover/bases?from=…&to=…`           bases and the parts of the range they have
//! - `GET /rover/raw/KBN01.rtcm3?from=…&to=…` as above
//!
//! Times are UTC `2026-12-11T04:35:00Z` or unix seconds, at most 24 h apart.

use crate::config;
use crate::cut;
use crate::db::{Db, RawFile};
use crate::login::{self, Login};
use crate::ntrip;
use crate::state::Hub;
use crate::timeutil::{amz_timestamp, day_string, parse_day, parse_iso_utc};
use serde_json::json;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PAGE: &str = include_str!("ui.html");
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RANGE_SECS: i64 = 24 * 3600;
static RANGE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub async fn serve(hub: Arc<Hub>, db: Db, listener: TcpListener) {
    loop {
        if let Ok((stream, peer)) = listener.accept().await {
            let (hub, db) = (hub.clone(), db.clone());
            tokio::spawn(async move { handle(hub, db, stream, peer).await });
        }
    }
}

/// Client IP: the proxy's `X-Forwarded-For` when the request came through a
/// proxy on this machine, the socket address otherwise.
fn client_ip(peer: SocketAddr, forwarded: Option<&str>) -> std::net::IpAddr {
    if peer.ip().is_loopback() {
        if let Some(ip) = forwarded.and_then(|f| f.split(',').next()).and_then(|s| s.trim().parse().ok()) {
            return ip;
        }
    }
    peer.ip()
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let read = async {
        loop {
            if let Some(end) = ntrip::head_end(&buf) {
                return Some(String::from_utf8_lossy(&buf[..end]).into_owned());
            }
            if buf.len() > 16 * 1024 {
                return None;
            }
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
    };
    tokio::time::timeout(HEAD_TIMEOUT, read).await.ok().flatten()
}

fn query_param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}

/// Unix seconds, or UTC `YYYY-MM-DDTHH:MM:SSZ` (`:` may be percent-encoded).
fn parse_time(s: &str) -> Option<i64> {
    if !s.is_empty() && s.len() <= 11 && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok();
    }
    parse_iso_utc(&s.replace("%3A", ":").replace("%3a", ":"))
}

/// `from` and `to` of a request, checked.
fn parse_range(query: &str) -> Result<(i64, i64), String> {
    let get = |n: &str| {
        query_param(query, n)
            .and_then(parse_time)
            .ok_or_else(|| format!("'{n}' must be a UTC time like 2026-12-11T04:35:00Z or unix seconds"))
    };
    let (from, to) = (get("from")?, get("to")?);
    if to <= from {
        return Err("'to' must be after 'from'".into());
    }
    if to - from > MAX_RANGE_SECS {
        return Err("the range can be at most 24 hours".into());
    }
    Ok((from, to))
}

fn with_header(mut r: Vec<u8>, header: &str) -> Vec<u8> {
    if let Some(at) = r.windows(4).position(|w| w == b"\r\n\r\n") {
        r.splice(at..at, format!("\r\n{header}").into_bytes());
    }
    r
}

pub async fn handle(hub: Arc<Hub>, db: Db, mut stream: TcpStream, peer: SocketAddr) {
    let Some(head) = read_head(&mut stream).await else { return };
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let http11 = parts.next() == Some("HTTP/1.1");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let header = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
    let ip = client_ip(peer, header("x-forwarded-for"));

    let response = if method != "GET" {
        reply("405 Method Not Allowed", "text/plain", b"Method not allowed\n".to_vec())
    } else if path == "/healthz" {
        reply("200 OK", "text/plain", b"ok\n".to_vec())
    } else if let Some(rest) = path.strip_prefix("/rover/") {
        match login::check(&hub, ip, header("authorization").and_then(ntrip::basic_auth)).await {
            Login::Allowed(_) => {}
            refused => {
                let (status, text) = refused.refusal();
                let r = reply(status, "text/plain", text.as_bytes().to_vec());
                let r = if status.starts_with("401") { with_header(r, "WWW-Authenticate: Basic realm=\"RTK base data\"") } else { r };
                let _ = stream.write_all(&r).await;
                return;
            }
        }
        match (rest, rest.strip_prefix("raw/")) {
            ("bases", _) => match parse_range(query) {
                Ok((from, to)) => match coverage(&hub, &db, from, to).await {
                    Ok(v) => json_reply(v),
                    Err(e) => server_error(e),
                },
                Err(e) => bad_request(&e),
            },
            (_, Some(file)) => return download_range(&hub, &db, &mut stream, file, query, http11).await,
            _ => reply("404 Not Found", "text/plain", b"Not found\n".to_vec()),
        }
    } else if !authorized(&hub, ip, header("authorization")) {
        with_header(reply("401 Unauthorized", "text/plain", b"Login required\n".to_vec()), "WWW-Authenticate: Basic realm=\"RTK caster status\"")
    } else if let Some(rest) = path.strip_prefix("/raw/") {
        if !rest.contains('/') {
            return download_range(&hub, &db, &mut stream, rest, query, http11).await;
        }
        return download(&hub, &db, &mut stream, rest).await;
    } else {
        match path {
            "/" => reply("200 OK", "text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
            "/api/status" => json_reply(hub.status_json()),
            "/api/rover-sessions" => match db.recent_rover_sessions(200).await {
                Ok(rows) => json_reply(json!(rows
                    .into_iter()
                    .map(|r| json!({
                        "username": r.username, "mountpoint": r.mountpoint, "ip": r.ip,
                        "start": r.start_ts, "end": r.end_ts, "bytes": r.bytes, "distance_km": r.distance_km,
                    }))
                    .collect::<Vec<_>>())),
                Err(e) => server_error(e),
            },
            "/api/coverage" => match parse_range(query) {
                Ok((from, to)) => match coverage(&hub, &db, from, to).await {
                    Ok(v) => json_reply(v),
                    Err(e) => server_error(e),
                },
                Err(e) => bad_request(&e),
            },
            "/api/raw" => match query_param(query, "mount").filter(|m| hub.config.base(m).is_some()) {
                None => reply("404 Not Found", "text/plain", b"Unknown base\n".to_vec()),
                Some(m) => match db.raw_files(m, None).await {
                    Ok(files) => json_reply(raw_listing(&files)),
                    Err(e) => server_error(e),
                },
            },
            _ => reply("404 Not Found", "text/plain", b"Not found\n".to_vec()),
        }
    };
    let _ = tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&response)).await;
    let _ = stream.shutdown().await;
}

/// Raw files grouped per UTC day, newest day first.
fn raw_listing(files: &[RawFile]) -> serde_json::Value {
    let mut days: BTreeMap<String, Vec<&RawFile>> = BTreeMap::new();
    for f in files {
        days.entry(day_string(f.hour * 3600)).or_default().push(f);
    }
    let list: Vec<_> = days
        .iter()
        .rev()
        .map(|(day, fs)| {
            let mut hours: Vec<_> = fs.iter().map(|f| json!({"hour": f.hour.rem_euclid(24), "bytes": f.bytes})).collect();
            hours.sort_by_key(|h| h["hour"].as_i64());
            json!({
                "day": day,
                "bytes": fs.iter().map(|f| f.bytes).sum::<u64>(),
                "hours": hours,
                "in_s3": fs.iter().filter(|f| f.uploaded_at.is_some()).count(),
            })
        })
        .collect();
    json!({"days": list})
}

/// `KBN01/2026-12-09.rtcm3` or `KBN01/2026-12-09/13.rtcm3`.
fn parse_raw_path(rest: &str) -> Option<(&str, i64, Option<i64>)> {
    let rest = rest.strip_suffix(".rtcm3")?;
    let (mount, when) = rest.split_once('/')?;
    match when.split_once('/') {
        Some((day, hour)) => {
            let h: i64 = hour.parse().ok().filter(|h| (0..24).contains(h))?;
            if hour.len() > 2 {
                return None;
            }
            Some((mount, parse_day(day)?, Some(h)))
        }
        None => Some((mount, parse_day(when)?, None)),
    }
}

enum Part {
    Local(std::path::PathBuf),
    S3(String),
}

async fn fetch_s3(hub: &Hub, key: &str, len: u64) -> Result<Vec<u8>, String> {
    let client = hub.s3.clone().ok_or("S3 is not configured")?;
    let k = key.to_string();
    let data = tokio::task::spawn_blocking(move || client.get(&k)).await.map_err(|e| e.to_string())??;
    if data.len() as u64 != len {
        return Err(format!("S3 object {key} has {} bytes, expected {len}", data.len()));
    }
    Ok(data)
}

/// The file of each hour, where it is now and its size. Hours that are neither
/// on this server nor in S3 are left out.
async fn locate(hub: &Hub, files: &[RawFile]) -> Vec<(i64, Part, u64)> {
    let mut parts = Vec::new();
    for f in files {
        let abs = hub.config.server.data_dir.join(&f.path);
        if let Ok(meta) = tokio::fs::metadata(&abs).await {
            parts.push((f.hour, Part::Local(abs), meta.len()));
        } else if let (Some(s3), Some(_)) = (&hub.s3, f.uploaded_at) {
            parts.push((f.hour, Part::S3(s3.key_for(&f.path)), f.bytes));
        }
    }
    parts
}

fn archive_unreachable() -> Vec<u8> {
    reply("502 Bad Gateway", "text/plain", b"The archive (S3) is not reachable, try again later\n".to_vec())
}

/// One recording of exactly `from`..`to`, whatever hours it spans.
async fn download_range(hub: &Hub, db: &Db, stream: &mut TcpStream, file: &str, query: &str, http11: bool) {
    let answer = async {
        let mount = file.strip_suffix(".rtcm3").filter(|m| hub.config.base(m).is_some());
        let mount = mount.ok_or_else(|| reply("404 Not Found", "text/plain", b"Unknown base\n".to_vec()))?;
        let (from, to) = parse_range(query).map_err(|e| bad_request(&e))?;
        let hours = ((from - cut::MAX_LATENCY).div_euclid(3600), (to + cut::MAX_LATENCY).div_euclid(3600) + 1);
        let mut files = db.raw_files_between(mount, hours.0, hours.1).await.map_err(server_error)?;
        files.sort_by_key(|f| f.hour);
        Ok::<_, Vec<u8>>((mount, from, to, files))
    };
    let (mount, from, to, files) = match answer.await {
        Ok(v) => v,
        Err(r) => {
            let _ = stream.write_all(&r).await;
            return;
        }
    };
    // Cutting reads whole hours into memory: a few at a time.
    let Ok(_slot) = RANGE_SLOTS.acquire().await else { return };
    let mut cutter = cut::Cutter::new(from as f64, to as f64);
    let mut head_sent = false;
    for (hour, part, len) in locate(hub, &files).await {
        let data = match &part {
            Part::Local(p) => tokio::fs::read(p).await.map_err(|e| e.to_string()),
            Part::S3(key) => fetch_s3(hub, key, len).await,
        };
        let data = match data {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[web] {e}");
                if !head_sent {
                    let _ = stream.write_all(&archive_unreachable()).await;
                }
                return; // no final chunk: the client reports a failed download
            }
        };
        let Ok((c, out)) = tokio::task::spawn_blocking(move || {
            let out = cutter.push(hour, &data);
            (cutter, out)
        })
        .await
        else {
            return;
        };
        cutter = c;
        if out.is_empty() {
            continue;
        }
        if !head_sent {
            head_sent = true;
            let name = format!("{mount}_{}_{}.rtcm3", amz_timestamp(from), amz_timestamp(to));
            let encoding = if http11 { "Transfer-Encoding: chunked\r\n" } else { "" };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n{encoding}Content-Disposition: attachment; filename=\"{name}\"\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
        }
        for piece in out.chunks(64 * 1024) {
            let piece = if http11 { ntrip::chunk(piece) } else { piece.to_vec() };
            if !matches!(tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&piece)).await, Ok(Ok(()))) {
                return;
            }
        }
    }
    let end = if !head_sent {
        reply("404 Not Found", "text/plain", b"This base has no data in that time range\n".to_vec())
    } else if http11 {
        b"0\r\n\r\n".to_vec()
    } else {
        Vec::new()
    };
    let _ = stream.write_all(&end).await;
    let _ = stream.shutdown().await;
}

/// Parts of `from..to` (unix seconds) a base has recordings for: the minutes
/// it was sending, or the whole hour when that history is no longer kept.
fn recorded_parts(hours: &[i64], minutes: &[(i64, u8)], from: i64, to: i64) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    let mut add = |a: i64, b: i64| {
        let (a, b) = (a.max(from), b.min(to));
        match out.last_mut() {
            _ if a >= b => {}
            Some(last) if last.1 >= a => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    };
    for &h in hours {
        let known: Vec<_> = minutes.iter().filter(|(m, _)| m.div_euclid(60) == h).collect();
        if known.is_empty() {
            add(h * 3600, h * 3600 + 3600);
        }
        known.iter().filter(|(_, s)| *s == 1).for_each(|(m, _)| add(m * 60, m * 60 + 60));
    }
    out
}

async fn coverage(hub: &Hub, db: &Db, from: i64, to: i64) -> Result<serde_json::Value, sqlx::Error> {
    let now = crate::state::unix_now() as i64;
    let end = to.min(now); // nothing is recorded in the future
    let mut bases = Vec::new();
    for b in &hub.config.bases {
        let files = db.raw_files_between(&b.mountpoint, from.div_euclid(3600), (to - 1).div_euclid(3600) + 1).await?;
        let mut hours: Vec<i64> = locate(hub, &files).await.iter().map(|(h, _, _)| *h).collect();
        hours.sort();
        let mut minutes = db.minutes_between(&b.mountpoint, from.div_euclid(60), to.div_euclid(60) + 1).await?;
        let online = hub.is_usable(&b.mountpoint);
        if online {
            minutes.push((now.div_euclid(60), 1)); // not in the history until it is over
        }
        let parts = recorded_parts(&hours, &minutes, from, end);
        bases.push(json!({
            "mountpoint": b.mountpoint, "name": b.name,
            "lat": b.lat, "lon": b.lon, "height": b.height,
            "online": online,
            "available": parts.iter().map(|(a, b)| json!({"from": a, "to": b})).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({"from": from, "to": to, "bases": bases}))
}

/// Streams recorded RTCM. Paths come from the database, never from the URL.
async fn download(hub: &Hub, db: &Db, stream: &mut TcpStream, rest: &str) {
    let not_found = reply("404 Not Found", "text/plain", b"No data\n".to_vec());
    let Some((mount, day, hour)) = parse_raw_path(rest).filter(|(m, _, _)| hub.config.base(m).is_some()) else {
        let _ = stream.write_all(&not_found).await;
        return;
    };
    let mut files = match db.raw_files(mount, Some(day)).await {
        Ok(f) => f,
        Err(e) => {
            let _ = stream.write_all(&server_error(e)).await;
            return;
        }
    };
    files.sort_by_key(|f| f.hour);
    if let Some(h) = hour {
        files.retain(|f| f.hour.rem_euclid(24) == h);
    }
    // Sizes now: the current hour keeps growing, send what exists at this moment.
    // Hours no longer on this server come from S3.
    let parts: Vec<(Part, u64)> = locate(hub, &files).await.into_iter().map(|(_, p, n)| (p, n)).collect();
    if parts.is_empty() {
        let _ = stream.write_all(&not_found).await;
        return;
    }
    // Fetch the first archived hour before answering, so that an S3 problem is
    // a clear error instead of a truncated file.
    let mut first = None;
    if let Some((Part::S3(key), len)) = parts.first() {
        match fetch_s3(hub, key, *len).await {
            Ok(data) => first = Some(data),
            Err(e) => {
                eprintln!("[web] {e}");
                let _ = stream.write_all(&archive_unreachable()).await;
                return;
            }
        }
    }
    let total: u64 = parts.iter().map(|(_, n)| n).sum();
    let compact = day_string(day).replace('-', "");
    let name = match hour {
        Some(h) => format!("{mount}_{compact}_{h:02}00.rtcm3"),
        None => format!("{mount}_{compact}.rtcm3"),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total}\r\nContent-Disposition: attachment; filename=\"{name}\"\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let mut buf = vec![0u8; 64 * 1024];
    for (part, len) in parts {
        let path = match part {
            Part::Local(p) => p,
            Part::S3(key) => {
                let data = match first.take() {
                    Some(d) => d,
                    None => match fetch_s3(hub, &key, len).await {
                        Ok(d) => d,
                        Err(e) => {
                            eprintln!("[web] {e}");
                            return; // short body: the client reports a failed download
                        }
                    },
                };
                for chunk in data.chunks(64 * 1024) {
                    if !matches!(tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(chunk)).await, Ok(Ok(()))) {
                        return;
                    }
                }
                continue;
            }
        };
        let Ok(file) = tokio::fs::File::open(&path).await else { return };
        let mut file = file.take(len);
        let mut sent = 0u64;
        while sent < len {
            let n = match file.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            match tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&buf[..n])).await {
                Ok(Ok(())) => sent += n as u64,
                _ => return,
            }
        }
        if sent < len {
            return; // file shrank (deleted by retention): the client sees a short body
        }
    }
    let _ = stream.shutdown().await;
}

fn authorized(hub: &Hub, ip: std::net::IpAddr, value: Option<&str>) -> bool {
    if hub.auth_blocked(ip) {
        return false;
    }
    let ok = value
        .and_then(ntrip::basic_auth)
        .is_some_and(|(u, p)| u == hub.config.admin.username && config::verify_password(&hub.config.admin.password, &p));
    if ok {
        hub.auth_ok(ip);
    } else if value.is_some() {
        hub.auth_failed(ip);
    }
    ok
}

fn json_reply(v: serde_json::Value) -> Vec<u8> {
    reply("200 OK", "application/json", v.to_string().into_bytes())
}

fn bad_request(text: &str) -> Vec<u8> {
    reply("400 Bad Request", "text/plain", format!("{text}\n").into_bytes())
}

fn server_error(e: impl std::fmt::Display) -> Vec<u8> {
    eprintln!("[web] {e}");
    reply("500 Internal Server Error", "text/plain", b"Server error\n".to_vec())
}

fn reply(status: &str, content_type: &str, body: Vec<u8>) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_ip_only_trusted_from_loopback() {
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "8.8.8.8:5000".parse().unwrap();
        assert_eq!(client_ip(local, Some("1.2.3.4, 10.0.0.1")).to_string(), "1.2.3.4");
        assert_eq!(client_ip(remote, Some("1.2.3.4")).to_string(), "8.8.8.8");
        assert_eq!(client_ip(local, None).to_string(), "127.0.0.1");
    }

    #[test]
    fn raw_paths() {
        let day = parse_day("2026-12-09").unwrap();
        assert_eq!(parse_raw_path("KBN01/2026-12-09.rtcm3"), Some(("KBN01", day, None)));
        assert_eq!(parse_raw_path("KBN01/2026-12-09/07.rtcm3"), Some(("KBN01", day, Some(7))));
        assert_eq!(parse_raw_path("KBN01/2026-12-09/24.rtcm3"), None);
        assert_eq!(parse_raw_path("KBN01/../../etc/passwd.rtcm3"), None);
        assert_eq!(parse_raw_path("KBN01/2026-12-09"), None);
    }

    #[test]
    fn listing_groups_by_day() {
        let day = parse_day("2026-12-09").unwrap() / 3600;
        let f = |hour: i64, bytes: u64| RawFile::recording("K", hour, String::new(), bytes);
        let v = raw_listing(&[f(day + 25, 5), f(day + 3, 10), f(day + 1, 20)]);
        assert_eq!(v["days"][0]["day"], "2026-12-10");
        assert_eq!(v["days"][1]["day"], "2026-12-09");
        assert_eq!(v["days"][1]["bytes"], 30);
        assert_eq!(v["days"][1]["hours"][0]["hour"], 1);
    }

    #[test]
    fn ranges() {
        let t = parse_iso_utc("2026-12-11T04:50:00Z").unwrap();
        assert_eq!(parse_range("from=2026-12-11T04:50:00Z&to=2026-12-11T05:05:00Z"), Ok((t, t + 900)));
        assert_eq!(parse_range(&format!("to={}&from=2026-12-11T04%3A50%3A00Z", t + 900)), Ok((t, t + 900)));
        for bad in ["", "from=1&to=1", "from=2&to=1", "from=0&to=86401", "from=x&to=5", "from=1", "from=2026-12-11&to=5"] {
            assert!(parse_range(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn recorded_parts_follow_the_minutes_the_base_was_sending() {
        let h = 494_000;
        let m = h * 60;
        // Sending 10 minutes, silent 1, offline 1, sending 2; then an hour without history.
        let mut minutes: Vec<(i64, u8)> = (0..10).map(|i| (m + i, 1)).collect();
        minutes.extend([(m + 10, 2), (m + 11, 0), (m + 12, 1), (m + 13, 1)]);
        let at = |min: i64| (m + min) * 60;
        assert_eq!(
            recorded_parts(&[h, h + 1], &minutes, at(5) + 30, at(90)),
            [(at(5) + 30, at(10)), (at(12), at(14)), (at(60), at(90))]
        );
        assert!(recorded_parts(&[], &minutes, at(0), at(60)).is_empty(), "no file, no data");
    }
}

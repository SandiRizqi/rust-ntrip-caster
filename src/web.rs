//! Status page and API, admin Basic auth. Meant to sit behind an HTTPS
//! reverse proxy (Caddy).
//!
//! - `GET /`                                  page
//! - `GET /api/status`                        live status (JSON)
//! - `GET /api/rover-sessions`                last 200 finished rover sessions
//! - `GET /api/raw?mount=KBN01`               recorded RTCM per day / hour
//! - `GET /raw/KBN01/2026-12-09.rtcm3`        one UTC day of RTCM (hours joined)
//! - `GET /raw/KBN01/2026-12-09/13.rtcm3`     one hour
//! - `GET /healthz`                           no login

use crate::config;
use crate::db::{Db, RawFile};
use crate::ntrip;
use crate::state::Hub;
use crate::timeutil::{day_string, parse_day};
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

pub async fn handle(hub: Arc<Hub>, db: Db, mut stream: TcpStream, peer: SocketAddr) {
    let Some(head) = read_head(&mut stream).await else { return };
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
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
    } else if !authorized(&hub, ip, header("authorization")) {
        let mut r = reply("401 Unauthorized", "text/plain", b"Login required\n".to_vec());
        let at = r.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        r.splice(at..at, b"\r\nWWW-Authenticate: Basic realm=\"RTK caster status\"".iter().copied());
        r
    } else if let Some(rest) = path.strip_prefix("/raw/") {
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
    let data_dir = &hub.config.server.data_dir;
    let mut parts = Vec::new();
    for f in &files {
        let abs = data_dir.join(&f.path);
        if let Ok(meta) = tokio::fs::metadata(&abs).await {
            parts.push((Part::Local(abs), meta.len()));
        } else if let (Some(s3), Some(_)) = (&hub.s3, f.uploaded_at) {
            parts.push((Part::S3(s3.key_for(&f.path)), f.bytes));
        }
    }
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
                let _ = stream
                    .write_all(&reply("502 Bad Gateway", "text/plain", b"The archive (S3) is not reachable, try again later\n".to_vec()))
                    .await;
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
}

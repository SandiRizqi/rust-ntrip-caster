//! Status page: `GET /` (HTML), `GET /api/status` (JSON), `GET /healthz`.
//! Admin Basic auth. Meant to sit behind an HTTPS reverse proxy (Caddy).

use crate::config;
use crate::ntrip;
use crate::state::Hub;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PAGE: &str = include_str!("ui.html");

pub async fn serve(hub: Arc<Hub>, listener: TcpListener) {
    loop {
        if let Ok((stream, peer)) = listener.accept().await {
            let hub = hub.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(15), handle(hub, stream, peer)).await;
            });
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

pub async fn handle(hub: Arc<Hub>, mut stream: TcpStream, peer: SocketAddr) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let head = loop {
        if let Some(end) = ntrip::head_end(&buf) {
            break String::from_utf8_lossy(&buf[..end]).into_owned();
        }
        if buf.len() > 16 * 1024 {
            return;
        }
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let path = path.split('?').next().unwrap_or("/");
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
    } else {
        match path {
            "/" => reply("200 OK", "text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
            "/api/status" => reply("200 OK", "application/json", hub.status_json().to_string().into_bytes()),
            _ => reply("404 Not Found", "text/plain", b"Not found\n".to_vec()),
        }
    };
    let _ = stream.write_all(&response).await;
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
}

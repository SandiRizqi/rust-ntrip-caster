//! NTRIP server: accepts bases (SOURCE / POST) and rovers (GET).

use crate::login::{self, Login};
use crate::ntrip::{self, Request};
use crate::rtcm::{self, Scanner};
use crate::state::{Chunk, Hub};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{error::RecvError, Receiver};
use tokio::time::timeout;

const HEAD_LIMIT: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const ROVER_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a rover on the nearest base is checked for a better one.
const NEAREST_CHECK: Duration = Duration::from_secs(5);
/// A rover that asked for the nearest base but never says where it is.
const NO_POSITION_TIMEOUT: Duration = Duration::from_secs(120);

pub async fn serve(hub: Arc<Hub>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let hub = hub.clone();
                tokio::spawn(async move {
                    let _ = stream.set_nodelay(true);
                    handle(hub, stream, peer).await;
                });
            }
            Err(e) => {
                eprintln!("[ntrip] accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

async fn read_head(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let read = async {
        loop {
            if let Some(end) = ntrip::head_end(&buf) {
                let rest = buf.split_off(end);
                return Some((String::from_utf8_lossy(&buf).into_owned(), rest));
            }
            if buf.len() > HEAD_LIMIT {
                return None;
            }
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    };
    timeout(HEAD_TIMEOUT, read).await.ok().flatten()
}

async fn handle(hub: Arc<Hub>, mut stream: TcpStream, peer: SocketAddr) {
    let Some((head, rest)) = read_head(&mut stream).await else { return };
    let server = format!("NTRIP {}", hub.config.server.caster_name);
    let ip = peer.ip();
    match ntrip::parse_request(&head) {
        Request::Source { password, mountpoint } => {
            if hub.auth_blocked(ip) || !hub.check_base(&mountpoint, None, &password) {
                hub.auth_failed(ip);
                eprintln!("[ntrip] base login refused for {mountpoint:?} from {ip}");
                let _ = stream.write_all(b"ERROR - Bad Password\r\n").await;
                return;
            }
            hub.auth_ok(ip);
            if stream.write_all(b"ICY 200 OK\r\n\r\n").await.is_err() {
                return;
            }
            run_base(hub, stream, peer, mountpoint, rest, false).await;
        }
        Request::Post { mountpoint, auth, chunked } => {
            let ok = !hub.auth_blocked(ip)
                && auth.as_ref().is_some_and(|(u, p)| hub.check_base(&mountpoint, Some(u), p));
            if !ok {
                hub.auth_failed(ip);
                eprintln!("[ntrip] base login refused for {mountpoint:?} from {ip}");
                let _ = stream.write_all(&ntrip::refused(&server, &mountpoint, true, Login::Refused.refusal())).await;
                return;
            }
            hub.auth_ok(ip);
            let reply = format!("HTTP/1.1 200 OK\r\nNtrip-Version: Ntrip/2.0\r\nServer: {server}\r\nConnection: close\r\n\r\n");
            if stream.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            run_base(hub, stream, peer, mountpoint, rest, chunked).await;
        }
        Request::Get { mountpoint, auth, v2 } => {
            let nearest = mountpoint.eq_ignore_ascii_case(ntrip::NEAREST);
            let sourcetable = || ntrip::sourcetable_response(&server, &hub.sourcetable_lines(), v2);
            if !nearest && hub.config.base(&mountpoint).is_none() {
                // Unknown mountpoint, or the request for the list itself.
                let _ = stream.write_all(&sourcetable()).await;
                return;
            }
            let user = match login::check(&hub, ip, auth).await {
                Login::Allowed(u) => u,
                refused => {
                    let _ = stream.write_all(&ntrip::refused(&server, &mountpoint, v2, refused.refusal())).await;
                    return;
                }
            };
            let source = if nearest {
                Source::Nearest
            } else {
                match hub.subscribe(&mountpoint) {
                    Some(rx) => Source::Base(mountpoint, rx),
                    None => {
                        let _ = stream.write_all(&sourcetable()).await; // offline now
                        return;
                    }
                }
            };
            let reply = if v2 {
                format!("HTTP/1.1 200 OK\r\nNtrip-Version: Ntrip/2.0\r\nServer: {server}\r\nContent-Type: gnss/data\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
            } else {
                "ICY 200 OK\r\n\r\n".to_string()
            };
            if stream.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            run_rover(hub, stream, peer, user, source, v2, rest).await;
        }
        Request::Unsupported(line) => {
            eprintln!("[ntrip] unsupported request from {ip}: {line:?}");
            let _ = stream.write_all(&ntrip::error_line(true, "400 Bad Request", "Bad request")).await;
        }
    }
}

async fn run_base(hub: Arc<Hub>, mut stream: TcpStream, peer: SocketAddr, mountpoint: String, first: Vec<u8>, chunked: bool) {
    let (id, tx) = hub.base_connected(&mountpoint, peer);
    if hub.config.storage.record_raw {
        crate::recorder::spawn(hub.clone(), mountpoint.clone(), tx.subscribe());
    }
    let idle = Duration::from_secs(hub.config.server.idle_timeout_secs);
    let mut scanner = Scanner::default();
    let mut decoder = chunked.then(ntrip::Chunked::default);
    let mut buf = vec![0u8; 8192];
    let mut pending = first;
    let mut last_data = Instant::now();
    let reason = loop {
        if !pending.is_empty() {
            let data = match decoder.as_mut() {
                Some(d) => match d.push(&pending) {
                    Ok(v) => v,
                    Err(e) => break format!("bad chunked body: {e}"),
                },
                None => std::mem::take(&mut pending),
            };
            pending.clear();
            if !data.is_empty() {
                let frames = scanner.push(&data);
                hub.base_data(&mountpoint, id, data.len(), &frames, scanner.crc_errors);
                let chunk: Chunk = Arc::from(data.into_boxed_slice());
                let _ = tx.send(chunk); // no rovers is fine
            }
            if decoder.as_ref().is_some_and(|d| d.done) {
                break "base ended the stream".into();
            }
        }
        // Read in short slices so a replaced connection notices quickly.
        match timeout(Duration::from_secs(1), stream.read(&mut buf)).await {
            Err(_) => {
                if !hub.is_current_base(&mountpoint, id) {
                    break "replaced by a newer connection".into();
                }
                if last_data.elapsed() >= idle {
                    break format!("no data for {} s", idle.as_secs());
                }
            }
            Ok(Err(e)) => break format!("connection error: {e}"),
            Ok(Ok(0)) => break "connection closed".into(),
            Ok(Ok(n)) => {
                if !hub.is_current_base(&mountpoint, id) {
                    break "replaced by a newer connection".into();
                }
                last_data = Instant::now();
                pending.extend_from_slice(&buf[..n]);
            }
        }
    };
    drop(tx);
    hub.base_disconnected(&mountpoint, id, &reason);
}

/// Where a rover's corrections come from.
enum Source {
    Base(String, Receiver<Chunk>),
    /// The base nearest to the position the rover sends.
    Nearest,
}

/// The base a rover is receiving now.
struct Feed {
    mountpoint: String,
    rx: Receiver<Chunk>,
    /// Set when the base can change under the rover: only whole messages are
    /// passed on, so that a half message never swallows the start of the next base.
    scanner: Option<Scanner>,
}

/// Follows the base nearest to a rover.
struct Nearest {
    last: Option<String>,
    /// Since when `last` has not been sending.
    lost: Option<Instant>,
    checked: Option<Instant>,
}

impl Nearest {
    /// The base to change to now, if any.
    fn next(&mut self, hub: &Hub, pos: Option<(f64, f64)>, feed: Option<&Feed>) -> Option<String> {
        if feed.is_some() && self.checked.is_some_and(|t| t.elapsed() < NEAREST_CHECK) {
            return None;
        }
        self.checked = Some(Instant::now());
        match &self.last {
            Some(m) if !hub.is_usable(m) => {
                let since = *self.lost.get_or_insert_with(Instant::now);
                if since.elapsed() < Duration::from_secs(hub.config.server.nearest_hold_secs) {
                    return None;
                }
            }
            _ => self.lost = None,
        }
        let best = hub.nearest_base(pos?, self.last.as_deref())?;
        if feed.is_some_and(|f| f.mountpoint == best) {
            return None;
        }
        self.last = Some(best.clone());
        self.lost = None;
        Some(best)
    }
}

async fn run_rover(
    hub: Arc<Hub>,
    stream: TcpStream,
    peer: SocketAddr,
    user: String,
    source: Source,
    v2: bool,
    first: Vec<u8>,
) {
    let (mut feed, mut nearest) = match source {
        Source::Base(mountpoint, rx) => (Some(Feed { mountpoint, rx, scanner: None }), None),
        Source::Nearest => (None, Some(Nearest { last: None, lost: None, checked: None })),
    };
    let asked = feed.as_ref().map_or(ntrip::NEAREST, |f| f.mountpoint.as_str()).to_string();
    let id = hub.rover_connected(&user, &asked, peer.ip());
    eprintln!("[ntrip] rover {user} connected to {asked} from {}", peer.ip());
    let mut greeting = feed.as_ref().and_then(|f| hub.station_frame(&f.mountpoint));
    let mut idle_since = Instant::now();
    let (mut rd, mut wr) = stream.into_split();

    // Rover → caster: GGA sentences (RTKLIB sends them every few seconds).
    let hub_r = hub.clone();
    let reader = tokio::spawn(async move {
        let mut line = String::from_utf8_lossy(&first).into_owned();
        let mut buf = [0u8; 1024];
        loop {
            while let Some(i) = line.find('\n') {
                let l: String = line.drain(..=i).collect();
                if let Some(pos) = ntrip::parse_gga(&l) {
                    hub_r.rover_position(id, pos);
                }
            }
            if line.len() > 4096 {
                line.clear();
            }
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => line.push_str(&String::from_utf8_lossy(&buf[..n])),
            }
        }
    });

    let reason = loop {
        if reader.is_finished() {
            break "rover closed";
        }
        if let Some(n) = nearest.as_mut() {
            if let Some(m) = n.next(&hub, hub.rover_fix(id), feed.as_ref()) {
                if let Some(rx) = hub.subscribe(&m) {
                    eprintln!("[ntrip] rover {user}: nearest base is {m}");
                    hub.rover_served_by(id, &m);
                    greeting = hub.station_frame(&m);
                    feed = Some(Feed { mountpoint: m, rx, scanner: Some(Scanner::default()) });
                }
            }
        }
        let data = if let Some(position) = greeting.take() {
            position
        } else if let Some(f) = feed.as_mut() {
            match timeout(Duration::from_millis(500), f.rx.recv()).await {
                Err(_) => continue, // check the reader and the nearest base again
                Ok(Ok(chunk)) => match f.scanner.as_mut() {
                    Some(s) => s.push(&chunk).iter().flat_map(|m| rtcm::frame(&m.payload)).collect(),
                    None => chunk.to_vec(),
                },
                Ok(Err(RecvError::Lagged(_))) => continue, // slow rover: skip old data
                Ok(Err(RecvError::Closed)) if nearest.is_some() => {
                    feed = None;
                    idle_since = Instant::now();
                    continue;
                }
                Ok(Err(RecvError::Closed)) => break "base disconnected",
            }
        } else {
            // No position from the rover yet, or no base online.
            if hub.rover_fix(id).is_none() && idle_since.elapsed() > NO_POSITION_TIMEOUT {
                break "no position (GGA) received";
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        if data.is_empty() {
            continue;
        }
        let sent = data.len();
        let data = if v2 { ntrip::chunk(&data) } else { data };
        match timeout(ROVER_WRITE_TIMEOUT, wr.write_all(&data)).await {
            Ok(Ok(())) => hub.rover_sent(id, sent),
            _ => break "write failed",
        }
    };
    reader.abort();
    hub.rover_disconnected(id);
    eprintln!("[ntrip] rover {user} left {asked}: {reason}");
}

//! NTRIP server on port 2101: accepts bases (SOURCE / POST) and rovers (GET).

use crate::ntrip::{self, Request};
use crate::rtcm::Scanner;
use crate::state::{Chunk, Hub};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::timeout;

const HEAD_LIMIT: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const ROVER_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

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
                let _ = stream.write_all(&ntrip::unauthorized(&server, &mountpoint, true)).await;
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
            let rx = if mountpoint.is_empty() { None } else { hub.subscribe(&mountpoint) };
            let Some(rx) = rx else {
                // Unknown or offline mountpoint: answer with the sourcetable.
                let _ = stream.write_all(&ntrip::sourcetable_response(&server, &hub.sourcetable_lines(), v2)).await;
                return;
            };
            let user = match auth {
                Some((u, p)) if !hub.auth_blocked(ip) && hub.check_rover(&u, &p) => u,
                _ => {
                    hub.auth_failed(ip);
                    let _ = stream.write_all(&ntrip::unauthorized(&server, &mountpoint, v2)).await;
                    return;
                }
            };
            hub.auth_ok(ip);
            let reply = if v2 {
                format!("HTTP/1.1 200 OK\r\nNtrip-Version: Ntrip/2.0\r\nServer: {server}\r\nContent-Type: gnss/data\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
            } else {
                "ICY 200 OK\r\n\r\n".to_string()
            };
            if stream.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            run_rover(hub, stream, peer, user, mountpoint, rx, v2, rest).await;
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
    let mut last_data = std::time::Instant::now();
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
                last_data = std::time::Instant::now();
                pending.extend_from_slice(&buf[..n]);
            }
        }
    };
    drop(tx);
    hub.base_disconnected(&mountpoint, id, &reason);
}

#[allow(clippy::too_many_arguments)]
async fn run_rover(
    hub: Arc<Hub>,
    stream: TcpStream,
    peer: SocketAddr,
    user: String,
    mountpoint: String,
    mut rx: tokio::sync::broadcast::Receiver<Chunk>,
    v2: bool,
    first: Vec<u8>,
) {
    let id = hub.rover_connected(&user, &mountpoint, peer.ip());
    eprintln!("[ntrip] rover {user} connected to {mountpoint} from {}", peer.ip());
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
        let msg = match timeout(Duration::from_millis(500), rx.recv()).await {
            Err(_) => continue, // check the reader again
            Ok(m) => m,
        };
        match msg {
            Ok(chunk) => {
                let data = if v2 { ntrip::chunk(&chunk) } else { chunk.to_vec() };
                match timeout(ROVER_WRITE_TIMEOUT, wr.write_all(&data)).await {
                    Ok(Ok(())) => hub.rover_sent(id, chunk.len()),
                    _ => break "write failed",
                }
            }
            Err(RecvError::Lagged(_)) => continue, // slow rover: skip old data
            Err(RecvError::Closed) => break "base disconnected",
        }
    };
    reader.abort();
    hub.rover_disconnected(id);
    eprintln!("[ntrip] rover {user} left {mountpoint}: {reason}");
}

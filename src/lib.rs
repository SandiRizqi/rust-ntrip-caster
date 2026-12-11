//! Small NTRIP caster for company RTK base stations, with a status page.

pub mod caster;
pub mod config;
pub mod cut;
pub mod db;
pub mod geo;
pub mod login;
pub mod ntrip;
pub mod recorder;
pub mod rtcm;
pub mod s3;
pub mod state;
pub mod timeutil;
pub mod web;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

pub struct Running {
    pub hub: Arc<state::Hub>,
    pub db: db::Db,
    pub ntrip_addrs: Vec<SocketAddr>,
    pub web_addr: SocketAddr,
}

fn io_err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Imports `events.jsonl` written by the first version, once.
async fn import_legacy_events(db: &db::Db, data_dir: &std::path::Path) {
    let path = data_dir.join("events.jsonl");
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let ops: Vec<db::DbOp> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<state::Event>(l).ok())
        .map(db::DbOp::Event)
        .collect();
    let n = ops.len();
    if db.apply(ops).await.is_ok() {
        let _ = std::fs::rename(&path, data_dir.join("events.jsonl.imported"));
        eprintln!("[db] imported {n} events from events.jsonl");
    }
}

/// Uptime % over 7 and 30 days and the raw data size, from the database.
async fn refresh_stats(hub: &state::Hub, db: &db::Db) {
    let minute = (state::unix_now() / 60.0) as i64;
    let pct = |(ok, total): (i64, i64)| (total > 0).then_some(ok as f64 * 100.0 / total as f64);
    let (Ok(w), Ok(m)) = (db.uptime_since(minute - 7 * 1440).await, db.uptime_since(minute - 30 * 1440).await) else {
        return;
    };
    let mut stats = HashMap::new();
    for b in &hub.config.bases {
        stats.insert(
            b.mountpoint.clone(),
            (w.get(&b.mountpoint).copied().and_then(pct), m.get(&b.mountpoint).copied().and_then(pct)),
        );
    }
    hub.set_uptime_stats(stats);
    if let Ok(b) = db.raw_total_bytes().await {
        *hub.raw_bytes.lock().unwrap() = Some(b);
    }
}

/// Deletes raw files and history past their retention.
pub async fn prune(hub: &state::Hub, db: &db::Db) {
    let s = &hub.config.storage;
    let now = state::unix_now();
    // With S3 the local copies are handled by the uploader; this only drops
    // files past the archive retention (the bucket lifecycle deletes them there).
    let raw_days = hub.config.s3.as_ref().map_or(s.raw_retention_days, |s3| s3.retention_days);
    let raw_before = (raw_days > 0).then(|| ((now - raw_days as f64 * 86_400.0) / 3600.0) as i64);
    let history_before = (s.history_retention_days > 0).then_some(now - s.history_retention_days as f64 * 86_400.0);
    match db.prune(raw_before, history_before).await {
        Ok(paths) => {
            if !paths.is_empty() {
                let dir = hub.config.server.data_dir.clone();
                let n = paths.len();
                let _ = tokio::task::spawn_blocking(move || recorder::delete_files(&dir, &paths)).await;
                eprintln!("[storage] dropped {n} raw file(s) older than {raw_days} days");
            }
        }
        Err(e) => eprintln!("[storage] prune failed: {e}"),
    }
}

/// Opens the database, binds both listeners and starts all background tasks
/// on the current runtime.
pub async fn start(config: config::Config) -> std::io::Result<Running> {
    let data_dir = config.server.data_dir.clone();
    std::fs::create_dir_all(&data_dir)?;
    let db = db::Db::open(&data_dir.join("caster.db")).await.map_err(io_err)?;
    import_legacy_events(&db, &data_dir).await;
    let now_minute = (state::unix_now() / 60.0) as i64;
    let loaded = state::Loaded {
        events: db.recent_events(1000).await.map_err(io_err)?,
        minutes: db.minutes_since(now_minute - 1440).await.map_err(io_err)?,
        states: db.base_states().await.map_err(io_err)?,
    };

    let mut ntrip = Vec::new();
    for addr in &config.server.ntrip_listen {
        ntrip.push(TcpListener::bind(addr).await.map_err(|e| io_err(format!("{addr}: {e}")))?);
    }
    let web = TcpListener::bind(&config.server.web_listen).await?;
    let ntrip_addrs = ntrip.iter().map(|l| l.local_addr()).collect::<Result<Vec<_>, _>>()?;
    let web_addr = web.local_addr()?;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(db.clone().writer(rx));
    let hub = state::Hub::new(config, loaded, Some(tx));
    for listener in ntrip {
        tokio::spawn(caster::serve(hub.clone(), listener));
    }
    tokio::spawn(web::serve(hub.clone(), db.clone(), web));
    tokio::spawn(s3::run(hub.clone(), db.clone()));

    let ticker = hub.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        loop {
            every.tick().await;
            ticker.tick();
        }
    });
    let (h, d) = (hub.clone(), db.clone());
    tokio::spawn(async move {
        let mut n: u64 = 0;
        let mut every = tokio::time::interval(Duration::from_secs(60));
        loop {
            every.tick().await;
            if n.is_multiple_of(60) {
                prune(&h, &d).await;
            }
            refresh_stats(&h, &d).await;
            n += 1;
        }
    });
    Ok(Running { hub, db, ntrip_addrs, web_addr })
}

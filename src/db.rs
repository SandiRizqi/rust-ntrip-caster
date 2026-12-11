//! SQLite storage (`<data_dir>/caster.db`): events, per-minute base status,
//! last known base state, rover sessions and the index of raw RTCM files.
//!
//! Writes come from synchronous code through [DbOp] messages handled by one
//! writer task; reads are async queries.

use crate::state::Event;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous};
use sqlx::Row;
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use tokio::sync::mpsc;

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS events (
        id INTEGER PRIMARY KEY, ts REAL NOT NULL, mountpoint TEXT NOT NULL,
        kind TEXT NOT NULL, detail TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS events_ts ON events(ts)",
    // state: 0 offline, 1 online, 2 no data (stalled)
    "CREATE TABLE IF NOT EXISTS base_minutes (
        mountpoint TEXT NOT NULL, minute INTEGER NOT NULL, state INTEGER NOT NULL,
        bytes INTEGER NOT NULL, satellites INTEGER, h_offset REAL,
        PRIMARY KEY (mountpoint, minute)) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS base_minutes_minute ON base_minutes(minute)",
    "CREATE TABLE IF NOT EXISTS base_state (
        mountpoint TEXT PRIMARY KEY, last_seen REAL,
        pos_x REAL, pos_y REAL, pos_z REAL, pos_ts REAL)",
    "CREATE TABLE IF NOT EXISTS rover_sessions (
        id INTEGER PRIMARY KEY, username TEXT NOT NULL, mountpoint TEXT NOT NULL,
        ip TEXT NOT NULL, start_ts REAL NOT NULL, end_ts REAL NOT NULL,
        bytes INTEGER NOT NULL, distance_km REAL)",
    "CREATE INDEX IF NOT EXISTS rover_sessions_start ON rover_sessions(start_ts)",
    // hour = unix time / 3600; path relative to data_dir.
    // uploaded_at: when the closed file was copied to S3; local_deleted: the
    // copy on this server was removed (only after upload).
    "CREATE TABLE IF NOT EXISTS raw_files (
        mountpoint TEXT NOT NULL, hour INTEGER NOT NULL, path TEXT NOT NULL,
        bytes INTEGER NOT NULL, uploaded_at REAL, local_deleted INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (mountpoint, hour)) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS raw_files_hour ON raw_files(hour)",
];

/// Columns added after the first release: (table, column, definition).
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("raw_files", "uploaded_at", "REAL"),
    ("raw_files", "local_deleted", "INTEGER NOT NULL DEFAULT 0"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Minute {
    pub mountpoint: String,
    pub minute: i64,
    pub state: u8,
    pub bytes: u64,
    pub satellites: Option<u32>,
    pub h_offset: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BaseState {
    pub mountpoint: String,
    pub last_seen: Option<f64>,
    /// Last reported ECEF position and when it was received.
    pub position: Option<([f64; 3], f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoverSessionRow {
    pub username: String,
    pub mountpoint: String,
    pub ip: String,
    pub start_ts: f64,
    pub end_ts: f64,
    pub bytes: u64,
    pub distance_km: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawFile {
    pub mountpoint: String,
    pub hour: i64,
    pub path: String,
    pub bytes: u64,
    /// Read-only here: set by [Db::mark_uploaded].
    pub uploaded_at: Option<f64>,
    /// Whether the file is still on this server.
    pub local: bool,
}

impl RawFile {
    /// A file the recorder is writing (not uploaded, on disk).
    pub fn recording(mountpoint: &str, hour: i64, path: String, bytes: u64) -> RawFile {
        RawFile { mountpoint: mountpoint.into(), hour, path, bytes, uploaded_at: None, local: true }
    }
}

#[derive(Debug)]
pub enum DbOp {
    Event(Event),
    Minutes(Vec<Minute>),
    BaseState(BaseState),
    RoverSession(RoverSessionRow),
    RawFile(RawFile),
}

#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    pub async fn open(path: &Path) -> Result<Db, sqlx::Error> {
        let opts = SqliteConnectOptions::from_str("sqlite://")?
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(10));
        let pool = SqlitePoolOptions::new().max_connections(4).connect_with(opts).await?;
        for stmt in SCHEMA {
            sqlx::query(stmt).execute(&pool).await?;
        }
        for (table, column, def) in ADDED_COLUMNS {
            let cols = sqlx::query(&format!("PRAGMA table_info({table})")).fetch_all(&pool).await?;
            if !cols.iter().any(|r| r.get::<String, _>(1) == *column) {
                sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN {column} {def}")).execute(&pool).await?;
            }
        }
        Ok(Db { pool })
    }

    pub async fn apply(&self, ops: Vec<DbOp>) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for op in ops {
            match op {
                DbOp::Event(e) => {
                    sqlx::query("INSERT INTO events (ts, mountpoint, kind, detail) VALUES (?, ?, ?, ?)")
                        .bind(e.ts)
                        .bind(e.mountpoint)
                        .bind(e.kind)
                        .bind(e.detail)
                        .execute(&mut *tx)
                        .await?;
                }
                DbOp::Minutes(rows) => {
                    for m in rows {
                        sqlx::query(
                            "INSERT OR REPLACE INTO base_minutes (mountpoint, minute, state, bytes, satellites, h_offset) VALUES (?, ?, ?, ?, ?, ?)",
                        )
                        .bind(m.mountpoint)
                        .bind(m.minute)
                        .bind(m.state as i64)
                        .bind(m.bytes as i64)
                        .bind(m.satellites.map(|s| s as i64))
                        .bind(m.h_offset)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                DbOp::BaseState(s) => {
                    let (p, t) = match s.position {
                        Some((p, t)) => (Some(p), Some(t)),
                        None => (None, None),
                    };
                    // Keep an older position when this update carries none.
                    sqlx::query(
                        "INSERT INTO base_state (mountpoint, last_seen, pos_x, pos_y, pos_z, pos_ts) VALUES (?, ?, ?, ?, ?, ?)
                         ON CONFLICT(mountpoint) DO UPDATE SET
                           last_seen = COALESCE(excluded.last_seen, last_seen),
                           pos_x = COALESCE(excluded.pos_x, pos_x), pos_y = COALESCE(excluded.pos_y, pos_y),
                           pos_z = COALESCE(excluded.pos_z, pos_z), pos_ts = COALESCE(excluded.pos_ts, pos_ts)",
                    )
                    .bind(s.mountpoint)
                    .bind(s.last_seen)
                    .bind(p.map(|p| p[0]))
                    .bind(p.map(|p| p[1]))
                    .bind(p.map(|p| p[2]))
                    .bind(t)
                    .execute(&mut *tx)
                    .await?;
                }
                DbOp::RoverSession(r) => {
                    sqlx::query(
                        "INSERT INTO rover_sessions (username, mountpoint, ip, start_ts, end_ts, bytes, distance_km) VALUES (?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(r.username)
                    .bind(r.mountpoint)
                    .bind(r.ip)
                    .bind(r.start_ts)
                    .bind(r.end_ts)
                    .bind(r.bytes as i64)
                    .bind(r.distance_km)
                    .execute(&mut *tx)
                    .await?;
                }
                DbOp::RawFile(f) => {
                    // A file that changes after upload (should not happen: hours are
                    // closed before upload) must be uploaded again.
                    sqlx::query(
                        "INSERT INTO raw_files (mountpoint, hour, path, bytes) VALUES (?, ?, ?, ?)
                         ON CONFLICT(mountpoint, hour) DO UPDATE SET
                           path = excluded.path,
                           uploaded_at = CASE WHEN excluded.bytes = bytes THEN uploaded_at ELSE NULL END,
                           local_deleted = 0,
                           bytes = excluded.bytes",
                    )
                        .bind(f.mountpoint)
                        .bind(f.hour)
                        .bind(f.path)
                        .bind(f.bytes as i64)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        tx.commit().await
    }

    /// Runs the writer: batches whatever is queued into one transaction.
    pub async fn writer(self, mut rx: mpsc::UnboundedReceiver<DbOp>) {
        while let Some(first) = rx.recv().await {
            let mut ops = vec![first];
            while let Ok(op) = rx.try_recv() {
                ops.push(op);
                if ops.len() >= 500 {
                    break;
                }
            }
            if let Err(e) = self.apply(ops).await {
                eprintln!("[db] write failed: {e}");
            }
        }
    }

    pub async fn recent_events(&self, limit: i64) -> Result<Vec<Event>, sqlx::Error> {
        let rows = sqlx::query("SELECT ts, mountpoint, kind, detail FROM events ORDER BY id DESC LIMIT ?")
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        let mut out: Vec<Event> = rows
            .iter()
            .map(|r| Event { ts: r.get(0), mountpoint: r.get(1), kind: r.get(2), detail: r.get(3) })
            .collect();
        out.reverse();
        Ok(out)
    }

    /// Per-minute states since `from_minute`, per mountpoint, oldest first.
    pub async fn minutes_since(&self, from_minute: i64) -> Result<HashMap<String, Vec<(i64, u8)>>, sqlx::Error> {
        let rows = sqlx::query("SELECT mountpoint, minute, state FROM base_minutes WHERE minute >= ? ORDER BY minute")
            .bind(from_minute)
            .fetch_all(&self.pool)
            .await?;
        let mut out: HashMap<String, Vec<(i64, u8)>> = HashMap::new();
        for r in rows {
            out.entry(r.get(0)).or_default().push((r.get(1), r.get::<i64, _>(2) as u8));
        }
        Ok(out)
    }

    /// States of one base for the minutes `from <= minute < to`, oldest first.
    pub async fn minutes_between(&self, mountpoint: &str, from: i64, to: i64) -> Result<Vec<(i64, u8)>, sqlx::Error> {
        let rows = sqlx::query("SELECT minute, state FROM base_minutes WHERE mountpoint = ? AND minute >= ? AND minute < ? ORDER BY minute")
            .bind(mountpoint)
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get::<i64, _>(1) as u8)).collect())
    }

    /// Minutes online / minutes recorded since `from_minute`, per mountpoint.
    /// Minutes when the caster itself was down are not recorded and not counted.
    pub async fn uptime_since(&self, from_minute: i64) -> Result<HashMap<String, (i64, i64)>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT mountpoint, SUM(state = 1), COUNT(*) FROM base_minutes WHERE minute >= ? GROUP BY mountpoint",
        )
        .bind(from_minute)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| (r.get(0), (r.get(1), r.get(2)))).collect())
    }

    pub async fn base_states(&self) -> Result<Vec<BaseState>, sqlx::Error> {
        let rows = sqlx::query("SELECT mountpoint, last_seen, pos_x, pos_y, pos_z, pos_ts FROM base_state")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let pos = match (r.get::<Option<f64>, _>(2), r.get::<Option<f64>, _>(3), r.get::<Option<f64>, _>(4), r.get::<Option<f64>, _>(5)) {
                    (Some(x), Some(y), Some(z), Some(t)) => Some(([x, y, z], t)),
                    _ => None,
                };
                BaseState { mountpoint: r.get(0), last_seen: r.get(1), position: pos }
            })
            .collect())
    }

    pub async fn recent_rover_sessions(&self, limit: i64) -> Result<Vec<RoverSessionRow>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT username, mountpoint, ip, start_ts, end_ts, bytes, distance_km FROM rover_sessions ORDER BY end_ts DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| RoverSessionRow {
                username: r.get(0),
                mountpoint: r.get(1),
                ip: r.get(2),
                start_ts: r.get(3),
                end_ts: r.get(4),
                bytes: r.get::<i64, _>(5) as u64,
                distance_km: r.get(6),
            })
            .collect())
    }

    /// Raw files of a base, newest first; `day_start` limits to one UTC day.
    pub async fn raw_files(&self, mountpoint: &str, day_start: Option<i64>) -> Result<Vec<RawFile>, sqlx::Error> {
        let (from, to) = match day_start {
            Some(d) => (d / 3600, d / 3600 + 24),
            None => (i64::MIN, i64::MAX),
        };
        self.raw_files_between(mountpoint, from, to).await
    }

    /// Raw files of the hours `from <= hour < to`, newest first.
    pub async fn raw_files_between(&self, mountpoint: &str, from: i64, to: i64) -> Result<Vec<RawFile>, sqlx::Error> {
        let rows = sqlx::query(&format!(
            "SELECT {RAW_COLUMNS} FROM raw_files WHERE mountpoint = ? AND hour >= ? AND hour < ? ORDER BY hour DESC"
        ))
        .bind(mountpoint)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(raw_row).collect())
    }

    /// Closed files (hour < `before_hour`) not yet in S3, oldest first.
    pub async fn pending_uploads(&self, before_hour: i64, limit: i64) -> Result<Vec<RawFile>, sqlx::Error> {
        let rows = sqlx::query(&format!(
            "SELECT {RAW_COLUMNS} FROM raw_files WHERE uploaded_at IS NULL AND local_deleted = 0 AND hour < ? ORDER BY hour LIMIT ?"
        ))
        .bind(before_hour)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(raw_row).collect())
    }

    pub async fn pending_upload_count(&self) -> Result<i64, sqlx::Error> {
        let r = sqlx::query("SELECT COUNT(*) FROM raw_files WHERE uploaded_at IS NULL AND local_deleted = 0")
            .fetch_one(&self.pool)
            .await?;
        Ok(r.get(0))
    }

    /// Records a successful upload of exactly `bytes` bytes. Returns false when
    /// the file changed meanwhile (it stays pending).
    pub async fn mark_uploaded(&self, mountpoint: &str, hour: i64, bytes: u64, at: f64) -> Result<bool, sqlx::Error> {
        let r = sqlx::query("UPDATE raw_files SET uploaded_at = ?, bytes = ? WHERE mountpoint = ? AND hour = ? AND bytes <= ?")
            .bind(at)
            .bind(bytes as i64)
            .bind(mountpoint)
            .bind(hour)
            .bind(bytes as i64)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Uploaded files still on this server with hour < `before_hour`; marks
    /// them as deleted locally and returns their paths.
    pub async fn take_local_deletable(&self, before_hour: i64) -> Result<Vec<String>, sqlx::Error> {
        let rows = sqlx::query("SELECT path FROM raw_files WHERE uploaded_at IS NOT NULL AND local_deleted = 0 AND hour < ?")
            .bind(before_hour)
            .fetch_all(&self.pool)
            .await?;
        sqlx::query("UPDATE raw_files SET local_deleted = 1 WHERE uploaded_at IS NOT NULL AND local_deleted = 0 AND hour < ?")
            .bind(before_hour)
            .execute(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }

    /// (bytes on this server, bytes in S3).
    pub async fn raw_total_bytes(&self) -> Result<(i64, i64), sqlx::Error> {
        let r = sqlx::query(
            "SELECT COALESCE(SUM(CASE WHEN local_deleted = 0 THEN bytes END), 0),
                    COALESCE(SUM(CASE WHEN uploaded_at IS NOT NULL THEN bytes END), 0) FROM raw_files",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok((r.get(0), r.get(1)))
    }

    /// Deletes rows older than the cut-offs; returns raw file paths to delete.
    pub async fn prune(&self, raw_before_hour: Option<i64>, history_before: Option<f64>) -> Result<Vec<String>, sqlx::Error> {
        let mut paths = Vec::new();
        if let Some(h) = raw_before_hour {
            let rows = sqlx::query("SELECT path FROM raw_files WHERE hour < ?").bind(h).fetch_all(&self.pool).await?;
            paths = rows.into_iter().map(|r| r.get(0)).collect();
            sqlx::query("DELETE FROM raw_files WHERE hour < ?").bind(h).execute(&self.pool).await?;
        }
        if let Some(t) = history_before {
            sqlx::query("DELETE FROM events WHERE ts < ?").bind(t).execute(&self.pool).await?;
            sqlx::query("DELETE FROM base_minutes WHERE minute < ?").bind((t / 60.0) as i64).execute(&self.pool).await?;
            sqlx::query("DELETE FROM rover_sessions WHERE end_ts < ?").bind(t).execute(&self.pool).await?;
        }
        Ok(paths)
    }
}

const RAW_COLUMNS: &str = "mountpoint, hour, path, bytes, uploaded_at, local_deleted";

fn raw_row(r: &sqlx::sqlite::SqliteRow) -> RawFile {
    RawFile {
        mountpoint: r.get(0),
        hour: r.get(1),
        path: r.get(2),
        bytes: r.get::<i64, _>(3) as u64,
        uploaded_at: r.get(4),
        local: r.get::<i64, _>(5) == 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    async fn open(name: &str) -> Db {
        let dir = std::env::temp_dir().join(format!("ntrip-db-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Db::open(&dir.join("caster.db")).await.unwrap()
    }

    #[test]
    fn stores_and_reads_everything() {
        rt().block_on(async {
            let db = open("all").await;
            let e = |ts: f64, kind: &str| DbOp::Event(Event { ts, mountpoint: "KBN01".into(), kind: kind.into(), detail: "d".into() });
            let m = |minute: i64, state: u8| Minute { mountpoint: "KBN01".into(), minute, state, bytes: 100, satellites: Some(20), h_offset: Some(0.01) };
            db.apply(vec![
                e(10.0, "base_connected"),
                e(20.0, "base_stalled"),
                DbOp::Minutes(vec![m(1000, 1), m(1001, 1), m(1002, 2), m(1003, 0)]),
                DbOp::BaseState(BaseState { mountpoint: "KBN01".into(), last_seen: Some(5.0), position: Some(([1.0, 2.0, 3.0], 4.0)) }),
                DbOp::BaseState(BaseState { mountpoint: "KBN01".into(), last_seen: Some(9.0), position: None }),
                DbOp::RoverSession(RoverSessionRow { username: "andi".into(), mountpoint: "KBN01".into(), ip: "1.2.3.4".into(), start_ts: 1.0, end_ts: 2.0, bytes: 7, distance_km: Some(3.5) }),
                DbOp::RawFile(RawFile::recording("KBN01", 500_000, "raw/a".into(), 10)),
                DbOp::RawFile(RawFile::recording("KBN01", 500_000, "raw/a".into(), 25)),
                DbOp::RawFile(RawFile::recording("KBN01", 500_030, "raw/b".into(), 5)),
            ])
            .await
            .unwrap();

            let ev = db.recent_events(10).await.unwrap();
            assert_eq!(ev.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["base_connected", "base_stalled"]);
            assert_eq!(db.minutes_since(1001).await.unwrap()["KBN01"], vec![(1001, 1), (1002, 2), (1003, 0)]);
            assert_eq!(db.uptime_since(0).await.unwrap()["KBN01"], (2, 4));
            let st = &db.base_states().await.unwrap()[0];
            assert_eq!(st.last_seen, Some(9.0));
            assert_eq!(st.position, Some(([1.0, 2.0, 3.0], 4.0)), "position kept when an update has none");
            assert_eq!(db.recent_rover_sessions(5).await.unwrap()[0].distance_km, Some(3.5));
            let files = db.raw_files("KBN01", None).await.unwrap();
            assert_eq!(files.iter().map(|f| (f.hour, f.bytes)).collect::<Vec<_>>(), [(500_030, 5), (500_000, 25)]);
            let day = db.raw_files("KBN01", Some(500_000 * 3600)).await.unwrap();
            assert_eq!(day.len(), 1, "500030 is the next day");
            assert_eq!(db.raw_total_bytes().await.unwrap(), (30, 0));

            let paths = db.prune(Some(500_010), Some(15.0)).await.unwrap();
            assert_eq!(paths, ["raw/a"]);
            assert_eq!(db.raw_files("KBN01", None).await.unwrap().len(), 1);
            assert_eq!(db.recent_events(10).await.unwrap().len(), 1, "event at 10 s removed, 20 s kept");
            assert_eq!(db.minutes_since(0).await.unwrap()["KBN01"].len(), 4, "minutes are after the cut-off");
            assert!(db.recent_rover_sessions(5).await.unwrap().is_empty());
            db.prune(None, Some(1002.0 * 60.0)).await.unwrap();
            assert_eq!(db.minutes_since(0).await.unwrap()["KBN01"], vec![(1002, 2), (1003, 0)]);
        });
    }

    #[test]
    fn upload_bookkeeping() {
        rt().block_on(async {
            let db = open("upload").await;
            let rec = |hour, bytes| DbOp::RawFile(RawFile::recording("K", hour, format!("raw/K/{hour}"), bytes));
            db.apply(vec![rec(10, 100), rec(11, 200), rec(12, 300)]).await.unwrap();

            // Only closed hours (< 12) are pending, oldest first.
            let p = db.pending_uploads(12, 10).await.unwrap();
            assert_eq!(p.iter().map(|f| f.hour).collect::<Vec<_>>(), [10, 11]);
            assert!(db.mark_uploaded("K", 10, 100, 1.0).await.unwrap());
            assert_eq!(db.pending_upload_count().await.unwrap(), 2);
            assert_eq!(db.raw_total_bytes().await.unwrap(), (600, 100));

            // A file that grew after being read stays pending.
            db.apply(vec![rec(11, 250)]).await.unwrap();
            assert!(!db.mark_uploaded("K", 11, 200, 2.0).await.unwrap());
            assert!(db.mark_uploaded("K", 11, 250, 2.0).await.unwrap());
            // Re-recording an uploaded hour with new data clears the upload.
            db.apply(vec![rec(11, 260)]).await.unwrap();
            assert_eq!(db.pending_uploads(12, 10).await.unwrap()[0].hour, 11);
            db.apply(vec![rec(11, 260)]).await.unwrap();
            assert!(db.mark_uploaded("K", 11, 260, 3.0).await.unwrap());

            // Only uploaded files are deleted locally, and only once.
            assert_eq!(db.take_local_deletable(13).await.unwrap(), ["raw/K/10", "raw/K/11"]);
            assert!(db.take_local_deletable(13).await.unwrap().is_empty());
            let files = db.raw_files("K", None).await.unwrap();
            assert_eq!(files.iter().map(|f| (f.hour, f.local, f.uploaded_at.is_some())).collect::<Vec<_>>(),
                [(12, true, false), (11, false, true), (10, false, true)]);
            assert_eq!(db.raw_total_bytes().await.unwrap(), (300, 360));
            assert!(db.pending_uploads(13, 10).await.unwrap().iter().all(|f| f.hour == 12), "deleted files are not re-uploaded");
        });
    }

    #[test]
    fn upload_marked_deleted_when_file_grows() {
        rt().block_on(async {
            let db = open("upload_grow").await;
            let rec = |hour, bytes| DbOp::RawFile(RawFile::recording("K", hour, format!("raw/K/{hour}"), bytes));
            db.apply(vec![rec(10, 100)]).await.unwrap();
            assert!(db.mark_uploaded("K", 10, 100, 1.0).await.unwrap());

            // File grows after upload - should be marked for re-upload
            db.apply(vec![rec(10, 150)]).await.unwrap();
            let pending = db.pending_uploads(20, 10).await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].hour, 10);
            assert!(pending[0].local); // Still on local disk for re-upload
        });
    }

    #[test]
    fn prune_removes_only_old_files() {
        rt().block_on(async {
            let db = open("prune").await;
            let rec = |hour, bytes| DbOp::RawFile(RawFile::recording("K", hour, format!("raw/K/{hour}"), bytes));
            db.apply(vec![rec(100, 100), rec(200, 200), rec(300, 300)]).await.unwrap();

            // Prune files before hour 200
            let paths = db.prune(Some(200), None).await.unwrap();
            assert_eq!(paths, ["raw/K/100"]);
            assert_eq!(db.raw_files("K", None).await.unwrap().len(), 2);
        });
    }

    #[test]
    fn upload_error_handling() {
        rt().block_on(async {
            let db = open("upload_errors").await;
            let rec = |hour, bytes| DbOp::RawFile(RawFile::recording("K", hour, format!("raw/K/{hour}"), bytes));
            db.apply(vec![rec(10, 100), rec(11, 200)]).await.unwrap();

            // Mark first file as uploaded
            assert!(db.mark_uploaded("K", 10, 100, 1.0).await.unwrap());

            // Second file still pending
            let pending = db.pending_uploads(20, 10).await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].hour, 11);
        });
    }

    #[test]
    fn adds_new_columns_to_an_old_database() {
        rt().block_on(async {
            let dir = std::env::temp_dir().join(format!("ntrip-db-old-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("caster.db");
            {
                let opts = SqliteConnectOptions::from_str("sqlite://").unwrap().filename(&path).create_if_missing(true);
                let pool = SqlitePoolOptions::new().connect_with(opts).await.unwrap();
                sqlx::query("CREATE TABLE raw_files (mountpoint TEXT NOT NULL, hour INTEGER NOT NULL, path TEXT NOT NULL, bytes INTEGER NOT NULL, PRIMARY KEY (mountpoint, hour)) WITHOUT ROWID")
                    .execute(&pool).await.unwrap();
                sqlx::query("INSERT INTO raw_files VALUES ('K', 1, 'raw/x', 5)").execute(&pool).await.unwrap();
                pool.close().await;
            }
            let db = Db::open(&path).await.unwrap();
            let f = &db.raw_files("K", None).await.unwrap()[0];
            assert_eq!((f.bytes, f.local, f.uploaded_at), (5, true, None));
        });
    }

    #[test]
    fn writer_batches_ops_from_a_channel() {
        rt().block_on(async {
            let db = open("writer").await;
            let (tx, rx) = mpsc::unbounded_channel();
            for i in 0..50 {
                tx.send(DbOp::Event(Event { ts: i as f64, mountpoint: String::new(), kind: "k".into(), detail: String::new() })).unwrap();
            }
            drop(tx);
            db.clone().writer(rx).await;
            assert_eq!(db.recent_events(100).await.unwrap().len(), 50);
        });
    }
}

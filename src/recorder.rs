//! Records each base's RTCM stream to hourly files for post-processing:
//! `<data_dir>/raw/<MOUNT>/<YYYY-MM-DD>/<MOUNT>_<YYYYMMDD>_<HH>00.rtcm3` (UTC).
//!
//! Files contain the stream exactly as the base sent it. Emlid Studio,
//! RTKLIB RTKCONV / convbin and most PPK tools read RTCM 3 directly and
//! convert it to RINEX.

use crate::db::{DbOp, RawFile};
use crate::state::{unix_now, Chunk, Hub};
use crate::timeutil::day_string;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::{error::RecvError, Receiver};

const FLUSH_EVERY: Duration = Duration::from_secs(5);
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// Path of the file for `hour` (unix time / 3600), relative to `data_dir`.
pub fn relative_path(mountpoint: &str, hour: i64) -> String {
    let day = day_string(hour * 3600);
    let compact = day.replace('-', "");
    format!("raw/{mountpoint}/{day}/{mountpoint}_{compact}_{:02}00.rtcm3", hour.rem_euclid(24))
}

struct Current {
    hour: i64,
    rel: String,
    abs: PathBuf,
    out: BufWriter<File>,
    flushed: Instant,
    reported: Instant,
}

/// Starts recording on its own thread; ends when the base stream closes.
pub fn spawn(hub: Arc<Hub>, mountpoint: String, rx: Receiver<Chunk>) {
    std::thread::Builder::new()
        .name(format!("rec-{mountpoint}"))
        .spawn(move || record(&hub, &mountpoint, rx))
        .expect("spawn recorder thread");
}

fn report(hub: &Hub, mountpoint: &str, cur: &mut Current) {
    let _ = cur.out.flush();
    cur.flushed = Instant::now();
    cur.reported = Instant::now();
    if let Ok(meta) = std::fs::metadata(&cur.abs) {
        hub.store(DbOp::RawFile(RawFile {
            mountpoint: mountpoint.into(),
            hour: cur.hour,
            path: cur.rel.clone(),
            bytes: meta.len(),
        }));
    }
}

fn open(data_dir: &Path, mountpoint: &str, hour: i64) -> std::io::Result<Current> {
    let rel = relative_path(mountpoint, hour);
    let abs = data_dir.join(&rel);
    if let Some(dir) = abs.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Append: a base that reconnects within the hour continues the same file.
    let f = OpenOptions::new().create(true).append(true).open(&abs)?;
    Ok(Current { hour, rel, abs, out: BufWriter::with_capacity(64 * 1024, f), flushed: Instant::now(), reported: Instant::now() })
}

fn record(hub: &Hub, mountpoint: &str, mut rx: Receiver<Chunk>) {
    let data_dir = hub.config.server.data_dir.clone();
    let mut cur: Option<Current> = None;
    let mut failed_hour: Option<i64> = None;
    loop {
        let chunk = match rx.blocking_recv() {
            Ok(c) => c,
            Err(RecvError::Lagged(n)) => {
                eprintln!("[raw] {mountpoint}: recorder fell behind, {n} chunks not recorded");
                continue;
            }
            Err(RecvError::Closed) => break,
        };
        let hour = (unix_now() / 3600.0) as i64;
        if cur.as_ref().is_some_and(|c| c.hour != hour) {
            report(hub, mountpoint, cur.as_mut().unwrap());
            cur = None;
        }
        if cur.is_none() && failed_hour != Some(hour) {
            match open(&data_dir, mountpoint, hour) {
                Ok(c) => {
                    cur = Some(c);
                    report(hub, mountpoint, cur.as_mut().unwrap());
                }
                Err(e) => {
                    // Try again next hour; say so once per hour.
                    failed_hour = Some(hour);
                    hub.event(mountpoint, "raw_record_error", &format!("cannot open raw file: {e}"));
                }
            }
        }
        let Some(c) = cur.as_mut() else { continue };
        if let Err(e) = c.out.write_all(&chunk) {
            failed_hour = Some(hour);
            hub.event(mountpoint, "raw_record_error", &format!("cannot write raw file: {e}"));
            cur = None;
            continue;
        }
        if c.reported.elapsed() >= REPORT_EVERY {
            report(hub, mountpoint, c);
        } else if c.flushed.elapsed() >= FLUSH_EVERY {
            let _ = c.out.flush();
            c.flushed = Instant::now();
        }
    }
    if let Some(c) = cur.as_mut() {
        report(hub, mountpoint, c);
    }
}

/// Deletes raw files (paths relative to `data_dir`) and directories left empty.
pub fn delete_files(data_dir: &Path, paths: &[String]) {
    for rel in paths {
        // Paths come from our own database, but never leave data_dir/raw.
        if !rel.starts_with("raw/") || rel.contains("..") {
            continue;
        }
        let abs = data_dir.join(rel);
        let _ = std::fs::remove_file(&abs);
        let mut dir = abs.parent().map(Path::to_path_buf);
        while let Some(d) = dir {
            if d == data_dir.join("raw") || std::fs::remove_dir(&d).is_err() {
                break; // not empty (or the raw root)
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hourly_path_is_utc_day_and_hour() {
        // 2026-12-09 13:xx UTC
        let hour = (1_796_774_400 + 13 * 3600) / 3600;
        assert_eq!(relative_path("KBN01", hour), "raw/KBN01/2026-12-09/KBN01_20261209_1300.rtcm3");
    }

    #[test]
    fn delete_removes_files_and_empty_folders_only_inside_raw() {
        let dir = std::env::temp_dir().join(format!("ntrip-rec-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = "raw/K/2026-01-01/a.rtcm3".to_string();
        let b = "raw/K/2026-01-02/b.rtcm3".to_string();
        for p in [&a, &b] {
            std::fs::create_dir_all(dir.join(p).parent().unwrap()).unwrap();
            std::fs::write(dir.join(p), b"x").unwrap();
        }
        std::fs::write(dir.join("keep.txt"), b"x").unwrap();
        delete_files(&dir, &[a.clone(), "../keep.txt".into(), "keep.txt".into()]);
        assert!(!dir.join(&a).exists());
        assert!(!dir.join("raw/K/2026-01-01").exists(), "empty day folder removed");
        assert!(dir.join(&b).exists());
        assert!(dir.join("keep.txt").exists());
    }
}

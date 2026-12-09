//! Shared caster state: base streams, rover sessions, users, events.

use crate::config::{self, Config};
use crate::geo;
use crate::rtcm::{self, Frame, StationPosition, CONSTELLATIONS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub type Chunk = Arc<[u8]>;

const EVENT_CAP: usize = 1000;
const UPTIME_MINUTES: usize = 24 * 60;
const MIN_SATELLITES: u32 = 10;
const POSITION_MSG_MAX_AGE: Duration = Duration::from_secs(60);
const AUTH_WINDOW: Duration = Duration::from_secs(300);
const AUTH_MAX_FAILURES: u32 = 10;

pub fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub ts: f64,
    pub mountpoint: String,
    pub kind: String,
    pub detail: String,
}

#[derive(Default)]
struct MsgStat {
    count: u64,
    last: Option<Instant>,
    /// Smoothed seconds between messages.
    interval: Option<f64>,
}

#[derive(Default)]
pub struct BaseRuntime {
    sender: Option<broadcast::Sender<Chunk>>,
    conn_id: u64,
    connected_at: Option<(Instant, f64)>,
    remote: Option<SocketAddr>,
    last_data: Option<Instant>,
    last_seen_unix: Option<f64>,
    bytes_total: u64,
    rate_window: Option<(Instant, u64)>,
    rate_bps: f64,
    msgs: BTreeMap<u16, MsgStat>,
    sats: [Option<(u32, Instant)>; 6],
    position: Option<(StationPosition, Instant)>,
    crc_errors: u64,
    ever_connected: bool,
    stalled: bool,
    offset_warned: bool,
    /// Per-minute samples, oldest first: 0 offline, 1 online, 2 stalled.
    uptime: VecDeque<u8>,
}

impl BaseRuntime {
    pub fn is_connected(&self) -> bool {
        self.sender.is_some()
    }
}

pub struct RoverSession {
    pub username: String,
    pub mountpoint: String,
    pub ip: IpAddr,
    pub since: (Instant, f64),
    pub bytes: u64,
    pub last_fix: Option<((f64, f64), Instant)>,
}

#[derive(Default, Clone)]
pub struct SyncStatus {
    pub last_ok: Option<f64>,
    pub last_error: Option<(f64, String)>,
    pub users: usize,
}

pub struct Hub {
    pub config: Config,
    bases: Mutex<HashMap<String, BaseRuntime>>,
    rovers: Mutex<HashMap<u64, RoverSession>>,
    /// Users from Django: name → sha256(password).
    users: RwLock<HashMap<String, [u8; 32]>>,
    pub sync: Mutex<SyncStatus>,
    events: Mutex<VecDeque<Event>>,
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    next_id: AtomicU64,
    started: f64,
}

impl Hub {
    pub fn new(config: Config) -> Arc<Hub> {
        let mut bases = HashMap::new();
        for b in &config.bases {
            bases.insert(b.mountpoint.clone(), BaseRuntime::default());
        }
        let hub = Hub {
            config,
            bases: Mutex::new(bases),
            rovers: Mutex::new(HashMap::new()),
            users: RwLock::new(HashMap::new()),
            sync: Mutex::new(SyncStatus::default()),
            events: Mutex::new(VecDeque::new()),
            failures: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            started: unix_now(),
        };
        hub.load_events();
        hub.event("", "caster_started", "");
        Arc::new(hub)
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    // ---------- events ----------

    fn events_path(&self) -> std::path::PathBuf {
        self.config.server.data_dir.join("events.jsonl")
    }

    fn load_events(&self) {
        let Ok(text) = std::fs::read_to_string(self.events_path()) else { return };
        let mut ev = self.events.lock().unwrap();
        for line in text.lines() {
            if let Ok(e) = serde_json::from_str::<Event>(line) {
                ev.push_back(e);
                if ev.len() > EVENT_CAP {
                    ev.pop_front();
                }
            }
        }
    }

    pub fn event(&self, mountpoint: &str, kind: &str, detail: &str) {
        let e = Event { ts: unix_now(), mountpoint: mountpoint.into(), kind: kind.into(), detail: detail.into() };
        if let Ok(line) = serde_json::to_string(&e) {
            let _ = std::fs::create_dir_all(&self.config.server.data_dir);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.events_path()) {
                let _ = writeln!(f, "{line}");
            }
        }
        eprintln!("[event] {} {} {}", e.mountpoint, e.kind, e.detail);
        let mut ev = self.events.lock().unwrap();
        ev.push_back(e);
        if ev.len() > EVENT_CAP {
            ev.pop_front();
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().iter().cloned().collect()
    }

    // ---------- auth ----------

    pub fn auth_blocked(&self, ip: IpAddr) -> bool {
        let f = self.failures.lock().unwrap();
        matches!(f.get(&ip), Some((n, t)) if *n >= AUTH_MAX_FAILURES && t.elapsed() < AUTH_WINDOW)
    }

    pub fn auth_failed(&self, ip: IpAddr) {
        let mut f = self.failures.lock().unwrap();
        let e = f.entry(ip).or_insert((0, Instant::now()));
        if e.1.elapsed() >= AUTH_WINDOW {
            *e = (0, Instant::now());
        }
        e.0 += 1;
        if f.len() > 10_000 {
            f.retain(|_, (_, t)| t.elapsed() < AUTH_WINDOW);
        }
    }

    pub fn auth_ok(&self, ip: IpAddr) {
        self.failures.lock().unwrap().remove(&ip);
    }

    pub fn check_base(&self, mountpoint: &str, username: Option<&str>, password: &str) -> bool {
        let Some(b) = self.config.base(mountpoint) else { return false };
        if let Some(u) = username {
            if !b.username.is_empty() && b.username != u {
                return false;
            }
        }
        config::verify_password(&b.password, password)
    }

    pub fn check_rover(&self, username: &str, password: &str) -> bool {
        if let Some(r) = self.config.rovers.iter().find(|r| r.username == username) {
            return config::verify_password(&r.password, password);
        }
        let users = self.users.read().unwrap();
        match users.get(username) {
            Some(h) => config::constant_time_eq(h, &config::sha256(password.as_bytes())),
            None => false,
        }
    }

    pub fn set_users(&self, users: HashMap<String, [u8; 32]>) {
        let n = users.len();
        *self.users.write().unwrap() = users;
        self.sync.lock().unwrap().users = n;
    }

    // ---------- bases ----------

    /// Registers a new source connection for `mountpoint`, replacing any
    /// previous one (its rovers are disconnected and reconnect).
    pub fn base_connected(&self, mountpoint: &str, remote: SocketAddr) -> (u64, broadcast::Sender<Chunk>) {
        let id = self.next_id();
        let (tx, _) = broadcast::channel(512);
        let replaced;
        {
            let mut bases = self.bases.lock().unwrap();
            let b = bases.entry(mountpoint.to_string()).or_default();
            replaced = b.sender.is_some();
            b.sender = Some(tx.clone());
            b.conn_id = id;
            b.ever_connected = true;
            b.connected_at = Some((Instant::now(), unix_now()));
            b.remote = Some(remote);
            b.stalled = false;
            b.rate_window = None;
            b.rate_bps = 0.0;
        }
        let detail = if replaced { format!("from {} (replaced previous connection)", remote.ip()) } else { format!("from {}", remote.ip()) };
        self.event(mountpoint, "base_connected", &detail);
        (id, tx)
    }

    pub fn base_disconnected(&self, mountpoint: &str, conn_id: u64, reason: &str) {
        let duration = {
            let mut bases = self.bases.lock().unwrap();
            let Some(b) = bases.get_mut(mountpoint) else { return };
            if b.conn_id != conn_id || b.sender.is_none() {
                return; // already replaced by a newer connection
            }
            b.sender = None;
            b.stalled = false;
            b.rate_bps = 0.0;
            b.rate_window = None;
            b.connected_at.take().map(|(t, _)| t.elapsed())
        };
        let mut detail = reason.to_string();
        if let Some(d) = duration {
            detail = format!("{reason}; was connected {}", fmt_duration(d));
        }
        self.event(mountpoint, "base_disconnected", &detail);
    }

    /// Data from a base: updates statistics. Forwarding is done by the caller.
    pub fn base_data(&self, mountpoint: &str, conn_id: u64, bytes: usize, frames: &[Frame], crc_errors: u64) {
        let now = Instant::now();
        let mut resumed = false;
        let mut offset_event: Option<(&str, String)> = None;
        {
            let mut bases = self.bases.lock().unwrap();
            let Some(b) = bases.get_mut(mountpoint) else { return };
            if b.conn_id != conn_id {
                return;
            }
            b.last_data = Some(now);
            b.last_seen_unix = Some(unix_now());
            b.bytes_total += bytes as u64;
            b.crc_errors = crc_errors;
            if b.stalled {
                b.stalled = false;
                resumed = true;
            }
            match &mut b.rate_window {
                Some((start, n)) => {
                    *n += bytes as u64;
                    let secs = start.elapsed().as_secs_f64();
                    if secs >= 10.0 {
                        b.rate_bps = *n as f64 / secs;
                        b.rate_window = Some((now, 0));
                    }
                }
                None => b.rate_window = Some((now, bytes as u64)),
            }
            for f in frames {
                let s = b.msgs.entry(f.msg_type).or_default();
                if let Some(last) = s.last {
                    let dt = now.duration_since(last).as_secs_f64();
                    if dt > 0.05 {
                        s.interval = Some(match s.interval {
                            Some(i) => i * 0.8 + dt * 0.2,
                            None => dt,
                        });
                    }
                }
                s.count += 1;
                s.last = Some(now);
                if let (Some(c), Some((n, _))) = (rtcm::constellation(f.msg_type), rtcm::msm_satellites(f)) {
                    b.sats[c] = Some((n, now));
                }
                if let Some(p) = rtcm::station_position(f) {
                    b.position = Some((p, now));
                    if let Some(cfg) = self.config.base(mountpoint) {
                        let (h, _) = offset(cfg, &p);
                        let warn = h > self.config.server.position_warn_m;
                        if warn && !b.offset_warned {
                            b.offset_warned = true;
                            offset_event = Some(("position_offset", format!("reported position is {h:.2} m (horizontal) from the registered one")));
                        } else if !warn && b.offset_warned {
                            b.offset_warned = false;
                            offset_event = Some(("position_ok", format!("reported position within {h:.2} m again")));
                        }
                    }
                }
            }
        }
        if resumed {
            self.event(mountpoint, "base_resumed", "data flowing again");
        }
        if let Some((kind, detail)) = offset_event {
            self.event(mountpoint, kind, &detail);
        }
    }

    /// Whether connection `conn_id` still owns `mountpoint`.
    pub fn is_current_base(&self, mountpoint: &str, conn_id: u64) -> bool {
        let bases = self.bases.lock().unwrap();
        bases.get(mountpoint).is_some_and(|b| b.conn_id == conn_id && b.sender.is_some())
    }

    pub fn subscribe(&self, mountpoint: &str) -> Option<broadcast::Receiver<Chunk>> {
        let bases = self.bases.lock().unwrap();
        bases.get(mountpoint)?.sender.as_ref().map(|s| s.subscribe())
    }

    /// Called every second: stalled detection. Every minute: uptime samples.
    pub fn tick(&self, minute: bool) {
        let stale = Duration::from_secs(self.config.server.stale_after_secs);
        let mut stalled = Vec::new();
        {
            let mut bases = self.bases.lock().unwrap();
            for (m, b) in bases.iter_mut() {
                if b.is_connected() && !b.stalled {
                    let since = b.last_data.or(b.connected_at.map(|c| c.0));
                    if since.is_some_and(|t| t.elapsed() > stale) {
                        b.stalled = true;
                        stalled.push(m.clone());
                    }
                }
                // No uptime history for a base that never connected: "never" says it all.
                if minute && b.ever_connected {
                    let sample = if !b.is_connected() { 0 } else if b.stalled { 2 } else { 1 };
                    b.uptime.push_back(sample);
                    if b.uptime.len() > UPTIME_MINUTES {
                        b.uptime.pop_front();
                    }
                }
            }
        }
        for m in stalled {
            self.event(&m, "base_stalled", &format!("no data for more than {} s", stale.as_secs()));
        }
    }

    /// Sourcetable lines for bases that are online and sending data.
    pub fn sourcetable_lines(&self) -> Vec<String> {
        let bases = self.bases.lock().unwrap();
        let mut out = Vec::new();
        for cfg in &self.config.bases {
            let Some(b) = bases.get(&cfg.mountpoint) else { continue };
            if !b.is_connected() || b.stalled || b.last_data.is_none() {
                continue;
            }
            let fresh = |t: &Instant| t.elapsed() < Duration::from_secs(60);
            let details: Vec<String> = b
                .msgs
                .iter()
                .filter(|(_, s)| s.last.as_ref().is_some_and(fresh))
                .map(|(t, s)| match s.interval {
                    Some(i) => format!("{t}({})", i.round().max(1.0) as u64),
                    None => t.to_string(),
                })
                .collect();
            let nav: Vec<&str> = (0..CONSTELLATIONS.len())
                .filter(|&i| b.sats[i].as_ref().is_some_and(|(_, t)| fresh(t)))
                .map(|i| ["GPS", "GLO", "GAL", "BDS", "QZS", "SBAS"][i])
                .collect();
            out.push(crate::ntrip::str_line(&crate::ntrip::StrEntry {
                mountpoint: &cfg.mountpoint,
                name: &cfg.name,
                format_details: details.join(","),
                nav_system: nav.join("+"),
                network: &self.config.server.caster_name,
                country: &cfg.country,
                lat: cfg.lat,
                lon: cfg.lon,
                bitrate: (b.rate_bps * 8.0).round() as u64,
            }));
        }
        out
    }

    // ---------- rovers ----------

    pub fn rover_connected(&self, username: &str, mountpoint: &str, ip: IpAddr) -> u64 {
        let id = self.next_id();
        self.rovers.lock().unwrap().insert(
            id,
            RoverSession {
                username: username.into(),
                mountpoint: mountpoint.into(),
                ip,
                since: (Instant::now(), unix_now()),
                bytes: 0,
                last_fix: None,
            },
        );
        id
    }

    pub fn rover_sent(&self, id: u64, bytes: usize) {
        if let Some(r) = self.rovers.lock().unwrap().get_mut(&id) {
            r.bytes += bytes as u64;
        }
    }

    pub fn rover_position(&self, id: u64, pos: (f64, f64)) {
        if let Some(r) = self.rovers.lock().unwrap().get_mut(&id) {
            r.last_fix = Some((pos, Instant::now()));
        }
    }

    pub fn rover_disconnected(&self, id: u64) {
        self.rovers.lock().unwrap().remove(&id);
    }

    // ---------- status for the web page ----------

    pub fn status_json(&self) -> Value {
        let now_unix = unix_now();
        let stale = self.config.server.stale_after_secs;
        let rovers = self.rovers.lock().unwrap();
        let bases = self.bases.lock().unwrap();
        let mut base_list = Vec::new();
        for cfg in &self.config.bases {
            let empty = BaseRuntime::default();
            let b = bases.get(&cfg.mountpoint).unwrap_or(&empty);
            let status = if b.is_connected() {
                if b.stalled { "stalled" } else { "online" }
            } else if b.ever_connected {
                "offline"
            } else {
                "never"
            };
            let mut issues: Vec<String> = Vec::new();
            match status {
                "stalled" => issues.push(format!("Connected but no data for more than {stale} s")),
                "offline" => issues.push("Base is not connected".into()),
                "never" => issues.push("Base has not connected since the caster started".into()),
                _ => {}
            }
            let fresh = |t: &Instant| t.elapsed() < Duration::from_secs(30);
            let sats: BTreeMap<&str, u32> = (0..CONSTELLATIONS.len())
                .filter_map(|i| b.sats[i].as_ref().filter(|(_, t)| fresh(t)).map(|(n, _)| (CONSTELLATIONS[i], *n)))
                .collect();
            let total: u32 = sats.values().sum();
            let mut position = Value::Null;
            if let Some((p, t)) = &b.position {
                let (lat, lon, h) = geo::from_ecef(p.ecef);
                let (hz, vt) = offset(cfg, p);
                position = json!({
                    "lat": lat, "lon": lon, "height": h,
                    "antenna_height": p.antenna_height,
                    "station_id": p.station_id,
                    "horizontal_offset_m": hz,
                    "vertical_offset_m": vt,
                    "age_s": t.elapsed().as_secs_f64(),
                });
                if hz > self.config.server.position_warn_m {
                    issues.push(format!("Reported position is {hz:.2} m from the registered position (base moved or wrong coordinates)"));
                }
            }
            if status == "online" {
                if b.position.as_ref().is_none_or(|(_, t)| t.elapsed() >= POSITION_MSG_MAX_AGE) {
                    issues.push("No station position message (1005/1006) in the last 60 s".into());
                }
                if total < MIN_SATELLITES && b.connected_at.is_some_and(|(t, _)| t.elapsed() > Duration::from_secs(30)) {
                    issues.push(format!("Only {total} satellites in the corrections"));
                }
            }
            let messages: Vec<Value> = b
                .msgs
                .iter()
                .map(|(t, s)| json!({
                    "type": t, "count": s.count,
                    "interval_s": s.interval,
                    "age_s": s.last.map(|l| l.elapsed().as_secs_f64()),
                }))
                .collect();
            let up: Vec<u8> = b.uptime.iter().copied().collect();
            let up_pct = if up.is_empty() { None } else { Some(up.iter().filter(|&&s| s == 1).count() as f64 * 100.0 / up.len() as f64) };
            let rover_count = rovers.values().filter(|r| r.mountpoint == cfg.mountpoint).count();
            base_list.push(json!({
                "mountpoint": cfg.mountpoint,
                "name": cfg.name,
                "registered": {"lat": cfg.lat, "lon": cfg.lon, "height": cfg.height},
                "status": status,
                "issues": issues,
                "remote_ip": b.remote.filter(|_| b.is_connected()).map(|r| r.ip().to_string()),
                "connected_since": b.connected_at.map(|c| c.1),
                "last_data_age_s": b.last_data.map(|t| t.elapsed().as_secs_f64()),
                "last_seen": b.last_seen_unix,
                "rate_bps": b.rate_bps,
                "bytes_total": b.bytes_total,
                "crc_errors": b.crc_errors,
                "satellites": sats,
                "satellites_total": total,
                "position": position,
                "messages": messages,
                "uptime_minutes": up,
                "uptime_pct": up_pct,
                "rovers": rover_count,
            }));
        }
        let mut rover_list: Vec<Value> = rovers
            .values()
            .map(|r| {
                let distance = r.last_fix.and_then(|((la, lo), _)| {
                    self.config.base(&r.mountpoint).map(|b| geo::distance_km(la, lo, b.lat, b.lon))
                });
                json!({
                    "username": r.username,
                    "mountpoint": r.mountpoint,
                    "ip": r.ip.to_string(),
                    "since": r.since.1,
                    "connected_s": r.since.0.elapsed().as_secs_f64(),
                    "bytes": r.bytes,
                    "distance_km": distance,
                    "fix_age_s": r.last_fix.map(|(_, t)| t.elapsed().as_secs_f64()),
                })
            })
            .collect();
        rover_list.sort_by(|a, b| a["username"].as_str().cmp(&b["username"].as_str()));
        let sync = self.sync.lock().unwrap().clone();
        let mut events = self.events();
        events.reverse();
        events.truncate(200);
        json!({
            "caster": self.config.server.caster_name,
            "now": now_unix,
            "started": self.started,
            "bases": base_list,
            "rovers": rover_list,
            "sync": {
                "enabled": self.config.django.is_some(),
                "last_ok": sync.last_ok,
                "last_error": sync.last_error.map(|(t, e)| json!({"ts": t, "error": e})),
                "users": sync.users,
                "static_users": self.config.rovers.len(),
            },
            "events": events,
        })
    }
}

/// Horizontal and vertical difference between reported and registered position.
fn offset(cfg: &crate::config::Base, p: &StationPosition) -> (f64, f64) {
    let reported = geo::from_ecef(p.ecef);
    let h = cfg.height.unwrap_or(reported.2);
    let [e, n, u] = geo::enu((cfg.lat, cfg.lon, h), p.ecef);
    ((e * e + n * n).sqrt(), if cfg.height.is_some() { u } else { 0.0 })
}

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 86_400 {
        format!("{}d {}h", s / 86_400, s % 86_400 / 3600)
    } else if s >= 3600 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::config::{hash_password, Config};
    use crate::rtcm::{testing, Scanner};

    pub fn test_config(dir: &std::path::Path) -> Config {
        let h = |p: &str| hash_password(p);
        let text = format!(
            "[server]\ndata_dir = {dir:?}\nstale_after_secs = 1\n[admin]\nusername = \"admin\"\npassword = \"{}\"\n\
             [[base]]\nmountpoint = \"KBN01\"\nname = \"Kebun Satu\"\nlat = -0.5\nlon = 117.1\nheight = 50.0\npassword = \"{}\"\n\
             [[base]]\nmountpoint = \"KBN02\"\nlat = -1.5\nlon = 113.9\nusername = \"b2\"\npassword = \"{}\"\n\
             [[rover]]\nusername = \"tester\"\npassword = \"{}\"\n",
            h("admin-pw"),
            h("base1"),
            h("base2"),
            h("rover-pw"),
        );
        Config::parse(&text).unwrap()
    }

    pub fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ntrip-caster-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn addr() -> SocketAddr {
        "10.0.0.5:4000".parse().unwrap()
    }

    #[test]
    fn base_auth_checks_password_and_optional_username() {
        let hub = Hub::new(test_config(&temp_dir("auth")));
        assert!(hub.check_base("KBN01", None, "base1"));
        assert!(hub.check_base("KBN01", Some("anything"), "base1"));
        assert!(!hub.check_base("KBN01", None, "base2"));
        assert!(hub.check_base("KBN02", Some("b2"), "base2"));
        assert!(!hub.check_base("KBN02", Some("other"), "base2"));
        assert!(!hub.check_base("NOPE", None, "base1"));
    }

    #[test]
    fn rover_auth_uses_static_and_synced_users() {
        let hub = Hub::new(test_config(&temp_dir("rover")));
        assert!(hub.check_rover("tester", "rover-pw"));
        assert!(!hub.check_rover("andi", "tok"));
        hub.set_users(HashMap::from([("andi".to_string(), config::sha256(b"tok"))]));
        assert!(hub.check_rover("andi", "tok"));
        assert!(!hub.check_rover("andi", "tok2"));
        hub.set_users(HashMap::new());
        assert!(!hub.check_rover("andi", "tok"));
    }

    #[test]
    fn brute_force_is_blocked_after_ten_failures() {
        let hub = Hub::new(test_config(&temp_dir("bf")));
        let ip: IpAddr = "1.2.3.4".parse().unwrap();
        for _ in 0..9 {
            hub.auth_failed(ip);
        }
        assert!(!hub.auth_blocked(ip));
        hub.auth_failed(ip);
        assert!(hub.auth_blocked(ip));
        hub.auth_ok(ip);
        assert!(!hub.auth_blocked(ip));
    }

    #[test]
    fn status_tracks_connect_data_position_offset_and_disconnect() {
        let dir = temp_dir("status");
        let hub = Hub::new(test_config(&dir));
        let s = hub.status_json();
        assert_eq!(s["bases"][0]["status"], "never");
        assert!(hub.sourcetable_lines().is_empty());

        let (id, _tx) = hub.base_connected("KBN01", addr());
        // Registered at (-0.5, 117.1, 50); report a position 2 m east.
        let mut p = geo::to_ecef(-0.5, 117.1, 50.0);
        let east = [-(117.1f64.to_radians().sin()), 117.1f64.to_radians().cos(), 0.0];
        for k in 0..3 {
            p[k] += east[k] * 2.0;
        }
        let mut scan = Scanner::default();
        let mut bytes = testing::msg_1005(1, p);
        bytes.extend(testing::msm(1077, 12));
        let frames = scan.push(&bytes);
        hub.base_data("KBN01", id, bytes.len(), &frames, 0);

        let s = hub.status_json();
        let b = &s["bases"][0];
        assert_eq!(b["status"], "online");
        assert_eq!(b["satellites"]["GPS"], 12);
        let hz = b["position"]["horizontal_offset_m"].as_f64().unwrap();
        assert!((hz - 2.0).abs() < 0.01, "{hz}");
        assert!(b["issues"].as_array().unwrap().iter().any(|i| i.as_str().unwrap().contains("2.00 m")));
        let line = &hub.sourcetable_lines()[0];
        assert!(line.starts_with("STR;KBN01;Kebun Satu;") && line.contains(";GPS;"), "{line}");

        hub.base_disconnected("KBN01", id, "closed");
        let s = hub.status_json();
        assert_eq!(s["bases"][0]["status"], "offline");
        assert_eq!(s["bases"][0]["rate_bps"], 0.0);
        hub.tick(true);
        let s = hub.status_json();
        assert_eq!(s["bases"][0]["uptime_minutes"], json!([0]));
        assert_eq!(s["bases"][1]["uptime_minutes"], json!([]), "never-connected base has no samples");
        let kinds: Vec<String> = hub.events().into_iter().map(|e| e.kind).collect();
        assert!(kinds.ends_with(&["base_connected".into(), "position_offset".into(), "base_disconnected".into()]), "{kinds:?}");

        // Events survive a restart.
        let again = Hub::new(test_config(&dir));
        assert!(again.events().iter().any(|e| e.kind == "position_offset"));
    }

    #[test]
    fn newer_connection_replaces_older_one() {
        let hub = Hub::new(test_config(&temp_dir("replace")));
        let (old, old_tx) = hub.base_connected("KBN01", addr());
        let mut rx = old_tx.subscribe();
        let (new, _tx) = hub.base_connected("KBN01", addr());
        drop(old_tx);
        // Rovers of the old stream see it close once the old task ends.
        hub.base_disconnected("KBN01", old, "replaced");
        assert_eq!(hub.status_json()["bases"][0]["status"], "online");
        assert!(rx.try_recv().is_err());
        hub.base_disconnected("KBN01", new, "closed");
        assert_eq!(hub.status_json()["bases"][0]["status"], "offline");
    }

    #[test]
    fn stalled_and_resumed() {
        let hub = Hub::new(test_config(&temp_dir("stall")));
        let (id, _tx) = hub.base_connected("KBN01", addr());
        hub.base_data("KBN01", id, 10, &[], 0);
        std::thread::sleep(Duration::from_millis(1100));
        hub.tick(true);
        assert_eq!(hub.status_json()["bases"][0]["status"], "stalled");
        assert_eq!(hub.status_json()["bases"][0]["uptime_minutes"][0], 2);
        hub.base_data("KBN01", id, 10, &[], 0);
        assert_eq!(hub.status_json()["bases"][0]["status"], "online");
        let kinds: Vec<String> = hub.events().into_iter().map(|e| e.kind).collect();
        assert!(kinds.ends_with(&["base_stalled".into(), "base_resumed".into()]));
    }
}

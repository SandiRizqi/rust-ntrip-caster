//! Shared caster state: base streams, rover sessions, users, events.

use crate::config::{self, Config};
use crate::db::{self, DbOp};
use crate::geo;
use crate::rtcm::{self, Frame, StationPosition, CONSTELLATIONS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};

pub type Chunk = Arc<[u8]>;

/// Uptime % over 7 and 30 days per base.
pub type UptimeStats = HashMap<String, (Option<f64>, Option<f64>)>;

const EVENT_CAP: usize = 1000;
const UPTIME_MINUTES: usize = 24 * 60;
const MIN_SATELLITES: u32 = 10;
const POSITION_MSG_MAX_AGE: f64 = 60.0;
const SWITCH_MIN_GAIN_KM: f64 = 5.0;
const SWITCH_MIN_GAIN_RATIO: f64 = 0.2;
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
    /// Last 1005/1006 of this connection, as a full frame.
    station_frame: Option<Vec<u8>>,
    connected_at: Option<(Instant, f64)>,
    remote: Option<SocketAddr>,
    last_data: Option<Instant>,
    last_seen_unix: Option<f64>,
    bytes_total: u64,
    rate_window: Option<(Instant, u64)>,
    rate_bps: f64,
    msgs: BTreeMap<u16, MsgStat>,
    sats: [Option<(u32, Instant)>; 6],
    /// Last reported position and the unix time it was received.
    position: Option<(StationPosition, f64)>,
    crc_errors: u64,
    ever_connected: bool,
    stalled: bool,
    offset_warned: bool,
    /// Bytes received in the current minute.
    minute_bytes: u64,
    /// Per-minute samples (minute = unix / 60), oldest first:
    /// 0 offline, 1 online, 2 no data.
    uptime: VecDeque<(i64, u8)>,
}

impl BaseRuntime {
    pub fn is_connected(&self) -> bool {
        self.sender.is_some()
    }

    /// Connected, and this connection is sending data.
    fn is_usable(&self) -> bool {
        self.is_connected() && !self.stalled && self.last_data >= self.connected_at.map(|c| c.0)
    }
}

pub struct RoverSession {
    pub username: String,
    /// Asked for [crate::ntrip::NEAREST]; `mountpoint` is then the base serving it.
    pub nearest: bool,
    pub mountpoint: String,
    pub ip: IpAddr,
    pub since: (Instant, f64),
    pub bytes: u64,
    pub last_fix: Option<((f64, f64), Instant)>,
}

/// History loaded from the database at start-up.
#[derive(Default)]
pub struct Loaded {
    pub events: Vec<Event>,
    pub minutes: HashMap<String, Vec<(i64, u8)>>,
    pub states: Vec<db::BaseState>,
}

pub struct Hub {
    pub config: Config,
    bases: Mutex<HashMap<String, BaseRuntime>>,
    rovers: Mutex<HashMap<u64, RoverSession>>,
    pub logins: crate::login::Logins,
    events: Mutex<VecDeque<Event>>,
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    next_id: AtomicU64,
    started: f64,
    db: Option<mpsc::UnboundedSender<DbOp>>,
    last_minute: Mutex<i64>,
    /// Uptime % over 7 and 30 days per base, refreshed every minute from the database.
    uptime_stats: Mutex<UptimeStats>,
    /// Size of recorded raw files on this server / in S3, refreshed every minute.
    pub raw_bytes: Mutex<Option<(i64, i64)>>,
    pub s3: Option<Arc<crate::s3::S3Client>>,
    pub upload: Mutex<crate::s3::UploadStatus>,
}

impl Hub {
    /// `db`: where history is written; `None` keeps everything in memory (tests).
    pub fn new(config: Config, loaded: Loaded, db: Option<mpsc::UnboundedSender<DbOp>>) -> Arc<Hub> {
        let mut bases = HashMap::new();
        let now_minute = (unix_now() / 60.0) as i64;
        for b in &config.bases {
            let mut rt = BaseRuntime::default();
            if let Some(m) = loaded.minutes.get(&b.mountpoint) {
                rt.uptime = m.iter().copied().filter(|(t, _)| *t > now_minute - UPTIME_MINUTES as i64).collect();
            }
            if let Some(st) = loaded.states.iter().find(|s| s.mountpoint == b.mountpoint) {
                rt.ever_connected = true;
                rt.last_seen_unix = st.last_seen;
                rt.position = st.position.map(|(ecef, t)| (StationPosition { station_id: 0, ecef, antenna_height: None }, t));
            }
            bases.insert(b.mountpoint.clone(), rt);
        }
        let mut events: VecDeque<Event> = loaded.events.into();
        while events.len() > EVENT_CAP {
            events.pop_front();
        }
        let hub = Hub {
            config,
            bases: Mutex::new(bases),
            rovers: Mutex::new(HashMap::new()),
            logins: Default::default(),
            events: Mutex::new(events),
            failures: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            started: unix_now(),
            db,
            last_minute: Mutex::new(now_minute),
            uptime_stats: Mutex::new(HashMap::new()),
            raw_bytes: Mutex::new(None),
            s3: None,
            upload: Mutex::new(Default::default()),
        };
        let mut hub = hub;
        hub.s3 = hub.config.s3.clone().map(|c| Arc::new(crate::s3::S3Client::new(c)));
        hub.event("", "caster_started", "");
        Arc::new(hub)
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    // ---------- events ----------

    pub fn store(&self, op: DbOp) {
        if let Some(tx) = &self.db {
            let _ = tx.send(op);
        }
    }

    pub fn event(&self, mountpoint: &str, kind: &str, detail: &str) {
        let e = Event { ts: unix_now(), mountpoint: mountpoint.into(), kind: kind.into(), detail: detail.into() };
        self.store(DbOp::Event(e.clone()));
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

    /// `[[rover]]` accounts from the config; `None` when there is no such user.
    pub fn check_static_rover(&self, username: &str, password: &str) -> Option<bool> {
        let r = self.config.rovers.iter().find(|r| r.username == username)?;
        Some(config::verify_password(&r.password, password))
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
            b.station_frame = None;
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
            self.store(DbOp::BaseState(db::BaseState {
                mountpoint: mountpoint.into(),
                last_seen: b.last_seen_unix,
                position: b.position.map(|(p, t)| (p.ecef, t)),
            }));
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
            b.minute_bytes += bytes as u64;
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
                    b.position = Some((p, unix_now()));
                    b.station_frame = Some(rtcm::frame(&f.payload));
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

    /// The station position message to send a rover before anything else.
    pub fn station_frame(&self, mountpoint: &str) -> Option<Vec<u8>> {
        self.bases.lock().unwrap().get(mountpoint)?.station_frame.clone()
    }

    pub fn is_usable(&self, mountpoint: &str) -> bool {
        self.bases.lock().unwrap().get(mountpoint).is_some_and(|b| b.is_usable())
    }

    /// The base to serve at `(lat, lon)`. `current` is kept while it works,
    /// unless another one is closer by 5 km and 20 % (Terestria's own rule):
    /// changing base costs the rover its fix.
    pub fn nearest_base(&self, (lat, lon): (f64, f64), current: Option<&str>) -> Option<String> {
        let bases = self.bases.lock().unwrap();
        let usable: Vec<(&str, f64)> = self
            .config
            .bases
            .iter()
            .filter(|c| bases.get(&c.mountpoint).is_some_and(|b| b.is_usable()))
            .map(|c| (c.mountpoint.as_str(), geo::distance_km(lat, lon, c.lat, c.lon)))
            .collect();
        let best = usable.iter().min_by(|a, b| a.1.total_cmp(&b.1))?;
        let keep = current.and_then(|m| usable.iter().find(|(n, _)| *n == m)).filter(|(_, d)| {
            let gain = d - best.1;
            gain < SWITCH_MIN_GAIN_KM || gain < d * SWITCH_MIN_GAIN_RATIO
        });
        Some(keep.unwrap_or(best).0.to_string())
    }

    /// Called every second: stalled detection, and a per-minute sample when
    /// the clock minute changes.
    pub fn tick(&self) {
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
            }
        }
        for m in stalled {
            self.event(&m, "base_stalled", &format!("no data for more than {} s", stale.as_secs()));
        }
        let minute = (unix_now() / 60.0) as i64;
        let finished = {
            let mut last = self.last_minute.lock().unwrap();
            let f = (minute > *last).then_some(*last);
            *last = minute;
            f
        };
        if let Some(m) = finished {
            self.minute_sample(m);
        }
    }

    /// Records the state of every base for `minute` (unix time / 60) and
    /// stores it, together with each connected base's last state.
    pub fn minute_sample(&self, minute: i64) {
        let mut rows = Vec::new();
        let mut states = Vec::new();
        {
            let mut bases = self.bases.lock().unwrap();
            for cfg in &self.config.bases {
                let Some(b) = bases.get_mut(&cfg.mountpoint) else { continue };
                // No history for a base that never connected: "never" says it all.
                if !b.ever_connected {
                    continue;
                }
                let state = if !b.is_connected() { 0 } else if b.stalled { 2 } else { 1 };
                b.uptime.push_back((minute, state));
                while b.uptime.front().is_some_and(|(t, _)| *t <= minute - UPTIME_MINUTES as i64) {
                    b.uptime.pop_front();
                }
                let fresh = |t: &Instant| t.elapsed() < Duration::from_secs(90);
                let sats: u32 = b.sats.iter().flatten().filter(|(_, t)| fresh(t)).map(|(n, _)| n).sum();
                rows.push(db::Minute {
                    mountpoint: cfg.mountpoint.clone(),
                    minute,
                    state,
                    bytes: std::mem::take(&mut b.minute_bytes),
                    satellites: (state == 1).then_some(sats),
                    h_offset: b.position.as_ref().filter(|_| state == 1).map(|(p, _)| offset(cfg, p).0),
                });
                if b.is_connected() {
                    states.push(db::BaseState {
                        mountpoint: cfg.mountpoint.clone(),
                        last_seen: b.last_seen_unix,
                        position: b.position.map(|(p, t)| (p.ecef, t)),
                    });
                }
            }
        }
        if !rows.is_empty() {
            self.store(DbOp::Minutes(rows));
        }
        for st in states {
            self.store(DbOp::BaseState(st));
        }
    }

    pub fn set_uptime_stats(&self, stats: UptimeStats) {
        *self.uptime_stats.lock().unwrap() = stats;
    }

    /// Sourcetable lines: the nearest-base service (always, also while no base
    /// is online), then the bases that are online and sending data.
    pub fn sourcetable_lines(&self) -> Vec<String> {
        let bases = self.bases.lock().unwrap();
        let mut out = Vec::new();
        if let Some(first) = self.config.bases.first() {
            out.push(crate::ntrip::str_line(&crate::ntrip::StrEntry {
                mountpoint: crate::ntrip::NEAREST,
                name: crate::ntrip::NEAREST,
                format_details: String::new(), // depends on the base chosen
                nav_system: "GPS+GLO+GAL+BDS".into(),
                network: &self.config.server.caster_name,
                country: &first.country,
                lat: first.lat,
                lon: first.lon,
                bitrate: 0,
                nmea: true,
            }));
        }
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
                nmea: false,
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
                nearest: mountpoint == crate::ntrip::NEAREST,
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

    pub fn rover_fix(&self, id: u64) -> Option<(f64, f64)> {
        self.rovers.lock().unwrap().get(&id)?.last_fix.map(|(p, _)| p)
    }

    /// The base a nearest-base rover gets its corrections from now.
    pub fn rover_served_by(&self, id: u64, mountpoint: &str) {
        if let Some(r) = self.rovers.lock().unwrap().get_mut(&id) {
            r.mountpoint = mountpoint.into();
        }
    }

    pub fn rover_disconnected(&self, id: u64) {
        let Some(r) = self.rovers.lock().unwrap().remove(&id) else { return };
        let distance = r.last_fix.and_then(|((la, lo), _)| {
            self.config.base(&r.mountpoint).map(|b| geo::distance_km(la, lo, b.lat, b.lon))
        });
        self.store(DbOp::RoverSession(db::RoverSessionRow {
            username: r.username,
            mountpoint: r.mountpoint,
            ip: r.ip.to_string(),
            start_ts: r.since.1,
            end_ts: unix_now(),
            bytes: r.bytes,
            distance_km: distance,
        }));
    }

    // ---------- status for the web page ----------

    pub fn status_json(&self) -> Value {
        let now_unix = unix_now();
        let stale = self.config.server.stale_after_secs;
        let now_minute = (now_unix / 60.0) as i64;
        let uptime_stats = self.uptime_stats.lock().unwrap().clone();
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
                    "age_s": now_unix - t,
                });
                if hz > self.config.server.position_warn_m {
                    issues.push(format!("Reported position is {hz:.2} m from the registered position (base moved or wrong coordinates)"));
                }
            }
            if status == "online" {
                if b.position.as_ref().is_none_or(|(_, t)| now_unix - t >= POSITION_MSG_MAX_AGE) {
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
            // Last 24 h aligned to clock minutes, oldest first; null = no record
            // (caster not running, or base not yet known).
            let first = now_minute - UPTIME_MINUTES as i64;
            let mut up: Vec<Option<u8>> = vec![None; UPTIME_MINUTES];
            for (t, st) in &b.uptime {
                if *t >= first && *t < now_minute {
                    up[(*t - first) as usize] = Some(*st);
                }
            }
            let known: Vec<u8> = up.iter().flatten().copied().collect();
            let up_pct = if known.is_empty() { None } else { Some(known.iter().filter(|&&s| s == 1).count() as f64 * 100.0 / known.len() as f64) };
            let (up7, up30) = uptime_stats.get(&cfg.mountpoint).copied().unwrap_or((None, None));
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
                "uptime_7d_pct": up7,
                "uptime_30d_pct": up30,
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
                    "nearest": r.nearest,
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
        let login = self.logins.status.lock().unwrap().clone();
        let mut events = self.events();
        events.reverse();
        events.truncate(200);
        json!({
            "caster": self.config.server.caster_name,
            "ntrip_ports": self.config.server.ntrip_listen.iter().filter_map(|a| a.rsplit(':').next()?.parse::<u16>().ok()).collect::<Vec<_>>(),
            "nearest_mountpoint": crate::ntrip::NEAREST,
            "now": now_unix,
            "started": self.started,
            "bases": base_list,
            "rovers": rover_list,
            "login": {
                "django": self.config.django.is_some(),
                "last_ok": login.last_ok,
                "last_error": login.last_error.map(|(t, e)| json!({"ts": t, "error": e})),
                "static_users": self.config.rovers.len(),
            },
            "events": events,
            "storage": {
                "database": self.db.is_some(),
                "record_raw": self.config.storage.record_raw,
                "raw_retention_days": self.config.storage.raw_retention_days,
                "history_retention_days": self.config.storage.history_retention_days,
                "raw_bytes": self.raw_bytes.lock().unwrap().map(|b| b.0),
                "s3": self.config.s3.as_ref().map(|s| {
                    let u = self.upload.lock().unwrap().clone();
                    json!({
                        "bucket": s.bucket,
                        "local_retention_days": s.local_retention_days,
                        "retention_days": s.retention_days,
                        "bytes": self.raw_bytes.lock().unwrap().map(|b| b.1),
                        "pending": u.pending,
                        "last_ok": u.last_ok,
                        "last_error": u.last_error.map(|(t, e)| json!({"ts": t, "error": e})),
                    })
                }),
            },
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
        let hub = Hub::new(test_config(&temp_dir("auth")), Loaded::default(), None);
        assert!(hub.check_base("KBN01", None, "base1"));
        assert!(hub.check_base("KBN01", Some("anything"), "base1"));
        assert!(!hub.check_base("KBN01", None, "base2"));
        assert!(hub.check_base("KBN02", Some("b2"), "base2"));
        assert!(!hub.check_base("KBN02", Some("other"), "base2"));
        assert!(!hub.check_base("NOPE", None, "base1"));
    }

    #[test]
    fn local_rover_accounts_come_from_the_config() {
        let hub = Hub::new(test_config(&temp_dir("rover")), Loaded::default(), None);
        assert_eq!(hub.check_static_rover("tester", "rover-pw"), Some(true));
        assert_eq!(hub.check_static_rover("tester", "no"), Some(false));
        assert_eq!(hub.check_static_rover("andi", "tok"), None);
    }

    #[test]
    fn brute_force_is_blocked_after_ten_failures() {
        let hub = Hub::new(test_config(&temp_dir("bf")), Loaded::default(), None);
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
        let (tx, mut rx) = mpsc::unbounded_channel();
        let hub = Hub::new(test_config(&dir), Loaded::default(), Some(tx));
        let s = hub.status_json();
        assert_eq!(s["bases"][0]["status"], "never");
        assert_eq!(hub.sourcetable_lines().len(), 1, "only the nearest-base service");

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
        let line = &hub.sourcetable_lines()[1];
        assert!(line.starts_with("STR;KBN01;Kebun Satu;") && line.contains(";GPS;"), "{line}");

        hub.base_disconnected("KBN01", id, "closed");
        let s = hub.status_json();
        assert_eq!(s["bases"][0]["status"], "offline");
        assert_eq!(s["bases"][0]["rate_bps"], 0.0);
        let minute = (unix_now() / 60.0) as i64 - 1;
        hub.minute_sample(minute);
        let s = hub.status_json();
        let up = s["bases"][0]["uptime_minutes"].as_array().unwrap();
        assert_eq!(up.len(), 1440);
        assert_eq!(up[1439], 0, "last finished minute: offline");
        assert!(up[..1439].iter().all(|v| v.is_null()));
        assert!(s["bases"][1]["uptime_minutes"].as_array().unwrap().iter().all(|v| v.is_null()), "never-connected base has no samples");
        let kinds: Vec<String> = hub.events().into_iter().map(|e| e.kind).collect();
        assert!(kinds.ends_with(&["base_connected".into(), "position_offset".into(), "base_disconnected".into()]), "{kinds:?}");

        // Everything worth keeping went to the database channel.
        let mut ops = Vec::new();
        while let Ok(op) = rx.try_recv() {
            ops.push(op);
        }
        assert!(ops.iter().any(|o| matches!(o, DbOp::Event(e) if e.kind == "position_offset")));
        let state = ops.iter().find_map(|o| match o { DbOp::BaseState(s) => Some(s.clone()), _ => None }).unwrap();
        let stored = state.position.unwrap().0;
        assert!(stored.iter().zip(p).all(|(a, b)| (a - b).abs() < 1e-3), "RTCM keeps 0.1 mm: {stored:?}");
        assert!(ops.iter().any(|o| matches!(o, DbOp::Minutes(m) if m[0].minute == minute && m[0].state == 0)));

        // A restart with that history: offline (not "never"), last position and uptime kept.
        let loaded = Loaded {
            events: hub.events(),
            minutes: HashMap::from([("KBN01".to_string(), vec![(minute, 1)])]),
            states: vec![state],
        };
        let again = Hub::new(test_config(&dir), loaded, None);
        let s = again.status_json();
        assert_eq!(s["bases"][0]["status"], "offline");
        assert!((s["bases"][0]["position"]["horizontal_offset_m"].as_f64().unwrap() - 2.0).abs() < 0.01);
        assert_eq!(s["bases"][0]["uptime_minutes"][1439], 1);
        assert!(again.events().iter().any(|e| e.kind == "position_offset"));
    }

    #[test]
    fn rover_session_is_stored_when_it_ends() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let hub = Hub::new(test_config(&temp_dir("rs")), Loaded::default(), Some(tx));
        let id = hub.rover_connected("andi", "KBN01", "1.2.3.4".parse().unwrap());
        hub.rover_sent(id, 500);
        hub.rover_position(id, (-0.6, 117.1));
        hub.rover_disconnected(id);
        let mut found = None;
        while let Ok(op) = rx.try_recv() {
            if let DbOp::RoverSession(r) = op {
                found = Some(r);
            }
        }
        let r = found.unwrap();
        assert_eq!((r.username.as_str(), r.bytes), ("andi", 500));
        assert!((r.distance_km.unwrap() - 11.1).abs() < 0.2);
    }

    #[test]
    fn newer_connection_replaces_older_one() {
        let hub = Hub::new(test_config(&temp_dir("replace")), Loaded::default(), None);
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
        let hub = Hub::new(test_config(&temp_dir("stall")), Loaded::default(), None);
        let (id, _tx) = hub.base_connected("KBN01", addr());
        hub.base_data("KBN01", id, 10, &[], 0);
        std::thread::sleep(Duration::from_millis(1100));
        hub.tick();
        hub.minute_sample((unix_now() / 60.0) as i64 - 1);
        assert_eq!(hub.status_json()["bases"][0]["status"], "stalled");
        assert_eq!(hub.status_json()["bases"][0]["uptime_minutes"][1439], 2);
        hub.base_data("KBN01", id, 10, &[], 0);
        assert_eq!(hub.status_json()["bases"][0]["status"], "online");
        let kinds: Vec<String> = hub.events().into_iter().map(|e| e.kind).collect();
        assert!(kinds.ends_with(&["base_stalled".into(), "base_resumed".into()]));
    }

    #[test]
    fn nearest_base_is_kept_until_another_is_clearly_closer() {
        // KBN01 at (-0.5, 117.1), KBN02 at (-1.5, 113.9).
        let hub = Hub::new(test_config(&temp_dir("nearest")), Loaded::default(), None);
        assert_eq!(hub.nearest_base((-0.6, 117.0), None), None);
        let mut ids = Vec::new();
        for m in ["KBN01", "KBN02"] {
            let (id, _tx) = hub.base_connected(m, addr());
            assert!(!hub.is_usable(m), "connected, but no data yet");
            hub.base_data(m, id, 10, &[], 0);
            ids.push((id, _tx));
        }
        assert_eq!(hub.nearest_base((-0.6, 117.0), None).as_deref(), Some("KBN01"));
        assert_eq!(hub.nearest_base((-1.4, 114.0), None).as_deref(), Some("KBN02"));
        // Just past the middle the rover stays where it is; near the other base it moves.
        let middle = (-1.0, 115.49);
        assert_eq!(hub.nearest_base(middle, None).as_deref(), Some("KBN02"));
        assert_eq!(hub.nearest_base(middle, Some("KBN01")).as_deref(), Some("KBN01"));
        assert_eq!(hub.nearest_base((-1.4, 114.0), Some("KBN01")).as_deref(), Some("KBN02"));
        hub.base_disconnected("KBN02", ids[1].0, "test");
        assert_eq!(hub.nearest_base((-1.4, 114.0), Some("KBN02")).as_deref(), Some("KBN01"));
    }
}

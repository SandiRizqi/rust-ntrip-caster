//! Configuration file and password hashing.

use crate::geo;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub admin: Admin,
    pub django: Option<Django>,
    #[serde(default)]
    pub storage: Storage,
    /// Archive raw files in S3 (optional).
    pub s3: Option<S3>,
    #[serde(default, rename = "base")]
    pub bases: Vec<Base>,
    #[serde(default, rename = "rover")]
    pub rovers: Vec<Rover>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// One address or a list.
    #[serde(default = "default_ntrip_listen", deserialize_with = "one_or_many")]
    pub ntrip_listen: Vec<String>,
    #[serde(default = "default_web_listen")]
    pub web_listen: String,
    pub data_dir: PathBuf,
    #[serde(default = "default_caster_name")]
    pub caster_name: String,
    /// A connected base that sends nothing for this long is "stalled".
    #[serde(default = "default_stale")]
    pub stale_after_secs: u64,
    /// A connected base that sends nothing for this long is disconnected.
    #[serde(default = "default_idle")]
    pub idle_timeout_secs: u64,
    /// Warn when the position a base reports is this far (horizontally)
    /// from its registered position.
    #[serde(default = "default_position_warn")]
    pub position_warn_m: f64,
    /// How long a rover on `Nearest-rtcm3` waits for its base to come back
    /// before it is moved to the next nearest one.
    #[serde(default = "default_nearest_hold")]
    pub nearest_hold_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admin {
    pub username: String,
    /// `salt$sha256hex`, from `ntrip-caster hash-password`.
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Django {
    /// The login endpoint Terestria itself uses, e.g.
    /// `https://backend.example.com/mobile/loginldap/`.
    pub login_url: String,
}

/// What is kept on disk (in `data_dir`): `caster.db` (SQLite: events,
/// per-minute status, rover sessions) and `raw/` (RTCM per base per hour).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// Record each base's RTCM stream to hourly files for post-processing.
    #[serde(default = "default_true")]
    pub record_raw: bool,
    /// Delete raw files older than this many days (0 = keep forever).
    #[serde(default = "default_raw_days")]
    pub raw_retention_days: u64,
    /// Delete events, per-minute status and rover sessions older than this (0 = keep forever).
    #[serde(default = "default_history_days")]
    pub history_retention_days: u64,
}

impl Default for Storage {
    fn default() -> Self {
        Storage { record_raw: true, raw_retention_days: default_raw_days(), history_retention_days: default_history_days() }
    }
}

/// Raw files are uploaded to S3 once their hour is over; the copy on this
/// server is removed after `local_retention_days` (only if uploaded).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3 {
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    /// Key prefix, e.g. `raw/` → `raw/KBN01/2026-12-09/KBN01_20261209_1300.rtcm3`.
    #[serde(default = "default_prefix")]
    pub prefix: String,
    /// Only for S3-compatible servers / tests (path-style URLs).
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default = "default_local_days")]
    pub local_retention_days: u64,
    /// How long files stay listed and downloadable; match the bucket's
    /// lifecycle expiration (0 = forever).
    #[serde(default = "default_s3_days")]
    pub retention_days: u64,
}

fn default_region() -> String {
    "ap-southeast-3".into()
}
fn default_prefix() -> String {
    "raw/".into()
}
fn default_local_days() -> u64 {
    7
}
fn default_s3_days() -> u64 {
    1825
}

fn default_true() -> bool {
    true
}
fn default_raw_days() -> u64 {
    30
}
fn default_history_days() -> u64 {
    365
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Base {
    pub mountpoint: String,
    #[serde(default)]
    pub name: String,
    /// Registered position: latitude/longitude in degrees, ellipsoidal height in metres.
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub height: Option<f64>,
    /// User name a base may send with NTRIP 2 (any name is accepted when empty).
    #[serde(default)]
    pub username: String,
    /// `salt$sha256hex`.
    pub password: String,
    #[serde(default = "default_country")]
    pub country: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rover {
    pub username: String,
    /// `salt$sha256hex`.
    pub password: String,
}

/// 2101 is the usual NTRIP port, 2001 the one InaCORS (and so Terestria) uses.
fn default_ntrip_listen() -> Vec<String> {
    vec!["0.0.0.0:2101".into(), "0.0.0.0:2001".into()]
}
fn default_nearest_hold() -> u64 {
    30
}
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}
fn default_web_listen() -> String {
    "127.0.0.1:8080".into()
}
fn default_caster_name() -> String {
    "Company RTK".into()
}
fn default_stale() -> u64 {
    10
}
fn default_idle() -> u64 {
    60
}
fn default_position_warn() -> f64 {
    0.5
}
fn default_country() -> String {
    "IDN".into()
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Config::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let c: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        c.validate()?;
        Ok(c)
    }

    fn validate(&self) -> Result<(), String> {
        check_hash("admin.password", &self.admin.password)?;
        if self.server.ntrip_listen.is_empty() {
            return Err("server.ntrip_listen needs at least one address".into());
        }
        let mut seen = HashSet::new();
        for b in &self.bases {
            if b.mountpoint.is_empty()
                || b.mountpoint.len() > 100
                || !b.mountpoint.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(format!("base mountpoint {:?}: use letters, digits, '_' or '-'", b.mountpoint));
            }
            if b.mountpoint.eq_ignore_ascii_case(crate::ntrip::NEAREST) {
                return Err(format!("base mountpoint {:?} is reserved for the nearest-base service", b.mountpoint));
            }
            if !seen.insert(b.mountpoint.to_ascii_lowercase()) {
                return Err(format!("base mountpoint {:?} is listed twice", b.mountpoint));
            }
            if !(-90.0..=90.0).contains(&b.lat) || !(-180.0..=180.0).contains(&b.lon) {
                return Err(format!("base {}: lat/lon out of range", b.mountpoint));
            }
            check_hash(&format!("base {} password", b.mountpoint), &b.password)?;
        }
        if let Some(s3) = &self.s3 {
            if s3.bucket.trim().is_empty() || s3.bucket.contains('/') {
                return Err("s3.bucket must be a bucket name".into());
            }
            if !(s3.prefix.is_empty() || s3.prefix.ends_with('/')) || s3.prefix.starts_with('/') {
                return Err("s3.prefix must be empty or end with '/' (and not start with '/')".into());
            }
            if !self.storage.record_raw {
                return Err("[s3] needs storage.record_raw = true".into());
            }
        }
        if let Some(django) = &self.django {
            check_login_url(&django.login_url).map_err(|e| format!("[django.login_url] {e}"))?;
        }
        // Validate URLs for SSRF protection
        if let Some(s3) = &self.s3 {
            if let Some(endpoint) = &s3.endpoint {
                geo::is_safe_url(endpoint).map_err(|e| format!("[s3.endpoint] {e}"))?;
            }
        }
        for r in &self.rovers {
            check_hash(&format!("rover {} password", r.username), &r.password)?;
        }
        Ok(())
    }

    pub fn base(&self, mountpoint: &str) -> Option<&Base> {
        self.bases.iter().find(|b| b.mountpoint == mountpoint)
    }
}

/// Passwords are sent here: HTTPS only, except to this machine itself.
fn check_login_url(url: &str) -> Result<(), String> {
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    let loopback = match u.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d == "localhost",
        None => return Err("no host".into()),
    };
    match u.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        _ => Err("must start with https:// (passwords are sent to it)".into()),
    }
}

fn check_hash(what: &str, h: &str) -> Result<(), String> {
    match h.split_once('$') {
        Some((salt, hex)) if !salt.is_empty() && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) => Ok(()),
        _ => Err(format!("{what} must be a hash from `ntrip-caster hash-password` (salt$hex)")),
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Comparison that does not stop at the first different byte.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn hash_password(password: &str) -> String {
    let salt = random_salt();
    let digest = sha256(format!("{salt}{password}").as_bytes());
    format!("{salt}${}", hex(&digest))
}

pub fn verify_password(stored: &str, password: &str) -> bool {
    let Some((salt, h)) = stored.split_once('$') else { return false };
    let Some(want) = unhex(h) else { return false };
    constant_time_eq(&sha256(format!("{salt}{password}").as_bytes()), &want)
}

/// A salt only has to be unique, not secret.
pub fn random_salt() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample(bases: &str) -> String {
        let h = hash_password("secret");
        format!(
            "[server]\ndata_dir = \"data\"\n[admin]\nusername = \"admin\"\npassword = \"{h}\"\n{bases}"
        )
    }

    #[test]
    fn password_hash_round_trip_and_unique_salt() {
        let a = hash_password("pw");
        assert!(verify_password(&a, "pw"));
        assert!(!verify_password(&a, "pW"));
        assert_ne!(a, hash_password("pw"));
        assert!(!verify_password("garbage", "pw"));
    }

    #[test]
    fn parses_bases_with_defaults() {
        let h = hash_password("b");
        let c = Config::parse(&sample(&format!(
            "[[base]]\nmountpoint = \"KBN01\"\nlat = -0.5\nlon = 117.1\npassword = \"{h}\"\n"
        )))
        .unwrap();
        assert_eq!(c.server.ntrip_listen, ["0.0.0.0:2101", "0.0.0.0:2001"]);
        assert_eq!(c.server.nearest_hold_secs, 30);
        assert_eq!(c.server.web_listen, "127.0.0.1:8080");
        assert_eq!(c.bases[0].country, "IDN");
        assert!(c.base("KBN01").is_some());
        assert!(c.django.is_none());
        assert!(c.s3.is_none());
        assert!(c.storage.record_raw);
        assert_eq!((c.storage.raw_retention_days, c.storage.history_retention_days), (30, 365));
    }

    #[test]
    fn s3_defaults_and_checks() {
        let c = Config::parse(&sample("[s3]
bucket = \"rtk-raw\"
")).unwrap();
        let s3 = c.s3.unwrap();
        assert_eq!((s3.region.as_str(), s3.prefix.as_str(), s3.local_retention_days, s3.retention_days), ("ap-southeast-3", "raw/", 7, 1825));
        assert!(Config::parse(&sample("[s3]
bucket = \"\"
")).is_err());
        assert!(Config::parse(&sample("[s3]
bucket = \"b\"
prefix = \"raw\"
")).is_err());
        assert!(Config::parse(&sample("[storage]
record_raw = false
[s3]
bucket = \"b\"
")).is_err());
        // SSRF protection: block private IPs
        let h = hash_password("b");
        assert!(Config::parse(&sample(&format!("[s3]
bucket = \"b\"
endpoint = \"http://127.0.0.1:9000\"
[[base]]\nmountpoint = \"K\"\nlat = 0\nlon = 0\npassword = \"{h}\"\n"
        ))).is_err());
        assert!(Config::parse(&sample(&format!("[s3]
bucket = \"b\"
endpoint = \"http://169.254.169.254:8080\"
[[base]]\nmountpoint = \"K\"\nlat = 0\nlon = 0\npassword = \"{h}\"\n"
        ))).is_err());
    }

    #[test]
    fn django_login_url_must_be_encrypted() {
        let with = |u: &str| Config::parse(&sample(&format!("[django]\nlogin_url = \"{u}\"\n")));
        assert!(with("https://backend.example.com/mobile/loginldap/").is_ok());
        assert!(with("http://127.0.0.1:8000/mobile/loginldap/").is_ok());
        assert!(with("http://localhost:8000/mobile/loginldap/").is_ok());
        assert!(with("http://backend.example.com/mobile/loginldap/").unwrap_err().contains("https"));
        assert!(with("http://10.0.0.5/mobile/loginldap/").is_err());
        assert!(with("not a url").is_err());
        // A config from before this version says what to change.
        assert!(Config::parse(&sample("[django]\nsync_url = \"https://x/\"\n")).unwrap_err().contains("login_url"));
    }

    #[test]
    fn rejects_duplicate_and_bad_mountpoints_and_plain_passwords() {
        let h = hash_password("b");
        let dup = format!(
            "[[base]]\nmountpoint = \"A\"\nlat = 0\nlon = 0\npassword = \"{h}\"\n[[base]]\nmountpoint = \"a\"\nlat = 0\nlon = 0\npassword = \"{h}\"\n"
        );
        assert!(Config::parse(&sample(&dup)).unwrap_err().contains("twice"));
        let bad = format!("[[base]]\nmountpoint = \"A B\"\nlat = 0\nlon = 0\npassword = \"{h}\"\n");
        assert!(Config::parse(&sample(&bad)).is_err());
        let reserved = format!("[[base]]\nmountpoint = \"nearest-RTCM3\"\nlat = 0\nlon = 0\npassword = \"{h}\"\n");
        assert!(Config::parse(&sample(&reserved)).unwrap_err().contains("reserved"));
        let plain = "[[base]]\nmountpoint = \"A\"\nlat = 0\nlon = 0\npassword = \"hunter2\"\n";
        assert!(Config::parse(&sample(plain)).unwrap_err().contains("hash-password"));
    }
}

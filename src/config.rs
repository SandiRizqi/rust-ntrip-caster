//! Configuration file and password hashing.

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
    #[serde(default, rename = "base")]
    pub bases: Vec<Base>,
    #[serde(default, rename = "rover")]
    pub rovers: Vec<Rover>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    #[serde(default = "default_ntrip_listen")]
    pub ntrip_listen: String,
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
    pub sync_url: String,
    #[serde(default = "default_sync_interval")]
    pub interval_secs: u64,
    /// Environment variable holding the caster key sent as `X-Caster-Key`.
    #[serde(default = "default_key_env")]
    pub key_env: String,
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

fn default_ntrip_listen() -> String {
    "0.0.0.0:2101".into()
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
fn default_sync_interval() -> u64 {
    60
}
fn default_key_env() -> String {
    "NTRIP_DJANGO_KEY".into()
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
        let mut seen = HashSet::new();
        for b in &self.bases {
            if b.mountpoint.is_empty()
                || b.mountpoint.len() > 100
                || !b.mountpoint.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(format!("base mountpoint {:?}: use letters, digits, '_' or '-'", b.mountpoint));
            }
            if !seen.insert(b.mountpoint.to_ascii_lowercase()) {
                return Err(format!("base mountpoint {:?} is listed twice", b.mountpoint));
            }
            if !(-90.0..=90.0).contains(&b.lat) || !(-180.0..=180.0).contains(&b.lon) {
                return Err(format!("base {}: lat/lon out of range", b.mountpoint));
            }
            check_hash(&format!("base {} password", b.mountpoint), &b.password)?;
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
fn random_salt() -> String {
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
        assert_eq!(c.server.ntrip_listen, "0.0.0.0:2101");
        assert_eq!(c.server.web_listen, "127.0.0.1:8080");
        assert_eq!(c.bases[0].country, "IDN");
        assert!(c.base("KBN01").is_some());
        assert!(c.django.is_none());
        assert!(c.storage.record_raw);
        assert_eq!((c.storage.raw_retention_days, c.storage.history_retention_days), (30, 365));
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
        let plain = "[[base]]\nmountpoint = \"A\"\nlat = 0\nlon = 0\npassword = \"hunter2\"\n";
        assert!(Config::parse(&sample(plain)).unwrap_err().contains("hash-password"));
    }
}

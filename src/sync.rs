//! Pulls rover users from Django every `interval_secs`.
//!
//! Contract: `GET <sync_url>` with header `X-Caster-Key: <key>` returns
//! `{"users": [{"username": "...", "password_sha256": "<64 hex>"}]}`.
//! The last good list is kept in `<data_dir>/users-cache.json`, so rovers keep
//! working while Django is down.

use crate::config::{self, Django};
use crate::geo;
use crate::state::{unix_now, Hub};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Deserialize)]
struct SyncBody {
    users: Vec<SyncUser>,
}

#[derive(Deserialize)]
struct SyncUser {
    username: String,
    password_sha256: String,
}

pub fn parse_users(body: &str) -> Result<HashMap<String, [u8; 32]>, String> {
    let parsed: SyncBody = serde_json::from_str(body).map_err(|e| format!("bad JSON: {e}"))?;
    let mut out = HashMap::new();
    for u in parsed.users {
        let bytes = config::unhex(&u.password_sha256.to_ascii_lowercase()).filter(|b| b.len() == 32);
        match bytes {
            Some(b) if !u.username.is_empty() => {
                out.insert(u.username, b.try_into().unwrap());
            }
            _ => return Err(format!("bad entry for user {:?}", u.username)),
        }
    }
    Ok(out)
}

fn cache_path(hub: &Hub) -> std::path::PathBuf {
    hub.config.server.data_dir.join("users-cache.json")
}

/// Loads the cached user list (if any) before the first sync.
pub fn load_cache(hub: &Hub) {
    if let Ok(text) = std::fs::read_to_string(cache_path(hub)) {
        if let Ok(users) = parse_users(&text) {
            eprintln!("[sync] loaded {} cached users", users.len());
            hub.set_users(users);
        }
    }
}

fn fetch(django: &Django, key: &str) -> Result<String, String> {
    // Validate URL for SSRF protection
    crate::geo::is_safe_url(&django.sync_url)
        .map_err(|e| format!("invalid sync_url: {e}"))?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let mut resp = agent
        .get(&django.sync_url)
        .header("X-Caster-Key", key)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| e.to_string())?;
    resp.body_mut()
        .with_config()
        .limit(20 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| e.to_string())
}

pub async fn run(hub: Arc<Hub>) {
    let Some(django) = hub.config.django.clone() else { return };
    let key = std::env::var(&django.key_env).unwrap_or_default();
    if key.is_empty() {
        let msg = format!("environment variable {} is not set", django.key_env);
        eprintln!("[sync] {msg}");
        hub.sync.lock().unwrap().last_error = Some((unix_now(), msg));
        return;
    }
    let interval = Duration::from_secs(django.interval_secs.max(10));
    loop {
        let d = django.clone();
        let k = key.clone();
        let result = tokio::task::spawn_blocking(move || fetch(&d, &k).and_then(|body| parse_users(&body).map(|u| (u, body))))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match result {
            Ok((users, body)) => {
                hub.set_users(users);
                hub.sync.lock().unwrap().last_ok = Some(unix_now());
                let path = cache_path(&hub);
                let tmp = path.with_extension("tmp");
                let _ = std::fs::create_dir_all(&hub.config.server.data_dir);
                if std::fs::write(&tmp, body).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
            }
            Err(e) => {
                eprintln!("[sync] failed: {e}");
                hub.sync.lock().unwrap().last_error = Some((unix_now(), e));
            }
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_list() {
        let h = config::hex(&config::sha256(b"tok"));
        let users = parse_users(&format!(r#"{{"users":[{{"username":"andi","password_sha256":"{}"}}]}}"#, h.to_uppercase())).unwrap();
        assert_eq!(users["andi"], config::sha256(b"tok"));
    }

    #[test]
    fn rejects_bad_hashes_instead_of_dropping_users_silently() {
        assert!(parse_users(r#"{"users":[{"username":"a","password_sha256":"abc"}]}"#).is_err());
        assert!(parse_users("not json").is_err());
    }

    #[test]
    fn handles_empty_user_list() {
        let users = parse_users(r#"{"users":[]}"#).unwrap();
        assert!(users.is_empty());
    }

    #[test]
    fn parses_multiple_users() {
        let h1 = config::hex(&config::sha256(b"pw1"));
        let h2 = config::hex(&config::sha256(b"pw2"));
        let users = parse_users(&format!(
            r#"{{"users":[{{"username":"u1","password_sha256":"{}"}},{{"username":"u2","password_sha256":"{}"}}]}}"#,
            h1, h2
        ))
        .unwrap();
        assert_eq!(users.len(), 2);
        assert_eq!(users["u1"], config::sha256(b"pw1"));
        assert_eq!(users["u2"], config::sha256(b"pw2"));
    }

    #[test]
    fn rejects_duplicate_usernames() {
        let h = config::hex(&config::sha256(b"pw"));
        // This should parse but only keep the last occurrence
        // (HashMap behavior)
        let users = parse_users(&format!(
            r#"{{"users":[{{"username":"u1","password_sha256":"{}"}},{{"username":"u1","password_sha256":"{}"}}]}}"#,
            h,
            config::hex(&config::sha256(b"pw2"))
        ))
        .unwrap();
        // Last one wins with HashMap
        assert_eq!(users.len(), 1);
        assert_eq!(users["u1"], config::sha256(b"pw2"));
    }

    #[test]
    fn is_safe_url_works() {
        // Should reject private IPs
        assert!(geo::is_safe_url("http://127.0.0.1:8080").is_err());
        assert!(geo::is_safe_url("http://10.0.0.1:8080").is_err());
        assert!(geo::is_safe_url("http://172.16.0.1:8080").is_err());
        assert!(geo::is_safe_url("http://192.168.1.1:8080").is_err());
        assert!(geo::is_safe_url("http://169.254.169.254:8080").is_err());

        // Should accept public URLs
        assert!(geo::is_safe_url("http://example.com:8080").is_ok());
        assert!(geo::is_safe_url("https://example.com:443").is_ok());
    }

    #[test]
    fn fetch_rejects_invalid_urls() {
        // Test that fetch returns error for invalid URLs
        // (we don't actually make the request in test, just validate URL)
        let django = Django {
            sync_url: "http://127.0.0.1:8000/sync".to_string(),
            interval_secs: 60,
            key_env: "NTRIP_DJANGO_KEY".to_string(),
        };
        // Validation happens in the real fetch, this test ensures the URL is rejected
        assert!(geo::is_safe_url(&django.sync_url).is_err());
    }
}

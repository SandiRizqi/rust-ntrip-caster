//! Rover logins, checked against the Terestria login endpoint on Django.
//!
//! Contract: `POST <login_url>` with `{"username": "...", "password": "..."}`
//! answers 200 with a `token` when the account is right and 400/401/403 when
//! it is not. Anything else means the login service itself has a problem.
//!
//! The endpoint asks the office directory (LDAP), which locks accounts after
//! repeated wrong passwords, and rovers reconnect forever. So every answer is
//! remembered, in memory only: passwords are kept as hashes with a salt that
//! changes on every start, and never reach the disk or the log.

use crate::config::{self, Django};
use crate::state::{unix_now, Hub};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An accepted account is asked again after this long.
const RECHECK: Duration = Duration::from_secs(3600);
/// While Django cannot be reached, an accepted account keeps working this long.
const GRACE: Duration = Duration::from_secs(24 * 3600);
/// A refused password is not sent to Django again for this long.
const REFUSED_FOR: Duration = Duration::from_secs(600);
/// Different wrong passwords sent to Django per user within [REFUSED_FOR].
const MAX_WRONG: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_USERS: usize = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Login {
    /// The account name, as the rest of the caster should show it.
    Allowed(String),
    Refused,
    /// Too many wrong passwords; nothing was checked.
    TooMany,
    /// The login service did not answer.
    Unavailable,
}

impl Login {
    /// HTTP status line text and body for a login that was not allowed.
    pub fn refusal(&self) -> (&'static str, &'static str) {
        match self {
            Login::TooMany => ("429 Too many login attempts", "Too many login attempts, try again in 10 minutes\n"),
            Login::Unavailable => ("503 Login service unavailable", "The login service is not reachable, try again later\n"),
            _ => ("401 Unauthorized", "Unauthorized\n"),
        }
    }
}

#[derive(Default, Clone)]
pub struct LoginStatus {
    /// Last time Django answered a login, right or wrong.
    pub last_ok: Option<f64>,
    pub last_error: Option<(f64, String)>,
}

type Fingerprint = [u8; 32];

#[derive(Default)]
struct Known {
    accepted: Option<(Fingerprint, Instant)>,
    refused: Vec<(Fingerprint, Instant)>,
    /// One question to Django at a time per user.
    asking: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, PartialEq)]
enum Remembered {
    Allowed,
    Refused,
    TooMany,
    /// Django has to be asked; `fallback`: allowed if it cannot be reached.
    Ask { fallback: bool },
}

pub struct Logins {
    salt: String,
    users: Mutex<HashMap<String, Known>>,
    pub status: Mutex<LoginStatus>,
}

impl Default for Logins {
    fn default() -> Self {
        Logins { salt: config::random_salt(), users: Default::default(), status: Default::default() }
    }
}

impl Logins {
    fn fingerprint(&self, password: &str) -> Fingerprint {
        config::sha256(format!("{}{password}", self.salt).as_bytes())
    }

    fn recall(&self, user: &str, fp: &Fingerprint, now: Instant) -> Remembered {
        let mut users = self.users.lock().unwrap();
        let Some(k) = users.get_mut(user) else { return Remembered::Ask { fallback: false } };
        k.refused.retain(|(_, t)| now.duration_since(*t) < REFUSED_FOR);
        let age = k.accepted.as_ref().filter(|(h, _)| config::constant_time_eq(h, fp)).map(|(_, t)| now.duration_since(*t));
        if age.is_some_and(|a| a < RECHECK) {
            return Remembered::Allowed;
        }
        if k.refused.iter().any(|(h, _)| config::constant_time_eq(h, fp)) {
            return Remembered::Refused;
        }
        if k.refused.len() >= MAX_WRONG {
            return Remembered::TooMany;
        }
        Remembered::Ask { fallback: age.is_some_and(|a| a < GRACE) }
    }

    fn remember(&self, user: &str, fp: Fingerprint, accepted: bool, now: Instant) {
        let mut users = self.users.lock().unwrap();
        if users.len() >= MAX_USERS {
            users.retain(|_, k| {
                k.accepted.as_ref().is_some_and(|(_, t)| now.duration_since(*t) < GRACE)
                    || k.refused.iter().any(|(_, t)| now.duration_since(*t) < REFUSED_FOR)
            });
        }
        let k = users.entry(user.to_string()).or_default();
        if accepted {
            k.accepted = Some((fp, now));
            k.refused.clear();
        } else {
            if k.accepted.as_ref().is_some_and(|(h, _)| *h == fp) {
                k.accepted = None;
            }
            k.refused.push((fp, now));
        }
    }

    fn turn(&self, user: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.users.lock().unwrap().entry(user.to_string()).or_default().asking.clone()
    }
}

/// `Ok(true)` accepted, `Ok(false)` refused, `Err` the service has a problem.
fn ask(django: &Django, username: &str, password: &str) -> Result<bool, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        // Following a redirect would hand the password to another address.
        .max_redirects(0)
        .build()
        .into();
    let body = serde_json::json!({ "username": username, "password": password }).to_string();
    let mut resp = agent
        .post(&django.login_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(body)
        .map_err(|e| e.to_string())?;
    match resp.status().as_u16() {
        200 => {
            // Without this check a wrong URL that answers 200 would let everyone in.
            let text = resp.body_mut().with_config().limit(256 * 1024).read_to_string().map_err(|e| e.to_string())?;
            let token = serde_json::from_str::<serde_json::Value>(&text).ok().is_some_and(|v| v["token"].as_str().is_some_and(|t| !t.is_empty()));
            if token { Ok(true) } else { Err("the answer has no login token; check django.login_url".into()) }
        }
        400 | 401 | 403 => Ok(false),
        s => Err(format!("the login service answered HTTP {s}")),
    }
}

/// Checks the account a rover sent. Used for corrections and for base data.
pub async fn check(hub: &Arc<Hub>, ip: IpAddr, auth: Option<(String, String)>) -> Login {
    let Some((username, password)) = auth else { return Login::Refused };
    if let Some(ok) = hub.check_static_rover(&username, &password) {
        if hub.auth_blocked(ip) {
            return Login::TooMany;
        }
        if !ok {
            hub.auth_failed(ip);
            return Login::Refused;
        }
        return Login::Allowed(username);
    }
    let user = username.trim().to_lowercase(); // what the Terestria login does
    let Some(django) = hub.config.django.clone() else {
        hub.auth_failed(ip);
        return Login::Refused;
    };
    if user.is_empty() || password.is_empty() || user.len() > 150 || password.len() > 256 {
        return Login::Refused;
    }
    let fp = hub.logins.fingerprint(&password);
    let known = |r| match r {
        Remembered::Allowed => Some(Login::Allowed(user.clone())),
        Remembered::Refused => Some(Login::Refused),
        Remembered::TooMany => Some(Login::TooMany),
        Remembered::Ask { .. } => None,
    };
    if let Some(l) = known(hub.logins.recall(&user, &fp, Instant::now())) {
        return l;
    }
    if hub.auth_blocked(ip) {
        return Login::TooMany;
    }
    let turn = hub.logins.turn(&user);
    let _turn = turn.lock().await;
    let fallback = match hub.logins.recall(&user, &fp, Instant::now()) {
        Remembered::Ask { fallback } => fallback,
        r => return known(r).unwrap_or(Login::Refused),
    };
    let (u, p) = (user.clone(), password);
    let answer = tokio::task::spawn_blocking(move || ask(&django, &u, &p)).await.unwrap_or_else(|_| Err("login check failed".into()));
    let mut status = hub.logins.status.lock().unwrap();
    match answer {
        Ok(accepted) => {
            status.last_ok = Some(unix_now());
            hub.logins.remember(&user, fp, accepted, Instant::now());
            if accepted {
                hub.auth_ok(ip);
                Login::Allowed(user)
            } else {
                hub.auth_failed(ip);
                Login::Refused
            }
        }
        Err(e) => {
            eprintln!("[login] cannot check {user:?}: {e}");
            status.last_error = Some((unix_now(), e));
            if fallback { Login::Allowed(user) } else { Login::Unavailable }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_account_is_asked_again_after_an_hour_and_has_a_day_of_grace() {
        let l = Logins::default();
        let (t, fp) = (Instant::now(), l.fingerprint("pw"));
        assert_eq!(l.recall("andi", &fp, t), Remembered::Ask { fallback: false });
        l.remember("andi", fp, true, t);
        assert_eq!(l.recall("andi", &fp, t + RECHECK - Duration::from_secs(1)), Remembered::Allowed);
        assert_eq!(l.recall("andi", &fp, t + RECHECK), Remembered::Ask { fallback: true });
        assert_eq!(l.recall("andi", &fp, t + GRACE), Remembered::Ask { fallback: false });
        // A different password never rides on the remembered one.
        assert_eq!(l.recall("andi", &l.fingerprint("other"), t), Remembered::Ask { fallback: false });
        // Django refuses it later (password changed): no grace any more.
        l.remember("andi", fp, false, t + RECHECK);
        assert_eq!(l.recall("andi", &fp, t + RECHECK), Remembered::Refused);
    }

    #[test]
    fn at_most_four_wrong_passwords_per_user_reach_django() {
        let l = Logins::default();
        let t = Instant::now();
        for i in 0..MAX_WRONG {
            let fp = l.fingerprint(&format!("wrong{i}"));
            assert_eq!(l.recall("andi", &fp, t), Remembered::Ask { fallback: false });
            l.remember("andi", fp, false, t);
            assert_eq!(l.recall("andi", &fp, t), Remembered::Refused);
        }
        assert_eq!(l.recall("andi", &l.fingerprint("right"), t), Remembered::TooMany);
        assert_eq!(l.recall("budi", &l.fingerprint("right"), t), Remembered::Ask { fallback: false });
        assert_eq!(l.recall("andi", &l.fingerprint("right"), t + REFUSED_FOR), Remembered::Ask { fallback: false });
    }

    #[test]
    fn someone_guessing_does_not_lock_out_an_accepted_account() {
        let l = Logins::default();
        let (t, good) = (Instant::now(), l.fingerprint("pw"));
        l.remember("andi", good, true, t);
        for i in 0..MAX_WRONG {
            l.remember("andi", l.fingerprint(&format!("guess{i}")), false, t);
        }
        assert_eq!(l.recall("andi", &good, t), Remembered::Allowed);
    }
}

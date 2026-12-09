//! Archive of raw RTCM files in Amazon S3.
//!
//! Closed hourly files are uploaded once (single PUT, signed with AWS
//! Signature V4). Credentials come from `AWS_ACCESS_KEY_ID` /
//! `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` when set, otherwise from the
//! EC2 instance role (IMDSv2) — no keys stored on the server.
//! Local copies are deleted only after their upload succeeded.

use crate::config::{hex, sha256, S3 as S3Config};
use crate::db::Db;
use crate::state::{unix_now, Hub};
use crate::timeutil::{amz_timestamp, parse_iso_utc};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Files of an hour are uploaded once the hour ended this long ago.
const CLOSE_MARGIN_S: f64 = 120.0;
const IMDS: &str = "http://169.254.169.254";

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(data);
    let mut outer: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&sha256(&inner));
    sha256(&outer)
}

/// URI-encodes per AWS rules; `/` kept when `keep_slash`.
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub token: Option<String>,
    /// Unix time the credentials expire (instance role credentials rotate).
    pub expires: Option<i64>,
}

/// Headers to send for a request signed with Signature V4 (header form).
/// `headers`: extra headers to sign, names in lower case; `host` is added.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &str,
    host: &str,
    canonical_uri: &str,
    canonical_query: &str,
    headers: &[(&str, &str)],
    payload_sha256: &str,
    creds: &Credentials,
    region: &str,
    unix: i64,
) -> Vec<(String, String)> {
    let amz_date = amz_timestamp(unix);
    let date = &amz_date[..8];
    let mut all: Vec<(String, String)> = headers.iter().map(|(k, v)| (k.to_string(), v.trim().to_string())).collect();
    all.push(("host".into(), host.into()));
    all.push(("x-amz-content-sha256".into(), payload_sha256.into()));
    all.push(("x-amz-date".into(), amz_date.clone()));
    if let Some(t) = &creds.token {
        all.push(("x-amz-security-token".into(), t.clone()));
    }
    all.sort();
    let canonical_headers: String = all.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed: Vec<&str> = all.iter().map(|(k, _)| k.as_str()).collect();
    let signed = signed.join(";");
    let canonical_request =
        format!("{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed}\n{payload_sha256}");
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&sha256(canonical_request.as_bytes())));
    let mut key = hmac_sha256(format!("AWS4{}", creds.secret_key).as_bytes(), date.as_bytes());
    for part in [region, "s3", "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    let signature = hex(&hmac_sha256(&key, to_sign.as_bytes()));
    let mut out: Vec<(String, String)> = all.into_iter().filter(|(k, _)| k != "host").collect();
    out.push((
        "authorization".into(),
        format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}", creds.access_key),
    ));
    out
}

pub struct S3Client {
    pub cfg: S3Config,
    agent: ureq::Agent,
    creds: Mutex<Option<Credentials>>,
}

impl S3Client {
    pub fn new(cfg: S3Config) -> S3Client {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(120)))
            .http_status_as_error(false)
            .build()
            .into();
        S3Client { cfg, agent, creds: Mutex::new(None) }
    }

    /// Object key for a raw file path (`raw/KBN01/...` → `<prefix>KBN01/...`).
    pub fn key_for(&self, path: &str) -> String {
        format!("{}{}", self.cfg.prefix, path.strip_prefix("raw/").unwrap_or(path))
    }

    /// (url, host, canonical uri) for an object key.
    fn location(&self, key: &str) -> (String, String, String) {
        let key = uri_encode(key, true);
        match &self.cfg.endpoint {
            // Path style, for S3-compatible servers and tests.
            Some(ep) => {
                let ep = ep.trim_end_matches('/');
                let host = ep.split("://").nth(1).unwrap_or(ep).to_string();
                let path = format!("/{}/{key}", uri_encode(&self.cfg.bucket, false));
                (format!("{ep}{path}"), host, path)
            }
            None => {
                let host = format!("{}.s3.{}.amazonaws.com", self.cfg.bucket, self.cfg.region);
                (format!("https://{host}/{key}"), host.clone(), format!("/{key}"))
            }
        }
    }

    fn credentials(&self) -> Result<Credentials, String> {
        if let (Ok(a), Ok(s)) = (std::env::var("AWS_ACCESS_KEY_ID"), std::env::var("AWS_SECRET_ACCESS_KEY")) {
            if !a.is_empty() && !s.is_empty() {
                let token = std::env::var("AWS_SESSION_TOKEN").ok().filter(|t| !t.is_empty());
                return Ok(Credentials { access_key: a, secret_key: s, token, expires: None });
            }
        }
        let now = unix_now() as i64;
        let mut cached = self.creds.lock().unwrap();
        if let Some(c) = cached.as_ref() {
            if c.expires.is_none_or(|e| e - now > 300) {
                return Ok(c.clone());
            }
        }
        let c = self.instance_role_credentials()?;
        *cached = Some(c.clone());
        Ok(c)
    }

    /// Credentials of the EC2 instance role through IMDSv2.
    fn instance_role_credentials(&self) -> Result<Credentials, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(3))).build().into();
        let err = |e: ureq::Error| format!("instance role (IMDS) not reachable: {e}");
        let token = agent
            .put(format!("{IMDS}/latest/api/token"))
            .header("X-aws-ec2-metadata-token-ttl-seconds", "21600")
            .send_empty()
            .map_err(err)?
            .body_mut()
            .read_to_string()
            .map_err(err)?;
        let get = |path: &str| -> Result<String, String> {
            agent
                .get(format!("{IMDS}{path}"))
                .header("X-aws-ec2-metadata-token", &token)
                .call()
                .map_err(err)?
                .body_mut()
                .read_to_string()
                .map_err(err)
        };
        let roles = get("/latest/meta-data/iam/security-credentials/")?;
        let role = roles.lines().next().filter(|r| !r.is_empty()).ok_or("no IAM role attached to this instance")?;
        let v: serde_json::Value =
            serde_json::from_str(&get(&format!("/latest/meta-data/iam/security-credentials/{role}"))?).map_err(|e| e.to_string())?;
        let s = |k: &str| v[k].as_str().map(str::to_string).ok_or(format!("instance role credentials without {k}"));
        Ok(Credentials {
            access_key: s("AccessKeyId")?,
            secret_key: s("SecretAccessKey")?,
            token: Some(s("Token")?),
            expires: v["Expiration"].as_str().and_then(parse_iso_utc),
        })
    }

    fn request(&self, method: &str, key: &str, body: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let creds = self.credentials()?;
        let (url, host, uri) = self.location(key);
        let payload = hex(&sha256(body.unwrap_or(&[])));
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if body.is_some() {
            extra.push(("content-type", "application/octet-stream"));
        }
        let headers = sign(method, &host, &uri, "", &extra, &payload, &creds, &self.cfg.region, unix_now() as i64);
        let resp = match body {
            Some(b) => {
                let mut req = self.agent.put(&url);
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                req.send(b)
            }
            None => {
                let mut req = self.agent.get(&url);
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                req.call()
            }
        };
        let mut resp = resp.map_err(|e| format!("S3 {method} {key}: {e}"))?;
        let status = resp.status().as_u16();
        let data = resp
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| format!("S3 {method} {key}: {e}"))?;
        if !(200..300).contains(&status) {
            let text = String::from_utf8_lossy(&data);
            let code = text.split("<Code>").nth(1).and_then(|t| t.split('<').next()).unwrap_or("");
            return Err(format!("S3 {method} {key}: HTTP {status} {code}"));
        }
        Ok(data)
    }

    pub fn put(&self, key: &str, body: &[u8]) -> Result<(), String> {
        self.request("PUT", key, Some(body)).map(|_| ())
    }

    pub fn get(&self, key: &str) -> Result<Vec<u8>, String> {
        self.request("GET", key, None)
    }
}

#[derive(Default, Clone)]
pub struct UploadStatus {
    pub last_ok: Option<f64>,
    pub last_error: Option<(f64, String)>,
    pub pending: i64,
    pub uploaded_files: u64,
}

/// Uploads closed raw files and removes local copies past
/// `local_retention_days`. Runs forever; one pass per minute.
pub async fn run(hub: Arc<Hub>, db: Db) {
    let Some(client) = hub.s3.clone() else { return };
    loop {
        upload_pass(&hub, &db, &client).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

pub async fn upload_pass(hub: &Hub, db: &Db, client: &Arc<S3Client>) {
    let before_hour = ((unix_now() - CLOSE_MARGIN_S) / 3600.0).floor() as i64;
    let pending = db.pending_uploads(before_hour, 500).await.unwrap_or_default();
    for f in pending {
        let abs = hub.config.server.data_dir.join(&f.path);
        let key = client.key_for(&f.path);
        let c = client.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            let data = std::fs::read(&abs).map_err(|e| format!("cannot read {}: {e}", abs.display()))?;
            c.put(&key, &data)?;
            Ok(data.len() as u64)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match result {
            Ok(n) => {
                if db.mark_uploaded(&f.mountpoint, f.hour, n, unix_now()).await.unwrap_or(false) {
                    let mut st = hub.upload.lock().unwrap();
                    st.last_ok = Some(unix_now());
                    st.uploaded_files += 1;
                }
            }
            Err(e) => {
                eprintln!("[s3] {e}");
                hub.upload.lock().unwrap().last_error = Some((unix_now(), e));
                break; // try again next pass
            }
        }
    }
    let days = client.cfg.local_retention_days;
    if days > 0 {
        let cutoff = (unix_now() / 3600.0) as i64 - days as i64 * 24;
        if let Ok(paths) = db.take_local_deletable(cutoff).await {
            if !paths.is_empty() {
                let dir = hub.config.server.data_dir.clone();
                let n = paths.len();
                let _ = tokio::task::spawn_blocking(move || crate::recorder::delete_files(&dir, &paths)).await;
                eprintln!("[s3] removed {n} local file(s) older than {days} days (kept in S3)");
            }
        }
    }
    if let Ok(n) = db.pending_upload_count().await {
        hub.upload.lock().unwrap().pending = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_creds() -> Credentials {
        // Example keys from the AWS documentation.
        Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            token: None,
            expires: None,
        }
    }

    #[test]
    fn hmac_rfc4231_case_2() {
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn signs_the_aws_documentation_get_object_example() {
        // "Example: GET Object" in the S3 Signature V4 documentation.
        let empty = hex(&sha256(b""));
        let h = sign(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            "",
            &[("range", "bytes=0-9")],
            &empty,
            &example_creds(),
            "us-east-1",
            1_369_353_600, // 2013-05-24T00:00:00Z
        );
        let auth = &h.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert!(h.iter().any(|(k, v)| k == "x-amz-date" && v == "20130524T000000Z"));
    }

    #[test]
    fn session_token_is_signed() {
        let mut c = example_creds();
        c.token = Some("tok".into());
        let h = sign("PUT", "b.s3.ap-southeast-3.amazonaws.com", "/k", "", &[], "UNSIGNED", &c, "ap-southeast-3", 0);
        assert!(h.iter().any(|(k, v)| k == "x-amz-security-token" && v == "tok"));
        assert!(h.iter().find(|(k, _)| k == "authorization").unwrap().1.contains("x-amz-security-token"));
    }

    #[test]
    fn keys_and_locations() {
        let cfg = S3Config {
            bucket: "rtk-raw".into(),
            region: "ap-southeast-3".into(),
            prefix: "raw/".into(),
            endpoint: None,
            local_retention_days: 7,
            retention_days: 1825,
        };
        let c = S3Client::new(cfg.clone());
        let key = c.key_for("raw/KBN01/2026-12-09/KBN01_20261209_1300.rtcm3");
        assert_eq!(key, "raw/KBN01/2026-12-09/KBN01_20261209_1300.rtcm3");
        let (url, host, uri) = c.location(&key);
        assert_eq!(host, "rtk-raw.s3.ap-southeast-3.amazonaws.com");
        assert_eq!(url, format!("https://{host}/{key}"));
        assert_eq!(uri, format!("/{key}"));
        let c = S3Client::new(S3Config { endpoint: Some("http://127.0.0.1:9000/".into()), prefix: "a b/".into(), ..cfg });
        let (url, host, uri) = c.location(&c.key_for("raw/K/x.rtcm3"));
        assert_eq!((url.as_str(), host.as_str(), uri.as_str()), ("http://127.0.0.1:9000/rtk-raw/a%20b/K/x.rtcm3", "127.0.0.1:9000", "/rtk-raw/a%20b/K/x.rtcm3"));
    }

    #[test]
    fn sign_with_path_style_endpoint() {
        let creds = example_creds();
        let h = sign(
            "GET",
            "127.0.0.1:9000",
            "/rtk-raw/raw/KBN01/file.rtcm3",
            "",
            &[],
            "UNSIGNED",
            &creds,
            "ap-southeast-3",
            1_700_000_000,
        );
        let auth = &h.iter().find(|(k, _)| k == "authorization").unwrap().1;
        assert!(auth.starts_with("AWS4-HMAC-SHA256"));
    }
}

#[cfg(test)]
mod mock_server_tests {
    use super::*;

    #[test]
    fn uri_encode_preserves_slash_when_requested() {
        assert_eq!(uri_encode("a/b", true), "a/b");
        assert_eq!(uri_encode("a b", false), "a%20b");
        assert_eq!(uri_encode("a/b c", false), "a%2Fb%20c");
        assert_eq!(uri_encode("a/b c", true), "a/b%20c");
    }
}

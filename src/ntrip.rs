//! NTRIP protocol pieces: request parsing, Basic auth, chunked bodies, GGA,
//! sourcetable and response lines.

use base64::Engine;

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// NTRIP 1 base: `SOURCE <password> /<mountpoint>`.
    Source { password: String, mountpoint: String },
    /// NTRIP 2 base: `POST /<mountpoint>` with Basic auth.
    Post { mountpoint: String, auth: Option<(String, String)>, chunked: bool },
    /// Rover or sourcetable request. Empty mountpoint = `GET /`.
    Get { mountpoint: String, auth: Option<(String, String)>, v2: bool },
    /// Anything else (other methods, malformed lines).
    Unsupported(String),
}

/// Length of the request head including the blank line, once complete.
pub fn head_end(buf: &[u8]) -> Option<usize> {
    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(i + 4);
    }
    // Some old base firmware ends `SOURCE` heads with bare newlines.
    buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2)
}

pub fn parse_request(head: &str) -> Request {
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("").trim();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let auth = header("authorization").and_then(basic_auth);
    let v2 = header("ntrip-version").is_some_and(|v| v.to_ascii_lowercase().contains("ntrip/2"));

    let parts: Vec<&str> = first.split(' ').collect();
    match parts.as_slice() {
        // `SOURCE  /mount` (empty password) splits into an empty field too.
        ["SOURCE", password, mount, ..] => Request::Source {
            password: password.to_string(),
            mountpoint: clean_mount(mount),
        },
        ["POST", target, ..] => Request::Post {
            mountpoint: clean_mount(target),
            auth,
            chunked: header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")),
        },
        ["GET", target, ..] => Request::Get { mountpoint: clean_mount(target), auth, v2 },
        _ => Request::Unsupported(first.chars().take(40).collect()),
    }
}

fn clean_mount(target: &str) -> String {
    let t = target.split('?').next().unwrap_or("");
    t.trim_start_matches('/').to_string()
}

/// `Basic dXNlcjpwYXNz` → ("user", "pass").
pub fn basic_auth(value: &str) -> Option<(String, String)> {
    let (scheme, data) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let raw = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (u, p) = text.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

/// Decodes an HTTP chunked body that arrives in arbitrary pieces.
#[derive(Default)]
pub struct Chunked {
    line: Vec<u8>,
    remaining: usize,
    /// After a chunk's data, its trailing CRLF must be consumed.
    expect_crlf: bool,
    pub done: bool,
}

impl Chunked {
    pub fn push(&mut self, mut data: &[u8]) -> Result<Vec<u8>, &'static str> {
        let mut out = Vec::new();
        while !data.is_empty() && !self.done {
            if self.remaining > 0 {
                let n = self.remaining.min(data.len());
                out.extend_from_slice(&data[..n]);
                self.remaining -= n;
                data = &data[n..];
                if self.remaining == 0 {
                    self.expect_crlf = true;
                }
                continue;
            }
            let b = data[0];
            data = &data[1..];
            if b != b'\n' {
                self.line.push(b);
                if self.line.len() > 64 {
                    return Err("chunk size line too long");
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches('\r');
            if self.expect_crlf {
                if !text.is_empty() {
                    return Err("missing CRLF after chunk");
                }
                self.expect_crlf = false;
                continue;
            }
            let size = text.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size, 16).map_err(|_| "bad chunk size")?;
            if size == 0 {
                self.done = true;
            } else {
                self.remaining = size;
            }
        }
        Ok(out)
    }
}

pub fn chunk(data: &[u8]) -> Vec<u8> {
    let mut out = format!("{:X}\r\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    out
}

/// Latitude/longitude from a GGA sentence (any talker), if it carries a position.
pub fn parse_gga(line: &str) -> Option<(f64, f64)> {
    let line = line.trim();
    let body = line.strip_prefix('$')?;
    let (body, checksum) = match body.split_once('*') {
        Some((b, c)) => (b, Some(c)),
        None => (body, None),
    };
    if let Some(c) = checksum {
        let want = u8::from_str_radix(c.get(..2)?, 16).ok()?;
        if body.bytes().fold(0u8, |a, b| a ^ b) != want {
            return None;
        }
    }
    let f: Vec<&str> = body.split(',').collect();
    if f.len() < 7 || !f[0].ends_with("GGA") || f[6] == "0" {
        return None;
    }
    let lat = nmea_degrees(f[2], 2)? * if f[3] == "S" { -1.0 } else { 1.0 };
    let lon = nmea_degrees(f[4], 3)? * if f[5] == "W" { -1.0 } else { 1.0 };
    Some((lat, lon))
}

fn nmea_degrees(v: &str, deg_digits: usize) -> Option<f64> {
    if v.len() < deg_digits + 2 || !v.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let d: f64 = v[..deg_digits].parse().ok()?;
    let m: f64 = v[deg_digits..].parse().ok()?;
    Some(d + m / 60.0).filter(|v| *v <= 180.0)
}

/// Mountpoint that serves the base nearest to the rover; the name InaCORS uses.
pub const NEAREST: &str = "Nearest-rtcm3";

pub struct StrEntry<'a> {
    pub mountpoint: &'a str,
    pub name: &'a str,
    pub format_details: String,
    pub nav_system: String,
    pub network: &'a str,
    pub country: &'a str,
    pub lat: f64,
    pub lon: f64,
    pub bitrate: u64,
    /// The caster needs the rover's position (GGA).
    pub nmea: bool,
}

fn field(s: &str) -> String {
    s.chars().filter(|&c| c != ';' && c != '\r' && c != '\n').collect()
}

/// One `STR;` line: single base (solution 0), no NMEA needed, Basic auth.
pub fn str_line(e: &StrEntry) -> String {
    format!(
        "STR;{};{};RTCM 3.2;{};2;{};{};{};{:.2};{:.2};{};0;rust-ntrip-caster;none;B;N;{};\r\n",
        field(e.mountpoint),
        field(if e.name.is_empty() { e.mountpoint } else { e.name }),
        field(&e.format_details),
        field(&e.nav_system),
        field(e.network),
        field(e.country),
        e.lat,
        e.lon,
        e.nmea as u8,
        e.bitrate
    )
}

pub fn sourcetable_response(server: &str, lines: &[String], v2: bool) -> Vec<u8> {
    let mut body = lines.concat();
    body.push_str("ENDSOURCETABLE\r\n");
    let head = if v2 {
        format!(
            "HTTP/1.1 200 OK\r\nNtrip-Version: Ntrip/2.0\r\nServer: {server}\r\nContent-Type: gnss/sourcetable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
    } else {
        format!(
            "SOURCETABLE 200 OK\r\nServer: {server}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
    };
    (head + &body).into_bytes()
}

/// A login that was not allowed; `(status, text)` from [crate::login::Login::refusal].
pub fn refused(server: &str, mountpoint: &str, v2: bool, (status, text): (&str, &str)) -> Vec<u8> {
    let http = if v2 { "HTTP/1.1" } else { "HTTP/1.0" };
    let challenge = if status.starts_with("401") {
        format!("WWW-Authenticate: Basic realm=\"/{}\"\r\n", field(mountpoint))
    } else {
        String::new()
    };
    format!(
        "{http} {status}\r\nServer: {server}\r\n{challenge}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )
    .into_bytes()
}

pub fn error_line(v2: bool, status: &str, text: &str) -> Vec<u8> {
    if v2 {
        format!("HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}\n", text.len() + 1).into_bytes()
    } else {
        format!("ERROR - {text}\r\n").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn parses_ntrip1_source() {
        assert_eq!(
            parse_request("SOURCE s3cret /KBN01\r\nSource-Agent: NTRIP Emlid\r\n\r\n"),
            Request::Source { password: "s3cret".into(), mountpoint: "KBN01".into() }
        );
        assert_eq!(
            parse_request("SOURCE pw KBN02\r\n\r\n"),
            Request::Source { password: "pw".into(), mountpoint: "KBN02".into() }
        );
    }

    #[test]
    fn parses_ntrip2_post_with_auth_and_chunked() {
        let head = format!(
            "POST /KBN01 HTTP/1.1\r\nHost: x\r\nNtrip-Version: Ntrip/2.0\r\nAuthorization: Basic {}\r\nTransfer-Encoding: chunked\r\n\r\n",
            b64("base:pw:with:colons")
        );
        assert_eq!(
            parse_request(&head),
            Request::Post {
                mountpoint: "KBN01".into(),
                auth: Some(("base".into(), "pw:with:colons".into())),
                chunked: true
            }
        );
    }

    #[test]
    fn parses_rtklib_rover_get() {
        let head = format!(
            "GET /KBN01 HTTP/1.0\r\nUser-Agent: NTRIP RTKLIB/2.4.3\r\nAuthorization: Basic {}\r\n\r\n",
            b64("andi:tok")
        );
        assert_eq!(
            parse_request(&head),
            Request::Get { mountpoint: "KBN01".into(), auth: Some(("andi".into(), "tok".into())), v2: false }
        );
        assert_eq!(
            parse_request("GET / HTTP/1.1\r\nNtrip-Version: Ntrip/2.0\r\n\r\n"),
            Request::Get { mountpoint: "".into(), auth: None, v2: true }
        );
        assert!(matches!(parse_request("DELETE / HTTP/1.1\r\n\r\n"), Request::Unsupported(_)));
    }

    #[test]
    fn head_end_finds_blank_line() {
        assert_eq!(head_end(b"GET / HTTP/1.0\r\n\r\nxyz"), Some(18));
        assert_eq!(head_end(b"SOURCE a /b\n\nxyz"), Some(13));
        assert_eq!(head_end(b"GET / HTTP/1.0\r\n"), None);
    }

    #[test]
    fn rejects_non_basic_auth() {
        assert_eq!(basic_auth("Bearer abc"), None);
        assert_eq!(basic_auth(&format!("basic {}", b64("u:p"))), Some(("u".into(), "p".into())));
    }

    #[test]
    fn decodes_chunked_body_split_anywhere() {
        let mut body = chunk(b"hello ");
        body.extend(chunk(b"world"));
        body.extend_from_slice(b"0\r\n\r\n");
        for size in 1..body.len() {
            let mut d = Chunked::default();
            let mut out = Vec::new();
            for piece in body.chunks(size) {
                out.extend(d.push(piece).unwrap());
            }
            assert_eq!(out, b"hello world", "piece size {size}");
            assert!(d.done);
        }
        assert!(Chunked::default().push(b"zz\r\n").is_err());
    }

    #[test]
    fn parses_gga_with_checksum() {
        let body = "GPGGA,123519,0030.000,S,11709.000,E,1,08,0.9,45.0,M,46.9,M,,";
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        let (lat, lon) = parse_gga(&format!("${body}*{sum:02X}")).unwrap();
        assert!((lat + 0.5).abs() < 1e-9 && (lon - 117.15).abs() < 1e-9);
        assert_eq!(parse_gga(&format!("${body}*00")), None);
        assert_eq!(parse_gga("$GNGGA,,,,,,0,,,,,,,,"), None);
    }

    #[test]
    fn str_line_has_fields_terestria_reads() {
        let line = str_line(&StrEntry {
            mountpoint: "KBN01",
            name: "Kebun; Satu",
            format_details: "1005(10),1077(1)".into(),
            nav_system: "GPS+GLO".into(),
            network: "Company RTK",
            country: "IDN",
            lat: -0.50123,
            lon: 117.1,
            bitrate: 9600,
            nmea: false,
        });
        let f: Vec<&str> = line.trim_end().split(';').collect();
        assert_eq!(f[0], "STR");
        assert_eq!(f[1], "KBN01");
        assert_eq!(f[2], "Kebun Satu");
        assert_eq!((f[9], f[10], f[11], f[12]), ("-0.50", "117.10", "0", "0"));
        assert_eq!(f[15], "B");
    }

    #[test]
    fn sourcetable_v1_and_v2() {
        let v1 = String::from_utf8(sourcetable_response("X", &["STR;a\r\n".into()], false)).unwrap();
        assert!(v1.starts_with("SOURCETABLE 200 OK\r\n") && v1.ends_with("ENDSOURCETABLE\r\n"));
        let v2 = String::from_utf8(sourcetable_response("X", &[], true)).unwrap();
        assert!(v2.starts_with("HTTP/1.1 200 OK\r\nNtrip-Version: Ntrip/2.0"));
        assert!(v2.contains("Content-Length: 16\r\n"));
    }
}

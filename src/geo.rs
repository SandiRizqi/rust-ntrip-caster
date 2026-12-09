//! WGS84 conversions for comparing the position a base reports with the
//! position it was registered with.

use url::Url;

const A: f64 = 6_378_137.0;
const F: f64 = 1.0 / 298.257_223_563;
const E2: f64 = F * (2.0 - F);

/// Latitude / longitude in degrees, ellipsoidal height in metres → ECEF.
pub fn to_ecef(lat: f64, lon: f64, h: f64) -> [f64; 3] {
    let (la, lo) = (lat.to_radians(), lon.to_radians());
    let n = A / (1.0 - E2 * la.sin().powi(2)).sqrt();
    [
        (n + h) * la.cos() * lo.cos(),
        (n + h) * la.cos() * lo.sin(),
        (n * (1.0 - E2) + h) * la.sin(),
    ]
}

/// ECEF → (latitude°, longitude°, ellipsoidal height m).
pub fn from_ecef(p: [f64; 3]) -> (f64, f64, f64) {
    let [x, y, z] = p;
    let lon = y.atan2(x);
    let r = (x * x + y * y).sqrt();
    let mut lat = z.atan2(r * (1.0 - E2));
    let mut h = 0.0;
    for _ in 0..10 {
        let n = A / (1.0 - E2 * lat.sin().powi(2)).sqrt();
        h = r / lat.cos() - n;
        lat = z.atan2(r * (1.0 - E2 * n / (n + h)));
    }
    (lat.to_degrees(), lon.to_degrees(), h)
}

/// Offset of `p` from the reference point as (east, north, up) metres.
pub fn enu(reference: (f64, f64, f64), p: [f64; 3]) -> [f64; 3] {
    let r = to_ecef(reference.0, reference.1, reference.2);
    let d = [p[0] - r[0], p[1] - r[1], p[2] - r[2]];
    let (la, lo) = (reference.0.to_radians(), reference.1.to_radians());
    let e = -lo.sin() * d[0] + lo.cos() * d[1];
    let n = -la.sin() * lo.cos() * d[0] - la.sin() * lo.sin() * d[1] + la.cos() * d[2];
    let u = la.cos() * lo.cos() * d[0] + la.cos() * lo.sin() * d[1] + la.sin() * d[2];
    [e, n, u]
}

/// Great-circle distance in km (good enough for rover-to-base distances).
pub fn distance_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6371.0 * a.sqrt().asin()
}

/// Validates a URL for SSRF protection.
/// Returns Ok(()) if the URL is safe, Err with message otherwise.
/// Blocks:
/// - Non http/https schemes
/// - Private IP addresses (127.0.0.0/8, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16)
/// - Link-local addresses
/// - IMDS endpoint (169.254.169.254)
pub fn is_safe_url(url: &str) -> Result<(), String> {
    let parsed = Url::parse(url).map_err(|e| format!("invalid URL: {e}"))?;

    // Only http and https allowed
    match parsed.scheme() {
        "http" | "https" => {}
        s => return Err(format!("scheme '{s}' not allowed (only http/https)")),
    }

    // Check host for private IPs
    if let Some(host) = parsed.host() {
        match host {
            url::Host::Domain(domain) => {
                // Block localhost and known bad domains
                if domain.to_lowercase() == "localhost" {
                    return Err("localhost not allowed".to_string());
                }
                if domain.to_lowercase().ends_with(".local") {
                    return Err("local domains not allowed".to_string());
                }
            }
            url::Host::Ipv4(ip) => {
                let bytes = ip.octets();
                // 127.0.0.0/8 - loopback
                if bytes[0] == 127 {
                    return Err("loopback addresses not allowed".to_string());
                }
                // 10.0.0.0/8 - private
                if bytes[0] == 10 {
                    return Err("private IP 10.x.x.x not allowed".to_string());
                }
                // 172.16.0.0/12 - private
                if bytes[0] == 172 && bytes[1] >= 16 && bytes[1] <= 31 {
                    return Err("private IP 172.16-31.x.x not allowed".to_string());
                }
                // 192.168.0.0/16 - private
                if bytes[0] == 192 && bytes[1] == 168 {
                    return Err("private IP 192.168.x.x not allowed".to_string());
                }
                // 169.254.0.0/16 - link-local / IMDS
                if bytes[0] == 169 && bytes[1] == 254 {
                    return Err("link-local addresses not allowed".to_string());
                }
            }
            url::Host::Ipv6(_) => {
                // For IPv6, we'd need to check for localhost (::1), unique local (fc00::/7),
                // and link-local (fe80::/10) addresses. For simplicity, block all IPv6
                // unless explicitly configured.
                return Err("IPv6 addresses not allowed".to_string());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecef_round_trip_in_kalimantan() {
        let (lat, lon, h) = (-0.502_345_6, 117.153_210_9, 62.345);
        let (la, lo, hh) = from_ecef(to_ecef(lat, lon, h));
        assert!((la - lat).abs() < 1e-9 && (lo - lon).abs() < 1e-9 && (hh - h).abs() < 1e-4);
    }

    #[test]
    fn enu_offset_of_a_point_moved_north_and_up() {
        let r = (-1.5, 113.9, 40.0);
        // ~1 m north (1 m ≈ 8.98e-6° latitude), 0.3 m up.
        let p = to_ecef(-1.5 + 1.0 / 111_320.0, 113.9, 40.3);
        let [e, n, u] = enu(r, p);
        assert!(e.abs() < 0.01, "e={e}");
        assert!((n - 1.0).abs() < 0.02, "n={n}");
        assert!((u - 0.3).abs() < 0.01, "u={u}");
    }

    #[test]
    fn distance_one_degree_of_latitude() {
        assert!((distance_km(0.0, 115.0, 1.0, 115.0) - 111.19).abs() < 0.1);
    }

    #[test]
    fn is_safe_url_rejects_loopback() {
        assert!(is_safe_url("http://127.0.0.1:8080").is_err());
    }

    #[test]
    fn is_safe_url_rejects_private_ips() {
        assert!(is_safe_url("http://10.0.0.1:8080").is_err());
        assert!(is_safe_url("http://172.16.0.1:8080").is_err());
        assert!(is_safe_url("http://192.168.1.1:8080").is_err());
    }

    #[test]
    fn is_safe_url_rejects_link_local() {
        assert!(is_safe_url("http://169.254.169.254:8080").is_err());
        assert!(is_safe_url("http://169.254.1.1:8080").is_err());
    }

    #[test]
    fn is_safe_url_accepts_public_urls() {
        assert!(is_safe_url("http://example.com:8080").is_ok());
        assert!(is_safe_url("https://example.com:443").is_ok());
        assert!(is_safe_url("http://1.2.3.4:8080").is_ok());
    }

    #[test]
    fn is_safe_url_rejects_non_http_schemes() {
        assert!(is_safe_url("ftp://example.com").is_err());
        assert!(is_safe_url("file:///etc/passwd").is_err());
        assert!(is_safe_url("http://example.com").is_ok());
        assert!(is_safe_url("https://example.com").is_ok());
    }

    #[test]
    fn is_safe_url_rejects_localhost_domain() {
        assert!(is_safe_url("http://localhost:8080").is_err());
    }
}

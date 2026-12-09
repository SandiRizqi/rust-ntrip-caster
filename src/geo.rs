//! WGS84 conversions for comparing the position a base reports with the
//! position it was registered with.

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
}

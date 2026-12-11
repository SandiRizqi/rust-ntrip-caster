//! Cuts recorded RTCM 3 to a time range, joining the hourly files.
//!
//! The time is the one inside each observation message (when the satellites
//! were measured), not when the bytes arrived. Other messages belong to the
//! observations around them. The result starts with the base position and the
//! satellite orbits received last before the range, because bases repeat those
//! only now and then and a short range could miss them.

use crate::rtcm::{constellation, frame, get_bits, Frame, Scanner};

const GPS_EPOCH: f64 = 315_964_800.0;
/// GPS time − UTC. Changes only with a new leap second.
const LEAP_SECONDS: f64 = 18.0;
const WEEK: f64 = 604_800.0;
const DAY: f64 = 86_400.0;
/// An epoch further than this from its hour file is not a usable time
/// (receiver without satellites yet).
const MAX_OFF: f64 = 1800.0 + 600.0;

/// Seconds a message can be recorded after its epoch; decides which hour
/// files can hold data of a range.
pub const MAX_LATENCY: i64 = 60;

/// Unix time of an observation message, taking the candidate nearest to `near`
/// (the messages only carry the time within the week or day).
pub fn epoch(f: &Frame, near: f64) -> Option<f64> {
    let system = constellation(f.msg_type)?;
    if f.payload.len() < 7 {
        return None;
    }
    let (offset, period) = match system {
        // GLONASS: time of day in UTC+3 (the MSM day number is not needed).
        1 if f.msg_type < 1080 => (get_bits(&f.payload, 24, 27) as f64 / 1000.0 - 10_800.0, DAY),
        1 => (get_bits(&f.payload, 27, 27) as f64 / 1000.0 - 10_800.0, DAY),
        // BeiDou time runs 14 s behind GPS time.
        3 => (GPS_EPOCH + get_bits(&f.payload, 24, 30) as f64 / 1000.0 + 14.0 - LEAP_SECONDS, WEEK),
        _ => (GPS_EPOCH + get_bits(&f.payload, 24, 30) as f64 / 1000.0 - LEAP_SECONDS, WEEK),
    };
    let t = offset + ((near - offset) / period).round() * period;
    ((t - near).abs() <= MAX_OFF).then_some(t)
}

/// What a later message of the same kind replaces; `None`: not worth keeping.
fn standing(f: &Frame) -> Option<(u16, u64)> {
    match f.msg_type {
        1005..=1008 | 1033 | 1230 => Some((f.msg_type, 0)),
        1019 | 1020 | 1042 | 1045 | 1046 => Some((f.msg_type, get_bits(&f.payload, 12, 6))),
        1044 => Some((f.msg_type, get_bits(&f.payload, 12, 4))),
        _ => None,
    }
}

pub struct Cutter {
    from: f64,
    to: f64,
    scanner: Scanner,
    /// Time of the last observation seen.
    now: f64,
    /// Last position, antenna and orbit messages before the range.
    before: Vec<((u16, u64), Frame)>,
    /// Observations inside the range were found.
    pub started: bool,
}

impl Cutter {
    /// Keeps `from <= time < to` (unix seconds), so adjacent ranges join without overlap.
    pub fn new(from: f64, to: f64) -> Cutter {
        Cutter { from, to, scanner: Scanner::default(), now: f64::NEG_INFINITY, before: Vec::new(), started: false }
    }

    /// Next bytes of the recording of `hour` (unix time / 3600), in order.
    pub fn push(&mut self, hour: i64, data: &[u8]) -> Vec<u8> {
        let near = hour as f64 * 3600.0 + 1800.0;
        let mut out = Vec::new();
        for f in self.scanner.push(data) {
            let t = epoch(&f, near);
            if let Some(t) = t {
                self.now = t;
            }
            if self.now >= self.to {
                continue;
            }
            if self.now >= self.from && (self.started || t.is_some()) {
                if !self.started {
                    self.started = true;
                    self.before.sort_by_key(|(k, _)| !matches!(k.0, 1005 | 1006));
                    for (_, f) in self.before.drain(..) {
                        out.extend(frame(&f.payload));
                    }
                }
                out.extend(frame(&f.payload));
            } else if let Some(key) = standing(&f) {
                self.before.retain(|(k, _)| *k != key);
                self.before.push((key, f));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcm::testing::{msg_1005, msm_at};
    use crate::timeutil::parse_iso_utc;

    const ECEF: [f64; 3] = [-2_900_000.0, 5_600_000.0, -60_000.0];

    fn unix(s: &str) -> f64 {
        parse_iso_utc(s).unwrap() as f64
    }

    /// Raw epoch field for a constellation, the other way round than [epoch].
    fn field(msg_type: u16, t: f64) -> u64 {
        let gps = (t + LEAP_SECONDS - GPS_EPOCH).rem_euclid(WEEK);
        (match msg_type {
            1087 => return ((2u64) << 27) | ((t + 10_800.0).rem_euclid(DAY) * 1000.0).round() as u64,
            1127 => (gps - 14.0).rem_euclid(WEEK),
            _ => gps,
        } * 1000.0)
            .round() as u64
    }

    fn obs(t: f64) -> Vec<u8> {
        [1077, 1087, 1097, 1127].iter().flat_map(|&m| msm_at(m, 8, field(m, t))).collect()
    }

    fn frames(data: &[u8]) -> Vec<Frame> {
        Scanner::default().push(data)
    }

    #[test]
    fn every_constellation_gives_the_same_utc_time() {
        // Around the GPS week change (Saturday → Sunday) and the GLONASS day change (21:00 UTC).
        for s in ["2026-12-12T23:59:40Z", "2026-12-12T23:59:50Z", "2026-12-11T20:59:59Z", "2026-12-11T21:00:00Z", "2026-12-11T04:50:00Z"] {
            let t = unix(s);
            for f in frames(&obs(t)) {
                let hour = (t / 3600.0).floor() * 3600.0 + 1800.0;
                assert_eq!(epoch(&f, hour), Some(t), "{s} type {}", f.msg_type);
            }
        }
        // A receiver that has no time yet.
        assert_eq!(epoch(&frames(&msm_at(1077, 8, 0))[0], unix("2026-12-11T04:30:00Z")), None);
    }

    #[test]
    fn cuts_across_the_hour_without_losing_or_repeating_an_epoch() {
        let (a, b) = (unix("2026-12-11T04:50:00Z"), unix("2026-12-11T05:05:00Z"));
        let turn = unix("2026-12-11T05:00:00Z");
        let mut early = msg_1005(1, [0.0, 0.0, 1.0]); // replaced by the next one
        early.extend(msg_1005(1, ECEF));
        let mut late = Vec::new();
        let mut t = turn - 1200.0;
        while t < turn + 1200.0 {
            // The last epoch of the hour arrives after the hour changed.
            if t < turn - 1.0 { early.extend(obs(t)) } else { late.extend(obs(t)) }
            t += 1.0;
        }
        // A recording can stop in the middle of a message that continues in the next file.
        let cut = early.len() - 7;
        late.splice(0..0, early.split_off(cut));

        let hour = (turn / 3600.0) as i64;
        let mut c = Cutter::new(a, b);
        let mut out = c.push(hour - 1, &early);
        out.extend(c.push(hour, &late));
        let got = frames(&out);
        assert_eq!(got[0].msg_type, 1005);
        assert!((crate::rtcm::station_position(&got[0]).unwrap().ecef[0] - ECEF[0]).abs() < 1e-3, "the latest position");
        let times: Vec<f64> = got.iter().filter(|f| f.msg_type == 1077).map(|f| epoch(f, turn).unwrap()).collect();
        let want: Vec<f64> = (0..900).map(|i| a + i as f64).collect();
        assert_eq!(times, want);
        assert_eq!(got.len(), 1 + 900 * 4);
    }

    #[test]
    fn orbits_from_before_the_range_are_kept_once_per_satellite() {
        use crate::rtcm::testing::BitWriter;
        let orbit = |sat: u64, mark: u64| {
            let mut w = BitWriter::new();
            w.put(1019, 12);
            w.put(sat, 6);
            w.put(mark, 30);
            frame(&w.bytes)
        };
        let t = unix("2026-12-11T04:30:00Z");
        let data = [orbit(5, 1), orbit(5, 2), orbit(7, 3), obs(t), msg_1005(1, ECEF), obs(t + 1.0), orbit(5, 4), obs(t + 2.0), orbit(9, 5)].concat();
        let mut c = Cutter::new(t + 1.0, t + 2.0);
        let types: Vec<u16> = frames(&c.push((t / 3600.0) as i64, &data)).iter().map(|f| f.msg_type).collect();
        assert_eq!(types, [1005, 1019, 1019, 1077, 1087, 1097, 1127, 1019]);
    }

    #[test]
    fn nothing_in_the_range_gives_nothing() {
        let t = unix("2026-12-11T04:30:00Z");
        let mut c = Cutter::new(t + 100.0, t + 200.0);
        assert!(c.push((t / 3600.0) as i64, &[msg_1005(1, ECEF), obs(t)].concat()).is_empty());
        assert!(!c.started);
    }
}

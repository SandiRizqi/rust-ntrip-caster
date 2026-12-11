//! RTCM 3 framing and the few messages the status page needs:
//! station position (1005/1006) and satellite counts from MSM headers.

pub const PREAMBLE: u8 = 0xD3;
/// Longest possible frame: 3 header + 1023 payload + 3 CRC.
const MAX_FRAME: usize = 3 + 1023 + 3;

/// CRC-24Q used by RTCM 3.
pub fn crc24q(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        crc ^= (b as u32) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x0100_0000 != 0 {
                crc ^= 0x0186_4CFB;
            }
        }
    }
    crc & 0x00FF_FFFF
}

/// Wraps a payload into a full RTCM 3 frame (header + CRC).
pub fn frame(payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= 1023);
    let mut out = Vec::with_capacity(payload.len() + 6);
    out.push(PREAMBLE);
    out.push(((payload.len() >> 8) & 0x03) as u8);
    out.push((payload.len() & 0xFF) as u8);
    out.extend_from_slice(payload);
    let crc = crc24q(&out);
    out.extend_from_slice(&[(crc >> 16) as u8, (crc >> 8) as u8, crc as u8]);
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub msg_type: u16,
    pub payload: Vec<u8>,
}

/// Finds RTCM 3 frames in a byte stream that arrives in arbitrary chunks.
#[derive(Default)]
pub struct Scanner {
    buf: Vec<u8>,
    pub crc_errors: u64,
}

impl Scanner {
    pub fn push(&mut self, data: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        let mut i = 0;
        loop {
            // Skip to the next preamble.
            match self.buf[i..].iter().position(|&b| b == PREAMBLE) {
                Some(p) => i += p,
                None => {
                    i = self.buf.len();
                    break;
                }
            }
            if self.buf.len() - i < 3 {
                break;
            }
            let len = (((self.buf[i + 1] & 0x03) as usize) << 8) | self.buf[i + 2] as usize;
            // The 6 reserved bits must be zero; otherwise this 0xD3 is just data.
            if self.buf[i + 1] & 0xFC != 0 {
                i += 1;
                continue;
            }
            let total = 3 + len + 3;
            if self.buf.len() - i < total {
                break;
            }
            let f = &self.buf[i..i + total];
            let crc = crc24q(&f[..3 + len]);
            let got = ((f[3 + len] as u32) << 16) | ((f[4 + len] as u32) << 8) | f[5 + len] as u32;
            if crc == got && len >= 2 {
                let payload = f[3..3 + len].to_vec();
                let msg_type = get_bits(&payload, 0, 12) as u16;
                frames.push(Frame { msg_type, payload });
                i += total;
            } else {
                if crc != got {
                    self.crc_errors += 1;
                }
                i += 1;
            }
        }
        self.buf.drain(..i);
        // Garbage without a frame start must not grow the buffer forever.
        if self.buf.len() > MAX_FRAME * 4 {
            let cut = self.buf.len() - MAX_FRAME;
            self.buf.drain(..cut);
        }
        frames
    }
}

/// Reads `len` (≤ 64) bits starting at bit `pos`, MSB first.
pub fn get_bits(data: &[u8], pos: usize, len: usize) -> u64 {
    let mut v: u64 = 0;
    for k in pos..pos + len {
        let byte = data.get(k / 8).copied().unwrap_or(0);
        v = (v << 1) | ((byte >> (7 - k % 8)) & 1) as u64;
    }
    v
}

pub fn get_bits_signed(data: &[u8], pos: usize, len: usize) -> i64 {
    let v = get_bits(data, pos, len);
    if len < 64 && v & (1 << (len - 1)) != 0 {
        (v as i64) - (1i64 << len)
    } else {
        v as i64
    }
}

/// Antenna reference point from message 1005/1006, ECEF metres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StationPosition {
    pub station_id: u16,
    pub ecef: [f64; 3],
    /// Antenna height above the marker (1006 only).
    pub antenna_height: Option<f64>,
}

pub fn station_position(f: &Frame) -> Option<StationPosition> {
    if f.msg_type != 1005 && f.msg_type != 1006 {
        return None;
    }
    let need = if f.msg_type == 1006 { 21 } else { 19 };
    if f.payload.len() < need {
        return None;
    }
    let p = &f.payload;
    let x = get_bits_signed(p, 34, 38) as f64 * 1e-4;
    let y = get_bits_signed(p, 74, 38) as f64 * 1e-4;
    let z = get_bits_signed(p, 114, 38) as f64 * 1e-4;
    let antenna_height = (f.msg_type == 1006).then(|| get_bits(p, 152, 16) as f64 * 1e-4);
    Some(StationPosition { station_id: get_bits(p, 12, 12) as u16, ecef: [x, y, z], antenna_height })
}

pub const CONSTELLATIONS: [&str; 6] = ["GPS", "GLONASS", "Galileo", "BeiDou", "QZSS", "SBAS"];

/// Constellation of an observation message (MSM or legacy), as an index into
/// [CONSTELLATIONS].
pub fn constellation(msg_type: u16) -> Option<usize> {
    match msg_type {
        1001..=1004 | 1071..=1077 => Some(0),
        1009..=1012 | 1081..=1087 => Some(1),
        1091..=1097 => Some(2),
        1121..=1127 => Some(3),
        1111..=1117 => Some(4),
        1101..=1107 => Some(5),
        _ => None,
    }
}

pub fn is_msm(msg_type: u16) -> bool {
    matches!(msg_type % 10, 1..=7) && (1071..=1127).contains(&msg_type)
}

/// Satellite count from an MSM header, and whether more MSM messages of the
/// same epoch follow.
pub fn msm_satellites(f: &Frame) -> Option<(u32, bool)> {
    if !is_msm(f.msg_type) || f.payload.len() < 18 {
        return None;
    }
    // type 12, station 12, epoch 30, multiple 1, IODS 3, reserved 7,
    // clock steering 2, ext clock 2, smoothing 1, smoothing interval 3 = 73.
    let multiple = get_bits(&f.payload, 54, 1) == 1;
    let mask = get_bits(&f.payload, 73, 64);
    Some((mask.count_ones(), multiple))
}

#[doc(hidden)]
pub mod testing {
    //! Builders for frames used in tests and by `examples/fake_base.rs`.

    pub struct BitWriter {
        pub bytes: Vec<u8>,
        pub bits: usize,
    }

    impl Default for BitWriter {
        fn default() -> Self {
            Self::new()
        }
    }

    impl BitWriter {
        pub fn new() -> Self {
            BitWriter { bytes: Vec::new(), bits: 0 }
        }
        pub fn put(&mut self, value: u64, len: usize) {
            for k in (0..len).rev() {
                if self.bits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = ((value >> k) & 1) as u8;
                let last = self.bytes.len() - 1;
                self.bytes[last] |= bit << (7 - self.bits % 8);
                self.bits += 1;
            }
        }
        pub fn put_signed(&mut self, value: i64, len: usize) {
            let mask = if len == 64 { u64::MAX } else { (1u64 << len) - 1 };
            self.put(value as u64 & mask, len);
        }
    }

    pub fn msg_1005(station: u16, ecef: [f64; 3]) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.put(1005, 12);
        w.put(station as u64, 12);
        w.put(0, 6);
        w.put(0b1110, 4);
        w.put_signed((ecef[0] * 1e4).round() as i64, 38);
        w.put(0, 2);
        w.put_signed((ecef[1] * 1e4).round() as i64, 38);
        w.put(0, 2);
        w.put_signed((ecef[2] * 1e4).round() as i64, 38);
        super::frame(&w.bytes)
    }

    /// MSM header with `sats` satellites, padded with some zero bytes.
    pub fn msm(msg_type: u16, sats: u32) -> Vec<u8> {
        msm_at(msg_type, sats, 0)
    }

    /// The same with the raw 30-bit epoch field set.
    pub fn msm_at(msg_type: u16, sats: u32, epoch: u64) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.put(msg_type as u64, 12);
        w.put(0, 12);
        w.put(epoch, 30);
        w.put(0, 1 + 3 + 7 + 2 + 2 + 1 + 3);
        let mask = if sats == 0 { 0 } else { u64::MAX << (64 - sats) };
        w.put(mask, 64);
        w.put(1 << 31, 32); // signal mask, one signal
        for _ in 0..20 {
            w.put(0, 8);
        }
        super::frame(&w.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn crc_matches_known_vector() {
        // Published check value of CRC-24Q.
        assert_eq!(crc24q(b"123456789"), 0x00CD_E703_u32);
    }

    #[test]
    fn scanner_reassembles_frames_split_across_chunks_and_skips_garbage() {
        let a = msg_1005(7, [-2_000_000.123_4, 6_000_000.5, -100_000.25]);
        let b = msm(1077, 9);
        let mut stream = vec![0x00, 0xD3, 0xFF, 0x12];
        stream.extend_from_slice(&a);
        stream.extend_from_slice(&[0x55, 0xD3]);
        stream.extend_from_slice(&b);
        let mut s = Scanner::default();
        let mut got = Vec::new();
        for chunk in stream.chunks(5) {
            got.extend(s.push(chunk));
        }
        let types: Vec<u16> = got.iter().map(|f| f.msg_type).collect();
        assert_eq!(types, vec![1005, 1077]);
    }

    #[test]
    fn scanner_counts_crc_errors() {
        let mut bad = msm(1077, 5);
        let n = bad.len();
        bad[n - 1] ^= 0xFF;
        let mut s = Scanner::default();
        assert!(s.push(&bad).is_empty());
        assert_eq!(s.crc_errors, 1);
    }

    #[test]
    fn reads_station_position() {
        let ecef = [-2_000_000.123_4, 6_000_000.5, -100_000.25];
        let f = Scanner::default().push(&msg_1005(42, ecef)).remove(0);
        let p = station_position(&f).unwrap();
        assert_eq!(p.station_id, 42);
        for (k, (got, want)) in p.ecef.iter().zip(ecef).enumerate() {
            assert!((got - want).abs() < 1e-4, "axis {k}: {got}");
        }
        assert_eq!(p.antenna_height, None);
    }

    #[test]
    fn counts_msm_satellites_per_constellation() {
        let f = Scanner::default().push(&msm(1127, 11)).remove(0);
        assert_eq!(msm_satellites(&f), Some((11, false)));
        assert_eq!(constellation(1127), Some(3));
        assert_eq!(CONSTELLATIONS[constellation(1087).unwrap()], "GLONASS");
        assert_eq!(constellation(1230), None);
        assert!(!is_msm(1230));
    }

    #[test]
    fn signed_bits() {
        let mut w = BitWriter::new();
        w.put_signed(-5, 38);
        assert_eq!(get_bits_signed(&w.bytes, 0, 38), -5);
    }
}

//! The glasses' IMU stream (TCP 169.254.2.1:52998, ~1000 samples/s), as in xreal-spaces
//! (`ImuFrameParser.swift`, `ImuStream.swift`).
//!
//! Frame: header `[0x28 | 0x27] 0x36 | u32 BE body length (128)`, body (LE): `0x08 u64 timestamp ns |
//! 0x18 u32 report type (0x0B IMU) | 0x1C gyro xyz f32 | 0x28 accel xyz f32 | 0x40 temperature f32`.
//! Values are in the sensor's frame: x right, y down, z forward.

use std::io::{ErrorKind, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const IMU_PORT: u16 = 52998;
const REPORT_IMU: u32 = 0x0B;
const MAX_BODY: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub timestamp_ns: u64,
    /// rad/s
    pub gyro: [f32; 3],
    /// specific force, m/s²
    pub accel: [f32; 3],
    pub temperature_c: f32,
}

#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
}

fn parse_slice(b: &[u8], out: &mut Vec<Sample>) -> usize {
    let mut i = 0;
    while b.len() - i >= 6 {
        let len = u32::from_be_bytes(b[i + 2..i + 6].try_into().unwrap()) as usize;
        if !((b[i] == 0x28 || b[i] == 0x27) && b[i + 1] == 0x36 && (0x48..=MAX_BODY).contains(&len)) {
            i += 1;
            continue;
        }
        if b.len() - i < 6 + len {
            break;
        }
        let body = &b[i + 6..i + 6 + len];
        let u32_at = |o: usize| u32::from_le_bytes(body[o..o + 4].try_into().unwrap());
        let f32_at = |o: usize| f32::from_bits(u32_at(o));
        if u32_at(0x18) == REPORT_IMU {
            out.push(Sample {
                timestamp_ns: u64::from_le_bytes(body[0x08..0x10].try_into().unwrap()),
                gyro: [f32_at(0x1C), f32_at(0x20), f32_at(0x24)],
                accel: [f32_at(0x28), f32_at(0x2C), f32_at(0x30)],
                temperature_c: f32_at(0x40),
            });
        }
        i += 6 + len;
    }
    i
}

impl Parser {
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<Sample>) {
        // Fast path: parse directly from `bytes` without copying when no leftover bytes exist.
        if self.buf.is_empty() {
            let used = parse_slice(bytes, out);
            if used < bytes.len() {
                self.buf.extend_from_slice(&bytes[used..]);
            }
            return;
        }
        self.buf.extend_from_slice(bytes);
        let used = parse_slice(&self.buf, out);
        self.buf.drain(..used);
    }
}

/// Connects (and reconnects) to the IMU stream; `on_sample(sample, host seconds)` per sample.
/// Returns a flag reflecting whether the IMU stream is currently connected.
pub fn start(running: Arc<AtomicBool>, mut on_sample: impl FnMut(&Sample, f64) + Send + 'static) -> Arc<AtomicBool> {
    let connected = Arc::new(AtomicBool::new(false));
    let conn_flag = connected.clone();
    std::thread::Builder::new()
        .name("xr.imu".into())
        .spawn(move || {
            let mut said = false;
            while running.load(Ordering::Relaxed) {
                let Some(mut s) = crate::control::dial(IMU_PORT) else {
                    conn_flag.store(false, Ordering::Release);
                    if !said {
                        eprintln!("[imu] no connection to the glasses yet");
                        said = true;
                    }
                    std::thread::sleep(Duration::from_millis(1500));
                    continue;
                };
                said = false;
                conn_flag.store(true, Ordering::Release);
                eprintln!("[imu] connected");
                s.set_read_timeout(Some(Duration::from_secs(2))).ok();
                let mut parser = Parser::default();
                let mut chunk = vec![0u8; 65536];
                let mut samples = Vec::with_capacity(64);
                while running.load(Ordering::Relaxed) {
                    let n = match s.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let now = crate::now_s();
                    samples.clear();
                    parser.feed(&chunk[..n], &mut samples);
                    for smp in &samples {
                        on_sample(smp, now);
                    }
                }
                conn_flag.store(false, Ordering::Release);
                if running.load(Ordering::Relaxed) {
                    eprintln!("[imu] stream ended; dialling again");
                    std::thread::sleep(Duration::from_millis(1500));
                }
            }
        })
        .unwrap();
    connected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(s: &Sample) -> Vec<u8> {
        let mut body = vec![0u8; 128];
        body[0x08..0x10].copy_from_slice(&s.timestamp_ns.to_le_bytes());
        body[0x18..0x1C].copy_from_slice(&REPORT_IMU.to_le_bytes());
        for (k, v) in s.gyro.iter().chain(&s.accel).enumerate() {
            body[0x1C + 4 * k..0x20 + 4 * k].copy_from_slice(&v.to_bits().to_le_bytes());
        }
        body[0x40..0x44].copy_from_slice(&s.temperature_c.to_bits().to_le_bytes());
        let mut out = vec![0x28, 0x36, 0, 0, 0, 128];
        out.extend(body);
        out
    }

    #[test]
    fn parses_split_and_garbage() {
        let s = Sample { timestamp_ns: 123456789, gyro: [0.1, -0.2, 0.3], accel: [0.0, -9.8, 0.1], temperature_c: 41.5 };
        let mut bytes = vec![1, 2, 3];
        bytes.extend(encode(&s));
        bytes.extend(encode(&s));
        let mut p = Parser::default();
        let mut out = vec![];
        p.feed(&bytes[..100], &mut out);
        assert!(out.is_empty());
        p.feed(&bytes[100..], &mut out);
        assert_eq!(out, vec![s, s]);
    }
}

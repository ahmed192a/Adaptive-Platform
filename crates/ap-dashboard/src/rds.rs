//! The console's raw data stream demo: a simulated lidar streams 32 KiB frames at 20 Hz to a
//! client in the same process over `ap-rds`. Each frame carries a CRC-32 the client checks;
//! "inject a corrupted frame" flips a byte after the checksum was computed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ap_core::json::Json;
use ap_log::Logger;
use ap_per::crc32;
use ap_rds::{RawDataStreamClient, RawDataStreamServer};

const FRAME: usize = 32 * 1024;
const PERIOD: Duration = Duration::from_millis(50);
const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct Stats {
    frames: u64,
    bytes: u64,
    errors: u64,
    window: (Instant, u64),
    rate: f64,
    endpoint: String,
    bad_frames: Vec<u32>,
}

pub(crate) struct RdsDemo {
    stats: Arc<Mutex<Stats>>,
    corrupt: Arc<AtomicBool>,
}

fn frame(number: u32, corrupt: bool) -> Vec<u8> {
    let [seed, ..] = number.to_le_bytes();
    let payload: Vec<u8> = (0..FRAME)
        .map(|i| {
            let [low, ..] = i.to_le_bytes();
            low ^ seed
        })
        .collect();
    let mut out = Vec::with_capacity(FRAME + 12);
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(&u32::try_from(FRAME).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&crc32(&payload).to_le_bytes());
    out.extend_from_slice(&payload);
    if corrupt {
        if let Some(b) = out.get_mut(12 + FRAME / 2) {
            *b ^= 0x5A;
        }
    }
    out
}

impl RdsDemo {
    pub(crate) fn start(log: &Logger) -> Result<Self, String> {
        let server = RawDataStreamServer::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let addr = server.local_addr().map_err(|e| e.to_string())?;
        let stats = Arc::new(Mutex::new(Stats {
            frames: 0,
            bytes: 0,
            errors: 0,
            window: (Instant::now(), 0),
            rate: 0.0,
            endpoint: addr.to_string(),
            bad_frames: Vec::new(),
        }));
        let corrupt = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&corrupt);
        let sensor_log = log.clone();
        thread::spawn(move || {
            loop {
                let Ok(mut stream) = server.wait_for_connection(Duration::from_secs(3600)) else {
                    continue;
                };
                for number in 0u32.. {
                    let data = frame(number, flag.swap(false, Ordering::Relaxed));
                    if let Err(e) = stream.write_data(&data, TIMEOUT) {
                        sensor_log.warn(format_args!("raw data stream: {e}"));
                        break;
                    }
                    thread::sleep(PERIOD);
                }
            }
        });
        let shared = Arc::clone(&stats);
        thread::spawn(move || {
            let Ok(mut stream) = RawDataStreamClient::connect(addr, TIMEOUT) else {
                return;
            };
            loop {
                let Ok(header) = stream.read_exact(12, TIMEOUT) else {
                    return;
                };
                let field = |i: usize| {
                    header
                        .get(i..i + 4)
                        .and_then(|b| b.try_into().ok())
                        .map_or(0, u32::from_le_bytes)
                };
                let (number, len, crc) = (field(0), field(4), field(8));
                let Ok(payload) = stream.read_exact(len as usize, TIMEOUT) else {
                    return;
                };
                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                s.frames += 1;
                s.bytes += 12 + u64::from(len);
                if crc32(&payload) != crc {
                    s.errors += 1;
                    s.bad_frames.push(number);
                }
                let elapsed = s.window.0.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    #[allow(clippy::cast_precision_loss)]
                    let rate = (s.bytes - s.window.1) as f64 / elapsed.as_secs_f64() / 1e6;
                    s.rate = rate;
                    s.window = (Instant::now(), s.bytes);
                }
            }
        });
        log.info(format_args!(
            "raw data stream: lidar sensor streaming 32 KiB frames at 20 Hz on {addr}"
        ));
        Ok(Self { stats, corrupt })
    }

    /// Makes the sensor damage its next frame.
    pub(crate) fn corrupt_next(&self) {
        self.corrupt.store(true, Ordering::Relaxed);
    }

    /// Frame numbers that failed their checksum since the last call.
    pub(crate) fn take_bad_frames(&self) -> Vec<u32> {
        std::mem::take(
            &mut self
                .stats
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .bad_frames,
        )
    }

    #[allow(clippy::cast_precision_loss)] // megabytes for display
    pub(crate) fn json(&self) -> Json {
        let s = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
        let n = |v: u64| Json::from(u32::try_from(v).unwrap_or(u32::MAX));
        Json::object([
            ("endpoint", Json::from(s.endpoint.as_str())),
            ("frames", n(s.frames)),
            ("megabytes", Json::from(s.bytes as f64 / 1e6)),
            ("rate", Json::from(s.rate)),
            ("errors", n(s.errors)),
        ])
    }
}

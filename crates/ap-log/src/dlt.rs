//! A DLT (Diagnostic Log and Trace, AUTOSAR PRS) remote sink.
//!
//! [`DltSink`] listens on TCP (port 3490 by convention) and sends every record to each connected
//! viewer as a DLT v1 verbose log message with one UTF-8 string argument, so DLT Viewer can
//! connect to a platform process directly.
//!
//! With a [`LevelControl`] ([`DltSink::listen_with_control`]) it also answers the viewer's
//! control requests: `SetLogLevel` (0x01), `GetDefaultLogLevel` (0x04), `SetDefaultLogLevel`
//! (0x11) and `GetSoftwareVersion` (0x13) change or report the thresholds of the process's
//! loggers at run time; other services are answered with "not supported".

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Instant;

use crate::{Level, LevelControl, Record, Sink};

/// The conventional DLT port.
pub const DLT_PORT: u16 = 3490;

const HTYP_UEH: u8 = 0x01;
const HTYP_MSBF: u8 = 0x02;
const HTYP_WEID: u8 = 0x04;
const HTYP_WSID: u8 = 0x08;
const HTYP_WTMS: u8 = 0x10;
const HTYP_VERSION_1: u8 = 0x20;
const MSIN_VERBOSE: u8 = 0x01;
const MSTP_CONTROL: u8 = 3;
const MTIN_REQUEST: u8 = 1;
const MTIN_RESPONSE: u8 = 2;
const TYPE_STRING_UTF8: u32 = 0x0000_8200;

/// Control service: set the level of an application/context.
pub const SERVICE_SET_LOG_LEVEL: u32 = 0x01;
/// Control service: report the default level.
pub const SERVICE_GET_DEFAULT_LOG_LEVEL: u32 = 0x04;
/// Control service: set the default level.
pub const SERVICE_SET_DEFAULT_LOG_LEVEL: u32 = 0x11;
/// Control service: report the software version.
pub const SERVICE_GET_SOFTWARE_VERSION: u32 = 0x13;
const STATUS_OK: u8 = 0;
const STATUS_NOT_SUPPORTED: u8 = 1;
const STATUS_ERROR: u8 = 2;

fn id4(s: &str) -> [u8; 4] {
    let mut out = [0u8; 4];
    for (o, b) in out.iter_mut().zip(s.bytes()) {
        *o = b;
    }
    out
}

fn dlt_level(level: Level) -> u8 {
    match level {
        Level::Fatal => 1,
        Level::Error => 2,
        Level::Warn => 3,
        Level::Info => 4,
        Level::Debug => 5,
        Level::Verbose => 6,
    }
}

/// DLT level byte to threshold: 0 is off (`None`), 1 (fatal) to 6 (verbose); other values are
/// returned as the error.
fn level_from_dlt(b: u8) -> Result<Option<Level>, u8> {
    Ok(match b {
        0 => None,
        1 => Some(Level::Fatal),
        2 => Some(Level::Error),
        3 => Some(Level::Warn),
        4 => Some(Level::Info),
        5 => Some(Level::Debug),
        6 => Some(Level::Verbose),
        other => return Err(other),
    })
}

fn level_to_dlt(level: Option<Level>) -> u8 {
    level.map_or(0, dlt_level)
}

/// The 4-byte id as text, without trailing NULs (empty means "all").
fn id_text(id: &[u8]) -> String {
    String::from_utf8_lossy(id)
        .trim_end_matches('\0')
        .to_owned()
}

/// A control message decoded from a viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRequest {
    /// Service id.
    pub service: u32,
    /// Service parameters after the service id, in little-endian order.
    pub payload: Vec<u8>,
}

/// Splits one DLT message off the front of `buf`: `Ok(Some((request, used)))` for a control
/// request, `Ok(None)` when more bytes are needed, `Err(used)` for a complete message that is
/// not a control request (skip `used` bytes).
pub fn decode_control(buf: &[u8]) -> Result<Option<(ControlRequest, usize)>, usize> {
    let [htyp, _counter, hi, lo, ..] = *buf else {
        return Ok(None);
    };
    let len = usize::from(u16::from_be_bytes([hi, lo]));
    if len < 4 {
        return Err(buf.len()); // garbage: drop what we have
    }
    let Some(msg) = buf.get(..len) else {
        return Ok(None);
    };
    let mut at = 4;
    for (flag, size) in [(HTYP_WEID, 4), (HTYP_WSID, 4), (HTYP_WTMS, 4)] {
        if htyp & flag != 0 {
            at += size;
        }
    }
    let Some(&[msin, _noar, ..]) = msg.get(at..).filter(|_| htyp & HTYP_UEH != 0) else {
        return Err(len);
    };
    let control_request = (msin >> 1) & 0x07 == MSTP_CONTROL && msin >> 4 == MTIN_REQUEST;
    let payload = msg.get(at + 10..).unwrap_or_default();
    let Some((&id, rest)) = payload.split_first_chunk::<4>().filter(|_| control_request) else {
        return Err(len);
    };
    let big_endian = htyp & HTYP_MSBF != 0;
    let service = if big_endian {
        u32::from_be_bytes(id)
    } else {
        u32::from_le_bytes(id)
    };
    Ok(Some((
        ControlRequest {
            service,
            payload: rest.to_vec(),
        },
        len,
    )))
}

/// Applies a control request to `control`; returns the response payload after the service id.
#[must_use]
pub fn handle_control(request: &ControlRequest, control: &LevelControl) -> Vec<u8> {
    let p = request.payload.as_slice();
    match request.service {
        SERVICE_SET_LOG_LEVEL => match p {
            [a0, a1, a2, a3, c0, c1, c2, c3, level, ..] => {
                let (app, ctx) = (
                    id_text(&[*a0, *a1, *a2, *a3]),
                    id_text(&[*c0, *c1, *c2, *c3]),
                );
                if *level == 0xFF {
                    control.clear(&app, &ctx); // -1: back to the default
                    vec![STATUS_OK]
                } else if let Ok(l) = level_from_dlt(*level) {
                    control.set(&app, &ctx, l);
                    vec![STATUS_OK]
                } else {
                    vec![STATUS_ERROR]
                }
            }
            _ => vec![STATUS_ERROR],
        },
        SERVICE_SET_DEFAULT_LOG_LEVEL => match p.first().map(|&b| level_from_dlt(b)) {
            Some(Ok(l)) => {
                control.set_default(l);
                vec![STATUS_OK]
            }
            _ => vec![STATUS_ERROR],
        },
        SERVICE_GET_DEFAULT_LOG_LEVEL => vec![STATUS_OK, level_to_dlt(control.default_level())],
        SERVICE_GET_SOFTWARE_VERSION => {
            let version = concat!("ap-log ", env!("CARGO_PKG_VERSION"));
            let mut out = vec![STATUS_OK];
            out.extend_from_slice(&u32::try_from(version.len()).unwrap_or(0).to_le_bytes());
            out.extend_from_slice(version.as_bytes());
            out
        }
        _ => vec![STATUS_NOT_SUPPORTED],
    }
}

/// Encodes a control response for `service` with `body` (status and parameters).
#[must_use]
pub fn encode_control_response(
    service: u32,
    body: &[u8],
    ecu: &str,
    counter: u8,
    timestamp: u32,
) -> Vec<u8> {
    let total = u16::try_from(4 + 4 + 4 + 10 + 4 + body.len()).unwrap_or(u16::MAX);
    let mut out = Vec::with_capacity(usize::from(total));
    out.push(HTYP_UEH | HTYP_WEID | HTYP_WTMS | HTYP_VERSION_1);
    out.push(counter);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&id4(ecu));
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.push((MTIN_RESPONSE << 4) | (MSTP_CONTROL << 1));
    out.push(0);
    out.extend_from_slice(b"DA1\0DC1\0");
    out.extend_from_slice(&service.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Encodes `record` as a DLT message. `timestamp` is in units of 0.1 ms. Messages longer than
/// the 16-bit length field allows are truncated.
#[must_use]
pub fn encode(record: &Record, ecu: &str, counter: u8, timestamp: u32) -> Vec<u8> {
    let max_text = usize::from(u16::MAX) - 64;
    let mut text = record.message.as_bytes();
    if text.len() > max_text {
        let mut cut = max_text;
        while !record.message.is_char_boundary(cut) {
            cut -= 1;
        }
        text = text.get(..cut).unwrap_or_default();
    }
    let mut payload = Vec::with_capacity(text.len() + 7);
    payload.extend_from_slice(&TYPE_STRING_UTF8.to_le_bytes());
    payload.extend_from_slice(
        &u16::try_from(text.len() + 1)
            .unwrap_or(u16::MAX)
            .to_le_bytes(),
    );
    payload.extend_from_slice(text);
    payload.push(0);

    let header_len = 4 + 4 + 4 + 10; // standard header, ECU id, timestamp, extended header
    let total = u16::try_from(header_len + payload.len()).unwrap_or(u16::MAX);
    let mut out = Vec::with_capacity(usize::from(total));
    out.push(HTYP_UEH | HTYP_WEID | HTYP_WTMS | HTYP_VERSION_1);
    out.push(counter);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&id4(ecu));
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.push(MSIN_VERBOSE | (dlt_level(record.level) << 4));
    out.push(1); // one argument
    out.extend_from_slice(&id4(&record.app));
    out.extend_from_slice(&id4(&record.context));
    out.extend_from_slice(&payload);
    out
}

type Viewer = Arc<Mutex<TcpStream>>;

/// Sends records to every connected DLT viewer.
#[derive(Debug)]
pub struct DltSink {
    shared: Arc<Shared>,
    local: SocketAddr,
}

#[derive(Debug)]
struct Shared {
    ecu: String,
    clients: Mutex<Vec<Viewer>>,
    counter: AtomicU8,
    start: Instant,
    control: Option<Arc<LevelControl>>,
}

impl Shared {
    fn next(&self) -> (u8, u32) {
        let ticks = self.start.elapsed().as_micros() / 100;
        (
            self.counter.fetch_add(1, Ordering::Relaxed),
            u32::try_from(ticks).unwrap_or(u32::MAX),
        )
    }

    /// Reads control requests from one viewer and answers them on the same connection.
    fn serve_viewer(&self, mut reader: TcpStream, viewer: &Viewer, control: &LevelControl) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = match reader.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
            loop {
                match decode_control(&buf) {
                    Ok(None) => break,
                    Err(used) => {
                        buf.drain(..used.min(buf.len()));
                    }
                    Ok(Some((request, used))) => {
                        buf.drain(..used.min(buf.len()));
                        let body = handle_control(&request, control);
                        let (counter, ts) = self.next();
                        let msg =
                            encode_control_response(request.service, &body, &self.ecu, counter, ts);
                        let mut stream = viewer.lock().unwrap_or_else(PoisonError::into_inner);
                        if stream.write_all(&msg).is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

impl DltSink {
    /// Listens for viewers on `addr`; `ecu` is the 4-character ECU id shown in the viewer.
    pub fn listen(addr: impl ToSocketAddrs, ecu: &str) -> io::Result<Self> {
        Self::start(addr, ecu, None)
    }

    /// Like [`listen`](Self::listen), and lets viewers change the thresholds in `control`.
    pub fn listen_with_control(
        addr: impl ToSocketAddrs,
        ecu: &str,
        control: Arc<LevelControl>,
    ) -> io::Result<Self> {
        Self::start(addr, ecu, Some(control))
    }

    fn start(
        addr: impl ToSocketAddrs,
        ecu: &str,
        control: Option<Arc<LevelControl>>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        let shared = Arc::new(Shared {
            ecu: ecu.to_owned(),
            clients: Mutex::new(Vec::new()),
            counter: AtomicU8::new(0),
            start: Instant::now(),
            control,
        });
        let s = Arc::clone(&shared);
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let _ = stream.set_nodelay(true);
                let reader = stream.try_clone();
                let viewer: Viewer = Arc::new(Mutex::new(stream));
                s.clients
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(Arc::clone(&viewer));
                if let (Some(control), Ok(reader)) = (s.control.clone(), reader) {
                    let s = Arc::clone(&s);
                    thread::spawn(move || s.serve_viewer(reader, &viewer, &control));
                }
            }
        });
        Ok(Self { shared, local })
    }

    /// The address viewers connect to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Number of connected viewers.
    #[must_use]
    pub fn viewer_count(&self) -> usize {
        self.shared
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl Sink for DltSink {
    fn write(&self, record: &Record) {
        let mut clients = self
            .shared
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if clients.is_empty() {
            return;
        }
        let (counter, ts) = self.shared.next();
        let msg = encode(record, &self.shared.ecu, counter, ts);
        clients.retain(|c| {
            c.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write_all(&msg)
                .is_ok()
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::Duration;

    use super::*;

    fn record(msg: &str) -> Record {
        Record {
            app: "EM".into(),
            context: "main".into(),
            level: Level::Warn,
            message: msg.into(),
        }
    }

    #[test]
    fn encodes_a_verbose_string_message() {
        let bytes = encode(&record("hi"), "ECU1", 7, 0x0102_0304);
        assert_eq!(
            bytes,
            [
                0x35, 7, 0, 31, // HTYP, counter, length
                b'E', b'C', b'U', b'1', // ECU id
                1, 2, 3, 4, // timestamp
                0x31, 1, // verbose, log level warn (3); one argument
                b'E', b'M', 0, 0, b'm', b'a', b'i', b'n', // APID, CTID
                0x00, 0x82, 0x00, 0x00, // type info: UTF-8 string (little endian)
                3, 0, b'h', b'i', 0 // length incl. NUL, text
            ]
        );
    }

    #[test]
    fn huge_messages_are_truncated_on_a_char_boundary() {
        let text = "é".repeat(40_000);
        let bytes = encode(&record(&text), "ECU1", 0, 0);
        let len = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
        assert_eq!(len, bytes.len());
        assert!(std::str::from_utf8(&bytes[28..bytes.len() - 1]).is_ok());
    }

    /// A control request as DLT Viewer sends it (little endian, with ECU id and extended header).
    fn request(service: u32, params: &[u8]) -> Vec<u8> {
        let len = u16::try_from(4 + 4 + 10 + 4 + params.len()).unwrap();
        let mut m = vec![HTYP_UEH | HTYP_WEID | HTYP_VERSION_1, 0];
        m.extend_from_slice(&len.to_be_bytes());
        m.extend_from_slice(b"ECU1");
        m.push((MTIN_REQUEST << 4) | (MSTP_CONTROL << 1));
        m.push(0);
        m.extend_from_slice(b"APP\0CON\0");
        m.extend_from_slice(&service.to_le_bytes());
        m.extend_from_slice(params);
        m
    }

    #[test]
    fn control_requests_are_decoded_and_applied() {
        let control = LevelControl::new(Level::Info);
        let set = request(SERVICE_SET_LOG_LEVEL, b"EM\0\0main\x06remo");
        let (req, used) = decode_control(&set).unwrap().unwrap();
        assert_eq!((req.service, used), (SERVICE_SET_LOG_LEVEL, set.len()));
        assert_eq!(handle_control(&req, &control), [STATUS_OK]);
        assert_eq!(control.threshold("EM", "main"), Some(Level::Verbose));
        assert_eq!(control.threshold("EM", "other"), Some(Level::Info));

        let off_for_app = request(SERVICE_SET_LOG_LEVEL, b"SM\0\0\0\0\0\0\x00remo");
        let (req, _) = decode_control(&off_for_app).unwrap().unwrap();
        assert_eq!(handle_control(&req, &control), [STATUS_OK]);
        assert_eq!(control.threshold("SM", "any"), None);
        let reset = request(SERVICE_SET_LOG_LEVEL, b"SM\0\0\0\0\0\0\xFFremo");
        assert_eq!(
            handle_control(&decode_control(&reset).unwrap().unwrap().0, &control),
            [STATUS_OK]
        );
        assert_eq!(control.threshold("SM", "any"), Some(Level::Info));

        let default = request(SERVICE_SET_DEFAULT_LOG_LEVEL, b"\x02remo");
        assert_eq!(
            handle_control(&decode_control(&default).unwrap().unwrap().0, &control),
            [STATUS_OK]
        );
        let get = request(SERVICE_GET_DEFAULT_LOG_LEVEL, &[]);
        assert_eq!(
            handle_control(&decode_control(&get).unwrap().unwrap().0, &control),
            [STATUS_OK, 2]
        );
        let bad = request(SERVICE_SET_LOG_LEVEL, b"EM\0\0main\x09remo");
        assert_eq!(
            handle_control(&decode_control(&bad).unwrap().unwrap().0, &control),
            [STATUS_ERROR]
        );
        let unknown = request(0x0F01, &[]);
        assert_eq!(
            handle_control(&decode_control(&unknown).unwrap().unwrap().0, &control),
            [STATUS_NOT_SUPPORTED]
        );
        let version = request(SERVICE_GET_SOFTWARE_VERSION, &[]);
        let body = handle_control(&decode_control(&version).unwrap().unwrap().0, &control);
        assert!(String::from_utf8_lossy(&body[5..]).starts_with("ap-log "));

        // Log messages, partial input and big-endian requests.
        let log = encode(&record("x"), "ECU1", 0, 0);
        assert_eq!(decode_control(&log), Err(log.len()));
        assert_eq!(decode_control(&set[..10]), Ok(None));
        let mut be = request(0, &[]);
        be[0] |= HTYP_MSBF;
        let n = be.len();
        be[n - 4..].copy_from_slice(&SERVICE_GET_DEFAULT_LOG_LEVEL.to_be_bytes());
        assert_eq!(
            decode_control(&be).unwrap().unwrap().0.service,
            SERVICE_GET_DEFAULT_LOG_LEVEL
        );
    }

    #[test]
    fn viewers_change_levels_over_tcp() {
        let control = LevelControl::new(Level::Info);
        let sink = DltSink::listen_with_control("127.0.0.1:0", "TEST", control.clone()).unwrap();
        let mut viewer = TcpStream::connect(sink.local_addr()).unwrap();
        viewer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        // Two requests in one write, the second split from the first.
        let mut both = request(SERVICE_SET_LOG_LEVEL, b"EM\0\0\0\0\0\0\x05remo");
        both.extend(request(SERVICE_GET_DEFAULT_LOG_LEVEL, &[]));
        viewer.write_all(&both[..7]).unwrap();
        thread::sleep(Duration::from_millis(20));
        viewer.write_all(&both[7..]).unwrap();
        let mut first = vec![0u8; 22 + 4 + 1];
        viewer.read_exact(&mut first).unwrap();
        assert_eq!(first[12], (MTIN_RESPONSE << 4) | (MSTP_CONTROL << 1));
        assert_eq!(&first[22..], [1, 0, 0, 0, STATUS_OK]);
        let mut second = vec![0u8; 22 + 4 + 2];
        viewer.read_exact(&mut second).unwrap();
        assert_eq!(&second[22..], [4, 0, 0, 0, STATUS_OK, 4]);
        assert_eq!(control.threshold("EM", "main"), Some(Level::Debug));
    }

    #[test]
    fn viewers_receive_records() {
        let sink = DltSink::listen("127.0.0.1:0", "TEST").unwrap();
        let mut viewer = TcpStream::connect(sink.local_addr()).unwrap();
        for _ in 0..200 {
            if sink.viewer_count() == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        sink.write(&record("one"));
        sink.write(&record("two"));
        viewer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = vec![0u8; 2 * 32]; // 32 bytes per three-letter message
        viewer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[4..8], b"TEST");
        assert_eq!(buf[1], 0);
        assert_eq!(buf[33], 1, "message counter increments");
        assert_eq!(&buf[60..63], b"two");
        drop(viewer);
        // Writing to a closed viewer eventually drops it.
        for _ in 0..50 {
            sink.write(&record("x"));
        }
        assert_eq!(sink.viewer_count(), 0);
    }
}

//! A DLT (Diagnostic Log and Trace, AUTOSAR PRS) remote sink.
//!
//! [`DltSink`] listens on TCP (port 3490 by convention) and sends every record to each connected
//! viewer as a DLT v1 verbose log message with one UTF-8 string argument, so DLT Viewer can
//! connect to a platform process directly.

use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Instant;

use crate::{Level, Record, Sink};

/// The conventional DLT port.
pub const DLT_PORT: u16 = 3490;

const HTYP_UEH: u8 = 0x01;
const HTYP_WEID: u8 = 0x04;
const HTYP_WTMS: u8 = 0x10;
const HTYP_VERSION_1: u8 = 0x20;
const MSIN_VERBOSE: u8 = 0x01;
const TYPE_STRING_UTF8: u32 = 0x0000_8200;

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

/// Sends records to every connected DLT viewer.
#[derive(Debug)]
pub struct DltSink {
    ecu: String,
    local: SocketAddr,
    clients: Arc<Mutex<Vec<TcpStream>>>,
    counter: AtomicU8,
    start: Instant,
}

impl DltSink {
    /// Listens for viewers on `addr`; `ecu` is the 4-character ECU id shown in the viewer.
    pub fn listen(addr: impl ToSocketAddrs, ecu: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        let clients: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let c = Arc::clone(&clients);
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let _ = stream.set_nodelay(true);
                c.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(stream);
            }
        });
        Ok(Self {
            ecu: ecu.to_owned(),
            local,
            clients,
            counter: AtomicU8::new(0),
            start: Instant::now(),
        })
    }

    /// The address viewers connect to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Number of connected viewers.
    #[must_use]
    pub fn viewer_count(&self) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl Sink for DltSink {
    fn write(&self, record: &Record) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if clients.is_empty() {
            return;
        }
        let ticks = self.start.elapsed().as_micros() / 100;
        let msg = encode(
            record,
            &self.ecu,
            self.counter.fetch_add(1, Ordering::Relaxed),
            u32::try_from(ticks).unwrap_or(u32::MAX),
        );
        clients.retain_mut(|c| c.write_all(&msg).is_ok());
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

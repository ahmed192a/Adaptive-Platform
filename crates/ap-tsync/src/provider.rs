//! Time providers that feed a [`TimeBase`](crate::TimeBase): the system clock and SNTP.
//!
//! [`SntpClient`] asks an NTP or SNTP server (RFC 4330, the client subset of RFC 5905) and
//! computes the global time at reception as `T3 + delay / 2`, where the round trip is measured
//! with the monotonic clock, so a wrong local wall clock does not matter. Answers are only
//! accepted when they echo the request's transmit time and the server is synchronized.
//! [`SntpServer`] answers requests from any time source, for example a synchronized
//! [`TimeBase`](crate::TimeBase) on a gateway.

use std::fmt;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
pub const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
/// Length of an NTP packet without extensions.
pub const PACKET_LEN: usize = 48;
const MODE_CLIENT: u8 = 3;
const MODE_SERVER: u8 = 4;
const VERSION: u8 = 4;
const LEAP_UNSYNCHRONIZED: u8 = 3;

/// A time sample from a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Global time (since the Unix epoch) at the moment the sample was taken.
    pub time: Duration,
    /// Round-trip delay to the source (zero for local sources).
    pub delay: Duration,
    /// Stratum of the source (1: reference clock).
    pub stratum: u8,
}

/// Why a provider gave no sample.
#[derive(Debug)]
pub enum ProviderError {
    /// Network or system error.
    Io(io::Error),
    /// No answer in time.
    Timeout,
    /// The answer is malformed or does not belong to the request.
    Invalid(&'static str),
    /// The server is not synchronized itself or sent a kiss-o'-death.
    Unsynchronized,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Timeout => f.write_str("no answer from the time server"),
            Self::Invalid(why) => write!(f, "invalid answer: {why}"),
            Self::Unsynchronized => f.write_str("the time server is not synchronized"),
        }
    }
}

impl std::error::Error for ProviderError {}

impl From<io::Error> for ProviderError {
    fn from(e: io::Error) -> Self {
        if matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            Self::Timeout
        } else {
            Self::Io(e)
        }
    }
}

/// A source of global time.
pub trait TimeProvider {
    /// Takes one sample.
    fn sample(&mut self) -> Result<Sample, ProviderError>;
}

/// The operating system's real-time clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProvider;

impl TimeProvider for SystemProvider {
    fn sample(&mut self) -> Result<Sample, ProviderError> {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| ProviderError::Invalid("system clock is before 1970"))?;
        Ok(Sample {
            time,
            delay: Duration::ZERO,
            stratum: 1,
        })
    }
}

/// Converts Unix time to an NTP timestamp (era 0, valid until 2036).
#[must_use]
pub fn to_ntp(unix: Duration) -> u64 {
    let secs = (unix.as_secs() + NTP_UNIX_OFFSET) & 0xFFFF_FFFF;
    let frac = (u64::from(unix.subsec_nanos()) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

/// Converts an NTP timestamp to Unix time; `None` before 1970.
#[must_use]
pub fn from_ntp(ntp: u64) -> Option<Duration> {
    let secs = (ntp >> 32).checked_sub(NTP_UNIX_OFFSET)?;
    let nanos = ((ntp & 0xFFFF_FFFF) * 1_000_000_000) >> 32;
    Some(Duration::new(secs, u32::try_from(nanos).unwrap_or(0)))
}

/// The fields of an NTP packet this implementation uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    /// Leap indicator (3: clock unsynchronized).
    pub leap: u8,
    /// Protocol version.
    pub version: u8,
    /// 3 client, 4 server.
    pub mode: u8,
    /// Stratum (0: kiss-o'-death, 16: unsynchronized).
    pub stratum: u8,
    /// Reference identifier (for stratum 1 a four-letter source such as `GPS\0`).
    pub reference_id: [u8; 4],
    /// Client's transmit time echoed by the server.
    pub originate: u64,
    /// Server's receive time.
    pub receive: u64,
    /// Sender's transmit time.
    pub transmit: u64,
}

impl Packet {
    /// Encodes the packet (root delay, dispersion and reference time are zero).
    #[must_use]
    pub fn encode(&self) -> [u8; PACKET_LEN] {
        let mut out = [0u8; PACKET_LEN];
        let mut put = |at: usize, bytes: &[u8]| {
            if let Some(dst) = out.get_mut(at..at + bytes.len()) {
                dst.copy_from_slice(bytes);
            }
        };
        put(
            0,
            &[
                (self.leap << 6) | ((self.version & 7) << 3) | (self.mode & 7),
                self.stratum,
                6,
                0xEC,
            ],
        );
        put(12, &self.reference_id);
        put(24, &self.originate.to_be_bytes());
        put(32, &self.receive.to_be_bytes());
        put(40, &self.transmit.to_be_bytes());
        out
    }

    /// Decodes a packet; extension fields after 48 bytes are ignored.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let ts = |at: usize| -> Option<u64> {
            Some(u64::from_be_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
        };
        let [first, stratum, ..] = *bytes.get(..PACKET_LEN)? else {
            return None;
        };
        Some(Self {
            leap: first >> 6,
            version: (first >> 3) & 7,
            mode: first & 7,
            stratum,
            reference_id: bytes.get(12..16)?.try_into().ok()?,
            originate: ts(24)?,
            receive: ts(32)?,
            transmit: ts(40)?,
        })
    }
}

fn ntp_diff(a: u64, b: u64) -> Option<Duration> {
    let (a, b) = (from_ntp(a)?, from_ntp(b)?);
    Some(a.saturating_sub(b))
}

/// An SNTP client of one server.
#[derive(Debug)]
pub struct SntpClient {
    socket: UdpSocket,
    server: SocketAddr,
}

impl SntpClient {
    /// A client of `server` (usually port 123) waiting up to `timeout` per request.
    pub fn new(server: impl ToSocketAddrs, timeout: Duration) -> io::Result<Self> {
        let server = server
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no address"))?;
        let local: SocketAddr = if server.is_ipv4() {
            ([0, 0, 0, 0], 0).into()
        } else {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(local)?;
        socket.set_read_timeout(Some(timeout))?;
        Ok(Self { socket, server })
    }
}

impl TimeProvider for SntpClient {
    fn sample(&mut self) -> Result<Sample, ProviderError> {
        // T1 only has to be unique: the server echoes it back.
        let t1 = to_ntp(SystemProvider.sample()?.time) | 1;
        let request = Packet {
            leap: 0,
            version: VERSION,
            mode: MODE_CLIENT,
            stratum: 0,
            reference_id: [0; 4],
            originate: 0,
            receive: 0,
            transmit: t1,
        };
        let sent = Instant::now();
        self.socket.send_to(&request.encode(), self.server)?;
        let mut buf = [0u8; 512];
        loop {
            let (n, from) = self.socket.recv_from(&mut buf)?;
            let round_trip = sent.elapsed();
            if from != self.server {
                continue; // not our server
            }
            let p = Packet::decode(buf.get(..n).unwrap_or_default())
                .ok_or(ProviderError::Invalid("short packet"))?;
            if p.originate != t1 {
                continue; // a late answer to an earlier request
            }
            if p.mode != MODE_SERVER || !(3..=4).contains(&p.version) {
                return Err(ProviderError::Invalid("not a server answer"));
            }
            if p.leap == LEAP_UNSYNCHRONIZED || p.stratum == 0 || p.stratum >= 16 {
                return Err(ProviderError::Unsynchronized);
            }
            let t3 = from_ntp(p.transmit).ok_or(ProviderError::Invalid("transmit time"))?;
            let server_time =
                ntp_diff(p.transmit, p.receive).ok_or(ProviderError::Invalid("receive time"))?;
            let delay = round_trip.saturating_sub(server_time);
            return Ok(Sample {
                time: t3 + delay / 2,
                delay,
                stratum: p.stratum,
            });
        }
    }
}

/// A source of time for [`SntpServer`]: `None` while it is not synchronized.
pub type TimeSource = Arc<dyn Fn() -> Option<Duration> + Send + Sync>;

/// An SNTP server answering from a [`TimeSource`].
pub struct SntpServer {
    local: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl fmt::Debug for SntpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SntpServer")
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

impl SntpServer {
    /// Serves on `addr` with `stratum` and reference id `reference` (for example `*b"GPS\0"`).
    /// While `source` returns `None` the answers say "unsynchronized", which clients reject.
    pub fn bind(
        addr: impl ToSocketAddrs,
        stratum: u8,
        reference: [u8; 4],
        source: TimeSource,
    ) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        let local = socket.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        thread::spawn(move || {
            let mut buf = [0u8; 512];
            while !flag.load(Ordering::Relaxed) {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let receive = source();
                let Some(request) = Packet::decode(buf.get(..n).unwrap_or_default()) else {
                    continue;
                };
                if request.mode != MODE_CLIENT {
                    continue;
                }
                let transmit = source();
                let answer = match (receive, transmit) {
                    (Some(rx), Some(tx)) => Packet {
                        leap: 0,
                        version: request.version.clamp(3, 4),
                        mode: MODE_SERVER,
                        stratum,
                        reference_id: reference,
                        originate: request.transmit,
                        receive: to_ntp(rx),
                        transmit: to_ntp(tx),
                    },
                    _ => Packet {
                        leap: LEAP_UNSYNCHRONIZED,
                        version: request.version.clamp(3, 4),
                        mode: MODE_SERVER,
                        stratum: 16,
                        reference_id: *b"INIT",
                        originate: request.transmit,
                        receive: 0,
                        transmit: 0,
                    },
                };
                let _ = socket.send_to(&answer.encode(), from);
            }
        });
        Ok(Self { local, stop })
    }

    /// The bound address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }
}

impl Drop for SntpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn ntp_timestamps() {
        let t = Duration::new(1_767_225_600, 500_000_000); // 2026-01-01 00:00:00.5
        let ntp = to_ntp(t);
        assert_eq!(ntp >> 32, 1_767_225_600 + NTP_UNIX_OFFSET);
        assert_eq!(ntp & 0xFFFF_FFFF, 0x8000_0000);
        let back = from_ntp(ntp).unwrap();
        assert!(back.abs_diff(t) < Duration::from_nanos(1));
        assert_eq!(from_ntp(0), None, "1900 is before the Unix epoch");
    }

    #[test]
    fn packet_layout() {
        let p = Packet {
            leap: 0,
            version: 4,
            mode: MODE_SERVER,
            stratum: 1,
            reference_id: *b"GPS\0",
            originate: 1,
            receive: 2,
            transmit: 3,
        };
        let b = p.encode();
        assert_eq!(b[0], 0x24);
        assert_eq!(&b[12..16], b"GPS\0");
        assert_eq!(b[31], 1);
        assert_eq!(b[47], 3);
        assert_eq!(Packet::decode(&b), Some(p));
        assert_eq!(Packet::decode(&b[..47]), None);
    }

    #[test]
    fn client_and_server_agree_on_the_time() {
        // The server's clock is exactly one hour ahead of the system clock.
        let source: TimeSource = Arc::new(|| {
            SystemProvider
                .sample()
                .ok()
                .map(|s| s.time + Duration::from_secs(3600))
        });
        let server = SntpServer::bind("127.0.0.1:0", 1, *b"GPS\0", source).unwrap();
        let mut client = SntpClient::new(server.local_addr(), Duration::from_secs(2)).unwrap();
        let sample = client.sample().unwrap();
        let expected = SystemProvider.sample().unwrap().time + Duration::from_secs(3600);
        assert!(
            sample.time.abs_diff(expected) < Duration::from_millis(50),
            "{sample:?}"
        );
        assert_eq!(sample.stratum, 1);
        assert!(sample.delay < Duration::from_millis(50));
    }

    #[test]
    fn unsynchronized_servers_are_rejected() {
        let synced = Arc::new(Mutex::new(false));
        let flag = Arc::clone(&synced);
        let source: TimeSource =
            Arc::new(move || (*flag.lock().unwrap()).then(|| Duration::from_secs(1_767_225_600)));
        let server = SntpServer::bind("127.0.0.1:0", 2, *b"LOCL", source).unwrap();
        let mut client = SntpClient::new(server.local_addr(), Duration::from_secs(2)).unwrap();
        assert!(matches!(
            client.sample(),
            Err(ProviderError::Unsynchronized)
        ));
        *synced.lock().unwrap() = true;
        assert_eq!(client.sample().unwrap().stratum, 2);
    }

    #[test]
    fn silent_servers_time_out() {
        let quiet = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut client =
            SntpClient::new(quiet.local_addr().unwrap(), Duration::from_millis(50)).unwrap();
        assert!(matches!(client.sample(), Err(ProviderError::Timeout)));
    }

    #[test]
    fn system_provider_is_after_2025() {
        let s = SystemProvider.sample().unwrap();
        assert!(s.time > Duration::from_secs(1_735_689_600));
        assert_eq!(s.delay, Duration::ZERO);
    }
}

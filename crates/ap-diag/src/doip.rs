//! Diagnostics over IP (ISO 13400-2): message codec, server and client.
//!
//! The server accepts testers on TCP port 13400, requires routing activation, acknowledges each
//! diagnostic message and passes its UDS payload to a [`DiagnosticServer`]. It also answers
//! vehicle identification requests on UDP.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::DiagnosticServer;

/// The DoIP port.
pub const DOIP_PORT: u16 = 13400;
/// Protocol version ISO 13400-2:2012.
pub const VERSION_2012: u8 = 0x02;
const HEADER_LEN: usize = 8;
/// Largest payload this implementation accepts.
pub const MAX_PAYLOAD: usize = 4096;

/// Routing activation response codes.
pub mod activation {
    /// The source address is not accepted.
    pub const UNKNOWN_SOURCE: u8 = 0x00;
    /// The activation type is not supported.
    pub const UNSUPPORTED_TYPE: u8 = 0x06;
    /// Routing is activated.
    pub const SUCCESS: u8 = 0x10;
}

/// Diagnostic message negative acknowledgement codes.
pub mod nack {
    /// The source address is invalid or routing was not activated.
    pub const INVALID_SOURCE: u8 = 0x02;
    /// The target address is unknown.
    pub const UNKNOWN_TARGET: u8 = 0x03;
}

/// Generic header negative acknowledgement codes.
pub mod generic_nack {
    /// The version and inverse version do not match.
    pub const INCORRECT_PATTERN: u8 = 0x00;
    /// The payload type is not known.
    pub const UNKNOWN_PAYLOAD_TYPE: u8 = 0x01;
    /// The payload is larger than [`MAX_PAYLOAD`](super::MAX_PAYLOAD).
    pub const MESSAGE_TOO_LARGE: u8 = 0x02;
    /// The payload length does not fit the payload type.
    pub const INVALID_PAYLOAD_LENGTH: u8 = 0x04;
}

/// A DoIP message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoipMessage {
    /// 0x0000
    GenericNack(u8),
    /// 0x0001
    VehicleIdRequest,
    /// 0x0004
    VehicleAnnouncement {
        /// Vehicle identification number.
        vin: [u8; 17],
        /// Logical address of the entity.
        logical_address: u16,
        /// Entity id (usually a MAC address).
        eid: [u8; 6],
        /// Group id.
        gid: [u8; 6],
    },
    /// 0x0005
    RoutingActivationRequest {
        /// Tester address.
        source: u16,
        /// Activation type (0 = default).
        activation_type: u8,
    },
    /// 0x0006
    RoutingActivationResponse {
        /// Tester address.
        tester: u16,
        /// Entity address.
        entity: u16,
        /// Response code, see [`activation`].
        code: u8,
    },
    /// 0x0007
    AliveCheckRequest,
    /// 0x0008
    AliveCheckResponse {
        /// Tester address.
        source: u16,
    },
    /// 0x8001
    Diagnostic {
        /// Sender.
        source: u16,
        /// Receiver.
        target: u16,
        /// UDS payload.
        data: Vec<u8>,
    },
    /// 0x8002
    DiagnosticAck {
        /// Sender of the ack (the entity).
        source: u16,
        /// Tester.
        target: u16,
    },
    /// 0x8003
    DiagnosticNack {
        /// Sender of the nack (the entity).
        source: u16,
        /// Tester.
        target: u16,
        /// Reason, see [`nack`].
        code: u8,
    },
}

/// A framed message (or the generic NACK code for it) and the number of bytes it occupied.
pub type Framed = (Result<DoipMessage, DecodeError>, usize);

/// Why bytes could not be decoded; carries the generic NACK code to answer with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeError(pub u8);

fn u16_at(p: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*p.get(i)?, *p.get(i + 1)?]))
}

impl DoipMessage {
    fn payload_type(&self) -> u16 {
        match self {
            Self::GenericNack(_) => 0x0000,
            Self::VehicleIdRequest => 0x0001,
            Self::VehicleAnnouncement { .. } => 0x0004,
            Self::RoutingActivationRequest { .. } => 0x0005,
            Self::RoutingActivationResponse { .. } => 0x0006,
            Self::AliveCheckRequest => 0x0007,
            Self::AliveCheckResponse { .. } => 0x0008,
            Self::Diagnostic { .. } => 0x8001,
            Self::DiagnosticAck { .. } => 0x8002,
            Self::DiagnosticNack { .. } => 0x8003,
        }
    }

    /// Encodes header and payload.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Self::GenericNack(code) => p.push(*code),
            Self::VehicleIdRequest | Self::AliveCheckRequest => {}
            Self::VehicleAnnouncement {
                vin,
                logical_address,
                eid,
                gid,
            } => {
                p.extend_from_slice(vin);
                p.extend_from_slice(&logical_address.to_be_bytes());
                p.extend_from_slice(eid);
                p.extend_from_slice(gid);
                p.push(0); // no further action required
            }
            Self::RoutingActivationRequest {
                source,
                activation_type,
            } => {
                p.extend_from_slice(&source.to_be_bytes());
                p.push(*activation_type);
                p.extend_from_slice(&[0; 4]);
            }
            Self::RoutingActivationResponse {
                tester,
                entity,
                code,
            } => {
                p.extend_from_slice(&tester.to_be_bytes());
                p.extend_from_slice(&entity.to_be_bytes());
                p.push(*code);
                p.extend_from_slice(&[0; 4]);
            }
            Self::AliveCheckResponse { source } => p.extend_from_slice(&source.to_be_bytes()),
            Self::Diagnostic {
                source,
                target,
                data,
            } => {
                p.extend_from_slice(&source.to_be_bytes());
                p.extend_from_slice(&target.to_be_bytes());
                p.extend_from_slice(data);
            }
            Self::DiagnosticAck { source, target } => {
                p.extend_from_slice(&source.to_be_bytes());
                p.extend_from_slice(&target.to_be_bytes());
                p.push(0);
            }
            Self::DiagnosticNack {
                source,
                target,
                code,
            } => {
                p.extend_from_slice(&source.to_be_bytes());
                p.extend_from_slice(&target.to_be_bytes());
                p.push(*code);
            }
        }
        let mut out = vec![VERSION_2012, !VERSION_2012];
        out.extend_from_slice(&self.payload_type().to_be_bytes());
        out.extend_from_slice(&u32::try_from(p.len()).unwrap_or(u32::MAX).to_be_bytes());
        out.extend_from_slice(&p);
        out
    }

    fn decode_payload(payload_type: u16, p: &[u8]) -> Result<Self, DecodeError> {
        let bad_len = DecodeError(generic_nack::INVALID_PAYLOAD_LENGTH);
        let need = |n: usize| if p.len() >= n { Ok(()) } else { Err(bad_len) };
        let addr = |i| u16_at(p, i).ok_or(bad_len);
        Ok(match payload_type {
            0x0000 => Self::GenericNack(*p.first().ok_or(bad_len)?),
            0x0001 => Self::VehicleIdRequest,
            0x0004 => {
                need(32)?;
                let arr = |r: std::ops::Range<usize>| p.get(r).ok_or(bad_len);
                Self::VehicleAnnouncement {
                    vin: arr(0..17)?.try_into().map_err(|_| bad_len)?,
                    logical_address: addr(17)?,
                    eid: arr(19..25)?.try_into().map_err(|_| bad_len)?,
                    gid: arr(25..31)?.try_into().map_err(|_| bad_len)?,
                }
            }
            0x0005 => {
                if p.len() != 7 && p.len() != 11 {
                    return Err(bad_len);
                }
                Self::RoutingActivationRequest {
                    source: addr(0)?,
                    activation_type: *p.get(2).ok_or(bad_len)?,
                }
            }
            0x0006 => {
                need(9)?;
                Self::RoutingActivationResponse {
                    tester: addr(0)?,
                    entity: addr(2)?,
                    code: *p.get(4).ok_or(bad_len)?,
                }
            }
            0x0007 => Self::AliveCheckRequest,
            0x0008 => Self::AliveCheckResponse { source: addr(0)? },
            0x8001 => {
                need(5)?;
                Self::Diagnostic {
                    source: addr(0)?,
                    target: addr(2)?,
                    data: p.get(4..).unwrap_or_default().to_vec(),
                }
            }
            0x8002 => {
                need(5)?;
                Self::DiagnosticAck {
                    source: addr(0)?,
                    target: addr(2)?,
                }
            }
            0x8003 => {
                need(5)?;
                Self::DiagnosticNack {
                    source: addr(0)?,
                    target: addr(2)?,
                    code: *p.get(4).ok_or(bad_len)?,
                }
            }
            _ => return Err(DecodeError(generic_nack::UNKNOWN_PAYLOAD_TYPE)),
        })
    }

    /// Decodes the first message of `buf`. `Ok(None)` when more bytes are needed; otherwise the
    /// message (or the generic NACK code for it) and the bytes it occupied.
    pub fn decode_prefix(buf: &[u8]) -> Result<Option<Framed>, DecodeError> {
        let Some(header) = buf.get(..HEADER_LEN) else {
            return Ok(None);
        };
        let [version, inverse, t0, t1, l0, l1, l2, l3] = <[u8; HEADER_LEN]>::try_from(header)
            .map_err(|_| DecodeError(generic_nack::INCORRECT_PATTERN))?;
        if version != !inverse || !(0x01..=0x04).contains(&version) {
            return Err(DecodeError(generic_nack::INCORRECT_PATTERN));
        }
        let payload_type = u16::from_be_bytes([t0, t1]);
        let len = usize::try_from(u32::from_be_bytes([l0, l1, l2, l3])).unwrap_or(usize::MAX);
        if len > MAX_PAYLOAD {
            return Err(DecodeError(generic_nack::MESSAGE_TOO_LARGE));
        }
        let Some(payload) = buf.get(HEADER_LEN..HEADER_LEN + len) else {
            return Ok(None);
        };
        Ok(Some((
            Self::decode_payload(payload_type, payload),
            HEADER_LEN + len,
        )))
    }
}

/// Reads DoIP messages from a stream.
#[derive(Debug)]
pub struct DoipReader<R> {
    inner: R,
    buf: Vec<u8>,
}

/// What [`DoipReader::read_next`] produced.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadResult {
    /// A message.
    Message(DoipMessage),
    /// A well-framed message that could not be decoded: answer with this generic NACK.
    Invalid(u8),
    /// The header is unusable; answer with this generic NACK and close.
    Fatal(u8),
    /// The peer closed the connection.
    Closed,
}

impl<R: Read> DoipReader<R> {
    /// Wraps a stream.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    /// The next message.
    pub fn read_next(&mut self) -> io::Result<ReadResult> {
        loop {
            match DoipMessage::decode_prefix(&self.buf) {
                Ok(Some((msg, used))) => {
                    self.buf.drain(..used);
                    return Ok(match msg {
                        Ok(m) => ReadResult::Message(m),
                        Err(DecodeError(code)) => ReadResult::Invalid(code),
                    });
                }
                Ok(None) => {}
                Err(DecodeError(code)) => return Ok(ReadResult::Fatal(code)),
            }
            let mut chunk = [0u8; 4096];
            let n = self.inner.read(&mut chunk)?;
            if n == 0 {
                return Ok(ReadResult::Closed);
            }
            self.buf
                .extend_from_slice(chunk.get(..n).unwrap_or_default());
        }
    }
}

/// Identity of the DoIP entity.
#[derive(Debug, Clone, Copy)]
pub struct EntityConfig {
    /// Logical address of the ECU.
    pub logical_address: u16,
    /// Vehicle identification number.
    pub vin: [u8; 17],
    /// Entity id.
    pub eid: [u8; 6],
    /// Group id.
    pub gid: [u8; 6],
}

impl EntityConfig {
    fn announcement(&self) -> DoipMessage {
        DoipMessage::VehicleAnnouncement {
            vin: self.vin,
            logical_address: self.logical_address,
            eid: self.eid,
            gid: self.gid,
        }
    }
}

/// A DoIP entity serving a [`DiagnosticServer`].
#[derive(Debug)]
pub struct DoipServer {
    local: SocketAddr,
    running: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

type SharedServer = Arc<Mutex<DiagnosticServer>>;

impl DoipServer {
    /// Serves TCP (and UDP vehicle identification on the same port number) at `addr`.
    pub fn bind(
        addr: impl ToSocketAddrs,
        config: EntityConfig,
        diag: SharedServer,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let udp = UdpSocket::bind(local)?;
        udp.set_read_timeout(Some(Duration::from_millis(50)))?;
        let running = Arc::new(AtomicBool::new(true));
        let r1 = Arc::clone(&running);
        let tcp_thread = thread::spawn(move || {
            while r1.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (diag, r) = (Arc::clone(&diag), Arc::clone(&r1));
                        thread::spawn(move || {
                            let _ = serve_tester(stream, config, &diag, &r);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        let r2 = Arc::clone(&running);
        let udp_thread = thread::spawn(move || {
            let mut buf = [0u8; 512];
            while r2.load(Ordering::Acquire) {
                let Ok((n, from)) = udp.recv_from(&mut buf) else {
                    continue;
                };
                if let Ok(Some((Ok(DoipMessage::VehicleIdRequest), _))) =
                    DoipMessage::decode_prefix(buf.get(..n).unwrap_or_default())
                {
                    let _ = udp.send_to(&config.announcement().encode(), from);
                }
            }
        });
        Ok(Self {
            local,
            running,
            threads: vec![tcp_thread, udp_thread],
        })
    }

    /// The bound address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }
}

impl Drop for DoipServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn serve_tester(
    stream: TcpStream,
    cfg: EntityConfig,
    diag: &SharedServer,
    running: &AtomicBool,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = DoipReader::new(stream);
    let mut tester: Option<u16> = None;
    let mut send = |m: &DoipMessage| writer.write_all(&m.encode());
    while running.load(Ordering::Acquire) {
        let msg = match reader.read_next() {
            Ok(ReadResult::Message(m)) => m,
            Ok(ReadResult::Invalid(code)) => {
                send(&DoipMessage::GenericNack(code))?;
                continue;
            }
            Ok(ReadResult::Fatal(code)) => {
                send(&DoipMessage::GenericNack(code))?;
                return Ok(());
            }
            Ok(ReadResult::Closed) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        match msg {
            DoipMessage::RoutingActivationRequest {
                source,
                activation_type,
            } => {
                let code = if activation_type != 0x00 {
                    activation::UNSUPPORTED_TYPE
                } else if (0x0E00..=0x0FFF).contains(&source) {
                    tester = Some(source);
                    activation::SUCCESS
                } else {
                    activation::UNKNOWN_SOURCE
                };
                send(&DoipMessage::RoutingActivationResponse {
                    tester: source,
                    entity: cfg.logical_address,
                    code,
                })?;
            }
            DoipMessage::AliveCheckRequest => {
                send(&DoipMessage::AliveCheckResponse {
                    source: cfg.logical_address,
                })?;
            }
            DoipMessage::VehicleIdRequest => send(&cfg.announcement())?,
            DoipMessage::Diagnostic {
                source,
                target,
                data,
            } => {
                let reply_to = |code| DoipMessage::DiagnosticNack {
                    source: cfg.logical_address,
                    target: source,
                    code,
                };
                if tester != Some(source) {
                    send(&reply_to(nack::INVALID_SOURCE))?;
                    return Ok(());
                }
                if target != cfg.logical_address {
                    send(&reply_to(nack::UNKNOWN_TARGET))?;
                    continue;
                }
                send(&DoipMessage::DiagnosticAck {
                    source: cfg.logical_address,
                    target: source,
                })?;
                let response = diag
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .handle(&data);
                if let Some(data) = response {
                    send(&DoipMessage::Diagnostic {
                        source: cfg.logical_address,
                        target: source,
                        data,
                    })?;
                }
            }
            _ => send(&DoipMessage::GenericNack(
                generic_nack::UNKNOWN_PAYLOAD_TYPE,
            ))?,
        }
    }
    Ok(())
}

/// Errors of the DoIP client.
#[derive(Debug)]
pub enum ClientError {
    /// Socket error.
    Io(io::Error),
    /// The entity refused routing activation with this code.
    ActivationRefused(u8),
    /// The entity sent a negative acknowledgement.
    Nack(u8),
    /// The entity did not answer in time.
    Timeout,
    /// The entity closed the connection.
    Closed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::ActivationRefused(c) => write!(f, "routing activation refused ({c:#04x})"),
            Self::Nack(c) => write!(f, "diagnostic message rejected ({c:#04x})"),
            Self::Timeout => f.write_str("no response"),
            Self::Closed => f.write_str("connection closed"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// A DoIP tester connection.
#[derive(Debug)]
pub struct DoipClient {
    writer: TcpStream,
    reader: DoipReader<TcpStream>,
    tester: u16,
    timeout: Duration,
}

impl DoipClient {
    /// Connects and activates routing for tester address `tester`.
    pub fn connect(addr: impl ToSocketAddrs, tester: u16) -> Result<Self, ClientError> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut c = Self {
            writer: stream.try_clone()?,
            reader: DoipReader::new(stream),
            tester,
            timeout: Duration::from_secs(2),
        };
        c.send(&DoipMessage::RoutingActivationRequest {
            source: tester,
            activation_type: 0,
        })?;
        match c.receive()? {
            DoipMessage::RoutingActivationResponse {
                code: activation::SUCCESS,
                ..
            } => Ok(c),
            DoipMessage::RoutingActivationResponse { code, .. } => {
                Err(ClientError::ActivationRefused(code))
            }
            _ => Err(ClientError::Closed),
        }
    }

    fn send(&mut self, m: &DoipMessage) -> Result<(), ClientError> {
        self.writer.write_all(&m.encode())?;
        Ok(())
    }

    fn receive(&mut self) -> Result<DoipMessage, ClientError> {
        let deadline = Instant::now() + self.timeout;
        loop {
            match self.reader.read_next() {
                Ok(ReadResult::Message(m)) => return Ok(m),
                Ok(ReadResult::Invalid(c) | ReadResult::Fatal(c)) => {
                    return Err(ClientError::Nack(c));
                }
                Ok(ReadResult::Closed) => return Err(ClientError::Closed),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(ClientError::Timeout);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Sends a UDS request to `target` and returns the response; `Ok(None)` when the entity
    /// acknowledged but sent no response within `quiet` (suppressed positive response).
    pub fn request(
        &mut self,
        target: u16,
        data: &[u8],
        quiet: Duration,
    ) -> Result<Option<Vec<u8>>, ClientError> {
        self.send(&DoipMessage::Diagnostic {
            source: self.tester,
            target,
            data: data.to_vec(),
        })?;
        match self.receive()? {
            DoipMessage::DiagnosticAck { .. } => {}
            DoipMessage::DiagnosticNack { code, .. } => return Err(ClientError::Nack(code)),
            _ => return Err(ClientError::Closed),
        }
        let saved = self.timeout;
        self.timeout = quiet;
        let r = self.receive();
        self.timeout = saved;
        match r {
            Ok(DoipMessage::Diagnostic { data, .. }) => Ok(Some(data)),
            Ok(_) => Err(ClientError::Closed),
            Err(ClientError::Timeout) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Checks that the entity is alive.
    pub fn alive_check(&mut self) -> Result<u16, ClientError> {
        self.send(&DoipMessage::AliveCheckRequest)?;
        match self.receive()? {
            DoipMessage::AliveCheckResponse { source } => Ok(source),
            _ => Err(ClientError::Closed),
        }
    }
}

/// Broadcasts a vehicle identification request and returns the first announcement.
pub fn identify(target: impl ToSocketAddrs, timeout: Duration) -> io::Result<Option<DoipMessage>> {
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.set_broadcast(true)?;
    s.set_read_timeout(Some(timeout))?;
    s.send_to(&DoipMessage::VehicleIdRequest.encode(), target)?;
    let mut buf = [0u8; 512];
    match s.recv_from(&mut buf) {
        Ok((n, _)) => Ok(DoipMessage::decode_prefix(buf.get(..n).unwrap_or_default())
            .ok()
            .flatten()
            .and_then(|(m, _)| m.ok())),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;
    use crate::StaticDid;

    const ECU: u16 = 0x1001;
    const TESTER: u16 = 0x0E00;

    fn config() -> EntityConfig {
        EntityConfig {
            logical_address: ECU,
            vin: *b"WVWZZZ1JZXW000001",
            eid: [1, 2, 3, 4, 5, 6],
            gid: [0; 6],
        }
    }

    fn server() -> DoipServer {
        let mut diag = DiagnosticServer::new(Arc::new(ManualClock::new()));
        diag.add_did(0xF190, StaticDid::read_only(b"VIN".to_vec()), 0);
        DoipServer::bind("127.0.0.1:0", config(), Arc::new(Mutex::new(diag))).unwrap()
    }

    #[test]
    fn codec_roundtrips_and_layout() {
        let msgs = [
            DoipMessage::GenericNack(1),
            DoipMessage::VehicleIdRequest,
            config().announcement(),
            DoipMessage::RoutingActivationRequest {
                source: TESTER,
                activation_type: 0,
            },
            DoipMessage::RoutingActivationResponse {
                tester: TESTER,
                entity: ECU,
                code: 0x10,
            },
            DoipMessage::AliveCheckRequest,
            DoipMessage::AliveCheckResponse { source: TESTER },
            DoipMessage::Diagnostic {
                source: TESTER,
                target: ECU,
                data: vec![0x22, 0xF1, 0x90],
            },
            DoipMessage::DiagnosticAck {
                source: ECU,
                target: TESTER,
            },
            DoipMessage::DiagnosticNack {
                source: ECU,
                target: TESTER,
                code: 3,
            },
        ];
        for m in msgs {
            let bytes = m.encode();
            assert_eq!(
                DoipMessage::decode_prefix(&bytes),
                Ok(Some((Ok(m.clone()), bytes.len())))
            );
            for n in 0..bytes.len() {
                assert_eq!(
                    DoipMessage::decode_prefix(&bytes[..n]),
                    Ok(None),
                    "{m:?} at {n}"
                );
            }
        }
        let diag = DoipMessage::Diagnostic {
            source: 0x0E00,
            target: 0x1001,
            data: vec![0x3E, 0x00],
        }
        .encode();
        assert_eq!(
            diag,
            [
                0x02, 0xFD, 0x80, 0x01, 0, 0, 0, 6, 0x0E, 0x00, 0x10, 0x01, 0x3E, 0x00
            ]
        );
    }

    #[test]
    fn malformed_headers_are_rejected() {
        let mut bad = DoipMessage::AliveCheckRequest.encode();
        bad[1] = 0x00;
        assert_eq!(
            DoipMessage::decode_prefix(&bad),
            Err(DecodeError(generic_nack::INCORRECT_PATTERN))
        );
        let huge = [0x02, 0xFD, 0x80, 0x01, 0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(
            DoipMessage::decode_prefix(&huge),
            Err(DecodeError(generic_nack::MESSAGE_TOO_LARGE))
        );
        let unknown = [0x02, 0xFD, 0x12, 0x34, 0, 0, 0, 0];
        assert_eq!(
            DoipMessage::decode_prefix(&unknown),
            Ok(Some((
                Err(DecodeError(generic_nack::UNKNOWN_PAYLOAD_TYPE)),
                8
            )))
        );
        let short_diag = [0x02, 0xFD, 0x80, 0x01, 0, 0, 0, 2, 0x0E, 0x00];
        assert_eq!(
            DoipMessage::decode_prefix(&short_diag),
            Ok(Some((
                Err(DecodeError(generic_nack::INVALID_PAYLOAD_LENGTH)),
                10
            )))
        );
    }

    #[test]
    fn tester_session_over_tcp() {
        let server = server();
        let mut client = DoipClient::connect(server.local_addr(), TESTER).unwrap();
        assert_eq!(client.alive_check().unwrap(), ECU);
        let resp = client
            .request(ECU, &[0x22, 0xF1, 0x90], Duration::from_secs(1))
            .unwrap();
        assert_eq!(resp.unwrap(), [0x62, 0xF1, 0x90, b'V', b'I', b'N']);
        // Suppressed positive response: acknowledged, no response.
        assert_eq!(
            client
                .request(ECU, &[0x3E, 0x80], Duration::from_millis(100))
                .unwrap(),
            None
        );
        assert!(matches!(
            client.request(0x2222, &[0x3E, 0x00], Duration::from_millis(100)),
            Err(ClientError::Nack(nack::UNKNOWN_TARGET))
        ));
    }

    #[test]
    fn routing_activation_is_required_and_checked() {
        let server = server();
        assert!(matches!(
            DoipClient::connect(server.local_addr(), 0x1234),
            Err(ClientError::ActivationRefused(activation::UNKNOWN_SOURCE))
        ));
        let mut raw = TcpStream::connect(server.local_addr()).unwrap();
        raw.write_all(
            &DoipMessage::Diagnostic {
                source: TESTER,
                target: ECU,
                data: vec![0x3E, 0],
            }
            .encode(),
        )
        .unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = DoipReader::new(raw);
        assert_eq!(
            r.read_next().unwrap(),
            ReadResult::Message(DoipMessage::DiagnosticNack {
                source: ECU,
                target: TESTER,
                code: nack::INVALID_SOURCE
            })
        );
        assert_eq!(r.read_next().unwrap(), ReadResult::Closed);
    }

    #[test]
    fn vehicle_identification_over_udp() {
        let server = server();
        let found = identify(server.local_addr(), Duration::from_secs(2)).unwrap();
        assert_eq!(found, Some(config().announcement()));
    }
}

//! ISO-TP (ISO 15765-2) segmentation for UDS over classical CAN.
//!
//! The protocol core is free of I/O: a [`Sender`] turns one message into single, first and
//! consecutive frames and obeys the receiver's flow control (block size, `STmin`, wait frames),
//! and a [`Receiver`] reassembles frames and produces the flow-control frames to send back. Both
//! take the current time as an argument, so every timer (`N_Bs`, `N_Cr`, `STmin`) is tested with
//! made-up time.
//!
//! [`IsoTpSocket`] runs the two over any [`CanInterface`]; [`UdpCan`] is a virtual CAN bus that
//! carries each frame in a UDP datagram, so two processes (or two threads) talk ISO-TP without a
//! CAN controller. A `SocketCAN` interface fits behind the same trait.
//!
//! Frame layout (8-byte classical CAN, `padding` fills short frames):
//!
//! ```text
//! single frame       0L dd dd dd dd dd dd dd          L = 1..7
//! first frame        1H LL dd dd dd dd dd dd          12-bit length 8..4095
//! first frame (long) 10 00 LL LL LL LL dd dd          32-bit length above 4095
//! consecutive frame  2N dd dd dd dd dd dd dd          N = sequence number mod 16
//! flow control       3S BS ST                         S: 0 continue, 1 wait, 2 overflow
//! ```

use std::fmt;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::DiagnosticServer;

/// Payload bytes of a classical CAN frame.
pub const CAN_DLC: usize = 8;
/// Bit set in [`CanFrame::id`] for a 29-bit identifier.
pub const EXTENDED_ID: u32 = 0x8000_0000;
/// Largest message length with the 12-bit first-frame length.
const SHORT_FF_MAX: usize = 0x0FFF;

/// One classical CAN frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanFrame {
    /// Identifier; 11-bit, or 29-bit with [`EXTENDED_ID`] set.
    pub id: u32,
    len: u8,
    data: [u8; CAN_DLC],
}

impl CanFrame {
    /// A frame with up to eight data bytes.
    #[must_use]
    pub fn new(id: u32, payload: &[u8]) -> Option<Self> {
        let len = u8::try_from(payload.len())
            .ok()
            .filter(|&l| usize::from(l) <= CAN_DLC)?;
        let mut data = [0; CAN_DLC];
        data.get_mut(..payload.len())?.copy_from_slice(payload);
        Some(Self { id, len, data })
    }

    /// The data bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or(&[])
    }

    /// Datagram encoding used by [`UdpCan`]: identifier (big endian), length, eight data bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; 13] {
        let [a, b, c, d] = self.id.to_be_bytes();
        let [x0, x1, x2, x3, x4, x5, x6, x7] = self.data;
        [a, b, c, d, self.len, x0, x1, x2, x3, x4, x5, x6, x7]
    }

    /// Decodes [`encode`](Self::encode)'s output; anything else is `None`.
    #[must_use]
    pub fn decode(datagram: &[u8]) -> Option<Self> {
        let [a, b, c, d, len, data @ ..] = datagram else {
            return None;
        };
        let data: [u8; CAN_DLC] = data.try_into().ok()?;
        (usize::from(*len) <= CAN_DLC).then(|| Self {
            id: u32::from_be_bytes([*a, *b, *c, *d]),
            len: *len,
            data,
        })
    }
}

/// Transport errors (the `N_Result` values of ISO 15765-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsoTpError {
    /// No flow control within `N_Bs`.
    TimeoutBs,
    /// No consecutive frame within `N_Cr`.
    TimeoutCr,
    /// A consecutive frame arrived out of sequence.
    WrongSequenceNumber,
    /// The receiver answered with flow status "overflow".
    BufferOverflow,
    /// More wait frames than `max_wait_frames` in a row.
    WaitLimit,
    /// A flow-control frame with an undefined flow status.
    InvalidFlowStatus,
    /// The message is empty or longer than the configured maximum.
    InvalidLength,
    /// The CAN interface failed.
    Io(io::ErrorKind),
}

impl fmt::Display for IsoTpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimeoutBs => f.write_str("N_Bs timeout: no flow control"),
            Self::TimeoutCr => f.write_str("N_Cr timeout: consecutive frame missing"),
            Self::WrongSequenceNumber => f.write_str("wrong consecutive frame sequence number"),
            Self::BufferOverflow => f.write_str("receiver reported buffer overflow"),
            Self::WaitLimit => f.write_str("too many wait frames"),
            Self::InvalidFlowStatus => f.write_str("invalid flow status"),
            Self::InvalidLength => f.write_str("message length not supported"),
            Self::Io(kind) => write!(f, "CAN interface: {kind}"),
        }
    }
}

impl std::error::Error for IsoTpError {}

impl From<io::Error> for IsoTpError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}

/// Protocol parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Block size this side asks for when receiving (0: no further flow control).
    pub block_size: u8,
    /// Minimum separation time this side asks for when receiving.
    pub st_min: Duration,
    /// Fill byte for frames shorter than eight bytes (`None`: send short frames).
    pub padding: Option<u8>,
    /// Time to wait for a flow-control frame.
    pub n_bs: Duration,
    /// Time to wait for the next consecutive frame.
    pub n_cr: Duration,
    /// Wait frames accepted in a row before giving up.
    pub max_wait_frames: u8,
    /// Longest message accepted or sent.
    pub max_len: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            block_size: 8,
            st_min: Duration::ZERO,
            padding: Some(0xCC),
            n_bs: Duration::from_secs(1),
            n_cr: Duration::from_secs(1),
            max_wait_frames: 10,
            max_len: 64 * 1024,
        }
    }
}

/// Encodes `STmin` (0-127 ms, or 100-900 µs).
fn encode_st_min(st: Duration) -> u8 {
    let us = st.as_micros();
    if us == 0 {
        0
    } else if us < 1000 {
        // 0xF1..=0xF9: 100..=900 µs, rounded up.
        0xF0 + u8::try_from(us.div_ceil(100).clamp(1, 9)).unwrap_or(9)
    } else {
        u8::try_from(st.as_millis().min(127)).unwrap_or(127)
    }
}

/// Decodes `STmin`; reserved values mean the maximum, 127 ms.
fn decode_st_min(b: u8) -> Duration {
    match b {
        0..=0x7F => Duration::from_millis(u64::from(b)),
        0xF1..=0xF9 => Duration::from_micros(u64::from(b - 0xF0) * 100),
        _ => Duration::from_millis(127),
    }
}

fn pad(mut frame: Vec<u8>, padding: Option<u8>) -> Vec<u8> {
    if let Some(p) = padding {
        frame.resize(CAN_DLC, p);
    }
    frame
}

/// What a [`Sender`] wants to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxPoll {
    /// Send this frame now.
    Frame(Vec<u8>),
    /// Nothing to send before this time: a flow control is awaited or `STmin` runs.
    WaitUntil(Duration),
    /// The whole message has been sent.
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxState {
    First,
    AwaitFlowControl {
        deadline: Duration,
        waits: u8,
    },
    Consecutive {
        block_left: Option<u8>,
        st_min: Duration,
        next_at: Duration,
    },
    Done,
}

/// Segments one message.
#[derive(Debug, Clone)]
pub struct Sender {
    config: Config,
    data: Vec<u8>,
    offset: usize,
    sequence: u8,
    state: TxState,
}

impl Sender {
    /// Prepares `payload` for sending.
    pub fn new(payload: &[u8], config: Config) -> Result<Self, IsoTpError> {
        if payload.is_empty() || payload.len() > config.max_len {
            return Err(IsoTpError::InvalidLength);
        }
        Ok(Self {
            config,
            data: payload.to_vec(),
            offset: 0,
            sequence: 1,
            state: TxState::First,
        })
    }

    /// Whether the sender waits for a flow-control frame.
    #[must_use]
    pub fn awaiting_flow_control(&self) -> bool {
        matches!(self.state, TxState::AwaitFlowControl { .. })
    }

    /// The next step at time `now`.
    pub fn poll(&mut self, now: Duration) -> Result<TxPoll, IsoTpError> {
        match self.state {
            TxState::Done => Ok(TxPoll::Done),
            TxState::First => Ok(TxPoll::Frame(self.first(now))),
            TxState::AwaitFlowControl { deadline, .. } => {
                if now >= deadline {
                    self.state = TxState::Done;
                    Err(IsoTpError::TimeoutBs)
                } else {
                    Ok(TxPoll::WaitUntil(deadline))
                }
            }
            TxState::Consecutive {
                block_left,
                st_min,
                next_at,
            } => {
                if now < next_at {
                    return Ok(TxPoll::WaitUntil(next_at));
                }
                let end = (self.offset + CAN_DLC - 1).min(self.data.len());
                let mut frame = vec![0x20 | self.sequence];
                frame.extend_from_slice(self.data.get(self.offset..end).unwrap_or_default());
                self.offset = end;
                self.sequence = (self.sequence + 1) & 0x0F;
                self.state = if self.offset == self.data.len() {
                    TxState::Done
                } else {
                    match block_left {
                        Some(1) => TxState::AwaitFlowControl {
                            deadline: now + self.config.n_bs,
                            waits: 0,
                        },
                        other => TxState::Consecutive {
                            block_left: other.map(|b| b - 1),
                            st_min,
                            next_at: now + st_min,
                        },
                    }
                };
                Ok(TxPoll::Frame(pad(frame, self.config.padding)))
            }
        }
    }

    fn first(&mut self, now: Duration) -> Vec<u8> {
        let len = self.data.len();
        if len < CAN_DLC {
            self.state = TxState::Done;
            self.offset = len;
            let mut frame = vec![u8::try_from(len).unwrap_or(0)];
            frame.extend_from_slice(&self.data);
            return pad(frame, self.config.padding);
        }
        let mut frame = if len <= SHORT_FF_MAX {
            let [_, _, hi, lo] = u32::try_from(len).unwrap_or(0).to_be_bytes();
            vec![0x10 | hi, lo]
        } else {
            let mut f = vec![0x10, 0x00];
            f.extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
            f
        };
        let take = CAN_DLC - frame.len();
        frame.extend_from_slice(self.data.get(..take).unwrap_or_default());
        self.offset = take;
        self.state = TxState::AwaitFlowControl {
            deadline: now + self.config.n_bs,
            waits: 0,
        };
        frame
    }

    /// Feeds a flow-control frame from the receiver. Frames that are not flow control, or that
    /// arrive when none is expected, are ignored.
    pub fn on_flow_control(&mut self, frame: &[u8], now: Duration) -> Result<(), IsoTpError> {
        let TxState::AwaitFlowControl { waits, .. } = self.state else {
            return Ok(());
        };
        let [pci, bs, st, ..] = frame else {
            return Ok(());
        };
        if pci >> 4 != 3 {
            return Ok(());
        }
        match pci & 0x0F {
            0 => {
                self.state = TxState::Consecutive {
                    block_left: (*bs != 0).then_some(*bs),
                    st_min: decode_st_min(*st),
                    next_at: now,
                };
                Ok(())
            }
            1 => {
                if waits >= self.config.max_wait_frames {
                    self.state = TxState::Done;
                    return Err(IsoTpError::WaitLimit);
                }
                self.state = TxState::AwaitFlowControl {
                    deadline: now + self.config.n_bs,
                    waits: waits + 1,
                };
                Ok(())
            }
            2 => {
                self.state = TxState::Done;
                Err(IsoTpError::BufferOverflow)
            }
            _ => {
                self.state = TxState::Done;
                Err(IsoTpError::InvalidFlowStatus)
            }
        }
    }
}

/// What a [`Receiver`] produced for a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RxEvent {
    /// Nothing to do (a frame in the middle of a message, or one that is ignored).
    Nothing,
    /// Send this flow-control frame to the sender.
    FlowControl(Vec<u8>),
    /// A complete message.
    Complete(Vec<u8>),
}

#[derive(Debug, Clone)]
struct Reception {
    buffer: Vec<u8>,
    expected: usize,
    sequence: u8,
    block_left: u8,
    deadline: Duration,
}

/// Reassembles messages.
#[derive(Debug, Clone)]
pub struct Receiver {
    config: Config,
    reception: Option<Reception>,
}

impl Receiver {
    /// An idle receiver.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            reception: None,
        }
    }

    /// When the current reception times out, if one is in progress.
    #[must_use]
    pub fn deadline(&self) -> Option<Duration> {
        self.reception.as_ref().map(|r| r.deadline)
    }

    /// Aborts a reception whose `N_Cr` expired.
    pub fn check_timeout(&mut self, now: Duration) -> Result<(), IsoTpError> {
        match &self.reception {
            Some(r) if now >= r.deadline => {
                self.reception = None;
                Err(IsoTpError::TimeoutCr)
            }
            _ => Ok(()),
        }
    }

    fn flow_control(&self, status: u8) -> Vec<u8> {
        let fc = vec![
            0x30 | status,
            self.config.block_size,
            encode_st_min(self.config.st_min),
        ];
        pad(fc, self.config.padding)
    }

    /// Feeds one received frame. A single or first frame during a reception starts over, as
    /// ISO 15765-2 requires; malformed frames and unexpected consecutive frames are ignored.
    pub fn on_frame(&mut self, frame: &[u8], now: Duration) -> Result<RxEvent, IsoTpError> {
        self.check_timeout(now)?;
        let Some(&pci) = frame.first() else {
            return Ok(RxEvent::Nothing);
        };
        match pci >> 4 {
            0 => {
                let len = usize::from(pci & 0x0F);
                let data = frame.get(1..=len).filter(|_| len > 0);
                Ok(data.map_or(RxEvent::Nothing, |d| {
                    self.reception = None;
                    RxEvent::Complete(d.to_vec())
                }))
            }
            1 => Ok(self.first_frame(frame, now)),
            2 => self.consecutive(frame, now),
            _ => Ok(RxEvent::Nothing),
        }
    }

    fn first_frame(&mut self, frame: &[u8], now: Duration) -> RxEvent {
        let (len, data) = match frame {
            [0x10, 0, l0, l1, l2, l3, rest @ ..] => {
                let len = u32::from_be_bytes([*l0, *l1, *l2, *l3]);
                match usize::try_from(len) {
                    Ok(l) if l > SHORT_FF_MAX => (l, rest),
                    _ => return RxEvent::Nothing,
                }
            }
            [pci, lo, rest @ ..] => (usize::from(u16::from_be_bytes([pci & 0x0F, *lo])), rest),
            _ => return RxEvent::Nothing,
        };
        self.reception = None;
        if len < CAN_DLC || data.is_empty() {
            return RxEvent::Nothing;
        }
        if len > self.config.max_len {
            return RxEvent::FlowControl(self.flow_control(2));
        }
        let take = data.len().min(len);
        self.reception = Some(Reception {
            buffer: data.get(..take).unwrap_or_default().to_vec(),
            expected: len,
            sequence: 1,
            block_left: self.config.block_size,
            deadline: now + self.config.n_cr,
        });
        RxEvent::FlowControl(self.flow_control(0))
    }

    fn consecutive(&mut self, frame: &[u8], now: Duration) -> Result<RxEvent, IsoTpError> {
        let Some(r) = self.reception.as_mut() else {
            return Ok(RxEvent::Nothing);
        };
        let [pci, data @ ..] = frame else {
            return Ok(RxEvent::Nothing);
        };
        if pci & 0x0F != r.sequence {
            self.reception = None;
            return Err(IsoTpError::WrongSequenceNumber);
        }
        let take = data.len().min(r.expected - r.buffer.len());
        r.buffer
            .extend_from_slice(data.get(..take).unwrap_or_default());
        r.sequence = (r.sequence + 1) & 0x0F;
        r.deadline = now + self.config.n_cr;
        if r.buffer.len() == r.expected {
            let done = std::mem::take(&mut r.buffer);
            self.reception = None;
            return Ok(RxEvent::Complete(done));
        }
        if self.config.block_size != 0 {
            r.block_left -= 1;
            if r.block_left == 0 {
                r.block_left = self.config.block_size;
                return Ok(RxEvent::FlowControl(self.flow_control(0)));
            }
        }
        Ok(RxEvent::Nothing)
    }
}

/// A CAN controller, real or virtual.
pub trait CanInterface: Send {
    /// Transmits one frame.
    fn send(&self, frame: &CanFrame) -> io::Result<()>;
    /// Waits up to `timeout` for a frame.
    fn recv(&self, timeout: Duration) -> io::Result<Option<CanFrame>>;
}

/// A virtual CAN bus: every frame goes to a fixed list of peers as a 13-byte UDP datagram.
#[derive(Debug)]
pub struct UdpCan {
    socket: UdpSocket,
    peers: Vec<SocketAddr>,
}

impl UdpCan {
    /// Binds `addr`; frames are sent to `peers`.
    pub fn bind(addr: impl ToSocketAddrs, peers: Vec<SocketAddr>) -> io::Result<Self> {
        Ok(Self {
            socket: UdpSocket::bind(addr)?,
            peers,
        })
    }

    /// The bound address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Adds a peer (for example one bound after this node).
    pub fn add_peer(&mut self, peer: SocketAddr) {
        self.peers.push(peer);
    }
}

impl CanInterface for UdpCan {
    fn send(&self, frame: &CanFrame) -> io::Result<()> {
        let datagram = frame.encode();
        for p in &self.peers {
            self.socket.send_to(&datagram, p)?;
        }
        Ok(())
    }

    fn recv(&self, timeout: Duration) -> io::Result<Option<CanFrame>> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 64];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.socket.set_read_timeout(Some(left))?;
            match self.socket.recv(&mut buf) {
                Ok(n) => {
                    if let Some(f) = buf.get(..n).and_then(CanFrame::decode) {
                        return Ok(Some(f));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// CAN identifiers of one ISO-TP connection (normal addressing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Addressing {
    /// Identifier this side transmits on.
    pub tx_id: u32,
    /// Identifier this side receives on.
    pub rx_id: u32,
    /// Functional (broadcast) identifier also accepted for single frames, such as 0x7DF.
    pub functional_id: Option<u32>,
}

/// How a received request was addressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// To this ECU alone.
    Physical,
    /// To every ECU (single frames on the functional identifier).
    Functional,
}

/// Serves `server` on `socket` until `stop` is set; returns when the CAN interface fails.
///
/// Transport errors of single messages (timeouts, lost frames) drop that message and go on.
/// Negative responses 0x11, 0x12, 0x31, 0x7E and 0x7F to functional requests are not sent, as
/// ISO 14229-1 requires, so ECUs that do not support a broadcast request stay silent.
pub fn serve<C: CanInterface>(
    socket: &mut IsoTpSocket<C>,
    server: &Mutex<DiagnosticServer>,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !stop.load(Ordering::Relaxed) {
        let (request, target) = match socket.recv_addressed(Duration::from_millis(100)) {
            Ok(Some(r)) => r,
            Err(IsoTpError::Io(kind)) => return Err(kind.into()),
            Ok(None) | Err(_) => continue,
        };
        let response = server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handle(&request);
        let Some(response) = response else { continue };
        let suppressed = target == Target::Functional
            && matches!(
                response.as_slice(),
                [0x7F, _, 0x11 | 0x12 | 0x31 | 0x7E | 0x7F]
            );
        if suppressed {
            continue;
        }
        // A response the tester stopped waiting for is dropped like any lost message.
        if let Err(IsoTpError::Io(kind)) = socket.send(&response) {
            return Err(kind.into());
        }
    }
    Ok(())
}

/// Blocking ISO-TP over a [`CanInterface`], half duplex.
#[derive(Debug)]
pub struct IsoTpSocket<C> {
    can: C,
    addressing: Addressing,
    config: Config,
    epoch: Instant,
}

impl<C: CanInterface> IsoTpSocket<C> {
    /// A socket on `can`.
    pub fn new(can: C, addressing: Addressing, config: Config) -> Self {
        Self {
            can,
            addressing,
            config,
            epoch: Instant::now(),
        }
    }

    /// The CAN interface.
    pub fn interface(&self) -> &C {
        &self.can
    }

    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }

    fn transmit(&self, data: &[u8]) -> Result<(), IsoTpError> {
        let frame = CanFrame::new(self.addressing.tx_id, data).ok_or(IsoTpError::InvalidLength)?;
        Ok(self.can.send(&frame)?)
    }

    /// Sends one message, waiting for flow control as needed.
    pub fn send(&mut self, payload: &[u8]) -> Result<(), IsoTpError> {
        let mut tx = Sender::new(payload, self.config)?;
        loop {
            match tx.poll(self.now())? {
                TxPoll::Done => return Ok(()),
                TxPoll::Frame(f) => self.transmit(&f)?,
                TxPoll::WaitUntil(t) => {
                    let wait = t.saturating_sub(self.now());
                    if !tx.awaiting_flow_control() {
                        thread::sleep(wait);
                    } else if let Some(frame) = self.can.recv(wait)? {
                        if frame.id == self.addressing.rx_id {
                            tx.on_flow_control(frame.data(), self.now())?;
                        }
                    }
                }
            }
        }
    }

    /// Receives one message, sending flow control as needed. `Ok(None)` when `timeout` passes
    /// before a message starts.
    pub fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, IsoTpError> {
        Ok(self.recv_addressed(timeout)?.map(|(msg, _)| msg))
    }

    /// Like [`recv`](Self::recv), and says whether the message came on the functional identifier.
    pub fn recv_addressed(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(Vec<u8>, Target)>, IsoTpError> {
        let mut rx = Receiver::new(self.config);
        let idle_deadline = self.now() + timeout;
        loop {
            let deadline = rx.deadline().unwrap_or(idle_deadline);
            let now = self.now();
            if now >= deadline {
                rx.check_timeout(now)?;
                return Ok(None);
            }
            let Some(frame) = self.can.recv(deadline.saturating_sub(now))? else {
                continue;
            };
            let functional = Some(frame.id) == self.addressing.functional_id
                && frame.data().first().is_some_and(|pci| pci >> 4 == 0);
            if frame.id != self.addressing.rx_id && !functional {
                continue;
            }
            let target = if functional {
                Target::Functional
            } else {
                Target::Physical
            };
            match rx.on_frame(frame.data(), self.now())? {
                RxEvent::Nothing => {}
                RxEvent::FlowControl(fc) => self.transmit(&fc)?,
                RxEvent::Complete(msg) => return Ok(Some((msg, target))),
            }
        }
    }

    /// Sends `request` and waits up to `timeout` for the response.
    pub fn request(
        &mut self,
        request: &[u8],
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, IsoTpError> {
        self.send(request)?;
        self.recv(timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn cfg() -> Config {
        Config {
            block_size: 2,
            ..Config::default()
        }
    }

    /// Runs a sender and a receiver against each other with no delays; returns the frames.
    fn exchange(payload: &[u8], tx_cfg: Config, rx_cfg: Config) -> (Vec<Vec<u8>>, Vec<u8>) {
        let mut tx = Sender::new(payload, tx_cfg).unwrap();
        let mut rx = Receiver::new(rx_cfg);
        let mut now = Duration::ZERO;
        let mut frames = Vec::new();
        loop {
            match tx.poll(now).unwrap() {
                TxPoll::Done => panic!("sender finished before the receiver"),
                TxPoll::WaitUntil(t) => now = t,
                TxPoll::Frame(f) => {
                    frames.push(f.clone());
                    match rx.on_frame(&f, now).unwrap() {
                        RxEvent::Nothing => {}
                        RxEvent::FlowControl(fc) => {
                            frames.push(fc.clone());
                            tx.on_flow_control(&fc, now).unwrap();
                        }
                        RxEvent::Complete(m) => {
                            assert_eq!(tx.poll(now).unwrap(), TxPoll::Done);
                            return (frames, m);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn single_frame() {
        let (frames, msg) = exchange(&[0x22, 0xF1, 0x90], cfg(), cfg());
        assert_eq!(
            frames,
            vec![vec![0x03, 0x22, 0xF1, 0x90, 0xCC, 0xCC, 0xCC, 0xCC]]
        );
        assert_eq!(msg, [0x22, 0xF1, 0x90]);
        let unpadded = Config {
            padding: None,
            ..cfg()
        };
        let (frames, _) = exchange(&[0x3E, 0x00], unpadded, cfg());
        assert_eq!(frames, vec![vec![0x02, 0x3E, 0x00]]);
    }

    #[test]
    fn segmented_message_with_block_size() {
        let payload: Vec<u8> = (0..20).collect();
        let (frames, msg) = exchange(&payload, cfg(), cfg());
        assert_eq!(msg, payload);
        assert_eq!(frames[0], [0x10, 20, 0, 1, 2, 3, 4, 5]);
        assert_eq!(frames[1], [0x30, 2, 0, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC]);
        assert_eq!(frames[2], [0x21, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(frames[3], [0x22, 13, 14, 15, 16, 17, 18, 19]);
        assert_eq!(
            frames.len(),
            4,
            "the block ends with the message, so no second FC"
        );

        let payload: Vec<u8> = (0..=255).cycle().take(200).collect();
        let (frames, msg) = exchange(&payload, cfg(), cfg());
        assert_eq!(msg, payload);
        let fcs = frames.iter().filter(|f| f[0] == 0x30).count();
        let cfs = frames.iter().filter(|f| f[0] >> 4 == 2).count();
        assert_eq!(cfs, (200 - 6usize).div_ceil(7));
        assert_eq!(
            fcs,
            cfs.div_ceil(2),
            "one FC after the FF and after every full block"
        );
        assert!(
            frames.iter().any(|f| f[0] == 0x20),
            "sequence number wraps to 0"
        );
    }

    #[test]
    fn long_first_frame_escape() {
        let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let big = Config {
            block_size: 0,
            ..Config::default()
        };
        let (frames, msg) = exchange(&payload, big, big);
        assert_eq!(msg, payload);
        assert_eq!(frames[0][..6], [0x10, 0x00, 0x00, 0x00, 0x13, 0x88]);
        assert_eq!(frames.iter().filter(|f| f[0] == 0x30).count(), 1);
    }

    #[test]
    fn st_min_spaces_consecutive_frames() {
        let mut tx = Sender::new(&[0; 20], cfg()).unwrap();
        assert!(matches!(tx.poll(Duration::ZERO).unwrap(), TxPoll::Frame(_)));
        tx.on_flow_control(&[0x30, 0, 5], Duration::ZERO).unwrap();
        assert!(matches!(tx.poll(Duration::ZERO).unwrap(), TxPoll::Frame(_)));
        assert_eq!(tx.poll(MS).unwrap(), TxPoll::WaitUntil(5 * MS));
        assert!(matches!(tx.poll(5 * MS).unwrap(), TxPoll::Frame(_)));
        assert_eq!(tx.poll(5 * MS).unwrap(), TxPoll::Done);

        assert_eq!(encode_st_min(Duration::from_micros(300)), 0xF3);
        assert_eq!(decode_st_min(0xF3), Duration::from_micros(300));
        assert_eq!(encode_st_min(Duration::from_secs(1)), 127);
        assert_eq!(
            decode_st_min(0x80),
            127 * MS,
            "reserved values mean the maximum"
        );
    }

    #[test]
    fn flow_control_timeouts_wait_and_overflow() {
        let mut tx = Sender::new(&[0; 20], cfg()).unwrap();
        tx.poll(Duration::ZERO).unwrap();
        assert_eq!(tx.poll(999 * MS).unwrap(), TxPoll::WaitUntil(1000 * MS));
        assert_eq!(tx.poll(1000 * MS), Err(IsoTpError::TimeoutBs));

        let mut tx = Sender::new(
            &[0; 20],
            Config {
                max_wait_frames: 2,
                ..cfg()
            },
        )
        .unwrap();
        tx.poll(Duration::ZERO).unwrap();
        tx.on_flow_control(&[0x31, 0, 0], 500 * MS).unwrap();
        assert_eq!(
            tx.poll(1400 * MS).unwrap(),
            TxPoll::WaitUntil(1500 * MS),
            "wait restarts N_Bs"
        );
        tx.on_flow_control(&[0x31, 0, 0], 600 * MS).unwrap();
        assert_eq!(
            tx.on_flow_control(&[0x31, 0, 0], 700 * MS),
            Err(IsoTpError::WaitLimit)
        );

        let mut tx = Sender::new(&[0; 20], cfg()).unwrap();
        tx.poll(Duration::ZERO).unwrap();
        tx.on_flow_control(&[0x45, 0, 0], MS).unwrap(); // not flow control: ignored
        assert_eq!(
            tx.on_flow_control(&[0x32, 0, 0], MS),
            Err(IsoTpError::BufferOverflow)
        );
        let mut tx = Sender::new(&[0; 20], cfg()).unwrap();
        tx.poll(Duration::ZERO).unwrap();
        assert_eq!(
            tx.on_flow_control(&[0x37, 0, 0], MS),
            Err(IsoTpError::InvalidFlowStatus)
        );

        assert_eq!(
            Sender::new(&[], cfg()).err(),
            Some(IsoTpError::InvalidLength)
        );
        let small = Config {
            max_len: 10,
            ..cfg()
        };
        assert_eq!(
            Sender::new(&[0; 11], small).err(),
            Some(IsoTpError::InvalidLength)
        );
    }

    #[test]
    fn receiver_errors_and_restarts() {
        let mut rx = Receiver::new(cfg());
        assert_eq!(
            rx.on_frame(&[0x21, 1, 2], Duration::ZERO).unwrap(),
            RxEvent::Nothing,
            "CF while idle"
        );
        assert_eq!(
            rx.on_frame(&[0x00, 1], Duration::ZERO).unwrap(),
            RxEvent::Nothing,
            "SF length 0"
        );
        assert_eq!(
            rx.on_frame(&[0x05, 1, 2], Duration::ZERO).unwrap(),
            RxEvent::Nothing,
            "SF too short"
        );
        assert_eq!(
            rx.on_frame(&[0x10, 5, 1, 2, 3, 4, 5, 6], Duration::ZERO)
                .unwrap(),
            RxEvent::Nothing,
            "FF < 8"
        );

        assert!(matches!(
            rx.on_frame(&[0x10, 20, 0, 1, 2, 3, 4, 5], Duration::ZERO)
                .unwrap(),
            RxEvent::FlowControl(_)
        ));
        assert_eq!(
            rx.on_frame(&[0x23, 0, 0], MS),
            Err(IsoTpError::WrongSequenceNumber)
        );
        assert_eq!(rx.deadline(), None);

        rx.on_frame(&[0x10, 20, 0, 1, 2, 3, 4, 5], Duration::ZERO)
            .unwrap();
        assert_eq!(
            rx.on_frame(&[0x21, 0, 0, 0, 0, 0, 0, 0], 1001 * MS),
            Err(IsoTpError::TimeoutCr)
        );

        rx.on_frame(&[0x10, 20, 0, 1, 2, 3, 4, 5], Duration::ZERO)
            .unwrap();
        assert_eq!(
            rx.on_frame(&[0x02, 0x3E, 0x00], MS).unwrap(),
            RxEvent::Complete(vec![0x3E, 0x00]),
            "a new single frame replaces the reception"
        );
        assert_eq!(rx.deadline(), None);

        let mut small = Receiver::new(Config {
            max_len: 100,
            ..cfg()
        });
        assert_eq!(
            small
                .on_frame(&[0x11, 0x00, 0, 0, 0, 0, 0, 0], Duration::ZERO)
                .unwrap(),
            RxEvent::FlowControl(vec![0x32, 2, 0, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC])
        );
    }

    #[test]
    fn uds_server_over_iso_tp_with_functional_requests() {
        use std::sync::Arc;

        let mut ecu_can = UdpCan::bind("127.0.0.1:0", vec![]).unwrap();
        let tester_can = UdpCan::bind("127.0.0.1:0", vec![ecu_can.local_addr().unwrap()]).unwrap();
        ecu_can.add_peer(tester_can.local_addr().unwrap());
        let mut ecu = IsoTpSocket::new(
            ecu_can,
            Addressing {
                tx_id: 0x7E8,
                rx_id: 0x7E0,
                functional_id: Some(0x7DF),
            },
            Config::default(),
        );
        let clock = Arc::new(ap_core::ManualClock::new());
        let diag = Arc::new(Mutex::new(crate::demo::server(clock)));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let (diag, stop) = (Arc::clone(&diag), Arc::clone(&stop));
            thread::spawn(move || serve(&mut ecu, &diag, &stop))
        };

        let mut physical = IsoTpSocket::new(
            tester_can,
            Addressing {
                tx_id: 0x7E0,
                rx_id: 0x7E8,
                functional_id: None,
            },
            Config::default(),
        );
        let t = Duration::from_secs(2);
        let vin = physical.request(&[0x22, 0xF1, 0x90], t).unwrap().unwrap();
        assert_eq!(
            &vin[3..],
            crate::demo::VIN,
            "a 20-byte response is segmented"
        );
        assert_eq!(
            physical.request(&[0xBA], t).unwrap(),
            Some(vec![0x7F, 0xBA, 0x11])
        );

        let can = physical.can;
        let mut functional = IsoTpSocket::new(
            can,
            Addressing {
                tx_id: 0x7DF,
                rx_id: 0x7E8,
                functional_id: None,
            },
            Config::default(),
        );
        assert_eq!(
            functional.request(&[0x3E, 0x00], t).unwrap(),
            Some(vec![0x7E, 0x00])
        );
        let quiet = Duration::from_millis(200);
        assert_eq!(
            functional.request(&[0xBA], quiet).unwrap(),
            None,
            "NRC 0x11 suppressed"
        );
        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn frame_codec() {
        let f = CanFrame::new(0x7E0 | EXTENDED_ID, &[1, 2, 3]).unwrap();
        assert_eq!(CanFrame::decode(&f.encode()), Some(f));
        assert_eq!(f.data(), [1, 2, 3]);
        assert!(CanFrame::new(1, &[0; 9]).is_none());
        assert!(CanFrame::decode(&[0; 12]).is_none());
        let mut bad = f.encode();
        bad[4] = 9;
        assert!(CanFrame::decode(&bad).is_none());
    }

    #[test]
    fn sockets_over_the_udp_bus() {
        let mut ecu_can = UdpCan::bind("127.0.0.1:0", vec![]).unwrap();
        let tester_can = UdpCan::bind("127.0.0.1:0", vec![ecu_can.local_addr().unwrap()]).unwrap();
        ecu_can.add_peer(tester_can.local_addr().unwrap());
        let ecu_addr = Addressing {
            tx_id: 0x7E8,
            rx_id: 0x7E0,
            functional_id: Some(0x7DF),
        };
        let tester_addr = Addressing {
            tx_id: 0x7E0,
            rx_id: 0x7E8,
            functional_id: None,
        };
        let config = Config {
            st_min: Duration::from_micros(200),
            ..cfg()
        };
        let mut ecu = IsoTpSocket::new(ecu_can, ecu_addr, config);
        let mut tester = IsoTpSocket::new(tester_can, tester_addr, config);

        let (done_tx, done_rx) = mpsc::channel();
        let echo = thread::spawn(move || {
            for _ in 0..2 {
                let req = ecu.recv(Duration::from_secs(5)).unwrap().unwrap();
                let mut resp = vec![req[0] + 0x40];
                resp.extend(std::iter::repeat_n(0xAB, 300));
                ecu.send(&resp).unwrap();
            }
            done_tx.send(()).unwrap();
        });
        let big_request: Vec<u8> = std::iter::once(0x2E).chain(0..100u8).collect();
        let resp = tester
            .request(&big_request, Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!((resp[0], resp.len()), (0x6E, 301));
        let resp = tester
            .request(&[0x3E, 0x00], Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(resp[0], 0x7E);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        echo.join().unwrap();
        assert_eq!(tester.recv(Duration::from_millis(20)).unwrap(), None);
    }
}

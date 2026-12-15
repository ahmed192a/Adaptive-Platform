use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;

use crate::dtc::{DtcMemory, status};

/// Negative response codes (ISO 14229-1 annex A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Nrc {
    /// 0x11
    ServiceNotSupported = 0x11,
    /// 0x12
    SubFunctionNotSupported = 0x12,
    /// 0x13
    IncorrectMessageLengthOrInvalidFormat = 0x13,
    /// 0x22
    ConditionsNotCorrect = 0x22,
    /// 0x24
    RequestSequenceError = 0x24,
    /// 0x31
    RequestOutOfRange = 0x31,
    /// 0x33
    SecurityAccessDenied = 0x33,
    /// 0x35
    InvalidKey = 0x35,
    /// 0x36
    ExceededNumberOfAttempts = 0x36,
    /// 0x37
    RequiredTimeDelayNotExpired = 0x37,
    /// 0x7E
    SubFunctionNotSupportedInActiveSession = 0x7E,
    /// 0x7F
    ServiceNotSupportedInActiveSession = 0x7F,
}

/// Diagnostic sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Session {
    /// 0x01: the session after start-up and after the S3 timeout.
    Default,
    /// 0x02: used for flashing.
    Programming,
    /// 0x03: extended diagnostics.
    Extended,
}

impl Session {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::Default),
            0x02 => Some(Self::Programming),
            0x03 => Some(Self::Extended),
            _ => None,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Default => 0x01,
            Self::Programming => 0x02,
            Self::Extended => 0x03,
        }
    }
}

/// A data identifier (DID) the tester can read and optionally write.
pub trait DataIdentifier: Send {
    /// Current value.
    fn read(&self) -> Vec<u8>;
    /// Replaces the value; the default refuses writes.
    fn write(&mut self, _data: &[u8]) -> Result<(), Nrc> {
        Err(Nrc::RequestOutOfRange)
    }
}

/// A DID backed by a byte vector, with a fixed length once written.
#[derive(Debug, Clone)]
pub struct StaticDid {
    data: Vec<u8>,
    writable: bool,
}

impl StaticDid {
    /// A read-only DID.
    #[must_use]
    pub fn read_only(data: Vec<u8>) -> Self {
        Self {
            data,
            writable: false,
        }
    }

    /// A DID the tester may overwrite with data of the same length.
    #[must_use]
    pub fn writable(data: Vec<u8>) -> Self {
        Self {
            data,
            writable: true,
        }
    }
}

impl DataIdentifier for StaticDid {
    fn read(&self) -> Vec<u8> {
        self.data.clone()
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Nrc> {
        if !self.writable {
            return Err(Nrc::RequestOutOfRange);
        }
        if data.len() != self.data.len() {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        }
        self.data.copy_from_slice(data);
        Ok(())
    }
}

struct DidEntry {
    handler: Box<dyn DataIdentifier>,
    /// Security level that must be unlocked to write (0: none).
    write_level: u8,
}

/// Seed and key handling for SecurityAccess.
pub trait SecurityProvider: Send {
    /// A fresh seed for `level`.
    fn seed(&mut self, level: u8) -> Vec<u8>;
    /// Whether `key` answers `seed` for `level`.
    fn verify(&self, level: u8, seed: &[u8], key: &[u8]) -> bool;
}

/// A routine reachable through RoutineControl.
pub trait RoutineHandler: Send {
    /// Starts the routine with `options` and returns status record bytes.
    fn start(&mut self, options: &[u8]) -> Result<Vec<u8>, Nrc>;
    /// Stops the routine.
    fn stop(&mut self) -> Result<Vec<u8>, Nrc> {
        Err(Nrc::SubFunctionNotSupported)
    }
    /// Returns the routine's results.
    fn results(&mut self) -> Result<Vec<u8>, Nrc> {
        Err(Nrc::SubFunctionNotSupported)
    }
}

const S3_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_KEY_ATTEMPTS: u8 = 3;
const LOCKOUT: Duration = Duration::from_secs(10);

const SID_SESSION: u8 = 0x10;
const SID_RESET: u8 = 0x11;
const SID_CLEAR_DTC: u8 = 0x14;
const SID_READ_DTC: u8 = 0x19;
const SID_READ_DID: u8 = 0x22;
const SID_SECURITY: u8 = 0x27;
const SID_COMM_CONTROL: u8 = 0x28;
const SID_DYNAMIC_DID: u8 = 0x2C;
const SID_WRITE_DID: u8 = 0x2E;
const SID_ROUTINE: u8 = 0x31;
const SID_TESTER_PRESENT: u8 = 0x3E;
const SID_DTC_SETTING: u8 = 0x85;
const SID_LINK_CONTROL: u8 = 0x87;

/// Identifiers available for `DynamicallyDefineDataIdentifier`.
pub const DYNAMIC_DID_RANGE: std::ops::RangeInclusive<u16> = 0xF200..=0xF3FF;
/// DTC format identifier reported by `ReadDTCInformation` 0x01 (ISO 14229-1 DTC format).
const DTC_FORMAT_ISO14229: u8 = 0x01;

/// Receive and transmit state of one message group under `CommunicationControl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    /// Reception enabled.
    pub rx: bool,
    /// Transmission enabled.
    pub tx: bool,
}

impl Channel {
    const ENABLED: Self = Self { rx: true, tx: true };
}

/// Communication state set through `CommunicationControl` (0x28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Communication {
    /// Normal (application) messages.
    pub normal: Channel,
    /// Network-management messages.
    pub network_management: Channel,
}

impl Default for Communication {
    fn default() -> Self {
        Self {
            normal: Channel::ENABLED,
            network_management: Channel::ENABLED,
        }
    }
}

/// Fixed baud rates of `LinkControl` 0x01 (ISO 14229-1 table B.3).
fn fixed_baudrate(id: u8) -> Option<u32> {
    Some(match id {
        0x01 => 9_600,
        0x02 => 19_200,
        0x03 => 38_400,
        0x04 => 57_600,
        0x05 => 115_200,
        0x10 => 125_000,
        0x11 => 250_000,
        0x12 => 500_000,
        0x13 => 1_000_000,
        _ => return None,
    })
}

/// One element of a dynamically defined DID: `size` bytes of `source` starting at `offset`.
#[derive(Debug, Clone, Copy)]
struct DidSlice {
    source: u16,
    offset: usize,
    size: usize,
}
const SUPPRESS_POSITIVE: u8 = 0x80;

#[derive(Debug)]
struct SecurityState {
    unlocked: Vec<u8>,
    pending_seed: Option<(u8, Vec<u8>)>,
    failed_attempts: u8,
    locked_until: Option<Duration>,
}

/// The UDS server.
pub struct DiagnosticServer {
    clock: Arc<dyn Clock>,
    session: Session,
    last_activity: Duration,
    dids: BTreeMap<u16, DidEntry>,
    routines: BTreeMap<u16, Box<dyn RoutineHandler>>,
    security_provider: Option<Box<dyn SecurityProvider>>,
    security: SecurityState,
    dtcs: DtcMemory,
    pending_reset: Option<u8>,
    communication: Communication,
    dynamic_dids: BTreeMap<u16, Vec<DidSlice>>,
    verified_baudrate: Option<u32>,
    pending_baudrate: Option<u32>,
}

type Outcome = Result<Option<Vec<u8>>, Nrc>;

impl DiagnosticServer {
    /// A server in the default session using `clock` for the S3 and lock-out timers.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
        Self {
            clock,
            session: Session::Default,
            last_activity: now,
            dids: BTreeMap::new(),
            routines: BTreeMap::new(),
            security_provider: None,
            security: SecurityState {
                unlocked: Vec::new(),
                pending_seed: None,
                failed_attempts: 0,
                locked_until: None,
            },
            dtcs: DtcMemory::new(),
            pending_reset: None,
            communication: Communication::default(),
            dynamic_dids: BTreeMap::new(),
            verified_baudrate: None,
            pending_baudrate: None,
        }
    }

    /// Registers a DID. `write_level` is the SecurityAccess level required to write it (0: none).
    pub fn add_did(&mut self, id: u16, handler: impl DataIdentifier + 'static, write_level: u8) {
        self.dids.insert(
            id,
            DidEntry {
                handler: Box::new(handler),
                write_level,
            },
        );
    }

    /// Registers a routine.
    pub fn add_routine(&mut self, id: u16, handler: impl RoutineHandler + 'static) {
        self.routines.insert(id, Box::new(handler));
    }

    /// Installs the SecurityAccess seed/key provider.
    pub fn set_security_provider(&mut self, provider: impl SecurityProvider + 'static) {
        self.security_provider = Some(Box::new(provider));
    }

    /// The fault memory.
    pub fn dtcs(&mut self) -> &mut DtcMemory {
        &mut self.dtcs
    }

    /// Replaces the fault memory, for example with one backed by a [`crate::DtcStore`].
    pub fn set_dtc_memory(&mut self, dtcs: DtcMemory) {
        self.dtcs = dtcs;
    }

    /// The state set through `CommunicationControl`; the application honours it.
    #[must_use]
    pub fn communication(&self) -> Communication {
        self.communication
    }

    /// Returns and clears the baud rate requested by `LinkControl` transition, if any.
    pub fn take_link_transition(&mut self) -> Option<u32> {
        self.pending_baudrate.take()
    }

    /// The current session (after applying the S3 timeout).
    pub fn session(&mut self) -> Session {
        self.apply_s3();
        self.session
    }

    /// Returns and clears the reset type requested through ECUReset, if any.
    pub fn take_reset(&mut self) -> Option<u8> {
        self.pending_reset.take()
    }

    fn apply_s3(&mut self) {
        if self.session != Session::Default
            && self.clock.now().saturating_sub(self.last_activity) >= S3_TIMEOUT
        {
            self.session = Session::Default;
            self.leave_non_default();
        }
    }

    /// What returning to the default session resets (ISO 14229-1 9.2.1).
    fn leave_non_default(&mut self) {
        self.security.unlocked.clear();
        self.security.pending_seed = None;
        self.communication = Communication::default();
        self.dtcs.set_recording(true);
        self.verified_baudrate = None;
    }

    /// Handles one request and returns the response, if one is due.
    pub fn handle(&mut self, request: &[u8]) -> Option<Vec<u8>> {
        self.apply_s3();
        let [sid, args @ ..] = request else {
            return None;
        };
        let sid = *sid;
        let outcome = self.dispatch(sid, args);
        self.last_activity = self.clock.now();
        match outcome {
            Ok(positive) => positive,
            Err(nrc) => Some(vec![0x7F, sid, nrc as u8]),
        }
    }

    fn dispatch(&mut self, sid: u8, args: &[u8]) -> Outcome {
        match sid {
            SID_SESSION => self.session_control(args),
            SID_RESET => self.ecu_reset(args),
            SID_CLEAR_DTC => self.clear_dtc(args),
            SID_READ_DTC => self.read_dtc(args),
            SID_READ_DID => self.read_did(args),
            SID_SECURITY => self.security_access(args),
            SID_COMM_CONTROL => self.communication_control(args),
            SID_DYNAMIC_DID => self.dynamic_did(args),
            SID_WRITE_DID => self.write_did(args),
            SID_ROUTINE => self.routine_control(args),
            SID_TESTER_PRESENT => Self::tester_present(args),
            SID_DTC_SETTING => self.dtc_setting(args),
            SID_LINK_CONTROL => self.link_control(args),
            _ => Err(Nrc::ServiceNotSupported),
        }
    }

    fn require_non_default(&self) -> Result<(), Nrc> {
        if self.session == Session::Default {
            Err(Nrc::ServiceNotSupportedInActiveSession)
        } else {
            Ok(())
        }
    }

    /// Splits the sub-function byte into (value, suppress-positive-response flag).
    fn sub_function(byte: u8) -> (u8, bool) {
        (byte & !SUPPRESS_POSITIVE, byte & SUPPRESS_POSITIVE != 0)
    }

    fn session_control(&mut self, args: &[u8]) -> Outcome {
        let [sub] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        let session = Session::from_u8(sub).ok_or(Nrc::SubFunctionNotSupported)?;
        if session != self.session {
            self.security.unlocked.clear();
            self.security.pending_seed = None;
            if session == Session::Default {
                self.leave_non_default();
            }
        }
        self.session = session;
        // P2 = 50 ms, P2* = 5000 ms in units of 1 ms and 10 ms.
        Ok((!suppress).then(|| vec![0x50, session.to_u8(), 0x00, 0x32, 0x01, 0xF4]))
    }

    fn ecu_reset(&mut self, args: &[u8]) -> Outcome {
        let [sub] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (kind, suppress) = Self::sub_function(*sub);
        if !(0x01..=0x03).contains(&kind) {
            return Err(Nrc::SubFunctionNotSupported);
        }
        self.pending_reset = Some(kind);
        Ok((!suppress).then(|| vec![0x51, kind]))
    }

    fn tester_present(args: &[u8]) -> Outcome {
        let [sub] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        if sub != 0 {
            return Err(Nrc::SubFunctionNotSupported);
        }
        Ok((!suppress).then(|| vec![0x7E, 0x00]))
    }

    fn read_did(&mut self, args: &[u8]) -> Outcome {
        if args.is_empty() || args.len() % 2 != 0 {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        }
        let mut out = vec![0x62];
        for pair in args.chunks_exact(2) {
            let &[hi, lo] = pair else { continue };
            let id = u16::from_be_bytes([hi, lo]);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&self.did_value(id)?);
        }
        Ok(Some(out))
    }

    /// The value of a static or dynamically defined DID.
    fn did_value(&self, id: u16) -> Result<Vec<u8>, Nrc> {
        if let Some(slices) = self.dynamic_dids.get(&id) {
            let mut value = Vec::new();
            for s in slices {
                let source = self.dids.get(&s.source).ok_or(Nrc::RequestOutOfRange)?;
                let data = source.handler.read();
                let part = data
                    .get(s.offset..s.offset + s.size)
                    .ok_or(Nrc::ConditionsNotCorrect)?;
                value.extend_from_slice(part);
            }
            return Ok(value);
        }
        Ok(self
            .dids
            .get(&id)
            .ok_or(Nrc::RequestOutOfRange)?
            .handler
            .read())
    }

    fn dynamic_did(&mut self, args: &[u8]) -> Outcome {
        let [sub, rest @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        let mut out = vec![0x6C, sub];
        match (sub, rest) {
            (0x01, [hi, lo, sources @ ..]) => {
                if sources.is_empty() || sources.len() % 4 != 0 {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                }
                let id = u16::from_be_bytes([*hi, *lo]);
                if !DYNAMIC_DID_RANGE.contains(&id) {
                    return Err(Nrc::RequestOutOfRange);
                }
                let mut slices = Vec::new();
                for chunk in sources.chunks_exact(4) {
                    let &[src_hi, src_lo, position, size] = chunk else {
                        continue;
                    };
                    let source = u16::from_be_bytes([src_hi, src_lo]);
                    let len = self
                        .dids
                        .get(&source)
                        .ok_or(Nrc::RequestOutOfRange)?
                        .handler
                        .read()
                        .len();
                    let (offset, size) = (usize::from(position), usize::from(size));
                    if offset == 0 || size == 0 || offset - 1 + size > len {
                        return Err(Nrc::RequestOutOfRange);
                    }
                    slices.push(DidSlice {
                        source,
                        offset: offset - 1,
                        size,
                    });
                }
                self.dynamic_dids.entry(id).or_default().extend(slices);
                out.extend_from_slice(&[*hi, *lo]);
            }
            (0x03, []) => self.dynamic_dids.clear(),
            (0x03, [hi, lo]) => {
                let id = u16::from_be_bytes([*hi, *lo]);
                if !DYNAMIC_DID_RANGE.contains(&id) {
                    return Err(Nrc::RequestOutOfRange);
                }
                self.dynamic_dids.remove(&id);
                out.extend_from_slice(&[*hi, *lo]);
            }
            (0x01 | 0x03, _) => return Err(Nrc::IncorrectMessageLengthOrInvalidFormat),
            _ => return Err(Nrc::SubFunctionNotSupported),
        }
        Ok((!suppress).then_some(out))
    }

    fn communication_control(&mut self, args: &[u8]) -> Outcome {
        self.require_non_default()?;
        let [sub, kind] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        let channel = match sub {
            0x00 => Channel { rx: true, tx: true },
            0x01 => Channel {
                rx: true,
                tx: false,
            },
            0x02 => Channel {
                rx: false,
                tx: true,
            },
            0x03 => Channel {
                rx: false,
                tx: false,
            },
            _ => return Err(Nrc::SubFunctionNotSupported),
        };
        match kind & 0x03 {
            0x01 => self.communication.normal = channel,
            0x02 => self.communication.network_management = channel,
            0x03 => {
                self.communication.normal = channel;
                self.communication.network_management = channel;
            }
            _ => return Err(Nrc::RequestOutOfRange),
        }
        Ok((!suppress).then(|| vec![0x68, sub]))
    }

    fn dtc_setting(&mut self, args: &[u8]) -> Outcome {
        self.require_non_default()?;
        let [sub, _record @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        match sub {
            0x01 => self.dtcs.set_recording(true),
            0x02 => self.dtcs.set_recording(false),
            _ => return Err(Nrc::SubFunctionNotSupported),
        }
        Ok((!suppress).then(|| vec![0xC5, sub]))
    }

    fn link_control(&mut self, args: &[u8]) -> Outcome {
        self.require_non_default()?;
        let [sub, rest @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        match (sub, rest) {
            (0x01, [id]) => {
                self.verified_baudrate = Some(fixed_baudrate(*id).ok_or(Nrc::RequestOutOfRange)?);
            }
            (0x02, [a, b, c]) => {
                let rate = u32::from_be_bytes([0, *a, *b, *c]);
                if rate == 0 {
                    return Err(Nrc::RequestOutOfRange);
                }
                self.verified_baudrate = Some(rate);
            }
            (0x03, []) => {
                self.pending_baudrate = Some(
                    self.verified_baudrate
                        .take()
                        .ok_or(Nrc::RequestSequenceError)?,
                );
            }
            (0x01..=0x03, _) => return Err(Nrc::IncorrectMessageLengthOrInvalidFormat),
            _ => return Err(Nrc::SubFunctionNotSupported),
        }
        Ok((!suppress).then(|| vec![0xC7, sub]))
    }

    fn write_did(&mut self, args: &[u8]) -> Outcome {
        self.require_non_default()?;
        let [hi, lo, data @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        if data.is_empty() {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        }
        let id = u16::from_be_bytes([*hi, *lo]);
        let entry = self.dids.get_mut(&id).ok_or(Nrc::RequestOutOfRange)?;
        if entry.write_level != 0 && !self.security.unlocked.contains(&entry.write_level) {
            return Err(Nrc::SecurityAccessDenied);
        }
        entry.handler.write(data)?;
        Ok(Some(vec![0x6E, *hi, *lo]))
    }

    fn security_access(&mut self, args: &[u8]) -> Outcome {
        self.require_non_default()?;
        let [sub, key @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        if *sub == 0 || *sub > 0x7F {
            return Err(Nrc::SubFunctionNotSupported);
        }
        let now = self.clock.now();
        if let Some(until) = self.security.locked_until {
            if now < until {
                return Err(Nrc::RequiredTimeDelayNotExpired);
            }
            self.security.locked_until = None;
            self.security.failed_attempts = 0;
        }
        let provider = self
            .security_provider
            .as_mut()
            .ok_or(Nrc::ServiceNotSupported)?;

        if sub % 2 == 1 {
            // requestSeed for level (sub + 1) / 2
            if !key.is_empty() {
                return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
            }
            let level = sub / 2 + 1;
            let seed = if self.security.unlocked.contains(&level) {
                vec![0; 4] // already unlocked: all-zero seed
            } else {
                let seed = provider.seed(level);
                self.security.pending_seed = Some((level, seed.clone()));
                seed
            };
            let mut out = vec![0x67, *sub];
            out.extend_from_slice(&seed);
            Ok(Some(out))
        } else {
            // sendKey for level sub / 2
            if key.is_empty() {
                return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
            }
            let level = sub / 2;
            let (seed_level, seed) = self
                .security
                .pending_seed
                .take()
                .ok_or(Nrc::RequestSequenceError)?;
            if seed_level != level {
                return Err(Nrc::RequestSequenceError);
            }
            if provider.verify(level, &seed, key) {
                self.security.failed_attempts = 0;
                if !self.security.unlocked.contains(&level) {
                    self.security.unlocked.push(level);
                }
                Ok(Some(vec![0x67, *sub]))
            } else {
                self.security.failed_attempts += 1;
                if self.security.failed_attempts >= MAX_KEY_ATTEMPTS {
                    self.security.locked_until = Some(now + LOCKOUT);
                    Err(Nrc::ExceededNumberOfAttempts)
                } else {
                    Err(Nrc::InvalidKey)
                }
            }
        }
    }

    fn routine_control(&mut self, args: &[u8]) -> Outcome {
        self.require_non_default()?;
        let [sub, hi, lo, options @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        let id = u16::from_be_bytes([*hi, *lo]);
        let routine = self.routines.get_mut(&id).ok_or(Nrc::RequestOutOfRange)?;
        let record = match sub {
            0x01 => routine.start(options)?,
            0x02 => routine.stop()?,
            0x03 => routine.results()?,
            _ => return Err(Nrc::SubFunctionNotSupported),
        };
        Ok((!suppress).then(|| {
            let mut out = vec![0x71, sub, *hi, *lo];
            out.extend_from_slice(&record);
            out
        }))
    }

    fn clear_dtc(&mut self, args: &[u8]) -> Outcome {
        let [a, b, c] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let group = u32::from_be_bytes([0, *a, *b, *c]);
        if self.dtcs.clear(group) {
            Ok(Some(vec![0x54]))
        } else {
            Err(Nrc::RequestOutOfRange)
        }
    }

    fn read_dtc(&mut self, args: &[u8]) -> Outcome {
        let [sub, rest @ ..] = args else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let (sub, suppress) = Self::sub_function(*sub);
        let mut out = vec![0x59, sub];
        match (sub, rest) {
            // reportNumberOfDTCByStatusMask
            (0x01, [mask]) => {
                let count = u16::try_from(self.dtcs.matching(*mask).count()).unwrap_or(u16::MAX);
                out.extend_from_slice(&[status::AVAILABILITY_MASK, DTC_FORMAT_ISO14229]);
                out.extend_from_slice(&count.to_be_bytes());
            }
            // reportDTCByStatusMask
            (0x02, [mask]) => {
                out.push(status::AVAILABILITY_MASK);
                for d in self.dtcs.matching(*mask) {
                    let [_, a, b, c] = d.code.to_be_bytes();
                    out.extend_from_slice(&[a, b, c, d.status]);
                }
            }
            // reportDTCExtDataRecordByDTCNumber: record 0x01 is the occurrence counter
            (0x06, [a, b, c, record]) => {
                let d = self
                    .dtcs
                    .get(u32::from_be_bytes([0, *a, *b, *c]))
                    .ok_or(Nrc::RequestOutOfRange)?;
                if !matches!(record, 0x01 | 0xFF) {
                    return Err(Nrc::RequestOutOfRange);
                }
                out.extend_from_slice(&[*a, *b, *c, d.status, 0x01, d.occurrences]);
            }
            // reportSupportedDTC
            (0x0A, []) => {
                out.push(status::AVAILABILITY_MASK);
                for d in self.dtcs.all() {
                    let [_, a, b, c] = d.code.to_be_bytes();
                    out.extend_from_slice(&[a, b, c, d.status]);
                }
            }
            (0x01 | 0x02 | 0x06 | 0x0A, _) => {
                return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
            }
            _ => return Err(Nrc::SubFunctionNotSupported),
        }
        Ok((!suppress).then_some(out))
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;

    /// Key = seed with every byte XOR 0xA5.
    struct XorSecurity;
    impl SecurityProvider for XorSecurity {
        fn seed(&mut self, _level: u8) -> Vec<u8> {
            vec![1, 2, 3, 4]
        }
        fn verify(&self, _level: u8, seed: &[u8], key: &[u8]) -> bool {
            seed.iter().map(|b| b ^ 0xA5).eq(key.iter().copied())
        }
    }

    struct Counter(u32);
    impl RoutineHandler for Counter {
        fn start(&mut self, options: &[u8]) -> Result<Vec<u8>, Nrc> {
            self.0 += u32::from(options.first().copied().unwrap_or(1));
            Ok(vec![0xAA])
        }
        fn results(&mut self) -> Result<Vec<u8>, Nrc> {
            Ok(self.0.to_be_bytes().to_vec())
        }
    }

    fn server() -> (DiagnosticServer, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let mut s = DiagnosticServer::new(clock.clone());
        s.add_did(0xF190, StaticDid::read_only(b"VIN12345".to_vec()), 0);
        s.add_did(0x0100, StaticDid::writable(vec![0, 0]), 0);
        s.add_did(0x0200, StaticDid::writable(vec![0]), 1);
        s.add_routine(0x0301, Counter(0));
        s.set_security_provider(XorSecurity);
        (s, clock)
    }

    #[allow(clippy::unnecessary_wraps)] // reads as `assert_eq!(handle(..), nrc(..))`
    fn nrc(sid: u8, code: Nrc) -> Option<Vec<u8>> {
        Some(vec![0x7F, sid, code as u8])
    }

    #[test]
    fn session_control_and_s3_timeout() {
        let (mut s, clock) = server();
        assert_eq!(
            s.handle(&[0x10, 0x03]),
            Some(vec![0x50, 0x03, 0x00, 0x32, 0x01, 0xF4])
        );
        assert_eq!(s.session(), Session::Extended);
        clock.advance(Duration::from_secs(4));
        assert_eq!(s.session(), Session::Extended);
        assert_eq!(s.handle(&[0x3E, 0x00]), Some(vec![0x7E, 0x00])); // keeps the session alive
        clock.advance(Duration::from_secs(4));
        assert_eq!(s.session(), Session::Extended);
        clock.advance(Duration::from_secs(2));
        assert_eq!(s.session(), Session::Default);
    }

    #[test]
    fn invalid_session_and_length() {
        let (mut s, _) = server();
        assert_eq!(
            s.handle(&[0x10, 0x09]),
            nrc(0x10, Nrc::SubFunctionNotSupported)
        );
        assert_eq!(
            s.handle(&[0x10]),
            nrc(0x10, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(s.handle(&[0x99]), nrc(0x99, Nrc::ServiceNotSupported));
        assert_eq!(s.handle(&[]), None);
    }

    #[test]
    fn suppress_positive_response() {
        let (mut s, _) = server();
        assert_eq!(s.handle(&[0x3E, 0x80]), None);
        assert_eq!(s.handle(&[0x10, 0x83]), None);
        assert_eq!(s.session(), Session::Extended);
        // Negative responses are never suppressed.
        assert_eq!(
            s.handle(&[0x3E, 0x81]),
            nrc(0x3E, Nrc::SubFunctionNotSupported)
        );
    }

    #[test]
    fn read_one_and_several_dids() {
        let (mut s, _) = server();
        let mut expected = vec![0x62, 0xF1, 0x90];
        expected.extend_from_slice(b"VIN12345");
        assert_eq!(s.handle(&[0x22, 0xF1, 0x90]), Some(expected));
        assert_eq!(
            s.handle(&[0x22, 0x01, 0x00, 0x02, 0x00]),
            Some(vec![0x62, 0x01, 0x00, 0, 0, 0x02, 0x00, 0])
        );
        assert_eq!(
            s.handle(&[0x22, 0xFF, 0xFF]),
            nrc(0x22, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x22, 0xF1]),
            nrc(0x22, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
    }

    #[test]
    fn write_did_needs_a_non_default_session() {
        let (mut s, _) = server();
        assert_eq!(
            s.handle(&[0x2E, 0x01, 0x00, 1, 2]),
            nrc(0x2E, Nrc::ServiceNotSupportedInActiveSession)
        );
        s.handle(&[0x10, 0x03]);
        assert_eq!(
            s.handle(&[0x2E, 0x01, 0x00, 1, 2]),
            Some(vec![0x6E, 0x01, 0x00])
        );
        assert_eq!(
            s.handle(&[0x22, 0x01, 0x00]),
            Some(vec![0x62, 0x01, 0x00, 1, 2])
        );
        // Wrong length and read-only DID.
        assert_eq!(
            s.handle(&[0x2E, 0x01, 0x00, 1]),
            nrc(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(
            s.handle(&[0x2E, 0xF1, 0x90, 1]),
            nrc(0x2E, Nrc::RequestOutOfRange)
        );
    }

    #[test]
    fn security_access_unlocks_protected_writes() {
        let (mut s, _) = server();
        s.handle(&[0x10, 0x03]);
        assert_eq!(
            s.handle(&[0x2E, 0x02, 0x00, 7]),
            nrc(0x2E, Nrc::SecurityAccessDenied)
        );
        assert_eq!(s.handle(&[0x27, 0x01]), Some(vec![0x67, 0x01, 1, 2, 3, 4]));
        assert_eq!(
            s.handle(&[0x27, 0x02, 1 ^ 0xA5, 2 ^ 0xA5, 3 ^ 0xA5, 4 ^ 0xA5]),
            Some(vec![0x67, 0x02])
        );
        assert_eq!(
            s.handle(&[0x2E, 0x02, 0x00, 7]),
            Some(vec![0x6E, 0x02, 0x00])
        );
        // Already unlocked: zero seed.
        assert_eq!(s.handle(&[0x27, 0x01]), Some(vec![0x67, 0x01, 0, 0, 0, 0]));
        // Leaving the session drops the unlock.
        s.handle(&[0x10, 0x01]);
        s.handle(&[0x10, 0x03]);
        assert_eq!(
            s.handle(&[0x2E, 0x02, 0x00, 7]),
            nrc(0x2E, Nrc::SecurityAccessDenied)
        );
    }

    #[test]
    fn security_access_errors_and_lockout() {
        let (mut s, clock) = server();
        s.handle(&[0x10, 0x03]);
        // Key without a seed.
        assert_eq!(
            s.handle(&[0x27, 0x02, 0]),
            nrc(0x27, Nrc::RequestSequenceError)
        );
        for expected in [
            Nrc::InvalidKey,
            Nrc::InvalidKey,
            Nrc::ExceededNumberOfAttempts,
        ] {
            s.handle(&[0x27, 0x01]);
            assert_eq!(s.handle(&[0x27, 0x02, 9, 9, 9, 9]), nrc(0x27, expected));
        }
        assert_eq!(
            s.handle(&[0x27, 0x01]),
            nrc(0x27, Nrc::RequiredTimeDelayNotExpired)
        );
        // Keep the session alive with TesterPresent while the 10 s lock-out runs down.
        for _ in 0..2 {
            clock.advance(Duration::from_secs(4));
            s.handle(&[0x3E, 0x00]);
        }
        clock.advance(Duration::from_secs(4));
        // Lock-out over and attempt counter reset: a new seed is issued.
        assert_eq!(s.handle(&[0x27, 0x01]), Some(vec![0x67, 0x01, 1, 2, 3, 4]));
        assert_eq!(
            s.handle(&[0x27, 0x02, 9, 9, 9, 9]),
            nrc(0x27, Nrc::InvalidKey)
        );
    }

    #[test]
    fn routine_control() {
        let (mut s, _) = server();
        s.handle(&[0x10, 0x03]);
        assert_eq!(
            s.handle(&[0x31, 0x01, 0x03, 0x01, 5]),
            Some(vec![0x71, 0x01, 0x03, 0x01, 0xAA])
        );
        assert_eq!(
            s.handle(&[0x31, 0x03, 0x03, 0x01]),
            Some(vec![0x71, 0x03, 0x03, 0x01, 0, 0, 0, 5])
        );
        assert_eq!(
            s.handle(&[0x31, 0x02, 0x03, 0x01]),
            nrc(0x31, Nrc::SubFunctionNotSupported)
        );
        assert_eq!(
            s.handle(&[0x31, 0x01, 0x99, 0x99]),
            nrc(0x31, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x31, 0x01]),
            nrc(0x31, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
    }

    #[test]
    fn dtc_reporting_and_clearing() {
        let (mut s, _) = server();
        s.dtcs()
            .report(0x0001_0203, status::CONFIRMED | status::TEST_FAILED);
        s.dtcs().report(0x0004_0506, status::PENDING);
        assert_eq!(
            s.handle(&[0x19, 0x02, status::CONFIRMED]),
            Some(vec![0x59, 0x02, 0x0F, 0x01, 0x02, 0x03, 0x09])
        );
        assert_eq!(
            s.handle(&[0x19, 0x01, 0xFF]),
            Some(vec![0x59, 0x01, 0x0F, 0x01, 0x00, 0x02])
        );
        assert_eq!(
            s.handle(&[0x19, 0x0A]),
            Some(vec![0x59, 0x0A, 0x0F, 1, 2, 3, 0x09, 4, 5, 6, 0x04])
        );
        assert_eq!(
            s.handle(&[0x19, 0x06, 1, 2, 3, 0xFF]),
            Some(vec![0x59, 0x06, 1, 2, 3, 0x09, 0x01, 0x01])
        );
        assert_eq!(
            s.handle(&[0x19, 0x06, 9, 9, 9, 0x01]),
            nrc(0x19, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x19, 0x06, 1, 2, 3, 0x02]),
            nrc(0x19, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x19, 0x0A, 0x00]),
            nrc(0x19, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(
            s.handle(&[0x19, 0x42]),
            nrc(0x19, Nrc::SubFunctionNotSupported)
        );
        assert_eq!(s.handle(&[0x14, 0x01, 0x02, 0x03]), Some(vec![0x54]));
        assert_eq!(
            s.handle(&[0x14, 0x01, 0x02, 0x03]),
            nrc(0x14, Nrc::RequestOutOfRange)
        );
        assert_eq!(s.handle(&[0x14, 0xFF, 0xFF, 0xFF]), Some(vec![0x54]));
        assert!(s.dtcs().is_empty());
    }

    #[test]
    fn communication_control() {
        let (mut s, _) = server();
        assert_eq!(
            s.handle(&[0x28, 0x03, 0x01]),
            nrc(0x28, Nrc::ServiceNotSupportedInActiveSession)
        );
        s.handle(&[0x10, 0x03]);
        assert_eq!(s.handle(&[0x28, 0x01, 0x01]), Some(vec![0x68, 0x01]));
        assert_eq!(
            s.communication().normal,
            Channel {
                rx: true,
                tx: false
            }
        );
        assert!(s.communication().network_management.tx);
        assert_eq!(
            s.handle(&[0x28, 0x83, 0x03]),
            None,
            "suppressed positive response"
        );
        assert_eq!(
            s.communication().network_management,
            Channel {
                rx: false,
                tx: false
            }
        );
        assert_eq!(
            s.handle(&[0x28, 0x01, 0x00]),
            nrc(0x28, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x28, 0x05, 0x01]),
            nrc(0x28, Nrc::SubFunctionNotSupported)
        );
        assert_eq!(
            s.handle(&[0x28, 0x01]),
            nrc(0x28, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
        s.handle(&[0x10, 0x01]);
        assert_eq!(
            s.communication(),
            Communication::default(),
            "default session re-enables"
        );
    }

    #[test]
    fn control_dtc_setting() {
        let (mut s, clock) = server();
        assert_eq!(
            s.handle(&[0x85, 0x02]),
            nrc(0x85, Nrc::ServiceNotSupportedInActiveSession)
        );
        s.handle(&[0x10, 0x03]);
        assert_eq!(s.handle(&[0x85, 0x02]), Some(vec![0xC5, 0x02]));
        s.dtcs().record_result(0x99, true);
        assert!(s.dtcs().is_empty(), "recording is off");
        assert_eq!(
            s.handle(&[0x85, 0x03]),
            nrc(0x85, Nrc::SubFunctionNotSupported)
        );
        clock.advance(Duration::from_secs(6)); // S3 timeout back to default
        assert_eq!(s.session(), Session::Default);
        s.dtcs().record_result(0x99, true);
        assert_eq!(
            s.dtcs().len(),
            1,
            "recording resumes in the default session"
        );
    }

    #[test]
    fn link_control() {
        let (mut s, _) = server();
        s.handle(&[0x10, 0x03]);
        assert_eq!(
            s.handle(&[0x87, 0x03]),
            nrc(0x87, Nrc::RequestSequenceError)
        );
        assert_eq!(
            s.handle(&[0x87, 0x01, 0x7F]),
            nrc(0x87, Nrc::RequestOutOfRange)
        );
        assert_eq!(s.handle(&[0x87, 0x01, 0x12]), Some(vec![0xC7, 0x01]));
        assert_eq!(s.handle(&[0x87, 0x03]), Some(vec![0xC7, 0x03]));
        assert_eq!(s.take_link_transition(), Some(500_000));
        assert_eq!(
            s.handle(&[0x87, 0x02, 0x07, 0xA1, 0x20]),
            Some(vec![0xC7, 0x02])
        );
        assert_eq!(s.handle(&[0x87, 0x83]), None);
        assert_eq!(s.take_link_transition(), Some(500_000));
        assert_eq!(
            s.handle(&[0x87, 0x02, 0x00]),
            nrc(0x87, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(
            s.handle(&[0x87, 0x09]),
            nrc(0x87, Nrc::SubFunctionNotSupported)
        );
    }

    #[test]
    fn dynamically_defined_dids() {
        let (mut s, _) = server();
        // F300 = bytes 1..=3 of the VIN followed by both bytes of 0x0100.
        assert_eq!(
            s.handle(&[0x2C, 0x01, 0xF3, 0x00, 0xF1, 0x90, 1, 3, 0x01, 0x00, 1, 2]),
            Some(vec![0x6C, 0x01, 0xF3, 0x00])
        );
        assert_eq!(
            s.handle(&[0x22, 0xF3, 0x00]),
            Some(vec![0x62, 0xF3, 0x00, b'V', b'I', b'N', 0, 0])
        );
        // A second definition appends; the value tracks the source.
        s.handle(&[0x2C, 0x01, 0xF3, 0x00, 0xF1, 0x90, 8, 1]);
        s.handle(&[0x10, 0x03]);
        s.handle(&[0x2E, 0x01, 0x00, 0xAB, 0xCD]);
        assert_eq!(
            s.handle(&[0x22, 0xF3, 0x00, 0xF1, 0x90]).unwrap()[..10],
            [0x62, 0xF3, 0x00, b'V', b'I', b'N', 0xAB, 0xCD, b'5', 0xF1]
        );
        // Errors.
        assert_eq!(
            s.handle(&[0x2C, 0x01, 0x01, 0x00, 0xF1, 0x90, 1, 1]),
            nrc(0x2C, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x2C, 0x01, 0xF3, 0x01, 0xFF, 0xFF, 1, 1]),
            nrc(0x2C, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x2C, 0x01, 0xF3, 0x01, 0xF1, 0x90, 0, 1]),
            nrc(0x2C, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x2C, 0x01, 0xF3, 0x01, 0xF1, 0x90, 8, 2]),
            nrc(0x2C, Nrc::RequestOutOfRange)
        );
        assert_eq!(
            s.handle(&[0x2C, 0x01, 0xF3, 0x01, 0xF1, 0x90, 1]),
            nrc(0x2C, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(
            s.handle(&[0x2C, 0x02]),
            nrc(0x2C, Nrc::SubFunctionNotSupported)
        );
        // Clearing.
        assert_eq!(
            s.handle(&[0x2C, 0x03, 0xF3, 0x00]),
            Some(vec![0x6C, 0x03, 0xF3, 0x00])
        );
        assert_eq!(
            s.handle(&[0x22, 0xF3, 0x00]),
            nrc(0x22, Nrc::RequestOutOfRange)
        );
        s.handle(&[0x2C, 0x01, 0xF2, 0x00, 0xF1, 0x90, 1, 1]);
        assert_eq!(s.handle(&[0x2C, 0x03]), Some(vec![0x6C, 0x03]));
        assert_eq!(
            s.handle(&[0x22, 0xF2, 0x00]),
            nrc(0x22, Nrc::RequestOutOfRange)
        );
    }

    #[test]
    fn ecu_reset_records_the_request() {
        let (mut s, _) = server();
        assert_eq!(s.handle(&[0x11, 0x01]), Some(vec![0x51, 0x01]));
        assert_eq!(s.take_reset(), Some(1));
        assert_eq!(s.take_reset(), None);
        assert_eq!(
            s.handle(&[0x11, 0x7F]),
            nrc(0x11, Nrc::SubFunctionNotSupported)
        );
    }

    #[test]
    fn arbitrary_requests_never_panic() {
        let (mut s, _) = server();
        s.handle(&[0x10, 0x03]);
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let len = (next() % 8) as usize;
            let mut req: Vec<u8> = (0..len).map(|_| next().to_le_bytes()[0]).collect();
            if let Some(first) = req.first_mut() {
                // Bias towards supported services so handlers are exercised.
                const SIDS: [u8; 13] = [
                    0x10, 0x11, 0x14, 0x19, 0x22, 0x27, 0x28, 0x2C, 0x2E, 0x31, 0x3E, 0x85, 0x87,
                ];
                *first = SIDS[usize::from(*first) % SIDS.len()];
            }
            let _ = s.handle(&req);
        }
    }
}

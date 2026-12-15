//! Network management (NM).
//!
//! A [`NetworkManager`] keeps one ECU's view of a shared bus: it decides when the bus may go to
//! sleep and keeps other nodes awake by sending [`NmPdu`]s. It has no bus driver; callers feed it
//! received PDUs and send what it returns from [`NetworkManager::poll`], so it runs identically
//! against a UDP socket, SocketCAN or a simulation.
//!
//! [`udp::UdpBus`] is a UDP bus driver for running nodes as separate processes.
//!
//! **Partial networking**: with a PN filter ([`Config::pn_filter`]) a node carries the partial
//! network clusters (PNCs) it requests as a bit vector in the PDU user data, ignores PDUs that
//! only concern PNCs it has no part in (they neither wake it nor keep it awake), and reports the
//! PNCs active on the bus ([`NetworkManager::active_pncs`]).
//!
//! **Coordination**: a [`Coordinator`] (a gateway on several buses) keeps all its buses awake
//! while any of them is needed and releases them together, so they go to sleep at the same time.
//!
//! State chart:
//!
//! ```text
//!            request / PDU rx                 repeat time over,
//! BusSleep ───────────────────► RepeatMessage ── no request ───► ReadySleep
//!    ▲                              │ repeat time over,            │  │ request
//!    │ wait-bus-sleep over          │ requested                    │  ▼
//! PrepareBusSleep ◄── nm timeout ───┴──────► NormalOperation ◄─────┘ (release → ReadySleep)
//!    └─ request / PDU rx ─► RepeatMessage
//! ```

pub mod udp;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;

/// Length of an NM PDU.
pub const PDU_LEN: usize = 8;
const FLAG_REPEAT_MESSAGE_REQUEST: u8 = 0x01;
const FLAG_PARTIAL_NETWORK_INFO: u8 = 0x40;

/// The NM state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The bus is asleep.
    BusSleep,
    /// Waiting for the bus to quiesce before sleeping.
    PrepareBusSleep,
    /// No node needs the bus; waiting for the NM timeout.
    ReadySleep,
    /// This node (or another) needs the network.
    NormalOperation,
    /// Announcing presence after a wake-up.
    RepeatMessage,
}

/// Timing configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// This node's identifier, sent in PDUs.
    pub node_id: u8,
    /// Time between NM PDUs while transmitting.
    pub message_cycle: Duration,
    /// Minimum time spent in [`State::RepeatMessage`].
    pub repeat_message_time: Duration,
    /// Time without received PDUs after which [`State::ReadySleep`] may continue to sleep.
    pub nm_timeout: Duration,
    /// Time spent in [`State::PrepareBusSleep`].
    pub wait_bus_sleep_time: Duration,
    /// Partial networking: the PNCs (bit `n` of byte `n / 8` is PNC `n`) relevant to this node;
    /// `None` disables partial networking.
    pub pn_filter: Option<[u8; 6]>,
    /// How long a PNC stays active after the last PDU requesting it.
    pub pn_reset_time: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            node_id: 0,
            message_cycle: Duration::from_millis(100),
            repeat_message_time: Duration::from_millis(1500),
            nm_timeout: Duration::from_secs(2),
            wait_bus_sleep_time: Duration::from_millis(1500),
            pn_filter: None,
            pn_reset_time: Duration::from_millis(2500),
        }
    }
}

/// Why bytes are not an NM PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PduLengthError {
    /// The length that was received.
    pub got: usize,
}

impl fmt::Display for PduLengthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NM PDU must be {PDU_LEN} bytes, got {}", self.got)
    }
}

impl std::error::Error for PduLengthError {}

/// An NM PDU: source node, control bits and user data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NmPdu {
    /// Sender's node id.
    pub source: u8,
    /// The sender asks all nodes to enter repeat-message state.
    pub repeat_message_request: bool,
    /// The user data carries partial network information.
    pub partial_network_info: bool,
    /// User data (partial network bits or application data).
    pub user_data: [u8; 6],
}

impl NmPdu {
    /// Encodes to the 8-byte wire format.
    #[must_use]
    pub fn encode(&self) -> [u8; PDU_LEN] {
        let mut control = 0;
        if self.repeat_message_request {
            control |= FLAG_REPEAT_MESSAGE_REQUEST;
        }
        if self.partial_network_info {
            control |= FLAG_PARTIAL_NETWORK_INFO;
        }
        let [u0, u1, u2, u3, u4, u5] = self.user_data;
        [self.source, control, u0, u1, u2, u3, u4, u5]
    }

    /// Decodes a received PDU; the length must be exactly 8.
    pub fn decode(bytes: &[u8]) -> Result<Self, PduLengthError> {
        let &[source, control, u0, u1, u2, u3, u4, u5] = bytes else {
            return Err(PduLengthError { got: bytes.len() });
        };
        Ok(Self {
            source,
            repeat_message_request: control & FLAG_REPEAT_MESSAGE_REQUEST != 0,
            partial_network_info: control & FLAG_PARTIAL_NETWORK_INFO != 0,
            user_data: [u0, u1, u2, u3, u4, u5],
        })
    }
}

/// The network manager of one node on one bus.
pub struct NetworkManager {
    cfg: Config,
    clock: Arc<dyn Clock>,
    state: State,
    network_requested: bool,
    state_entered: Duration,
    last_rx: Duration,
    last_tx: Option<Duration>,
    repeat_request_pending: bool,
    last_remote_rx: Option<Duration>,
    pnc_requested: [u8; 6],
    pnc_seen: [Option<Duration>; 48],
}

impl NetworkManager {
    /// A manager in [`State::BusSleep`].
    pub fn new(cfg: Config, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
        Self {
            cfg,
            clock,
            state: State::BusSleep,
            network_requested: false,
            state_entered: now,
            last_rx: now,
            last_tx: None,
            repeat_request_pending: false,
            last_remote_rx: None,
            pnc_requested: [0; 6],
            pnc_seen: [None; 48],
        }
    }

    fn requested(&self) -> bool {
        self.network_requested || self.pnc_requested != [0; 6]
    }

    /// Requests partial network cluster `pnc` (0-47), which also requests the network.
    pub fn request_pnc(&mut self, pnc: u8) {
        if let Some(byte) = self.pnc_requested.get_mut(usize::from(pnc / 8)) {
            *byte |= 1 << (pnc % 8);
            let full = self.network_requested;
            self.network_request();
            self.network_requested = full;
        }
    }

    /// Releases `pnc`; the network is released when nothing else is requested.
    pub fn release_pnc(&mut self, pnc: u8) {
        if let Some(byte) = self.pnc_requested.get_mut(usize::from(pnc / 8)) {
            *byte &= !(1 << (pnc % 8));
        }
        if !self.requested() && self.state == State::NormalOperation {
            self.enter(State::ReadySleep);
        }
    }

    /// PNCs requested by this node or, within the PN reset time, by others (bit `n` of byte
    /// `n / 8` is PNC `n`).
    #[must_use]
    pub fn active_pncs(&self) -> [u8; 6] {
        let now = self.clock.now();
        let mut active = self.pnc_requested;
        for (pnc, seen) in self.pnc_seen.iter().enumerate() {
            if seen.is_some_and(|t| now.saturating_sub(t) < self.cfg.pn_reset_time) {
                if let Some(byte) = active.get_mut(pnc / 8) {
                    *byte |= 1 << (pnc % 8);
                }
            }
        }
        active
    }

    /// Whether another node transmitted within the NM timeout.
    #[must_use]
    pub fn remote_activity(&self) -> bool {
        self.last_remote_rx
            .is_some_and(|t| self.clock.now().saturating_sub(t) < self.cfg.nm_timeout)
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> State {
        self.state
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        self.state_entered = self.clock.now();
        self.last_tx = None;
    }

    /// The application needs the network.
    pub fn network_request(&mut self) {
        self.network_requested = true;
        self.wake();
    }

    fn wake(&mut self) {
        match self.state {
            State::BusSleep | State::PrepareBusSleep => {
                self.last_rx = self.clock.now();
                self.enter(State::RepeatMessage);
            }
            State::ReadySleep => self.enter(State::NormalOperation),
            State::NormalOperation | State::RepeatMessage => {}
        }
    }

    /// The application no longer needs the network.
    pub fn network_release(&mut self) {
        self.network_requested = false;
        if !self.requested() && self.state == State::NormalOperation {
            self.enter(State::ReadySleep);
        }
    }

    /// Feeds a PDU received from the bus. With partial networking, a PDU whose PN information
    /// names none of this node's PNCs is ignored.
    pub fn on_pdu(&mut self, pdu: &NmPdu) {
        let now = self.clock.now();
        if let (Some(filter), true) = (self.cfg.pn_filter, pdu.partial_network_info) {
            let mut relevant = false;
            for (i, (&bits, &mask)) in pdu.user_data.iter().zip(&filter).enumerate() {
                for bit in 0..8 {
                    if bits & mask & (1 << bit) != 0 {
                        relevant = true;
                        if let Some(seen) = self.pnc_seen.get_mut(i * 8 + bit) {
                            *seen = Some(now);
                        }
                    }
                }
            }
            if !relevant {
                return;
            }
        }
        self.last_rx = now;
        self.last_remote_rx = Some(now);
        match self.state {
            State::BusSleep | State::PrepareBusSleep => self.enter(State::RepeatMessage),
            State::ReadySleep | State::NormalOperation if pdu.repeat_message_request => {
                self.enter(State::RepeatMessage);
            }
            _ => {}
        }
    }

    /// Asks every node on the bus to enter the repeat-message state with the next PDU.
    pub fn request_repeat_message(&mut self) {
        self.repeat_request_pending = true;
    }

    /// Advances timers and returns the PDU to transmit now, if one is due.
    pub fn poll(&mut self) -> Option<NmPdu> {
        let now = self.clock.now();
        let in_state = now.saturating_sub(self.state_entered);
        match self.state {
            State::RepeatMessage if in_state >= self.cfg.repeat_message_time => {
                self.enter(if self.requested() {
                    State::NormalOperation
                } else {
                    State::ReadySleep
                });
            }
            State::ReadySleep if now.saturating_sub(self.last_rx) >= self.cfg.nm_timeout => {
                self.enter(State::PrepareBusSleep);
            }
            State::PrepareBusSleep if in_state >= self.cfg.wait_bus_sleep_time => {
                self.enter(State::BusSleep);
            }
            _ => {}
        }

        let transmitting = matches!(self.state, State::RepeatMessage | State::NormalOperation);
        let due = self
            .last_tx
            .is_none_or(|t| now.saturating_sub(t) >= self.cfg.message_cycle);
        if transmitting && due {
            self.last_tx = Some(now);
            let repeat_message_request =
                self.state == State::RepeatMessage || self.repeat_request_pending;
            self.repeat_request_pending = false;
            let pn = self.cfg.pn_filter.is_some();
            return Some(NmPdu {
                source: self.cfg.node_id,
                repeat_message_request,
                partial_network_info: pn,
                user_data: if pn { self.pnc_requested } else { [0; 6] },
            });
        }
        None
    }
}

/// Coordinates several buses (an NM coordinator on a gateway): while any bus is needed, by a
/// local request or by other nodes on it, every bus is kept awake; when none is, all are
/// released together and fall asleep at the same time.
pub struct Coordinator {
    channels: Vec<NetworkManager>,
    requests: Vec<bool>,
    keeping_awake: bool,
}

impl fmt::Debug for Coordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Coordinator")
            .field("channels", &self.channels.len())
            .field("keeping_awake", &self.keeping_awake)
            .finish_non_exhaustive()
    }
}

impl Coordinator {
    /// Coordinates `channels`, one network manager per bus.
    #[must_use]
    pub fn new(channels: Vec<NetworkManager>) -> Self {
        let requests = vec![false; channels.len()];
        Self {
            channels,
            requests,
            keeping_awake: false,
        }
    }

    /// The network manager of `channel`.
    #[must_use]
    pub fn channel(&self, channel: usize) -> Option<&NetworkManager> {
        self.channels.get(channel)
    }

    /// A local application needs `channel` (or no longer does).
    pub fn set_request(&mut self, channel: usize, needed: bool) {
        if let Some(r) = self.requests.get_mut(channel) {
            *r = needed;
        }
    }

    /// Feeds a PDU received on `channel`.
    pub fn on_pdu(&mut self, channel: usize, pdu: &NmPdu) {
        if let Some(nm) = self.channels.get_mut(channel) {
            nm.on_pdu(pdu);
        }
    }

    /// Whether the coordinator currently holds every bus awake.
    #[must_use]
    pub fn keeping_awake(&self) -> bool {
        self.keeping_awake
    }

    /// Decides whether to keep the buses awake, advances every channel and returns the PDUs to
    /// send, with their channel.
    pub fn poll(&mut self) -> Vec<(usize, NmPdu)> {
        let needed = self.requests.iter().any(|&r| r)
            || self.channels.iter().any(NetworkManager::remote_activity);
        if needed != self.keeping_awake {
            self.keeping_awake = needed;
            for nm in &mut self.channels {
                if needed {
                    nm.network_request();
                } else {
                    nm.network_release();
                }
            }
        }
        self.channels
            .iter_mut()
            .enumerate()
            .filter_map(|(i, nm)| nm.poll().map(|pdu| (i, pdu)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn node(id: u8) -> (NetworkManager, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let cfg = Config {
            node_id: id,
            ..Config::default()
        };
        (NetworkManager::new(cfg, clock.clone()), clock)
    }

    #[test]
    fn pdu_roundtrip_and_layout() {
        let pdu = NmPdu {
            source: 0x12,
            repeat_message_request: true,
            partial_network_info: true,
            user_data: [1, 2, 3, 4, 5, 6],
        };
        assert_eq!(pdu.encode(), [0x12, 0x41, 1, 2, 3, 4, 5, 6]);
        assert_eq!(NmPdu::decode(&pdu.encode()), Ok(pdu));
    }

    #[test]
    fn pdu_length_is_enforced() {
        for n in [0, 1, 7, 9, 100] {
            assert_eq!(NmPdu::decode(&vec![0; n]), Err(PduLengthError { got: n }));
        }
    }

    #[test]
    fn request_wakes_the_bus_and_announces() {
        let (mut nm, _) = node(7);
        assert_eq!(nm.state(), State::BusSleep);
        assert_eq!(nm.poll(), None);
        nm.network_request();
        assert_eq!(nm.state(), State::RepeatMessage);
        let pdu = nm.poll().unwrap();
        assert_eq!(pdu.source, 7);
        assert!(pdu.repeat_message_request);
    }

    #[test]
    fn transmits_once_per_cycle() {
        let (mut nm, clock) = node(1);
        nm.network_request();
        assert!(nm.poll().is_some());
        clock.advance(MS(50));
        assert!(nm.poll().is_none());
        clock.advance(MS(50));
        assert!(nm.poll().is_some());
    }

    #[test]
    fn full_lifecycle_with_a_request() {
        let (mut nm, clock) = node(1);
        nm.network_request();
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::NormalOperation);
        assert!(!nm.poll().is_some_and(|p| p.repeat_message_request));

        nm.network_release();
        assert_eq!(nm.state(), State::ReadySleep);
        assert_eq!(nm.poll(), None, "ready sleep does not transmit");

        clock.advance(MS(2000));
        nm.poll();
        assert_eq!(nm.state(), State::PrepareBusSleep);
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::BusSleep);
    }

    #[test]
    fn repeat_message_without_request_goes_to_ready_sleep() {
        let (mut nm, clock) = node(1);
        nm.on_pdu(&NmPdu {
            source: 9,
            repeat_message_request: false,
            partial_network_info: false,
            user_data: [0; 6],
        });
        assert_eq!(nm.state(), State::RepeatMessage);
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::ReadySleep);
    }

    #[test]
    fn received_pdus_postpone_sleep() {
        let (mut nm, clock) = node(1);
        let pdu = NmPdu {
            source: 2,
            repeat_message_request: false,
            partial_network_info: false,
            user_data: [0; 6],
        };
        nm.on_pdu(&pdu);
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::ReadySleep);
        clock.advance(MS(1500));
        nm.on_pdu(&pdu); // another node is still alive
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::ReadySleep);
        clock.advance(MS(500));
        nm.poll();
        assert_eq!(nm.state(), State::PrepareBusSleep);
    }

    #[test]
    fn request_during_prepare_bus_sleep_wakes_again() {
        let (mut nm, clock) = node(1);
        nm.network_request();
        nm.network_release();
        clock.advance(MS(1500));
        nm.poll(); // repeat message over -> ready sleep
        clock.advance(MS(2000));
        nm.poll();
        assert_eq!(nm.state(), State::PrepareBusSleep);
        nm.network_request();
        assert_eq!(nm.state(), State::RepeatMessage);
    }

    #[test]
    fn repeat_message_request_from_a_peer_restarts_the_announcement() {
        let (mut nm, clock) = node(1);
        nm.network_request();
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::NormalOperation);
        nm.on_pdu(&NmPdu {
            source: 5,
            repeat_message_request: true,
            partial_network_info: false,
            user_data: [0; 6],
        });
        assert_eq!(nm.state(), State::RepeatMessage);
    }

    fn pn_node(id: u8, filter: [u8; 6], clock: &Arc<ManualClock>) -> NetworkManager {
        let cfg = Config {
            node_id: id,
            pn_filter: Some(filter),
            ..Config::default()
        };
        NetworkManager::new(cfg, clock.clone())
    }

    #[test]
    fn partial_networks_filter_wake_ups() {
        let clock = Arc::new(ManualClock::new());
        // Node 1 takes part in PNC 3 (infotainment); node 2 only in PNC 9 (body).
        let mut info = pn_node(1, [0b0000_1000, 0, 0, 0, 0, 0], &clock);
        let mut body = pn_node(2, [0, 0b0000_0010, 0, 0, 0, 0], &clock);
        let mut requester = pn_node(3, [0xFF; 6], &clock);
        requester.request_pnc(3);
        let pdu = requester.poll().unwrap();
        assert!(pdu.partial_network_info);
        assert_eq!(pdu.user_data, [0b0000_1000, 0, 0, 0, 0, 0]);

        info.on_pdu(&pdu);
        body.on_pdu(&pdu);
        assert_eq!(info.state(), State::RepeatMessage, "PNC 3 concerns node 1");
        assert_eq!(
            body.state(),
            State::BusSleep,
            "but not node 2, which stays asleep"
        );
        assert_eq!(info.active_pncs(), [0b0000_1000, 0, 0, 0, 0, 0]);
        assert_eq!(body.active_pncs(), [0; 6]);

        // A PDU without PN information concerns everyone.
        let plain = NmPdu {
            source: 4,
            repeat_message_request: false,
            partial_network_info: false,
            user_data: [0; 6],
        };
        body.on_pdu(&plain);
        assert_eq!(body.state(), State::RepeatMessage);

        // External PNC requests expire after the reset time.
        clock.advance(MS(2500));
        assert_eq!(info.active_pncs(), [0; 6]);
    }

    #[test]
    fn pnc_requests_keep_the_node_in_normal_operation() {
        let clock = Arc::new(ManualClock::new());
        let mut nm = pn_node(1, [0xFF; 6], &clock);
        nm.request_pnc(10);
        nm.request_pnc(47);
        assert_eq!(nm.state(), State::RepeatMessage);
        clock.advance(MS(1500));
        nm.poll();
        assert_eq!(nm.state(), State::NormalOperation);
        nm.release_pnc(10);
        assert_eq!(
            nm.state(),
            State::NormalOperation,
            "PNC 47 is still requested"
        );
        assert_eq!(nm.active_pncs(), [0, 0, 0, 0, 0, 0x80]);
        nm.release_pnc(47);
        assert_eq!(nm.state(), State::ReadySleep);
        nm.request_pnc(200); // out of range: ignored
        assert_eq!(nm.state(), State::ReadySleep);
    }

    #[test]
    fn coordinator_wakes_all_buses_and_puts_them_to_sleep_together() {
        let clock = Arc::new(ManualClock::new());
        let channel = |id| {
            NetworkManager::new(
                Config {
                    node_id: id,
                    ..Config::default()
                },
                clock.clone(),
            )
        };
        let mut gw = Coordinator::new(vec![channel(0x10), channel(0x20)]);
        let mut remote = channel(1); // a node on bus 0
        let events = gw.poll();
        assert!(events.is_empty(), "{events:?}");

        remote.network_request();
        let mut sent_on_bus1 = false;
        for _ in 0..40 {
            if let Some(pdu) = remote.poll() {
                gw.on_pdu(0, &pdu);
            }
            sent_on_bus1 |= gw.poll().iter().any(|(ch, _)| *ch == 1);
            clock.advance(MS(100));
        }
        assert!(gw.keeping_awake());
        assert!(sent_on_bus1, "activity on bus 0 wakes bus 1");
        assert_eq!(gw.channel(1).unwrap().state(), State::NormalOperation);

        remote.network_release();
        let mut asleep_at = [None, None];
        for step in 0..100 {
            if let Some(pdu) = remote.poll() {
                gw.on_pdu(0, &pdu);
            }
            gw.poll();
            for (ch, at) in asleep_at.iter_mut().enumerate() {
                if at.is_none() && gw.channel(ch).unwrap().state() == State::BusSleep {
                    *at = Some(step);
                }
            }
            clock.advance(MS(100));
        }
        assert!(!gw.keeping_awake());
        assert!(asleep_at[0].is_some());
        assert_eq!(
            asleep_at[0], asleep_at[1],
            "both buses fall asleep together"
        );

        gw.set_request(1, true);
        gw.poll();
        assert_eq!(
            gw.channel(0).unwrap().state(),
            State::RepeatMessage,
            "a local request wakes all"
        );
    }

    #[test]
    fn explicit_repeat_message_request_is_sent_once() {
        let (mut nm, clock) = node(1);
        nm.network_request();
        clock.advance(MS(1500));
        nm.poll();
        clock.advance(MS(100));
        nm.request_repeat_message();
        assert!(nm.poll().unwrap().repeat_message_request);
        clock.advance(MS(100));
        assert!(!nm.poll().unwrap().repeat_message_request);
    }
}

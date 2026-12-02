//! Network management (NM).
//!
//! A [`NetworkManager`] keeps one ECU's view of a shared bus: it decides when the bus may go to
//! sleep and keeps other nodes awake by sending [`NmPdu`]s. It has no bus driver; callers feed it
//! received PDUs and send what it returns from [`NetworkManager::poll`], so it runs identically
//! against a UDP socket, SocketCAN or a simulation.
//!
//! [`udp::UdpBus`] is a UDP bus driver for running nodes as separate processes.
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            node_id: 0,
            message_cycle: Duration::from_millis(100),
            repeat_message_time: Duration::from_millis(1500),
            nm_timeout: Duration::from_secs(2),
            wait_bus_sleep_time: Duration::from_millis(1500),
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
        }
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
        if self.state == State::NormalOperation {
            self.enter(State::ReadySleep);
        }
    }

    /// Feeds a PDU received from the bus.
    pub fn on_pdu(&mut self, pdu: &NmPdu) {
        self.last_rx = self.clock.now();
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
                self.enter(if self.network_requested {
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
            return Some(NmPdu {
                source: self.cfg.node_id,
                repeat_message_request,
                partial_network_info: false,
                user_data: [0; 6],
            });
        }
        None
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

//! SOME/IP-SD over UDP: sending offers and feeding received ones into a [`ServiceRegistry`].
//!
//! The SD port is 30490. Offers are normally sent to a multicast group; for tests and single-host
//! setups any unicast address works the same way.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::ComError;
use crate::message::{Message, SessionCounter};
use crate::registry::{ServiceKey, ServiceRegistry};
use crate::sd::{Entry, L4Protocol, RebootDetector, SdMessage, SdOption};

/// The standard SOME/IP-SD port.
pub const SD_PORT: u16 = 30490;

/// Builds an `OfferService` message for one service instance reachable at `endpoint`.
#[must_use]
pub fn offer_message(
    key: ServiceKey,
    major: u8,
    minor: u32,
    endpoint: SocketAddrV4,
    protocol: L4Protocol,
    ttl: u32,
) -> SdMessage {
    SdMessage {
        reboot: false,
        unicast: true,
        entries: vec![Entry::offer(
            key.service_id,
            key.instance_id,
            major,
            minor,
            ttl,
            0,
            1,
        )],
        options: vec![SdOption::Ipv4Endpoint {
            addr: *endpoint.ip(),
            protocol,
            port: endpoint.port(),
        }],
    }
}

/// Sends SD messages, managing the session id and the reboot flag.
#[derive(Debug)]
pub struct SdSender {
    socket: UdpSocket,
    target: SocketAddr,
    session: SessionCounter,
    rebooted: bool,
}

impl SdSender {
    /// Sends to `target` (a multicast group or a unicast address) from an ephemeral port.
    pub fn new(target: impl ToSocketAddrs) -> Result<Self, ComError> {
        let target = target
            .to_socket_addrs()?
            .next()
            .ok_or(ComError::InvalidField("sd target"))?;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        Ok(Self {
            socket,
            target,
            session: SessionCounter::new(),
            rebooted: true,
        })
    }

    /// Sends `msg`. The reboot flag stays set until the session counter first wraps.
    pub fn send(&mut self, msg: &SdMessage) -> Result<(), ComError> {
        let (session_id, wrapped) = self.session.next_id();
        let msg = SdMessage {
            reboot: self.rebooted,
            ..msg.clone()
        };
        if wrapped {
            self.rebooted = false;
        }
        self.socket
            .send_to(&msg.into_message(session_id)?.encode()?, self.target)?;
        Ok(())
    }
}

/// What a received datagram did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdEvent {
    /// The datagram was applied to the registry.
    Applied {
        /// Sender.
        from: SocketAddr,
        /// Number of entries.
        entries: usize,
    },
    /// The sender rebooted; its earlier offers may be stale.
    PeerRebooted(SocketAddr),
    /// The datagram was not a valid SD message.
    Ignored(ComError),
}

/// Receives SD messages and keeps a registry up to date.
#[derive(Debug)]
pub struct SdReceiver {
    socket: UdpSocket,
    registry: Arc<Mutex<ServiceRegistry>>,
    reboots: RebootDetector,
}

impl SdReceiver {
    /// Listens on `addr` (use port [`SD_PORT`] in production, 0 in tests).
    pub fn bind(
        addr: impl ToSocketAddrs,
        registry: Arc<Mutex<ServiceRegistry>>,
    ) -> Result<Self, ComError> {
        Ok(Self {
            socket: UdpSocket::bind(addr)?,
            registry,
            reboots: RebootDetector::new(),
        })
    }

    /// Joins an IPv4 multicast group on all interfaces.
    pub fn join_multicast(&self, group: Ipv4Addr) -> Result<(), ComError> {
        self.socket
            .join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
        Ok(())
    }

    /// The local address.
    pub fn local_addr(&self) -> Result<SocketAddr, ComError> {
        Ok(self.socket.local_addr()?)
    }

    /// Waits up to `timeout` for one datagram and processes it. `Ok(None)` on timeout.
    pub fn poll(&mut self, timeout: Duration) -> Result<Vec<SdEvent>, ComError> {
        self.socket
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        let mut buf = [0u8; 1500];
        let (n, from) = match self.socket.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        let parsed = Message::decode(buf.get(..n).unwrap_or_default())
            .and_then(|m| SdMessage::from_message(&m).map(|sd| (m.header.session_id, sd)));
        let (session_id, sd) = match parsed {
            Ok(v) => v,
            Err(e) => return Ok(vec![SdEvent::Ignored(e)]),
        };
        let mut events = Vec::new();
        if let SocketAddr::V4(v4) = from {
            if self.reboots.observe(*v4.ip(), sd.reboot, session_id) {
                events.push(SdEvent::PeerRebooted(from));
            }
        }
        self.registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handle_sd(&sd);
        events.push(SdEvent::Applied {
            from,
            entries: sd.entries.len(),
        });
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use ap_core::ManualClock;

    use super::*;

    #[test]
    fn offers_travel_over_udp_into_the_registry() {
        let registry = Arc::new(Mutex::new(ServiceRegistry::new(Arc::new(
            ManualClock::new(),
        ))));
        let mut rx = SdReceiver::bind("127.0.0.1:0", Arc::clone(&registry)).unwrap();
        let mut tx = SdSender::new(rx.local_addr().unwrap()).unwrap();
        let key = ServiceKey {
            service_id: 0x1234,
            instance_id: 1,
        };
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40000);
        tx.send(&offer_message(key, 1, 0, endpoint, L4Protocol::Tcp, 5))
            .unwrap();

        let events = rx.poll(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            events.last(),
            Some(SdEvent::Applied { entries: 1, .. })
        ));
        let reg = registry.lock().unwrap();
        let offer = reg.find(key).unwrap();
        assert_eq!(offer.endpoints[0].addr, endpoint);
    }

    #[test]
    fn a_restarted_sender_is_reported_as_rebooted() {
        let registry = Arc::new(Mutex::new(ServiceRegistry::new(Arc::new(
            ManualClock::new(),
        ))));
        let mut rx = SdReceiver::bind("127.0.0.1:0", registry).unwrap();
        let target = rx.local_addr().unwrap();
        let empty = SdMessage::default();
        let mut first = SdSender::new(target).unwrap();
        first.send(&empty).unwrap();
        first.send(&empty).unwrap();
        let mut restarted = SdSender::new(target).unwrap(); // session ids start over
        restarted.send(&empty).unwrap();
        let mut all = Vec::new();
        for _ in 0..3 {
            all.extend(rx.poll(Duration::from_secs(2)).unwrap());
        }
        assert_eq!(
            all.iter()
                .filter(|e| matches!(e, SdEvent::PeerRebooted(_)))
                .count(),
            1
        );
    }

    #[test]
    fn garbage_datagrams_are_ignored() {
        let registry = Arc::new(Mutex::new(ServiceRegistry::new(Arc::new(
            ManualClock::new(),
        ))));
        let mut rx = SdReceiver::bind("127.0.0.1:0", registry).unwrap();
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.send_to(b"not some/ip", rx.local_addr().unwrap()).unwrap();
        assert!(matches!(
            rx.poll(Duration::from_secs(2)).unwrap()[..],
            [SdEvent::Ignored(_)]
        ));
        assert!(rx.poll(Duration::from_millis(20)).unwrap().is_empty());
    }
}

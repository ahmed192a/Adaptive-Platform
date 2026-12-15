//! SOME/IP-SD over UDP: sending offers and feeding received ones into a [`ServiceRegistry`],
//! answering `FindService`, and event-group subscriptions for UDP endpoints ([`SdServer`],
//! [`find_service`], [`subscribe_eventgroup`]).
//!
//! The SD port is 30490. Offers are normally sent to a multicast group; for tests and single-host
//! setups any unicast address works the same way.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::ComError;
use crate::message::{Message, SessionCounter};
use crate::registry::{Endpoint, ServiceOffer};
use crate::registry::{ServiceKey, ServiceRegistry};
use crate::sd::{
    Entry, EntryData, EntryKind, L4Protocol, RebootDetector, SdMessage, SdOption, TTL_INFINITE,
};
use crate::transport::ServiceServer;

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

struct Offered {
    key: ServiceKey,
    major: u8,
    minor: u32,
    endpoint: SocketAddrV4,
    protocol: L4Protocol,
    server: Option<Arc<ServiceServer>>,
}

/// Answers service discovery for the services of this node.
pub struct SdServer {
    socket: UdpSocket,
    offers: Vec<Offered>,
    session: SessionCounter,
}

impl std::fmt::Debug for SdServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SdServer")
            .field("offers", &self.offers.len())
            .finish_non_exhaustive()
    }
}

fn matches(offer: &Offered, e: &Entry) -> bool {
    (e.service_id == 0xFFFF || e.service_id == offer.key.service_id)
        && (e.instance_id == 0xFFFF || e.instance_id == offer.key.instance_id)
        && (e.major_version == 0xFF || e.major_version == offer.major)
}

impl SdServer {
    /// Listens for SD messages on `addr` (port [`SD_PORT`] in production).
    pub fn bind(addr: impl ToSocketAddrs) -> Result<Self, ComError> {
        Ok(Self {
            socket: UdpSocket::bind(addr)?,
            offers: Vec::new(),
            session: SessionCounter::new(),
        })
    }

    /// The local address.
    pub fn local_addr(&self) -> Result<SocketAddr, ComError> {
        Ok(self.socket.local_addr()?)
    }

    /// Adds an offered instance. With `server`, UDP event-group subscriptions are registered on it.
    pub fn offer(
        &mut self,
        key: ServiceKey,
        version: (u8, u32),
        endpoint: (SocketAddrV4, L4Protocol),
        server: Option<Arc<ServiceServer>>,
    ) {
        self.offers.push(Offered {
            key,
            major: version.0,
            minor: version.1,
            endpoint: endpoint.0,
            protocol: endpoint.1,
            server,
        });
    }

    fn offer_message(&self, which: impl Fn(&Offered) -> bool, ttl: u32) -> SdMessage {
        let mut msg = SdMessage {
            unicast: true,
            ..SdMessage::default()
        };
        for o in self.offers.iter().filter(|o| which(o)) {
            let option = u8::try_from(msg.options.len()).unwrap_or(u8::MAX);
            msg.entries.push(Entry::offer(
                o.key.service_id,
                o.key.instance_id,
                o.major,
                o.minor,
                ttl,
                option,
                1,
            ));
            msg.options.push(SdOption::Ipv4Endpoint {
                addr: *o.endpoint.ip(),
                protocol: o.protocol,
                port: o.endpoint.port(),
            });
        }
        msg
    }

    fn send(&mut self, msg: &SdMessage, to: SocketAddr) -> Result<(), ComError> {
        let (session_id, _) = self.session.next_id();
        self.socket
            .send_to(&msg.into_message(session_id)?.encode()?, to)?;
        Ok(())
    }

    /// Sends every offer to `target` (usually the SD multicast group).
    pub fn announce(&mut self, target: SocketAddr, ttl: u32) -> Result<(), ComError> {
        let msg = self.offer_message(|_| true, ttl);
        self.send(&msg, target)
    }

    /// Waits up to `timeout` for one SD message and answers it. Returns the number of entries
    /// answered.
    pub fn poll(&mut self, timeout: Duration) -> Result<usize, ComError> {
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
                return Ok(0);
            }
            Err(e) => return Err(e.into()),
        };
        let Ok(sd) = Message::decode(buf.get(..n).unwrap_or_default())
            .and_then(|m| SdMessage::from_message(&m))
        else {
            return Ok(0);
        };
        let mut answered = 0;
        for e in &sd.entries {
            match e.kind {
                EntryKind::FindService => {
                    let reply = self.offer_message(|o| matches(o, e), TTL_INFINITE);
                    if !reply.entries.is_empty() {
                        self.send(&reply, from)?;
                        answered += 1;
                    }
                }
                EntryKind::SubscribeEventgroup => {
                    let EntryData::Eventgroup { eventgroup_id, .. } = e.data else {
                        continue;
                    };
                    let target = sd
                        .options_of(e)
                        .into_iter()
                        .find_map(|o| match o {
                            SdOption::Ipv4Endpoint {
                                addr,
                                protocol: L4Protocol::Udp,
                                port,
                            } => Some(SocketAddr::V4(SocketAddrV4::new(*addr, *port))),
                            _ => None,
                        })
                        .unwrap_or(from);
                    let ok = self
                        .offers
                        .iter()
                        .find(|o| matches(o, e) && o.server.is_some())
                        .and_then(|o| o.server.as_ref())
                        .is_some_and(|srv| {
                            srv.subscribe_udp(eventgroup_id, target, e.ttl > 0).is_ok()
                        });
                    let ack = Entry {
                        kind: EntryKind::SubscribeEventgroupAck,
                        first_option: 0,
                        first_count: 0,
                        second_option: 0,
                        second_count: 0,
                        ttl: if ok { e.ttl } else { 0 },
                        ..*e
                    };
                    self.send(
                        &SdMessage {
                            entries: vec![ack],
                            ..SdMessage::default()
                        },
                        from,
                    )?;
                    answered += 1;
                }
                EntryKind::OfferService | EntryKind::SubscribeEventgroupAck => {}
            }
        }
        Ok(answered)
    }
}

fn exchange(
    sd: SocketAddr,
    request: &SdMessage,
    timeout: Duration,
    accept: impl Fn(&SdMessage) -> Option<Result<(), ComError>>,
) -> Result<SdMessage, ComError> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.send_to(&request.into_message(1)?.encode()?, sd)?;
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(ComError::Timeout);
        }
        socket.set_read_timeout(Some(left))?;
        let Ok((n, _)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Ok(msg) = Message::decode(buf.get(..n).unwrap_or_default())
            .and_then(|m| SdMessage::from_message(&m))
        else {
            continue;
        };
        if let Some(result) = accept(&msg) {
            return result.map(|()| msg);
        }
    }
}

/// Asks the SD responder at `sd` for an instance of `service_id` (`instance_id` 0xFFFF: any) and
/// returns the first offer.
pub fn find_service(
    sd: SocketAddr,
    service_id: u16,
    instance_id: u16,
    timeout: Duration,
) -> Result<(ServiceKey, ServiceOffer), ComError> {
    let entry = Entry {
        kind: EntryKind::FindService,
        ..Entry::offer(
            service_id,
            instance_id,
            0xFF,
            0xFFFF_FFFF,
            TTL_INFINITE,
            0,
            0,
        )
    };
    let request = SdMessage {
        entries: vec![entry],
        ..SdMessage::default()
    };
    let is_offer =
        |e: &Entry| e.kind == EntryKind::OfferService && e.service_id == service_id && e.ttl > 0;
    let msg = exchange(sd, &request, timeout, |m| {
        m.entries.iter().any(is_offer).then_some(Ok(()))
    })?;
    let e = msg
        .entries
        .iter()
        .find(|e| is_offer(e))
        .ok_or(ComError::ServiceNotFound)?;
    let EntryData::Service { minor_version } = e.data else {
        return Err(ComError::ServiceNotFound);
    };
    let endpoints = msg
        .options_of(e)
        .into_iter()
        .filter_map(|o| match o {
            SdOption::Ipv4Endpoint {
                addr,
                protocol,
                port,
            } => Some(Endpoint {
                addr: SocketAddrV4::new(*addr, *port),
                protocol: *protocol,
            }),
            SdOption::Unknown { .. } => None,
        })
        .collect();
    Ok((
        ServiceKey {
            service_id: e.service_id,
            instance_id: e.instance_id,
        },
        ServiceOffer {
            major_version: e.major_version,
            minor_version,
            endpoints,
        },
    ))
}

/// Subscribes the UDP endpoint `endpoint` to `eventgroup` of a service through the SD responder at
/// `sd`.
pub fn subscribe_eventgroup(
    sd: SocketAddr,
    key: ServiceKey,
    major: u8,
    eventgroup: u16,
    endpoint: SocketAddrV4,
    timeout: Duration,
) -> Result<(), ComError> {
    let entry = Entry {
        kind: EntryKind::SubscribeEventgroup,
        first_option: 0,
        second_option: 0,
        first_count: 1,
        second_count: 0,
        service_id: key.service_id,
        instance_id: key.instance_id,
        major_version: major,
        ttl: TTL_INFINITE,
        data: EntryData::Eventgroup {
            counter: 0,
            eventgroup_id: eventgroup,
        },
    };
    let request = SdMessage {
        entries: vec![entry],
        options: vec![SdOption::Ipv4Endpoint {
            addr: *endpoint.ip(),
            protocol: L4Protocol::Udp,
            port: endpoint.port(),
        }],
        ..SdMessage::default()
    };
    exchange(sd, &request, timeout, |m| {
        m.entries
            .iter()
            .find(|e| e.kind == EntryKind::SubscribeEventgroupAck && e.service_id == key.service_id)
            .map(|e| {
                if e.ttl > 0 {
                    Ok(())
                } else {
                    Err(ComError::Remote(crate::message::ReturnCode::NotOk))
                }
            })
    })
    .map(|_| ())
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
    fn find_and_subscribe_over_sd() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let server = Arc::new(
            ServiceServer::bind_tcp("127.0.0.1:0", 0x1234, 1, |_: u16, p: &[u8]| Ok(p.to_vec()))
                .unwrap(),
        );
        let SocketAddr::V4(udp) = server.add_udp("127.0.0.1:0").unwrap() else {
            panic!("ipv4")
        };
        let key = ServiceKey {
            service_id: 0x1234,
            instance_id: 1,
        };
        let mut sd = SdServer::bind("127.0.0.1:0").unwrap();
        sd.offer(
            key,
            (1, 3),
            (udp, L4Protocol::Udp),
            Some(Arc::clone(&server)),
        );
        let sd_addr = sd.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = Arc::clone(&stop);
        let responder = std::thread::spawn(move || {
            while !s2.load(Ordering::Acquire) {
                sd.poll(Duration::from_millis(20)).unwrap();
            }
        });
        let t = Duration::from_secs(2);
        let (found, offer) = find_service(sd_addr, 0x1234, 0xFFFF, t).unwrap();
        assert_eq!(
            (found, offer.major_version, offer.minor_version),
            (key, 1, 3)
        );
        assert_eq!(offer.endpoints[0].addr, udp);
        assert_eq!(
            find_service(sd_addr, 0x9999, 0xFFFF, Duration::from_millis(200)),
            Err(ComError::Timeout)
        );

        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(me) = listener.local_addr().unwrap() else {
            panic!("ipv4")
        };
        subscribe_eventgroup(sd_addr, key, 1, 0x8001, me, t).unwrap();
        assert!(
            subscribe_eventgroup(sd_addr, key, 2, 0x8001, me, t).is_err(),
            "wrong major"
        );
        assert_eq!(server.notify(0x8001, b"obstacle").unwrap(), 1);
        listener.set_read_timeout(Some(t)).unwrap();
        let mut buf = [0u8; 256];
        let n = listener.recv(&mut buf).unwrap();
        assert_eq!(Message::decode(&buf[..n]).unwrap().payload, b"obstacle");
        stop.store(true, Ordering::Release);
        responder.join().unwrap();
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
        let got = rx.poll(Duration::from_millis(20)).unwrap();
        assert!(got.is_empty(), "{got:?}");
    }
}

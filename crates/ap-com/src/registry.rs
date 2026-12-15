//! An in-memory service registry fed by SD offers, with TTL expiry.
//!
//! It replaces the CSV file the C++ implementation used as service registry: no file races, no
//! state surviving a crash, and expiry driven by an injectable [`Clock`].

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;

use crate::ComError;
use crate::sd::{EntryKind, L4Protocol, SdMessage, SdOption, TTL_INFINITE};

/// Identifies a service instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServiceKey {
    /// Service id.
    pub service_id: u16,
    /// Instance id.
    pub instance_id: u16,
}

/// Where and how a service can be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// Socket address.
    pub addr: SocketAddrV4,
    /// Transport protocol.
    pub protocol: L4Protocol,
}

/// A currently valid service offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceOffer {
    /// Major interface version.
    pub major_version: u8,
    /// Minor interface version.
    pub minor_version: u32,
    /// Endpoints from the offer's options.
    pub endpoints: Vec<Endpoint>,
}

#[derive(Debug)]
struct Stored {
    offer: ServiceOffer,
    /// `None` for offers that never expire.
    expires_at: Option<Duration>,
}

/// Registry of offered services.
pub struct ServiceRegistry {
    clock: Arc<dyn Clock>,
    services: HashMap<ServiceKey, Stored>,
}

impl std::fmt::Debug for ServiceRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceRegistry")
            .field("services", &self.services.len())
            .finish_non_exhaustive()
    }
}

impl ServiceRegistry {
    /// An empty registry measuring TTLs with `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            services: HashMap::new(),
        }
    }

    /// Adds or refreshes an offer. A zero `ttl_secs` withdraws it; [`TTL_INFINITE`] never expires.
    pub fn offer(&mut self, key: ServiceKey, offer: ServiceOffer, ttl_secs: u32) {
        if ttl_secs == 0 {
            self.services.remove(&key);
            return;
        }
        let expires_at = (ttl_secs != TTL_INFINITE)
            .then(|| self.clock.now() + Duration::from_secs(u64::from(ttl_secs)));
        self.services.insert(key, Stored { offer, expires_at });
    }

    /// Withdraws an offer; returns whether it existed.
    pub fn stop_offer(&mut self, key: ServiceKey) -> bool {
        self.services.remove(&key).is_some()
    }

    /// Looks up a service, treating expired offers as absent.
    pub fn find(&self, key: ServiceKey) -> Result<&ServiceOffer, ComError> {
        let now = self.clock.now();
        self.services
            .get(&key)
            .filter(|s| s.expires_at.is_none_or(|t| t > now))
            .map(|s| &s.offer)
            .ok_or(ComError::ServiceNotFound)
    }

    /// Removes expired offers and returns their keys, sorted.
    pub fn expire(&mut self) -> Vec<ServiceKey> {
        let now = self.clock.now();
        let mut gone: Vec<_> = self
            .services
            .iter()
            .filter(|(_, s)| s.expires_at.is_some_and(|t| t <= now))
            .map(|(k, _)| *k)
            .collect();
        gone.sort();
        for k in &gone {
            self.services.remove(k);
        }
        gone
    }

    /// Applies every `OfferService` entry of `msg`; other entry kinds are ignored here.
    pub fn handle_sd(&mut self, msg: &SdMessage) {
        for entry in msg
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::OfferService)
        {
            let crate::sd::EntryData::Service { minor_version } = entry.data else {
                continue;
            };
            let endpoints = msg
                .options_of(entry)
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
            let key = ServiceKey {
                service_id: entry.service_id,
                instance_id: entry.instance_id,
            };
            let offer = ServiceOffer {
                major_version: entry.major_version,
                minor_version,
                endpoints,
            };
            self.offer(key, offer, entry.ttl);
        }
    }

    /// All offers that have not expired, sorted by key.
    #[must_use]
    pub fn offers(&self) -> Vec<(ServiceKey, ServiceOffer)> {
        let now = self.clock.now();
        let mut v: Vec<_> = self
            .services
            .iter()
            .filter(|(_, s)| s.expires_at.is_none_or(|t| t > now))
            .map(|(k, s)| (*k, s.offer.clone()))
            .collect();
        v.sort_by_key(|(k, _)| *k);
        v
    }

    /// Number of stored offers, including ones that expired but were not yet removed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.services.len()
    }

    /// Whether the registry holds no offers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use ap_core::ManualClock;

    use super::*;
    use crate::sd::Entry;

    const KEY: ServiceKey = ServiceKey {
        service_id: 0x1234,
        instance_id: 1,
    };

    fn offer() -> ServiceOffer {
        ServiceOffer {
            major_version: 1,
            minor_version: 0,
            endpoints: vec![],
        }
    }

    fn registry() -> (ServiceRegistry, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        (ServiceRegistry::new(clock.clone()), clock)
    }

    #[test]
    fn offers_expire_after_their_ttl() {
        let (mut reg, clock) = registry();
        reg.offer(KEY, offer(), 3);
        clock.advance(Duration::from_secs(2));
        assert!(reg.find(KEY).is_ok());
        clock.advance(Duration::from_secs(1));
        assert_eq!(reg.find(KEY), Err(ComError::ServiceNotFound));
        assert_eq!(reg.expire(), [KEY]);
        assert!(reg.is_empty());
    }

    #[test]
    fn refresh_extends_and_infinite_never_expires() {
        let (mut reg, clock) = registry();
        reg.offer(KEY, offer(), 3);
        clock.advance(Duration::from_secs(2));
        reg.offer(KEY, offer(), 3);
        clock.advance(Duration::from_secs(2));
        assert!(reg.find(KEY).is_ok());

        let other = ServiceKey {
            service_id: 9,
            instance_id: 9,
        };
        reg.offer(other, offer(), TTL_INFINITE);
        clock.advance(Duration::from_secs(1 << 30));
        assert!(reg.find(other).is_ok());
    }

    #[test]
    fn zero_ttl_withdraws() {
        let (mut reg, _) = registry();
        reg.offer(KEY, offer(), 10);
        reg.offer(KEY, offer(), 0);
        assert!(reg.is_empty());
        assert!(!reg.stop_offer(KEY));
    }

    #[test]
    fn sd_offers_populate_the_registry() {
        let (mut reg, _) = registry();
        let msg = SdMessage {
            entries: vec![Entry::offer(0x1234, 1, 2, 5, 10, 0, 1)],
            options: vec![SdOption::Ipv4Endpoint {
                addr: Ipv4Addr::new(10, 1, 2, 3),
                protocol: L4Protocol::Tcp,
                port: 4000,
            }],
            ..SdMessage::default()
        };
        reg.handle_sd(&msg);
        let found = reg.find(KEY).unwrap();
        assert_eq!((found.major_version, found.minor_version), (2, 5));
        assert_eq!(
            found.endpoints,
            [Endpoint {
                addr: SocketAddrV4::new(Ipv4Addr::new(10, 1, 2, 3), 4000),
                protocol: L4Protocol::Tcp
            }]
        );

        // A stop-offer (TTL 0) removes it again.
        let stop = SdMessage {
            entries: vec![Entry::offer(0x1234, 1, 2, 5, 0, 0, 0)],
            ..msg
        };
        reg.handle_sd(&stop);
        assert_eq!(reg.find(KEY), Err(ComError::ServiceNotFound));
    }
}

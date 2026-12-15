//! The console's firewall and intrusion detection demo: probes are judged by the firewall, and
//! what it drops or flags, wrong diagnostic keys and corrupted raw data frames become security
//! events that the IdsM filters and qualifies.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ap_core::Clock;
use ap_core::json::Json;
use ap_fw::{Action, Direction, Firewall, Packet, Protocol};
use ap_idsm::{EventType, FilterChain, IdsManager, Limits, QualifiedEvent, ReportingMode};
use ap_log::Logger;

/// A packet the firewall dropped by default.
pub(crate) const FW_PACKET_DROPPED: u16 = 0x8001;
/// A packet that matched a rule marked for reporting.
pub(crate) const FW_FORBIDDEN_SERVICE: u16 = 0x8002;
/// A wrong key in `SecurityAccess`.
pub(crate) const UDS_INVALID_KEY: u16 = 0x8003;
/// A raw data frame failed its checksum.
pub(crate) const RDS_INTEGRITY: u16 = 0x8004;
/// The self-supervised CAN intrusion detector raised an alarm.
pub(crate) const CAN_ANOMALY: u16 = 0x8005;

const FIREWALL: &str = r#"{"Firewall": {"Initial_state": "Running", "Rule_sets": [
  {"State": "Running", "Inbound_default": "drop", "Outbound_default": "accept", "Rules": [
    {"Name": "someip-sd", "Direction": "in", "Protocol": "udp", "Source": "10.0.0.0/24",
     "Destination_ports": "30490", "Action": "accept"},
    {"Name": "someip", "Direction": "in", "Protocol": "tcp", "Source": "10.0.0.0/24",
     "Destination_ports": "30500-30599", "Action": "accept"},
    {"Name": "telnet", "Direction": "in", "Protocol": "tcp", "Destination_ports": "23",
     "Action": "reject", "Report": true}]},
  {"State": "Workshop", "Inbound_default": "drop", "Outbound_default": "accept", "Rules": [
    {"Name": "someip-sd", "Direction": "in", "Protocol": "udp", "Source": "10.0.0.0/24",
     "Destination_ports": "30490", "Action": "accept"},
    {"Name": "doip", "Direction": "in", "Protocol": "tcp", "Destination_ports": "13400",
     "Action": "accept"},
    {"Name": "telnet", "Direction": "in", "Protocol": "tcp", "Destination_ports": "23",
     "Action": "reject", "Report": true}]}
]}}"#;

const RECENT: usize = 8;

pub(crate) struct Security {
    fw: Firewall,
    idsm: IdsManager,
    recent: VecDeque<QualifiedEvent>,
    log: Logger,
}

fn event(id: u16, name: &str, mode: ReportingMode, filters: FilterChain) -> EventType {
    EventType {
        id,
        name: name.to_owned(),
        mode,
        filters,
    }
}

fn sock(s: &str) -> SocketAddr {
    s.parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)))
}

impl Security {
    pub(crate) fn new(clock: Arc<dyn Clock>, log: Logger) -> Result<Self, String> {
        let types = vec![
            event(
                FW_PACKET_DROPPED,
                "FW_PACKET_DROPPED",
                ReportingMode::Brief,
                FilterChain {
                    aggregation: Some(Duration::from_secs(1)),
                    ..FilterChain::default()
                },
            ),
            event(
                FW_FORBIDDEN_SERVICE,
                "FW_FORBIDDEN_SERVICE",
                ReportingMode::Detailed,
                FilterChain::default(),
            ),
            event(
                UDS_INVALID_KEY,
                "UDS_INVALID_KEY",
                ReportingMode::Detailed,
                FilterChain {
                    threshold: Some((2, Duration::from_secs(60))),
                    ..FilterChain::default()
                },
            ),
            event(
                RDS_INTEGRITY,
                "RDS_INTEGRITY",
                ReportingMode::Detailed,
                FilterChain::default(),
            ),
            event(
                CAN_ANOMALY,
                "CAN_ANOMALY",
                ReportingMode::Detailed,
                FilterChain {
                    aggregation: Some(Duration::from_secs(1)),
                    ..FilterChain::default()
                },
            ),
        ];
        let limits = Limits {
            events: Some((20, Duration::from_secs(10))),
            context_bytes: Some((4096, Duration::from_secs(10))),
        };
        let mut idsm = IdsManager::new(types, limits, clock);
        idsm.set_machine_state("Running");
        Ok(Self {
            fw: Firewall::from_json(FIREWALL)?,
            idsm,
            recent: VecDeque::new(),
            log,
        })
    }

    /// Reports a security event from a sensor.
    pub(crate) fn report(&mut self, id: u16, context: &str) {
        let _ = self.idsm.report(id, context.as_bytes());
    }

    fn judge(&mut self, p: &Packet) -> (Action, Option<String>) {
        let v = self.fw.evaluate(p);
        let context = format!("{} -> {}", p.source, p.destination);
        if v.report {
            self.report(FW_FORBIDDEN_SERVICE, &context);
        } else if v.action != Action::Accept {
            self.report(FW_PACKET_DROPPED, &context);
        }
        (v.action, v.rule)
    }

    /// Sends a test packet (or a port scan) through the firewall.
    pub(crate) fn probe(&mut self, kind: &str) -> Result<String, String> {
        let inbound = |protocol, from: &str, to: &str| Packet {
            direction: Direction::Inbound,
            protocol,
            source: sock(from),
            destination: sock(to),
        };
        let describe = |(action, rule): (Action, Option<String>)| {
            let action = match action {
                Action::Accept => "accepted",
                Action::Drop => "dropped",
                Action::Reject => "rejected",
            };
            match rule {
                Some(r) => format!("{action} by rule {r}"),
                None => format!("{action} (default)"),
            }
        };
        let text = match kind {
            "someip" => {
                let p = inbound(Protocol::Udp, "10.0.0.2:30490", "10.0.0.1:30490");
                format!("SOME/IP-SD from 10.0.0.2: {}", describe(self.judge(&p)))
            }
            "telnet" => {
                let p = inbound(Protocol::Tcp, "192.168.7.7:40000", "10.0.0.1:23");
                format!("telnet from 192.168.7.7: {}", describe(self.judge(&p)))
            }
            "doip" => {
                let p = inbound(Protocol::Tcp, "192.168.7.7:50000", "10.0.0.1:13400");
                format!("DoIP from 192.168.7.7: {}", describe(self.judge(&p)))
            }
            "scan" => {
                let mut dropped = 0;
                for port in 1000..1020u16 {
                    let p = inbound(
                        Protocol::Tcp,
                        "192.168.7.7:41000",
                        &format!("10.0.0.1:{port}"),
                    );
                    if self.judge(&p).0 != Action::Accept {
                        dropped += 1;
                    }
                }
                format!("port scan from 192.168.7.7: {dropped} of 20 packets dropped")
            }
            _ => return Err(format!("unknown probe `{kind}`")),
        };
        self.log.info(format_args!("firewall: {text}"));
        Ok(text)
    }

    /// Switches the firewall's rule set and the IdsM machine state.
    pub(crate) fn set_state(&mut self, state: &str) -> Result<String, String> {
        self.fw.set_state(state)?;
        self.idsm.set_machine_state(state);
        self.log.info(format_args!(
            "firewall: rule set of machine state {state} active"
        ));
        Ok(format!("firewall state {state}"))
    }

    /// Collects qualified events; call regularly.
    pub(crate) fn tick(&mut self) {
        for q in self.idsm.poll() {
            let context = String::from_utf8_lossy(&q.context);
            self.log.warn(format_args!(
                "IdsM: qualified security event {} x{}{}",
                q.name,
                q.count,
                if context.is_empty() {
                    String::new()
                } else {
                    format!(" ({context})")
                }
            ));
            self.recent.push_front(q);
            self.recent.truncate(RECENT);
        }
    }

    pub(crate) fn firewall_json(&self) -> Json {
        let rules = self
            .fw
            .active_rules()
            .map(|s| {
                s.rules
                    .iter()
                    .map(|r| {
                        let action = match r.action {
                            Action::Accept => "accept",
                            Action::Drop => "drop",
                            Action::Reject => "reject",
                        };
                        Json::object([
                            ("name", Json::from(r.name.as_str())),
                            ("action", Json::from(action)),
                            (
                                "hits",
                                Json::from(
                                    u32::try_from(
                                        self.fw.hits().get(&r.name).copied().unwrap_or(0),
                                    )
                                    .unwrap_or(u32::MAX),
                                ),
                            ),
                        ])
                    })
                    .collect()
            })
            .unwrap_or_default();
        Json::object([
            ("state", Json::from(self.fw.state())),
            (
                "dropped",
                Json::from(u32::try_from(self.fw.dropped()).unwrap_or(u32::MAX)),
            ),
            ("rules", Json::Array(rules)),
            ("nft", Json::from(self.fw.nftables())),
        ])
    }

    pub(crate) fn idsm_json(&self) -> Json {
        let events = self
            .recent
            .iter()
            .map(|q| {
                Json::object([
                    ("name", Json::from(q.name.as_str())),
                    ("count", Json::from(q.count)),
                    (
                        "context",
                        Json::from(String::from_utf8_lossy(&q.context).into_owned()),
                    ),
                ])
            })
            .collect();
        let stats = self
            .idsm
            .event_types()
            .filter_map(|t| {
                let s = self.idsm.statistics(t.id)?;
                let n = |v: u64| Json::from(u32::try_from(v).unwrap_or(u32::MAX));
                Some(Json::object([
                    ("name", Json::from(t.name.as_str())),
                    ("reported", n(s.reported)),
                    ("qualified", n(s.qualified)),
                    ("dropped", n(s.dropped)),
                ]))
            })
            .collect();
        Json::object([
            ("events", Json::Array(events)),
            ("stats", Json::Array(stats)),
        ])
    }
}

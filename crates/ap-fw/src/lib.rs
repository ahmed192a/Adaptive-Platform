//! Firewall (AUTOSAR AP R25-11).
//!
//! A [`Firewall`] holds one [`RuleSet`] per machine state and switches between them when the
//! state changes, so for example diagnostics ports are only open in a workshop state. Packets are
//! judged statefully: the first matching rule decides, replies to accepted flows pass without a
//! rule, and rules can ask for a security event to be reported to intrusion detection when they
//! match.
//!
//! The same model drives the kernel: [`Firewall::nftables`] renders the active rule set as an
//! `nft -f` script, while [`Firewall::evaluate`] judges packets in user space (for testing rules
//! and for a demo without root).
//!
//! The configuration is JSON:
//!
//! ```json
//! {"Firewall": {"Initial_state": "Running", "Rule_sets": [
//!   {"State": "Running", "Inbound_default": "drop", "Outbound_default": "accept",
//!    "Rules": [{"Name": "someip-sd", "Direction": "in", "Protocol": "udp",
//!               "Source": "10.0.0.0/24", "Destination_ports": "30490", "Action": "accept"},
//!              {"Name": "telnet", "Direction": "in", "Protocol": "tcp",
//!               "Destination_ports": "23", "Action": "drop", "Report": true}]}]}}
//! ```

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;

use ap_core::json::Json;

/// Traffic direction seen from this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Received.
    Inbound,
    /// Sent.
    Outbound,
}

/// Transport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
    /// ICMP (no ports).
    Icmp,
}

/// What happens to a matching packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Let it pass.
    Accept,
    /// Discard it silently.
    Drop,
    /// Discard it and tell the sender.
    Reject,
}

/// An address block such as `10.0.0.0/24` or `fd00::/8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Parses `addr/prefix` or a single address.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (addr, prefix) = text.split_once('/').unwrap_or((text, ""));
        let addr: IpAddr = addr.parse().map_err(|_| format!("bad address `{text}`"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = if prefix.is_empty() {
            max
        } else {
            prefix
                .parse()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("bad prefix in `{text}`"))?
        };
        Ok(Self { addr, prefix })
    }

    /// Whether `ip` lies in the block.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        let bits = |a: IpAddr| -> (u128, u32) {
            match a {
                IpAddr::V4(v) => (u128::from(u32::from(v)), 32),
                IpAddr::V6(v) => (u128::from(v), 128),
            }
        };
        let ((net, width), (host, host_width)) = (bits(self.addr), bits(ip));
        if width != host_width {
            return false;
        }
        let shift = width - u32::from(self.prefix);
        if shift >= 128 {
            return true;
        }
        (net >> shift) == (host >> shift)
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// One rule; unset fields match anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Name, used in counters, logs and the nftables comment.
    pub name: String,
    /// Direction.
    pub direction: Direction,
    /// Protocol (`None`: any).
    pub protocol: Option<Protocol>,
    /// Source address block.
    pub source: Option<Cidr>,
    /// Destination address block.
    pub destination: Option<Cidr>,
    /// Destination ports.
    pub destination_ports: Option<RangeInclusive<u16>>,
    /// The verdict.
    pub action: Action,
    /// Report a security event when the rule matches.
    pub report: bool,
}

/// The rules of one machine state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSet {
    /// Machine state the set belongs to.
    pub state: String,
    /// Rules in priority order.
    pub rules: Vec<Rule>,
    /// Verdict for inbound packets no rule matches.
    pub inbound_default: Action,
    /// Verdict for outbound packets no rule matches.
    pub outbound_default: Action,
}

/// A packet to judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    /// Direction.
    pub direction: Direction,
    /// Protocol.
    pub protocol: Protocol,
    /// Sender.
    pub source: SocketAddr,
    /// Receiver.
    pub destination: SocketAddr,
}

/// The decision for a packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// What to do.
    pub action: Action,
    /// The rule that decided; `None` for the default or an established flow.
    pub rule: Option<String>,
    /// The packet belongs to a flow already accepted.
    pub established: bool,
    /// A security event should be reported.
    pub report: bool,
}

type Flow = (Protocol, SocketAddr, SocketAddr);

/// The firewall.
#[derive(Debug, Clone)]
pub struct Firewall {
    sets: BTreeMap<String, RuleSet>,
    active: String,
    flows: HashSet<Flow>,
    hits: BTreeMap<String, u64>,
    dropped: u64,
}

impl Firewall {
    /// A firewall with `sets`, starting in `initial`.
    pub fn new(sets: Vec<RuleSet>, initial: &str) -> Result<Self, String> {
        let sets: BTreeMap<String, RuleSet> =
            sets.into_iter().map(|s| (s.state.clone(), s)).collect();
        if !sets.contains_key(initial) {
            return Err(format!("no rule set for the initial state `{initial}`"));
        }
        Ok(Self {
            sets,
            active: initial.to_owned(),
            flows: HashSet::new(),
            hits: BTreeMap::new(),
            dropped: 0,
        })
    }

    /// Parses the JSON configuration.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let root = Json::parse(text).map_err(|e| e.to_string())?;
        let fw = root.get("Firewall").ok_or("`Firewall` is missing")?;
        let initial = fw
            .get("Initial_state")
            .and_then(Json::as_str)
            .ok_or("`Initial_state` is missing")?;
        let mut sets = Vec::new();
        for s in fw
            .get("Rule_sets")
            .and_then(Json::as_array)
            .ok_or("`Rule_sets` is missing")?
        {
            sets.push(parse_set(s)?);
        }
        Self::new(sets, initial)
    }

    /// The active machine state.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.active
    }

    /// The active rule set.
    #[must_use]
    pub fn active_rules(&self) -> Option<&RuleSet> {
        self.sets.get(&self.active)
    }

    /// Switches to the rule set of `state`; established flows are forgotten, so the new rules
    /// apply to every connection from now on.
    pub fn set_state(&mut self, state: &str) -> Result<(), String> {
        if !self.sets.contains_key(state) {
            return Err(format!("no rule set for state `{state}`"));
        }
        state.clone_into(&mut self.active);
        self.flows.clear();
        Ok(())
    }

    /// Judges `p`.
    pub fn evaluate(&mut self, p: &Packet) -> Verdict {
        let reply: Flow = (p.protocol, p.destination, p.source);
        if self.flows.contains(&reply)
            || self.flows.contains(&(p.protocol, p.source, p.destination))
        {
            return Verdict {
                action: Action::Accept,
                rule: None,
                established: true,
                report: false,
            };
        }
        let Some(set) = self.sets.get(&self.active) else {
            self.dropped += 1;
            return Verdict {
                action: Action::Drop,
                rule: None,
                established: false,
                report: false,
            };
        };
        let rule = set.rules.iter().find(|r| matches(r, p));
        let action = rule.map_or(
            match p.direction {
                Direction::Inbound => set.inbound_default,
                Direction::Outbound => set.outbound_default,
            },
            |r| r.action,
        );
        let verdict = Verdict {
            action,
            rule: rule.map(|r| r.name.clone()),
            established: false,
            report: rule.is_some_and(|r| r.report),
        };
        if let Some(name) = &verdict.rule {
            *self.hits.entry(name.clone()).or_default() += 1;
        }
        if action == Action::Accept {
            if p.protocol != Protocol::Icmp {
                self.flows.insert((p.protocol, p.source, p.destination));
            }
        } else {
            self.dropped += 1;
        }
        verdict
    }

    /// Matches per rule name.
    #[must_use]
    pub fn hits(&self) -> &BTreeMap<String, u64> {
        &self.hits
    }

    /// Packets dropped or rejected so far.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The active rule set as an `nft -f` script (table `inet ap_firewall`).
    #[must_use]
    pub fn nftables(&self) -> String {
        let mut out = String::from(
            "table inet ap_firewall\ndelete table inet ap_firewall\ntable inet ap_firewall {\n",
        );
        let Some(set) = self.sets.get(&self.active) else {
            return out + "}\n";
        };
        for (chain, hook, direction, default) in [
            ("input", "input", Direction::Inbound, set.inbound_default),
            (
                "output",
                "output",
                Direction::Outbound,
                set.outbound_default,
            ),
        ] {
            let _ = writeln!(out, "  chain {chain} {{");
            let _ = writeln!(
                out,
                "    type filter hook {hook} priority 0; policy {};",
                nft_action(default)
            );
            out.push_str("    ct state established,related accept\n");
            for r in set.rules.iter().filter(|r| r.direction == direction) {
                out.push_str("    ");
                out.push_str(&nft_rule(r));
                out.push('\n');
            }
            out.push_str("  }\n");
        }
        out.push_str("}\n");
        out
    }
}

fn family(c: &Cidr) -> &'static str {
    if c.addr.is_ipv4() { "ip" } else { "ip6" }
}

fn nft_action(a: Action) -> &'static str {
    match a {
        Action::Accept => "accept",
        Action::Drop | Action::Reject => "drop",
    }
}

fn nft_rule(r: &Rule) -> String {
    let mut parts = Vec::new();
    if let Some(s) = &r.source {
        parts.push(format!("{} saddr {s}", family(s)));
    }
    if let Some(d) = &r.destination {
        parts.push(format!("{} daddr {d}", family(d)));
    }
    match (r.protocol, &r.destination_ports) {
        (Some(Protocol::Tcp), Some(range)) => parts.push(format!("tcp dport {}", port_text(range))),
        (Some(Protocol::Udp), Some(range)) => parts.push(format!("udp dport {}", port_text(range))),
        (Some(Protocol::Tcp), None) => parts.push("meta l4proto tcp".into()),
        (Some(Protocol::Udp), None) => parts.push("meta l4proto udp".into()),
        (Some(Protocol::Icmp), _) => parts.push("meta l4proto { icmp, ipv6-icmp }".into()),
        (None, Some(range)) => parts.push(format!("th dport {}", port_text(range))),
        (None, None) => {}
    }
    if r.report {
        parts.push(format!("log prefix \"ap-fw {}: \"", r.name));
    }
    parts.push(
        match r.action {
            Action::Accept => "accept",
            Action::Drop => "drop",
            Action::Reject => "reject",
        }
        .to_owned(),
    );
    parts.push(format!("comment \"{}\"", r.name.replace('"', "'")));
    parts.join(" ")
}

fn port_text(p: &RangeInclusive<u16>) -> String {
    if p.start() == p.end() {
        p.start().to_string()
    } else {
        format!("{}-{}", p.start(), p.end())
    }
}

fn matches(r: &Rule, p: &Packet) -> bool {
    r.direction == p.direction
        && r.protocol.is_none_or(|proto| proto == p.protocol)
        && r.source.is_none_or(|c| c.contains(p.source.ip()))
        && r.destination.is_none_or(|c| c.contains(p.destination.ip()))
        && r.destination_ports.as_ref().is_none_or(|ports| {
            p.protocol != Protocol::Icmp && ports.contains(&p.destination.port())
        })
}

fn parse_action(v: Option<&Json>, what: &str) -> Result<Action, String> {
    match v.and_then(Json::as_str) {
        Some("accept") => Ok(Action::Accept),
        Some("drop") => Ok(Action::Drop),
        Some("reject") => Ok(Action::Reject),
        _ => Err(format!("{what} must be accept, drop or reject")),
    }
}

fn parse_ports(text: &str) -> Result<RangeInclusive<u16>, String> {
    let (a, b) = text.split_once('-').unwrap_or((text, text));
    let (a, b): (u16, u16) = (
        a.trim().parse().map_err(|_| format!("bad port `{text}`"))?,
        b.trim().parse().map_err(|_| format!("bad port `{text}`"))?,
    );
    if a > b {
        return Err(format!("bad port range `{text}`"));
    }
    Ok(a..=b)
}

fn parse_set(s: &Json) -> Result<RuleSet, String> {
    let state = s
        .get("State")
        .and_then(Json::as_str)
        .ok_or("a rule set needs a `State`")?
        .to_owned();
    let mut rules = Vec::new();
    for r in s.get("Rules").and_then(Json::as_array).unwrap_or_default() {
        let name = r
            .get("Name")
            .and_then(Json::as_str)
            .ok_or("a rule needs a `Name`")?
            .to_owned();
        let what = format!("rule `{name}`");
        let direction = match r.get("Direction").and_then(Json::as_str) {
            Some("in") => Direction::Inbound,
            Some("out") => Direction::Outbound,
            _ => return Err(format!("{what}: `Direction` must be in or out")),
        };
        let protocol = match r.get("Protocol").and_then(Json::as_str) {
            None | Some("any") => None,
            Some("tcp") => Some(Protocol::Tcp),
            Some("udp") => Some(Protocol::Udp),
            Some("icmp") => Some(Protocol::Icmp),
            Some(other) => return Err(format!("{what}: unknown protocol `{other}`")),
        };
        let cidr = |key: &str| -> Result<Option<Cidr>, String> {
            r.get(key)
                .map(|v| {
                    v.as_str()
                        .ok_or_else(|| format!("{what}: `{key}` must be a string"))
                        .and_then(Cidr::parse)
                })
                .transpose()
        };
        let destination_ports = r
            .get("Destination_ports")
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| format!("{what}: ports must be a string"))
                    .and_then(parse_ports)
            })
            .transpose()?;
        if protocol == Some(Protocol::Icmp) && destination_ports.is_some() {
            return Err(format!("{what}: ICMP has no ports"));
        }
        rules.push(Rule {
            direction,
            protocol,
            source: cidr("Source")?,
            destination: cidr("Destination")?,
            destination_ports,
            action: parse_action(r.get("Action"), &format!("{what}: `Action`"))?,
            report: r.get("Report").and_then(Json::as_bool).unwrap_or(false),
            name,
        });
    }
    Ok(RuleSet {
        inbound_default: parse_action(
            s.get("Inbound_default"),
            &format!("`{state}`: `Inbound_default`"),
        )?,
        outbound_default: parse_action(
            s.get("Outbound_default"),
            &format!("`{state}`: `Outbound_default`"),
        )?,
        state,
        rules,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"{"Firewall": {"Initial_state": "Running", "Rule_sets": [
      {"State": "Running", "Inbound_default": "drop", "Outbound_default": "accept", "Rules": [
        {"Name": "someip-sd", "Direction": "in", "Protocol": "udp", "Source": "10.0.0.0/24",
         "Destination_ports": "30490", "Action": "accept"},
        {"Name": "someip", "Direction": "in", "Protocol": "tcp", "Source": "10.0.0.0/24",
         "Destination_ports": "30500-30599", "Action": "accept"},
        {"Name": "telnet", "Direction": "in", "Protocol": "tcp", "Destination_ports": "23",
         "Action": "reject", "Report": true},
        {"Name": "ping", "Direction": "in", "Protocol": "icmp", "Action": "accept"}]},
      {"State": "Workshop", "Inbound_default": "drop", "Outbound_default": "accept", "Rules": [
        {"Name": "doip", "Direction": "in", "Protocol": "tcp", "Destination_ports": "13400",
         "Action": "accept"}]}
    ]}}"#;

    fn sock(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn inbound(proto: Protocol, from: &str, to: &str) -> Packet {
        Packet {
            direction: Direction::Inbound,
            protocol: proto,
            source: sock(from),
            destination: sock(to),
        }
    }

    #[test]
    fn cidr_blocks() {
        let c = Cidr::parse("10.0.0.0/24").unwrap();
        assert!(c.contains("10.0.0.77".parse().unwrap()));
        assert!(!c.contains("10.0.1.1".parse().unwrap()));
        assert!(!c.contains("::1".parse().unwrap()));
        assert!(
            Cidr::parse("0.0.0.0/0")
                .unwrap()
                .contains("8.8.8.8".parse().unwrap())
        );
        assert!(
            Cidr::parse("fd00::/8")
                .unwrap()
                .contains("fd12::1".parse().unwrap())
        );
        assert!(
            Cidr::parse("192.168.1.5")
                .unwrap()
                .contains("192.168.1.5".parse().unwrap())
        );
        assert!(Cidr::parse("10.0.0.0/33").is_err());
        assert!(Cidr::parse("ten").is_err());
    }

    #[test]
    fn first_matching_rule_decides_and_defaults_apply() {
        let mut fw = Firewall::from_json(CONFIG).unwrap();
        let sd = fw.evaluate(&inbound(Protocol::Udp, "10.0.0.2:30490", "10.0.0.1:30490"));
        assert_eq!(
            (sd.action, sd.rule.as_deref()),
            (Action::Accept, Some("someip-sd"))
        );
        let outsider = fw.evaluate(&inbound(
            Protocol::Udp,
            "192.168.7.7:30490",
            "10.0.0.1:30490",
        ));
        assert_eq!(
            (outsider.action, outsider.rule),
            (Action::Drop, None),
            "default drop"
        );
        let telnet = fw.evaluate(&inbound(Protocol::Tcp, "192.168.7.7:40000", "10.0.0.1:23"));
        assert_eq!(telnet.action, Action::Reject);
        assert!(telnet.report, "the telnet rule reports a security event");
        let ping = fw.evaluate(&inbound(Protocol::Icmp, "192.168.7.7:0", "10.0.0.1:0"));
        assert_eq!(ping.action, Action::Accept);
        let range = fw.evaluate(&inbound(Protocol::Tcp, "10.0.0.9:5000", "10.0.0.1:30555"));
        assert_eq!(range.rule.as_deref(), Some("someip"));
        assert_eq!(fw.hits()["someip-sd"], 1);
        assert_eq!(fw.dropped(), 2);
    }

    #[test]
    fn replies_to_accepted_flows_pass() {
        let mut fw = Firewall::from_json(CONFIG).unwrap();
        let out = Packet {
            direction: Direction::Outbound,
            protocol: Protocol::Tcp,
            source: sock("10.0.0.1:41000"),
            destination: sock("93.184.216.34:443"),
        };
        assert_eq!(
            fw.evaluate(&out).action,
            Action::Accept,
            "outbound default accept"
        );
        let reply = inbound(Protocol::Tcp, "93.184.216.34:443", "10.0.0.1:41000");
        let v = fw.evaluate(&reply);
        assert!(v.established && v.action == Action::Accept);
        let unsolicited = inbound(Protocol::Tcp, "93.184.216.34:443", "10.0.0.1:41001");
        assert_eq!(fw.evaluate(&unsolicited).action, Action::Drop);
    }

    #[test]
    fn rule_sets_follow_the_machine_state() {
        let mut fw = Firewall::from_json(CONFIG).unwrap();
        let doip = inbound(Protocol::Tcp, "192.168.7.7:50000", "10.0.0.1:13400");
        assert_eq!(
            fw.evaluate(&doip).action,
            Action::Drop,
            "no diagnostics in Running"
        );
        fw.set_state("Workshop").unwrap();
        assert_eq!(fw.state(), "Workshop");
        assert_eq!(fw.evaluate(&doip).action, Action::Accept);
        fw.set_state("Running").unwrap();
        assert_eq!(
            fw.evaluate(&doip).action,
            Action::Drop,
            "the flow is forgotten on a switch"
        );
        assert!(fw.set_state("Flying").is_err());
        assert!(Firewall::new(Vec::new(), "Running").is_err());
    }

    #[test]
    fn nftables_script() {
        let fw = Firewall::from_json(CONFIG).unwrap();
        let script = fw.nftables();
        assert!(script.starts_with("table inet ap_firewall\ndelete table inet ap_firewall\n"));
        assert!(script.contains("type filter hook input priority 0; policy drop;"));
        assert!(script.contains("type filter hook output priority 0; policy accept;"));
        assert!(
            script.contains("ip saddr 10.0.0.0/24 udp dport 30490 accept comment \"someip-sd\"")
        );
        assert!(script.contains("tcp dport 30500-30599 accept"));
        assert!(
            script.contains("tcp dport 23 log prefix \"ap-fw telnet: \" reject comment \"telnet\"")
        );
        assert!(script.contains("meta l4proto { icmp, ipv6-icmp } accept"));
    }

    #[test]
    fn configuration_errors() {
        for (bad, why) in [
            (
                CONFIG.replace(
                    "\"in\", \"Protocol\": \"udp\"",
                    "\"sideways\", \"Protocol\": \"udp\"",
                ),
                "Direction",
            ),
            (CONFIG.replace("\"30490\"", "\"30490-1\""), "port range"),
            (
                CONFIG.replace(
                    "\"10.0.0.0/24\",\n         \"Destination_ports\": \"30490\"",
                    "\"10.0.0.0/99\",\n         \"Destination_ports\": \"30490\"",
                ),
                "prefix",
            ),
            (
                CONFIG.replace("\"Action\": \"reject\"", "\"Action\": \"maybe\""),
                "Action",
            ),
            (
                CONFIG.replace(
                    "\"icmp\", \"Action\"",
                    "\"icmp\", \"Destination_ports\": \"1\", \"Action\"",
                ),
                "ICMP",
            ),
            (
                CONFIG.replace(
                    "\"Initial_state\": \"Running\"",
                    "\"Initial_state\": \"Parked\"",
                ),
                "initial",
            ),
            ("{}".to_owned(), "Firewall"),
        ] {
            let err = Firewall::from_json(&bad).unwrap_err();
            assert!(err.contains(why), "{err}");
        }
    }
}

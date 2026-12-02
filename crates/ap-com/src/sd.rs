//! SOME/IP Service Discovery (SOME/IP-SD) messages.

use std::net::Ipv4Addr;

use crate::ComError;
use crate::message::{Header, Message, MessageType, ReturnCode};
use crate::wire::{MAX_ITEM_LEN, Reader, Writer};

/// Service id of all SD messages.
pub const SD_SERVICE_ID: u16 = 0xFFFF;
/// Method id of all SD messages.
pub const SD_METHOD_ID: u16 = 0x8100;
/// TTL value meaning "until the next reboot".
pub const TTL_INFINITE: u32 = 0x00FF_FFFF;

const ENTRY_LEN: usize = 16;
const FLAG_REBOOT: u8 = 0x80;
const FLAG_UNICAST: u8 = 0x40;

/// Kind of an SD entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// Looking for a service.
    FindService,
    /// Offering a service (TTL 0 withdraws the offer).
    OfferService,
    /// Subscribing to an event group (TTL 0 unsubscribes).
    SubscribeEventgroup,
    /// Acknowledging a subscription (TTL 0 is a negative acknowledgement).
    SubscribeEventgroupAck,
}

impl EntryKind {
    fn to_u8(self) -> u8 {
        match self {
            Self::FindService => 0x00,
            Self::OfferService => 0x01,
            Self::SubscribeEventgroup => 0x06,
            Self::SubscribeEventgroupAck => 0x07,
        }
    }

    fn from_u8(v: u8) -> Result<Self, ComError> {
        Ok(match v {
            0x00 => Self::FindService,
            0x01 => Self::OfferService,
            0x06 => Self::SubscribeEventgroup,
            0x07 => Self::SubscribeEventgroupAck,
            _ => return Err(ComError::InvalidField("entry type")),
        })
    }

    fn is_service_entry(self) -> bool {
        matches!(self, Self::FindService | Self::OfferService)
    }
}

/// The last four bytes of an entry, whose meaning depends on the kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryData {
    /// Service entries carry the minor version.
    Service {
        /// Minor version of the service interface.
        minor_version: u32,
    },
    /// Event group entries carry a counter and the event group id.
    Eventgroup {
        /// Distinguishes subscriptions of the same event group (4 bits).
        counter: u8,
        /// Event group id.
        eventgroup_id: u16,
    },
}

/// One SD entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Entry kind.
    pub kind: EntryKind,
    /// Index of the first option of the first option run.
    pub first_option: u8,
    /// Index of the first option of the second option run.
    pub second_option: u8,
    /// Number of options in the first run (4 bits).
    pub first_count: u8,
    /// Number of options in the second run (4 bits).
    pub second_count: u8,
    /// Service id.
    pub service_id: u16,
    /// Instance id.
    pub instance_id: u16,
    /// Major version of the service interface.
    pub major_version: u8,
    /// Time to live in seconds (24 bits).
    pub ttl: u32,
    /// Kind specific data.
    pub data: EntryData,
}

impl Entry {
    /// An `OfferService` entry referencing `option_count` options starting at `first_option`.
    #[must_use]
    pub fn offer(
        service_id: u16,
        instance_id: u16,
        major_version: u8,
        minor_version: u32,
        ttl: u32,
        first_option: u8,
        option_count: u8,
    ) -> Self {
        Self {
            kind: EntryKind::OfferService,
            first_option,
            second_option: 0,
            first_count: option_count,
            second_count: 0,
            service_id,
            instance_id,
            major_version,
            ttl,
            data: EntryData::Service { minor_version },
        }
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self, ComError> {
        let kind = EntryKind::from_u8(r.u8()?)?;
        let first_option = r.u8()?;
        let second_option = r.u8()?;
        let counts = r.u8()?;
        let service_id = r.u16()?;
        let instance_id = r.u16()?;
        let major_version = r.u8()?;
        let ttl = r.u24()?;
        let data = if kind.is_service_entry() {
            EntryData::Service {
                minor_version: r.u32()?,
            }
        } else {
            let _reserved = r.u8()?;
            let counter = r.u8()? & 0x0F;
            EntryData::Eventgroup {
                counter,
                eventgroup_id: r.u16()?,
            }
        };
        Ok(Self {
            kind,
            first_option,
            second_option,
            first_count: counts >> 4,
            second_count: counts & 0x0F,
            service_id,
            instance_id,
            major_version,
            ttl,
            data,
        })
    }

    fn encode(&self, w: &mut Writer) {
        w.u8(self.kind.to_u8());
        w.u8(self.first_option);
        w.u8(self.second_option);
        w.u8((self.first_count & 0x0F) << 4 | (self.second_count & 0x0F));
        w.u16(self.service_id);
        w.u16(self.instance_id);
        w.u8(self.major_version);
        w.u24(self.ttl);
        match self.data {
            EntryData::Service { minor_version } => w.u32(minor_version),
            EntryData::Eventgroup {
                counter,
                eventgroup_id,
            } => {
                w.u8(0);
                w.u8(counter & 0x0F);
                w.u16(eventgroup_id);
            }
        }
    }
}

/// Transport protocol of an endpoint option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L4Protocol {
    /// TCP (0x06).
    Tcp,
    /// UDP (0x11).
    Udp,
}

/// One SD option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdOption {
    /// IPv4 unicast endpoint (type 0x04).
    Ipv4Endpoint {
        /// Address.
        addr: Ipv4Addr,
        /// Transport protocol.
        protocol: L4Protocol,
        /// Port.
        port: u16,
    },
    /// An option type this implementation does not interpret; kept so entries that reference it
    /// by index stay valid, and so it survives re-encoding.
    Unknown {
        /// Option type.
        kind: u8,
        /// Flags / reserved byte.
        flags: u8,
        /// Raw option data.
        data: Vec<u8>,
    },
}

const OPT_IPV4_ENDPOINT: u8 = 0x04;

impl SdOption {
    fn decode(r: &mut Reader<'_>) -> Result<Self, ComError> {
        let length = usize::from(r.u16()?);
        let kind = r.u8()?;
        let mut body = Reader::new(r.take(length)?);
        let flags = body.u8()?; // every option has at least the reserved/flags byte
        if kind == OPT_IPV4_ENDPOINT {
            if length != 9 {
                return Err(ComError::InvalidLength);
            }
            let addr = Ipv4Addr::from(body.array::<4>()?);
            let _reserved = body.u8()?;
            let protocol = match body.u8()? {
                0x06 => L4Protocol::Tcp,
                0x11 => L4Protocol::Udp,
                _ => return Err(ComError::InvalidField("l4 protocol")),
            };
            let port = body.u16()?;
            Ok(Self::Ipv4Endpoint {
                addr,
                protocol,
                port,
            })
        } else {
            Ok(Self::Unknown {
                kind,
                flags,
                data: body.take(body.remaining())?.to_vec(),
            })
        }
    }

    fn encode(&self, w: &mut Writer) -> Result<(), ComError> {
        match self {
            Self::Ipv4Endpoint {
                addr,
                protocol,
                port,
            } => {
                w.u16(9);
                w.u8(OPT_IPV4_ENDPOINT);
                w.u8(0);
                w.raw(&addr.octets());
                w.u8(0);
                w.u8(match protocol {
                    L4Protocol::Tcp => 0x06,
                    L4Protocol::Udp => 0x11,
                });
                w.u16(*port);
            }
            Self::Unknown { kind, flags, data } => {
                let length = u16::try_from(data.len() + 1).map_err(|_| ComError::InvalidLength)?;
                w.u16(length);
                w.u8(*kind);
                w.u8(*flags);
                w.raw(data);
            }
        }
        Ok(())
    }
}

/// A decoded SD message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SdMessage {
    /// Reboot flag: set until the sender's session counter first wraps.
    pub reboot: bool,
    /// Unicast flag: the sender supports unicast SD.
    pub unicast: bool,
    /// Entries.
    pub entries: Vec<Entry>,
    /// Options referenced by the entries.
    pub options: Vec<SdOption>,
}

impl SdMessage {
    /// Decodes an SD payload (the bytes after the SOME/IP header).
    pub fn decode(payload: &[u8]) -> Result<Self, ComError> {
        let mut r = Reader::new(payload);
        let flags = r.u8()?;
        r.take(3)?; // reserved
        let entries_len = r.length()?;
        if entries_len % ENTRY_LEN != 0 {
            return Err(ComError::InvalidLength);
        }
        let mut er = Reader::new(r.take(entries_len)?);
        let mut entries = Vec::with_capacity(entries_len / ENTRY_LEN);
        while !er.is_empty() {
            entries.push(Entry::decode(&mut er)?);
        }
        let options_len = r.length()?;
        let mut or = Reader::new(r.take(options_len)?);
        let mut options = Vec::new();
        while !or.is_empty() {
            options.push(SdOption::decode(&mut or)?);
        }
        r.finish()?;

        let msg = Self {
            reboot: flags & FLAG_REBOOT != 0,
            unicast: flags & FLAG_UNICAST != 0,
            entries,
            options,
        };
        msg.check_option_references()?;
        Ok(msg)
    }

    fn check_option_references(&self) -> Result<(), ComError> {
        let n = self.options.len();
        for e in &self.entries {
            let runs = [
                (e.first_option, e.first_count),
                (e.second_option, e.second_count),
            ];
            for (start, count) in runs {
                if count > 0 && usize::from(start) + usize::from(count) > n {
                    return Err(ComError::InvalidField("option run"));
                }
            }
        }
        Ok(())
    }

    /// The options referenced by `entry` (both runs).
    #[must_use]
    pub fn options_of(&self, entry: &Entry) -> Vec<&SdOption> {
        let run = |start: u8, count: u8| {
            self.options
                .iter()
                .skip(usize::from(start))
                .take(usize::from(count))
        };
        run(entry.first_option, entry.first_count)
            .chain(run(entry.second_option, entry.second_count))
            .collect()
    }

    /// Encodes the SD payload.
    pub fn encode(&self) -> Result<Vec<u8>, ComError> {
        let mut w = Writer::new();
        w.u8(
            if self.reboot { FLAG_REBOOT } else { 0 } | if self.unicast { FLAG_UNICAST } else { 0 }
        );
        w.raw(&[0, 0, 0]);
        let entries_len = self.entries.len() * ENTRY_LEN;
        if entries_len > MAX_ITEM_LEN {
            return Err(ComError::InvalidLength);
        }
        w.u32(u32::try_from(entries_len).map_err(|_| ComError::InvalidLength)?);
        for e in &self.entries {
            e.encode(&mut w);
        }
        let mut ow = Writer::new();
        for o in &self.options {
            o.encode(&mut ow)?;
        }
        w.bytes(ow.as_slice())?;
        Ok(w.into_bytes())
    }

    /// Wraps the SD payload in a SOME/IP message with the fixed SD header values.
    pub fn into_message(&self, session_id: u16) -> Result<Message, ComError> {
        Ok(Message {
            header: Header {
                service_id: SD_SERVICE_ID,
                method_id: SD_METHOD_ID,
                client_id: 0,
                session_id,
                interface_version: 1,
                message_type: MessageType::Notification,
                return_code: ReturnCode::Ok,
            },
            payload: self.encode()?,
        })
    }

    /// Decodes an SD message from a full SOME/IP message, checking the SD header values.
    pub fn from_message(msg: &Message) -> Result<Self, ComError> {
        let h = &msg.header;
        if h.service_id != SD_SERVICE_ID || h.method_id != SD_METHOD_ID {
            return Err(ComError::InvalidField("sd message id"));
        }
        Self::decode(&msg.payload)
    }
}

/// Detects a reboot of a remote SD participant from its reboot flag and session id.
///
/// A peer rebooted if its reboot flag goes from 0 to 1, or stays 1 while the session id does not
/// increase.
#[derive(Debug, Default)]
pub struct RebootDetector {
    last: std::collections::HashMap<Ipv4Addr, (bool, u16)>,
}

impl RebootDetector {
    /// An empty detector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the latest message of `peer` and returns whether it indicates a reboot.
    pub fn observe(&mut self, peer: Ipv4Addr, reboot: bool, session_id: u16) -> bool {
        match self.last.insert(peer, (reboot, session_id)) {
            None => false,
            Some((prev_reboot, prev_session)) => {
                reboot && (!prev_reboot || session_id <= prev_session)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer_message() -> SdMessage {
        SdMessage {
            reboot: true,
            unicast: true,
            entries: vec![Entry::offer(0x1234, 1, 1, 7, 3, 0, 1)],
            options: vec![SdOption::Ipv4Endpoint {
                addr: Ipv4Addr::new(192, 168, 0, 10),
                protocol: L4Protocol::Udp,
                port: 30509,
            }],
        }
    }

    #[test]
    fn roundtrip_through_a_someip_message() {
        let sd = offer_message();
        let wire = sd.into_message(5).unwrap().encode().unwrap();
        let back = SdMessage::from_message(&Message::decode(&wire).unwrap()).unwrap();
        assert_eq!(back, sd);
        assert_eq!(back.options_of(&back.entries[0]).len(), 1);
    }

    #[test]
    fn layout_matches_the_specification() {
        let bytes = offer_message().encode().unwrap();
        assert_eq!(&bytes[..4], [0xC0, 0, 0, 0]); // reboot + unicast flags
        assert_eq!(&bytes[4..8], [0, 0, 0, 16]); // one entry
        assert_eq!(&bytes[8..12], [0x01, 0, 0, 0x10]); // OfferService, 1 option in run 1
        assert_eq!(&bytes[12..16], [0x12, 0x34, 0x00, 0x01]); // service, instance
        assert_eq!(&bytes[16..20], [0x01, 0, 0, 3]); // major, ttl (24 bit)
        assert_eq!(&bytes[20..24], [0, 0, 0, 7]); // minor
        assert_eq!(&bytes[24..28], [0, 0, 0, 12]); // options length
        assert_eq!(&bytes[28..33], [0x00, 0x09, 0x04, 0x00, 192]); // length, type, flags, addr
    }

    #[test]
    fn eventgroup_entries_roundtrip() {
        let sd = SdMessage {
            entries: vec![Entry {
                kind: EntryKind::SubscribeEventgroup,
                first_option: 0,
                second_option: 0,
                first_count: 0,
                second_count: 0,
                service_id: 1,
                instance_id: 2,
                major_version: 3,
                ttl: TTL_INFINITE,
                data: EntryData::Eventgroup {
                    counter: 2,
                    eventgroup_id: 0x0101,
                },
            }],
            ..SdMessage::default()
        };
        assert_eq!(SdMessage::decode(&sd.encode().unwrap()).unwrap(), sd);
    }

    #[test]
    fn unknown_options_survive() {
        let sd = SdMessage {
            options: vec![SdOption::Unknown {
                kind: 0x7F,
                flags: 0x80,
                data: vec![1, 2, 3],
            }],
            ..SdMessage::default()
        };
        assert_eq!(SdMessage::decode(&sd.encode().unwrap()).unwrap(), sd);
    }

    #[test]
    fn rejects_out_of_range_option_runs() {
        let mut sd = offer_message();
        sd.entries[0].first_count = 2; // only one option exists
        let bytes = sd.encode().unwrap();
        assert_eq!(
            SdMessage::decode(&bytes),
            Err(ComError::InvalidField("option run"))
        );
    }

    #[test]
    fn rejects_malformed_payloads() {
        let good = offer_message().encode().unwrap();
        // Entries length not a multiple of 16.
        let mut bad = good.clone();
        bad[7] = 15;
        assert!(SdMessage::decode(&bad).is_err());
        // Every truncation fails cleanly.
        for n in 0..good.len() {
            assert!(SdMessage::decode(&good[..n]).is_err(), "len {n}");
        }
        // Trailing garbage.
        let mut extra = good;
        extra.push(0);
        assert!(SdMessage::decode(&extra).is_err());
    }

    #[test]
    fn wrong_sd_message_id_is_rejected() {
        let mut m = offer_message().into_message(1).unwrap();
        m.header.method_id = 0x0001;
        assert_eq!(
            SdMessage::from_message(&m),
            Err(ComError::InvalidField("sd message id"))
        );
    }

    #[test]
    fn decoder_never_panics_on_arbitrary_bytes() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let len = (next() % 80) as usize;
            let buf: Vec<u8> = (0..len).map(|_| next().to_le_bytes()[0]).collect();
            let _ = SdMessage::decode(&buf);
        }
    }

    #[test]
    fn reboot_detection() {
        let peer = Ipv4Addr::new(10, 0, 0, 1);
        let mut d = RebootDetector::new();
        assert!(!d.observe(peer, true, 1));
        assert!(!d.observe(peer, true, 2));
        assert!(d.observe(peer, true, 1)); // session id went back: rebooted
        assert!(!d.observe(peer, false, 100)); // counter wrapped, flag cleared
        assert!(d.observe(peer, true, 1)); // flag 0 -> 1: rebooted
    }
}

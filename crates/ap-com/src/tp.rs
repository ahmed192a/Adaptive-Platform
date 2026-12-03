//! SOME/IP-TP: segmentation of messages too large for one UDP datagram.
//!
//! A segment is a SOME/IP message whose message type has the TP flag (`0x20`) set, followed by a
//! 4-byte TP header: the segment's offset in the original payload in units of 16 bytes (upper 28
//! bits) and a "more segments" flag (lowest bit). Every segment but the last carries a multiple of
//! 16 payload bytes.

use std::collections::HashMap;

use crate::ComError;
use crate::message::{HEADER_LEN, MAX_MESSAGE_LEN, Message, PROTOCOL_VERSION};
use crate::wire::{Reader, Writer};

/// The TP flag in the message type byte.
pub const TP_FLAG: u8 = 0x20;
/// Default largest segment payload: fits a 1500-byte Ethernet frame with IP, UDP, SOME/IP and TP headers.
pub const DEFAULT_SEGMENT: usize = 1392;

/// Splits `msg` into encoded datagrams of at most `segment` payload bytes (rounded down to a multiple
/// of 16). A message that fits is returned as one ordinary datagram.
pub fn segment(msg: &Message, segment: usize) -> Result<Vec<Vec<u8>>, ComError> {
    let chunk = (segment / 16) * 16;
    if chunk == 0 {
        return Err(ComError::InvalidLength);
    }
    if msg.payload.len() <= chunk {
        return Ok(vec![msg.encode()?]);
    }
    let h = &msg.header;
    let pieces: Vec<&[u8]> = msg.payload.chunks(chunk).collect();
    let mut out = Vec::with_capacity(pieces.len());
    for (i, piece) in pieces.iter().enumerate() {
        let offset = u32::try_from(i * chunk / 16).map_err(|_| ComError::InvalidLength)?;
        let more = u32::from(i + 1 < pieces.len());
        let length = u32::try_from(8 + 4 + piece.len()).map_err(|_| ComError::InvalidLength)?;
        let mut w = Writer::new();
        w.u16(h.service_id);
        w.u16(h.method_id);
        w.u32(length);
        w.u16(h.client_id);
        w.u16(h.session_id);
        w.u8(PROTOCOL_VERSION);
        w.u8(h.interface_version);
        w.u8(h.message_type.to_u8() | TP_FLAG);
        w.u8(h.return_code.to_u8());
        w.u32((offset << 4) | more);
        w.raw(piece);
        out.push(w.into_bytes());
    }
    Ok(out)
}

/// Whether `datagram` is a TP segment.
#[must_use]
pub fn is_segment(datagram: &[u8]) -> bool {
    datagram.get(14).is_some_and(|t| t & TP_FLAG != 0)
}

type Key = (u16, u16, u16, u16);

#[derive(Debug, Default)]
struct Partial {
    data: Vec<u8>,
}

/// Collects segments into complete messages.
#[derive(Debug)]
pub struct Reassembler {
    partial: HashMap<Key, Partial>,
    max_len: usize,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new(MAX_MESSAGE_LEN)
    }
}

impl Reassembler {
    /// A reassembler that refuses messages larger than `max_len` payload bytes.
    #[must_use]
    pub fn new(max_len: usize) -> Self {
        Self {
            partial: HashMap::new(),
            max_len,
        }
    }

    /// Feeds one datagram. Returns the complete message when this datagram finished one (an
    /// ordinary datagram completes immediately), `Ok(None)` while segments are missing.
    ///
    /// Segments must arrive in order; a gap or an overlap discards the message, as SOME/IP-TP
    /// allows.
    pub fn feed(&mut self, datagram: &[u8]) -> Result<Option<Message>, ComError> {
        if !is_segment(datagram) {
            return Message::decode(datagram).map(Some);
        }
        let mut plain = datagram.to_vec();
        if let Some(t) = plain.get_mut(14) {
            *t &= !TP_FLAG;
        }
        let (Some(header), Some(rest)) = (plain.get(..HEADER_LEN), plain.get(HEADER_LEN..)) else {
            return Err(ComError::Truncated);
        };
        let mut r = Reader::new(rest);
        let tp = r.u32()?;
        let piece = r.take(r.remaining())?;
        let offset = usize::try_from(tp >> 4).map_err(|_| ComError::InvalidLength)? * 16;
        let more = tp & 1 == 1;
        // Decode the header through an empty message to validate it.
        let mut hdr = header.to_vec();
        hdr.splice(4..8, 8u32.to_be_bytes());
        let base = Message::decode(&hdr)?;
        let h = base.header;
        let key = (h.service_id, h.method_id, h.client_id, h.session_id);
        if more && piece.len() % 16 != 0 {
            self.partial.remove(&key);
            return Err(ComError::InvalidLength);
        }
        let p = self.partial.entry(key).or_default();
        if offset != p.data.len() || offset + piece.len() > self.max_len {
            self.partial.remove(&key);
            return Err(ComError::InvalidField("segment offset"));
        }
        p.data.extend_from_slice(piece);
        if more {
            return Ok(None);
        }
        let done = self.partial.remove(&key).unwrap_or_default();
        Ok(Some(Message {
            header: h,
            payload: done.data,
        }))
    }

    /// Number of messages waiting for more segments.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.partial.len()
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)] // test data generation
mod tests {
    use super::*;
    use crate::message::{Header, MessageType, ReturnCode};

    fn big(len: usize) -> Message {
        Message {
            header: Header {
                service_id: 0x1234,
                method_id: 0x0001,
                client_id: 1,
                session_id: 9,
                interface_version: 1,
                message_type: MessageType::Request,
                return_code: ReturnCode::Ok,
            },
            payload: (0..len).map(|i| (i % 251) as u8).collect(),
        }
    }

    #[test]
    fn segments_and_reassembles() {
        let msg = big(5000);
        let datagrams = segment(&msg, DEFAULT_SEGMENT).unwrap();
        assert_eq!(datagrams.len(), 4);
        assert!(
            datagrams
                .iter()
                .all(|d| is_segment(d) && d.len() <= 16 + 4 + DEFAULT_SEGMENT)
        );
        assert_eq!(
            &datagrams[1][16..20],
            &((DEFAULT_SEGMENT as u32 / 16) << 4 | 1).to_be_bytes()
        );
        let mut r = Reassembler::default();
        for d in &datagrams[..3] {
            assert_eq!(r.feed(d).unwrap(), None);
        }
        assert_eq!(r.feed(&datagrams[3]).unwrap(), Some(msg));
        assert_eq!(r.pending(), 0);
    }

    #[test]
    fn small_messages_are_not_segmented() {
        let msg = big(100);
        let d = segment(&msg, DEFAULT_SEGMENT).unwrap();
        assert_eq!(d, [msg.encode().unwrap()]);
        assert_eq!(Reassembler::default().feed(&d[0]).unwrap(), Some(msg));
    }

    #[test]
    fn gaps_overlaps_and_oversize_are_rejected() {
        let d = segment(&big(4000), 1024).unwrap();
        let mut r = Reassembler::default();
        r.feed(&d[0]).unwrap();
        assert!(r.feed(&d[2]).is_err(), "gap");
        assert_eq!(r.pending(), 0);
        r.feed(&d[0]).unwrap();
        assert!(r.feed(&d[0]).is_err(), "overlap");
        let mut small = Reassembler::new(2000);
        small.feed(&d[0]).unwrap();
        assert!(small.feed(&d[1]).is_err(), "too large");
        assert!(segment(&big(10), 8).is_err());
    }

    #[test]
    fn interleaved_messages_are_kept_apart() {
        let a = big(3000);
        let mut b = big(3000);
        b.header.session_id = 10;
        b.payload.reverse();
        let (da, db) = (segment(&a, 1024).unwrap(), segment(&b, 1024).unwrap());
        let mut r = Reassembler::default();
        let mut done = Vec::new();
        for (x, y) in da.iter().zip(&db) {
            done.extend(r.feed(x).unwrap());
            done.extend(r.feed(y).unwrap());
        }
        assert_eq!(done, [a, b]);
    }

    #[test]
    fn arbitrary_datagrams_never_panic() {
        let mut r = Reassembler::default();
        let mut x = 0xABCD_EF01_2345_6789u64;
        for _ in 0..5000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 60) as usize;
            let mut d: Vec<u8> = (0..len).map(|i| (x >> (i % 8 * 8)) as u8).collect();
            if let Some(t) = d.get_mut(14) {
                *t |= TP_FLAG;
            }
            let _ = r.feed(&d);
        }
    }
}

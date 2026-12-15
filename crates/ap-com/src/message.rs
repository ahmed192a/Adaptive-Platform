//! The SOME/IP message header and whole messages.

use crate::ComError;
use crate::wire::{Reader, Writer};

/// Size of the SOME/IP header in bytes.
pub const HEADER_LEN: usize = 16;
/// The only protocol version defined by SOME/IP.
pub const PROTOCOL_VERSION: u8 = 1;
/// Largest message accepted from the network (header included).
pub const MAX_MESSAGE_LEN: usize = 1 << 20;

/// Type of a SOME/IP message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    /// A request expecting a response.
    Request,
    /// A fire-and-forget request.
    RequestNoReturn,
    /// An event notification.
    Notification,
    /// A response to a request.
    Response,
    /// An error response.
    Error,
}

impl MessageType {
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Request => 0x00,
            Self::RequestNoReturn => 0x01,
            Self::Notification => 0x02,
            Self::Response => 0x80,
            Self::Error => 0x81,
        }
    }

    fn from_u8(v: u8) -> Result<Self, ComError> {
        Ok(match v {
            0x00 => Self::Request,
            0x01 => Self::RequestNoReturn,
            0x02 => Self::Notification,
            0x80 => Self::Response,
            0x81 => Self::Error,
            _ => return Err(ComError::InvalidField("message type")),
        })
    }
}

/// Return code of a response. Unassigned values are preserved in [`ReturnCode::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnCode {
    /// No error.
    Ok,
    /// Unspecified error.
    NotOk,
    /// The service id is unknown.
    UnknownService,
    /// The method id is unknown.
    UnknownMethod,
    /// The application is not running.
    NotReady,
    /// The system is running but the service cannot be reached.
    NotReachable,
    /// A timeout occurred.
    Timeout,
    /// The protocol version is not supported.
    WrongProtocolVersion,
    /// The interface version is not supported.
    WrongInterfaceVersion,
    /// The payload could not be deserialized.
    MalformedMessage,
    /// The message type is unexpected.
    WrongMessageType,
    /// Any other value.
    Other(u8),
}

impl ReturnCode {
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Ok => 0x00,
            Self::NotOk => 0x01,
            Self::UnknownService => 0x02,
            Self::UnknownMethod => 0x03,
            Self::NotReady => 0x04,
            Self::NotReachable => 0x05,
            Self::Timeout => 0x06,
            Self::WrongProtocolVersion => 0x07,
            Self::WrongInterfaceVersion => 0x08,
            Self::MalformedMessage => 0x09,
            Self::WrongMessageType => 0x0A,
            Self::Other(v) => v,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            0x00 => Self::Ok,
            0x01 => Self::NotOk,
            0x02 => Self::UnknownService,
            0x03 => Self::UnknownMethod,
            0x04 => Self::NotReady,
            0x05 => Self::NotReachable,
            0x06 => Self::Timeout,
            0x07 => Self::WrongProtocolVersion,
            0x08 => Self::WrongInterfaceVersion,
            0x09 => Self::MalformedMessage,
            0x0A => Self::WrongMessageType,
            other => Self::Other(other),
        }
    }
}

/// Parsed SOME/IP header (the length field is derived from the payload, not stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Service id.
    pub service_id: u16,
    /// Method or event id.
    pub method_id: u16,
    /// Client id.
    pub client_id: u16,
    /// Session id.
    pub session_id: u16,
    /// Major version of the service interface.
    pub interface_version: u8,
    /// Kind of message.
    pub message_type: MessageType,
    /// Result of the request (meaningful in responses).
    pub return_code: ReturnCode,
}

/// A complete SOME/IP message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The header.
    pub header: Header,
    /// The serialized payload.
    pub payload: Vec<u8>,
}

impl Message {
    /// Serializes the message. Fails if it would exceed [`MAX_MESSAGE_LEN`].
    pub fn encode(&self) -> Result<Vec<u8>, ComError> {
        let total = HEADER_LEN + self.payload.len();
        if total > MAX_MESSAGE_LEN {
            return Err(ComError::InvalidLength);
        }
        // The length field counts everything after itself: 8 header bytes plus the payload.
        let length = u32::try_from(total - 8).map_err(|_| ComError::InvalidLength)?;
        let h = &self.header;
        let mut w = Writer::new();
        w.u16(h.service_id);
        w.u16(h.method_id);
        w.u32(length);
        w.u16(h.client_id);
        w.u16(h.session_id);
        w.u8(PROTOCOL_VERSION);
        w.u8(h.interface_version);
        w.u8(h.message_type.to_u8());
        w.u8(h.return_code.to_u8());
        w.raw(&self.payload);
        Ok(w.into_bytes())
    }

    /// Decodes exactly one message that spans all of `buf` (the datagram case).
    pub fn decode(buf: &[u8]) -> Result<Self, ComError> {
        match Self::decode_prefix(buf)? {
            Some((msg, used)) if used == buf.len() => Ok(msg),
            Some(_) => Err(ComError::TrailingBytes),
            None => Err(ComError::Truncated),
        }
    }

    /// Decodes the first message from a byte stream (the TCP case).
    ///
    /// Returns `Ok(None)` when more bytes are needed, or the message and the number of bytes it
    /// occupied so the caller can drain them. A malformed header is an error rather than a request
    /// for more data, so a forged length cannot make the caller buffer without limit.
    pub fn decode_prefix(buf: &[u8]) -> Result<Option<(Self, usize)>, ComError> {
        let mut r = Reader::new(buf);
        let (Ok(service_id), Ok(method_id), Ok(length)) = (r.u16(), r.u16(), r.u32()) else {
            return Ok(None);
        };
        let length = usize::try_from(length).map_err(|_| ComError::InvalidLength)?;
        if !(8..=MAX_MESSAGE_LEN - 8).contains(&length) {
            return Err(ComError::InvalidLength);
        }
        let total = length + 8;
        if buf.len() < total {
            return Ok(None);
        }
        let client_id = r.u16()?;
        let session_id = r.u16()?;
        if r.u8()? != PROTOCOL_VERSION {
            return Err(ComError::InvalidField("protocol version"));
        }
        let interface_version = r.u8()?;
        let message_type = MessageType::from_u8(r.u8()?)?;
        let return_code = ReturnCode::from_u8(r.u8()?);
        let payload = r.take(total - HEADER_LEN)?.to_vec();
        let header = Header {
            service_id,
            method_id,
            client_id,
            session_id,
            interface_version,
            message_type,
            return_code,
        };
        Ok(Some((Self { header, payload }, total)))
    }
}

/// Generates session ids: 1 to 0xFFFF, wrapping back to 1 (0 means "session handling off").
#[derive(Debug, Clone, Copy)]
pub struct SessionCounter {
    next: u16,
}

impl Default for SessionCounter {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl SessionCounter {
    /// Starts at session id 1.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the next session id and whether the counter wrapped around doing so.
    pub fn next_id(&mut self) -> (u16, bool) {
        let id = self.next;
        let wrapped = id == u16::MAX;
        self.next = if wrapped { 1 } else { id + 1 };
        (id, wrapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Message {
        Message {
            header: Header {
                service_id: 0x1234,
                method_id: 0x0421,
                client_id: 0x0001,
                session_id: 0x0002,
                interface_version: 3,
                message_type: MessageType::Request,
                return_code: ReturnCode::Ok,
            },
            payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
        }
    }

    #[test]
    fn encodes_to_the_documented_layout() {
        let bytes = sample().encode().unwrap();
        assert_eq!(
            bytes,
            [
                0x12, 0x34, 0x04, 0x21, // message id
                0x00, 0x00, 0x00, 0x0C, // length = 8 + 4
                0x00, 0x01, 0x00, 0x02, // request id
                0x01, 0x03, 0x00, 0x00, // protocol, interface, type, return code
                0xDE, 0xAD, 0xBE, 0xEF
            ]
        );
    }

    #[test]
    fn roundtrip() {
        let m = sample();
        assert_eq!(Message::decode(&m.encode().unwrap()).unwrap(), m);
    }

    #[test]
    fn every_truncation_asks_for_more_data() {
        let bytes = sample().encode().unwrap();
        for n in 0..bytes.len() {
            assert_eq!(Message::decode_prefix(&bytes[..n]), Ok(None), "len {n}");
        }
        assert!(matches!(
            Message::decode(&bytes[..bytes.len() - 1]),
            Err(ComError::Truncated)
        ));
    }

    #[test]
    fn stream_framing_returns_consumed_length() {
        let a = sample().encode().unwrap();
        let mut stream = a.clone();
        stream.extend_from_slice(&a);
        stream.extend_from_slice(&[0x12, 0x34]); // start of a third message
        let (m, used) = Message::decode_prefix(&stream).unwrap().unwrap();
        assert_eq!(m, sample());
        assert_eq!(used, a.len());
        let rest = &stream[used..];
        let (_, used2) = Message::decode_prefix(rest).unwrap().unwrap();
        assert_eq!(Message::decode_prefix(&rest[used2..]), Ok(None));
    }

    #[test]
    fn forged_lengths_fail_fast() {
        let mut bytes = sample().encode().unwrap();
        bytes[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(Message::decode_prefix(&bytes), Err(ComError::InvalidLength));
        bytes[4..8].copy_from_slice(&7u32.to_be_bytes());
        assert_eq!(Message::decode_prefix(&bytes), Err(ComError::InvalidLength));
    }

    #[test]
    fn rejects_bad_version_and_type() {
        let mut bytes = sample().encode().unwrap();
        bytes[12] = 2;
        assert_eq!(
            Message::decode(&bytes),
            Err(ComError::InvalidField("protocol version"))
        );
        bytes[12] = 1;
        bytes[14] = 0x55;
        assert_eq!(
            Message::decode(&bytes),
            Err(ComError::InvalidField("message type"))
        );
    }

    fn next(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    #[test]
    fn decoder_never_panics_on_arbitrary_bytes() {
        // Deterministic xorshift fuzzing of the decoder.
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..20_000 {
            let len = (next(&mut x) % 40) as usize;
            let buf: Vec<u8> = (0..len).map(|_| next(&mut x).to_le_bytes()[0]).collect();
            let _ = Message::decode_prefix(&buf);
        }
    }

    #[test]
    fn session_counter_skips_zero_and_reports_wrap() {
        let mut c = SessionCounter { next: u16::MAX };
        assert_eq!(c.next_id(), (u16::MAX, true));
        assert_eq!(c.next_id(), (1, false));
    }
}

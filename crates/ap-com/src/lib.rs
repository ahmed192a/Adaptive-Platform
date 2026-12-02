//! Communication management for the Adaptive Platform.
//!
//! Every byte that arrives from the network goes through the decoders in this crate, so they are
//! written to be total: malformed input yields a [`ComError`], never a panic, an out-of-bounds
//! access or an unbounded allocation.
//!
//! * [`wire`]: big-endian [`Reader`](wire::Reader) / [`Writer`](wire::Writer) and the
//!   [`Serialize`](wire::Serialize) / [`Deserialize`](wire::Deserialize) traits for payloads.
//! * [`message`]: the 16-byte SOME/IP header and whole messages, including TCP stream framing.
//! * [`sd`]: SOME/IP Service Discovery entries and options.
//! * [`registry`]: an in-memory service registry with TTL expiry.

pub mod message;
pub mod registry;
pub mod sd;
pub mod wire;

use std::fmt;

use ap_core::{AutosarError, DomainId};

/// Errors of the communication cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComError {
    /// The input ended before a complete item was read.
    Truncated,
    /// A length field is inconsistent with the data or exceeds the configured limit.
    InvalidLength,
    /// A field holds a value the protocol does not allow.
    InvalidField(&'static str),
    /// Text is not valid UTF-8.
    InvalidUtf8,
    /// Bytes remain after the item was fully decoded.
    TrailingBytes,
    /// The service is not (or no longer) offered.
    ServiceNotFound,
}

impl fmt::Display for ComError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("input is truncated"),
            Self::InvalidLength => f.write_str("invalid or oversized length field"),
            Self::InvalidField(name) => write!(f, "invalid value in field `{name}`"),
            Self::InvalidUtf8 => f.write_str("text is not valid UTF-8"),
            Self::TrailingBytes => f.write_str("unexpected bytes after the item"),
            Self::ServiceNotFound => f.write_str("service not found"),
        }
    }
}

impl std::error::Error for ComError {}

impl AutosarError for ComError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0103);
    fn value(&self) -> i32 {
        match self {
            Self::Truncated => 1,
            Self::InvalidLength => 2,
            Self::InvalidField(_) => 3,
            Self::InvalidUtf8 => 4,
            Self::TrailingBytes => 5,
            Self::ServiceNotFound => 6,
        }
    }
}

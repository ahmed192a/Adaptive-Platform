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
//! * [`transport`]: SOME/IP over TCP and Unix domain sockets: a [`ServiceServer`](transport::ServiceServer)
//!   dispatching method calls and sending events, and a [`ServiceClient`](transport::ServiceClient).
//! * [`service!`](macro@crate::service): generates a typed proxy, skeleton and service trait from a service definition.
//! * [`sd_net`]: SOME/IP-SD over UDP: offers, find, and event-group subscription.
//! * [`tp`]: SOME/IP-TP segmentation; [`e2e`]: AUTOSAR E2E profile 4 protection.

pub mod e2e;
pub mod message;
pub mod registry;
pub mod sd;
pub mod sd_net;
pub mod service;
pub mod tp;
pub mod transport;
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
    /// The peer answered with an error return code.
    Remote(message::ReturnCode),
    /// No answer arrived in time.
    Timeout,
    /// The connection is closed.
    Disconnected,
    /// An operating-system I/O error.
    Io(String),
}

impl From<std::io::Error> for ComError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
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
            Self::Remote(code) => write!(f, "peer returned {code:?}"),
            Self::Timeout => f.write_str("timed out"),
            Self::Disconnected => f.write_str("connection closed"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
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
            Self::Remote(_) => 7,
            Self::Timeout => 8,
            Self::Disconnected => 9,
            Self::Io(_) => 10,
        }
    }
}

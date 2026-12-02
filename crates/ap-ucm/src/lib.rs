//! Update and configuration management.
//!
//! * [`package`]: the signed software package format.
//! * [`manager`]: the [`PackageManager`](manager::PackageManager) state machine: transfer,
//!   processing (signature and version checks, unpacking into the inactive A/B slot),
//!   activation, rollback and automatic rollback after repeated failed starts.
//! * [`service`]: the package manager as a SOME/IP service, and update hooks that drive
//!   state management through its service.

pub mod manager;
pub mod package;
pub mod service;

use std::fmt;

use ap_core::{AutosarError, DomainId};

/// Errors of update and configuration management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UcmError {
    /// The operation is not allowed in the current state.
    InvalidState(String),
    /// No transfer has this id.
    UnknownTransfer,
    /// A block arrived out of order.
    IncorrectBlock {
        /// The block number expected next.
        expected: u32,
        /// The block number received.
        got: u32,
    },
    /// The transfer size is zero, too large, or does not match the data.
    IncorrectSize,
    /// The package is malformed.
    InvalidPackage(String),
    /// No trusted key signed the package.
    AuthenticationFailed,
    /// The package is not newer than the installed version.
    OldVersion {
        /// Installed version.
        installed: String,
        /// Offered version.
        offered: String,
    },
    /// State management refused a step of the update.
    Hook(String),
    /// Persisting the installation state failed.
    Storage(String),
}

impl fmt::Display for UcmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidState(s) => write!(f, "not allowed in state {s}"),
            Self::UnknownTransfer => f.write_str("unknown transfer id"),
            Self::IncorrectBlock { expected, got } => {
                write!(f, "expected block {expected}, got {got}")
            }
            Self::IncorrectSize => f.write_str("incorrect transfer size"),
            Self::InvalidPackage(why) => write!(f, "invalid package: {why}"),
            Self::AuthenticationFailed => f.write_str("package signature not trusted"),
            Self::OldVersion { installed, offered } => {
                write!(
                    f,
                    "version {offered} is not newer than installed {installed}"
                )
            }
            Self::Hook(e) => write!(f, "state management: {e}"),
            Self::Storage(e) => write!(f, "storage: {e}"),
        }
    }
}

impl std::error::Error for UcmError {}

impl From<std::io::Error> for UcmError {
    fn from(e: std::io::Error) -> Self {
        Self::Storage(e.to_string())
    }
}

impl AutosarError for UcmError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0107);
    fn value(&self) -> i32 {
        match self {
            Self::InvalidState(_) => 1,
            Self::UnknownTransfer => 2,
            Self::IncorrectBlock { .. } => 3,
            Self::IncorrectSize => 4,
            Self::InvalidPackage(_) => 5,
            Self::AuthenticationFailed => 6,
            Self::OldVersion { .. } => 7,
            Self::Hook(_) => 8,
            Self::Storage(_) => 9,
        }
    }
}

//! Persistency for the Adaptive Platform.
//!
//! * [`KeyValueStorage`]: typed values under string keys, saved as one CRC-32 protected file.
//!   [`KeyValueStorage::sync`] writes a temporary file, flushes it to disk, keeps the previous
//!   version as `<name>.bak` and renames the new one into place, so a crash at any point leaves
//!   either the old or the new data readable. Loading falls back to the backup when the main file
//!   fails its integrity check. [`Redundancy`] keeps more backup generations and a mirror copy
//!   in another directory; [`KeyValueStorage::migrate`] upgrades the stored schema step by step
//!   on a software update and keeps a snapshot for rollback.
//! * [`FileStorage`]: named binary files in a directory, with name validation (no path
//!   traversal) and a size quota.

mod crc32;
mod file;
mod kv;

pub use crc32::crc32;
pub use file::FileStorage;
pub use kv::{KeyValueStorage, MigrationStep, Redundancy, SCHEMA_KEY, Value};

use std::fmt;
use std::io;

use ap_core::{AutosarError, DomainId};

/// Errors of the persistency cluster.
#[derive(Debug)]
pub enum PerError {
    /// Key or file name does not exist.
    NotFound(String),
    /// The stored data failed its integrity check and no backup was usable.
    Corrupted(String),
    /// The change would exceed the storage quota.
    QuotaExceeded {
        /// Bytes the storage would need.
        needed: u64,
        /// Configured limit.
        quota: u64,
    },
    /// The key or file name is empty, too long or contains forbidden characters.
    InvalidName(String),
    /// The value stored under a key has another type than requested.
    TypeMismatch(String),
    /// The stored schema is newer than this software supports.
    SchemaTooNew {
        /// Schema version found in the storage.
        found: u64,
        /// Newest version this software can migrate to.
        supported: u64,
    },
    /// An operating-system I/O error.
    Io(io::Error),
}

impl fmt::Display for PerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(n) => write!(f, "`{n}` not found"),
            Self::Corrupted(n) => write!(f, "`{n}` is corrupted"),
            Self::QuotaExceeded { needed, quota } => {
                write!(f, "quota exceeded: need {needed} bytes, limit is {quota}")
            }
            Self::InvalidName(n) => write!(f, "invalid name `{n}`"),
            Self::TypeMismatch(k) => write!(f, "value under `{k}` has a different type"),
            Self::SchemaTooNew { found, supported } => {
                write!(
                    f,
                    "stored schema {found} is newer than the supported {supported}"
                )
            }
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for PerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for PerError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl AutosarError for PerError {
    const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0102);
    fn value(&self) -> i32 {
        match self {
            Self::NotFound(_) => 1,
            Self::Corrupted(_) => 2,
            Self::QuotaExceeded { .. } => 3,
            Self::InvalidName(_) => 4,
            Self::TypeMismatch(_) => 5,
            Self::Io(_) => 6,
            Self::SchemaTooNew { .. } => 7,
        }
    }
}

/// Names are 1 to 128 characters of ASCII letters, digits, `_`, `-` and `.`, and may not start
/// with a dot.
pub(crate) fn validate_name(name: &str) -> Result<(), PerError> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if ok {
        Ok(())
    } else {
        Err(PerError::InvalidName(name.to_owned()))
    }
}

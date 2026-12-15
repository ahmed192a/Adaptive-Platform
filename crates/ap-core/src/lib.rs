//! Foundation types shared by every Adaptive Platform crate.
//!
//! Rust already provides `Result`, `Option`, futures and channels, so unlike the C++ `ara::core`
//! this crate only carries what the standard library lacks:
//!
//! * [`ErrorCode`] / [`AutosarError`]: the numeric (domain, value) pair AUTOSAR uses to report
//!   errors across process and language boundaries, derived from ordinary Rust error enums.
//! * [`InstanceSpecifier`]: a validated model path such as `Vehicle/Speed/Sensor`.
//! * [`json`]: a strict, depth-limited JSON parser for manifests.
//! * [`Clock`]: an injectable monotonic time source so state machines are testable without
//!   sleeping.

mod clock;
mod error;
mod instance;
pub mod json;

pub use clock::{Clock, ManualClock, SystemClock};
pub use error::{AutosarError, DomainId, ErrorCode};
pub use instance::{InstanceSpecifier, InstanceSpecifierError};

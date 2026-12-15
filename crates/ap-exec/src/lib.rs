//! Execution management.
//!
//! * [`manifest`]: the machine manifest (function groups and their modes) and the execution
//!   manifest (which process runs in which function-group modes), loaded from the same JSON files
//!   the C++ platform uses.
//! * [`manager`]: the [`ExecutionManager`], which turns function-group state changes into process
//!   starts and stops, and reports processes that die unexpectedly as execution errors.
//! * [`control`]: the control socket through which State Management requests function-group
//!   modes and receives execution errors.
//! * [`os`]: the real [`ProcessLauncher`] built on `std::process`.
//!
//! The manager is generic over a [`ProcessLauncher`], so all start/stop logic is unit-tested with
//! a fake launcher and no real processes.

pub mod control;
pub mod manager;
pub mod manifest;
pub mod os;

pub use manager::{
    ExecError, ExecutionEvent, ExecutionManager, ExecutionState, ExitInfo, ProcessHandle,
    ProcessLauncher, Transition,
};
pub use manifest::{
    Dependency, ExecutionManifest, MachineManifest, ManifestError, ProcessSpec, ResourceLimits,
    RestartPolicy, Scheduling, SchedulingPolicy, StartupConfig,
};
pub use os::OsLauncher;

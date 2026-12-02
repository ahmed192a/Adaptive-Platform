//! A transport-independent UDS (ISO 14229-1) diagnostic server.
//!
//! [`DiagnosticServer::handle`] takes one request as received from `DoIP`, `ISO-TP` or a test and
//! returns the response bytes (or `None` when no response is due, for example with a suppressed
//! positive response). Nothing here touches sockets, so the same server is driven by unit tests
//! and by any transport.
//!
//! [`doip`] carries the server over TCP/UDP (ISO 13400-2); [`demo`] is the ECU used by the
//! `ap-diag-ecu` and `ap-uds-tester` binaries.
//!
//! Supported services: `DiagnosticSessionControl` (0x10), `ECUReset` (0x11),
//! `ClearDiagnosticInformation` (0x14), `ReadDTCInformation` (0x19, sub-function 0x02),
//! `ReadDataByIdentifier` (0x22), `SecurityAccess` (0x27), `WriteDataByIdentifier` (0x2E),
//! `RoutineControl` (0x31) and `TesterPresent` (0x3E).

pub mod demo;
pub mod doip;
mod dtc;
mod server;

pub use dtc::{Dtc, DtcMemory, status};
pub use server::{
    DataIdentifier, DiagnosticServer, Nrc, RoutineHandler, SecurityProvider, Session, StaticDid,
};

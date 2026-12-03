//! A transport-independent UDS (ISO 14229-1) diagnostic server.
//!
//! [`DiagnosticServer::handle`] takes one request as received from `DoIP`, `ISO-TP` or a test and
//! returns the response bytes (or `None` when no response is due, for example with a suppressed
//! positive response). Nothing here touches sockets, so the same server is driven by unit tests
//! and by any transport.
//!
//! [`doip`] carries the server over TCP/UDP (ISO 13400-2), [`isotp`] over CAN (ISO 15765-2, with
//! a UDP virtual CAN bus); [`demo`] is the ECU used by the `ap-diag-ecu` and `ap-uds-tester`
//! binaries.
//!
//! Supported services: `DiagnosticSessionControl` (0x10), `ECUReset` (0x11),
//! `ClearDiagnosticInformation` (0x14), `ReadDTCInformation` (0x19, sub-functions 0x01, 0x02,
//! 0x06 and 0x0A), `ReadDataByIdentifier` (0x22), `SecurityAccess` (0x27),
//! `CommunicationControl` (0x28), `DynamicallyDefineDataIdentifier` (0x2C),
//! `WriteDataByIdentifier` (0x2E), `RoutineControl` (0x31), `TesterPresent` (0x3E),
//! `ControlDTCSetting` (0x85) and `LinkControl` (0x87).
//!
//! The fault memory ([`DtcMemory`]) confirms DTCs over operation cycles, counts occurrences and
//! can be kept in a persistency file through [`PerDtcStore`].

pub mod demo;
pub mod doip;
mod dtc;
pub mod isotp;
mod server;

pub use dtc::{CONFIRMATION_THRESHOLD, Dtc, DtcMemory, DtcStore, PerDtcStore, status};
pub use server::{
    Channel, Communication, DYNAMIC_DID_RANGE, DataIdentifier, DiagnosticServer, Nrc,
    RoutineHandler, SecurityProvider, Session, StaticDid,
};

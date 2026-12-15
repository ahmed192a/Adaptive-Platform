//! The demonstration ECU shared by `ap-diag-ecu`, `ap-uds-tester` and the dashboard.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ap_core::Clock;
use ap_per::PerError;

use crate::doip::EntityConfig;
use crate::isotp::Addressing;
use crate::{
    DiagnosticServer, DtcMemory, Nrc, PerDtcStore, RoutineHandler, SecurityProvider, StaticDid,
    status,
};

/// Logical address of the demo ECU.
pub const ECU_ADDRESS: u16 = 0x1001;
/// Logical address of the demo tester.
pub const TESTER_ADDRESS: u16 = 0x0E00;
/// CAN identifier the demo ECU receives physical requests on.
pub const CAN_REQUEST_ID: u32 = 0x7E0;
/// CAN identifier the demo ECU responds on.
pub const CAN_RESPONSE_ID: u32 = 0x7E8;
/// Functional (broadcast) request identifier.
pub const CAN_FUNCTIONAL_ID: u32 = 0x7DF;

/// ISO-TP identifiers of the demo ECU.
#[must_use]
pub fn ecu_can_addressing() -> Addressing {
    Addressing {
        tx_id: CAN_RESPONSE_ID,
        rx_id: CAN_REQUEST_ID,
        functional_id: Some(CAN_FUNCTIONAL_ID),
    }
}

/// ISO-TP identifiers of a tester talking to the demo ECU.
#[must_use]
pub fn tester_can_addressing() -> Addressing {
    Addressing {
        tx_id: CAN_REQUEST_ID,
        rx_id: CAN_RESPONSE_ID,
        functional_id: None,
    }
}

/// VIN reported by the demo ECU.
pub const VIN: &[u8; 17] = b"APRUST00000000001";

/// Seed/key scheme of the demo ECU: the key is the seed with every byte `XORed` with 0xA5.
/// For demonstration only; real ECUs use a secret algorithm or certificates.
#[derive(Debug, Default)]
pub struct XorSecurity {
    counter: AtomicU32,
}

/// The key the demo ECU expects for `seed`.
#[must_use]
pub fn key_for(seed: &[u8]) -> Vec<u8> {
    seed.iter().map(|b| b ^ 0xA5).collect()
}

impl SecurityProvider for XorSecurity {
    fn seed(&mut self, level: u8) -> Vec<u8> {
        let n = self.counter.fetch_add(0x9E37_79B9, Ordering::Relaxed) ^ u32::from(level);
        let seed = n.wrapping_mul(0x85EB_CA6B).to_be_bytes();
        // A zero seed means "already unlocked", so never hand one out.
        if seed == [0; 4] {
            [1, 2, 3, 4].to_vec()
        } else {
            seed.to_vec()
        }
    }

    fn verify(&self, _level: u8, seed: &[u8], key: &[u8]) -> bool {
        key_for(seed) == key
    }
}

/// A routine that counts how often it ran.
#[derive(Debug, Default)]
pub struct SelfTest {
    runs: u32,
}

impl RoutineHandler for SelfTest {
    fn start(&mut self, _options: &[u8]) -> Result<Vec<u8>, Nrc> {
        self.runs += 1;
        Ok(vec![0x00]) // started
    }
    fn results(&mut self) -> Result<Vec<u8>, Nrc> {
        Ok(self.runs.to_be_bytes().to_vec())
    }
}

/// The demo diagnostic server: identification DIDs, a writable configuration DID, a calibration
/// DID behind security level 1, a self-test routine and two stored DTCs.
#[must_use]
pub fn server(clock: Arc<dyn Clock>) -> DiagnosticServer {
    let mut s = DiagnosticServer::new(clock);
    s.add_did(0xF190, StaticDid::read_only(VIN.to_vec()), 0);
    s.add_did(0xF187, StaticDid::read_only(b"AP-RS-0300".to_vec()), 0);
    s.add_did(0xF18C, StaticDid::read_only(b"SN000042".to_vec()), 0);
    s.add_did(0x0100, StaticDid::writable(vec![0x00, 0x00]), 0);
    s.add_did(0x0200, StaticDid::writable(vec![0x10]), 1);
    s.add_routine(0x0301, SelfTest::default());
    s.set_security_provider(XorSecurity::default());
    seed_dtcs(s.dtcs());
    s
}

fn seed_dtcs(dtcs: &mut DtcMemory) {
    dtcs.report(0x0012_3456, status::TEST_FAILED | status::CONFIRMED);
    dtcs.report(0x000A_BCDE, status::PENDING);
}

/// The demo server with its fault memory saved in the persistency file `path`. A new file starts
/// with the two demo DTCs; an existing one keeps what the last run left (cleared DTCs stay cleared).
pub fn persistent_server(clock: Arc<dyn Clock>, path: &Path) -> Result<DiagnosticServer, PerError> {
    let fresh = !path.exists();
    let mut s = server(clock);
    let mut dtcs = DtcMemory::with_store(PerDtcStore::open(path)?)?;
    if fresh {
        seed_dtcs(&mut dtcs);
    }
    s.set_dtc_memory(dtcs);
    Ok(s)
}

/// DoIP identity of the demo ECU.
#[must_use]
pub fn entity() -> EntityConfig {
    EntityConfig {
        logical_address: ECU_ADDRESS,
        vin: *VIN,
        eid: [0x02, 0, 0, 0, 0, 0x01],
        gid: [0; 6],
    }
}

//! Fault memory: DTC status handling over operation cycles, recording control and persistence.

use std::fmt;
use std::path::PathBuf;

use ap_per::{KeyValueStorage, PerError, Value};

/// DTC status byte bits (ISO 14229-1 annex D).
pub mod status {
    /// The last test failed.
    pub const TEST_FAILED: u8 = 0x01;
    /// The test failed during the current operation cycle.
    pub const TEST_FAILED_THIS_CYCLE: u8 = 0x02;
    /// The DTC is pending.
    pub const PENDING: u8 = 0x04;
    /// The DTC is confirmed.
    pub const CONFIRMED: u8 = 0x08;
    /// All bits this server supports.
    pub const AVAILABILITY_MASK: u8 = 0x0F;
}

/// Operation cycles with a failure after which a DTC is confirmed.
pub const CONFIRMATION_THRESHOLD: u8 = 2;

/// A diagnostic trouble code with its status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dtc {
    /// Three byte DTC number (the top byte of the `u32` is ignored).
    pub code: u32,
    /// Status byte, see [`status`].
    pub status: u8,
    /// Operation cycles in which the test failed (the occurrence counter, extended data 0x01).
    pub occurrences: u8,
}

/// Where a [`DtcMemory`] keeps its content across restarts.
pub trait DtcStore: Send + fmt::Debug {
    /// The saved content, if any.
    fn load(&mut self) -> Result<Option<Vec<u8>>, PerError>;
    /// Replaces the saved content.
    fn save(&mut self, bytes: &[u8]) -> Result<(), PerError>;
}

/// A [`DtcStore`] in a persistency key-value storage file (key `dtcs`).
#[derive(Debug)]
pub struct PerDtcStore {
    kv: KeyValueStorage,
}

impl PerDtcStore {
    const KEY: &'static str = "dtcs";

    /// Opens (or creates) the storage file at `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, PerError> {
        Ok(Self {
            kv: KeyValueStorage::open(path, 64 * 1024)?,
        })
    }
}

impl DtcStore for PerDtcStore {
    fn load(&mut self) -> Result<Option<Vec<u8>>, PerError> {
        match self.kv.get(Self::KEY) {
            Ok(Value::Bytes(b)) => Ok(Some(b.clone())),
            Ok(_) | Err(PerError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn save(&mut self, bytes: &[u8]) -> Result<(), PerError> {
        self.kv.set(Self::KEY, Value::Bytes(bytes.to_vec()))?;
        self.kv.sync()
    }
}

const MAGIC: &[u8; 4] = b"DTC1";

/// Fault memory.
///
/// Monitors call [`record_result`](Self::record_result) with each test outcome. A failure sets
/// `testFailed`, `testFailedThisOperationCycle` and `pending`; a failure in
/// [`CONFIRMATION_THRESHOLD`] operation cycles confirms the DTC, and a cycle without a failure
/// clears `pending`. While recording is off (`ControlDTCSetting`) results are ignored.
#[derive(Debug)]
pub struct DtcMemory {
    entries: Vec<Dtc>,
    recording: bool,
    store: Option<Box<dyn DtcStore>>,
    store_error: Option<PerError>,
}

impl Default for DtcMemory {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            recording: true,
            store: None,
            store_error: None,
        }
    }
}

impl DtcMemory {
    /// An empty memory kept only in RAM.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A memory saved to `store` after every change, starting from the content it holds.
    /// A store with unreadable content starts empty and is overwritten on the next change.
    pub fn with_store(mut store: impl DtcStore + 'static) -> Result<Self, PerError> {
        let entries = store.load()?.and_then(|b| decode(&b)).unwrap_or_default();
        Ok(Self {
            entries,
            store: Some(Box::new(store)),
            ..Self::default()
        })
    }

    fn persist(&mut self) {
        if let Some(store) = self.store.as_mut() {
            self.store_error = store.save(&encode(&self.entries)).err();
        }
    }

    /// The error of the last failed save, if the last save failed.
    #[must_use]
    pub fn store_error(&self) -> Option<&PerError> {
        self.store_error.as_ref()
    }

    /// Whether results are recorded (`ControlDTCSetting` on).
    #[must_use]
    pub fn recording(&self) -> bool {
        self.recording
    }

    /// Turns recording on or off.
    pub fn set_recording(&mut self, on: bool) {
        self.recording = on;
    }

    fn entry(&mut self, code: u32) -> Option<&mut Dtc> {
        let code = code & 0x00FF_FFFF;
        if !self.entries.iter().any(|d| d.code == code) {
            self.entries.push(Dtc {
                code,
                status: 0,
                occurrences: 0,
            });
        }
        self.entries.iter_mut().find(|d| d.code == code)
    }

    /// Records a fault directly: ORs `status_bits` into the DTC's status, adding the DTC if new.
    /// Ignored while recording is off.
    pub fn report(&mut self, code: u32, status_bits: u8) {
        if !self.recording {
            return;
        }
        let bits = status_bits & status::AVAILABILITY_MASK;
        let Some(d) = self.entry(code) else { return };
        if bits & status::TEST_FAILED != 0 && d.status & status::TEST_FAILED == 0 {
            d.occurrences = d.occurrences.saturating_add(1);
        }
        d.status |= bits;
        self.persist();
    }

    /// Records one test outcome for `code`. Passing results for unknown DTCs are not stored.
    pub fn record_result(&mut self, code: u32, failed: bool) {
        if !self.recording {
            return;
        }
        if failed {
            let Some(d) = self.entry(code) else { return };
            if d.status & status::TEST_FAILED_THIS_CYCLE == 0 {
                d.occurrences = d.occurrences.saturating_add(1);
            }
            d.status |= status::TEST_FAILED | status::TEST_FAILED_THIS_CYCLE | status::PENDING;
            if d.occurrences >= CONFIRMATION_THRESHOLD {
                d.status |= status::CONFIRMED;
            }
        } else {
            let code = code & 0x00FF_FFFF;
            let Some(d) = self.entries.iter_mut().find(|d| d.code == code) else {
                return;
            };
            if d.status & status::TEST_FAILED == 0 {
                return;
            }
            d.status &= !status::TEST_FAILED;
        }
        self.persist();
    }

    /// Starts a new operation cycle: DTCs that did not fail in the cycle that ended are no
    /// longer pending, and `testFailedThisOperationCycle` is cleared.
    pub fn start_operation_cycle(&mut self) {
        for d in &mut self.entries {
            if d.status & status::TEST_FAILED_THIS_CYCLE == 0 {
                d.status &= !status::PENDING;
            }
            d.status &= !status::TEST_FAILED_THIS_CYCLE;
        }
        self.persist();
    }

    /// DTCs whose status has at least one bit in common with `mask`.
    pub fn matching(&self, mask: u8) -> impl Iterator<Item = &Dtc> {
        self.entries.iter().filter(move |d| d.status & mask != 0)
    }

    /// Every stored DTC.
    pub fn all(&self) -> impl Iterator<Item = &Dtc> {
        self.entries.iter()
    }

    /// The stored DTC `code`.
    #[must_use]
    pub fn get(&self, code: u32) -> Option<&Dtc> {
        let code = code & 0x00FF_FFFF;
        self.entries.iter().find(|d| d.code == code)
    }

    /// Clears the DTC `code`, or all DTCs for group `0xFF_FFFF`. Returns whether anything matched.
    pub fn clear(&mut self, group: u32) -> bool {
        let before = self.entries.len();
        if group == 0x00FF_FFFF {
            self.entries.clear();
        } else {
            self.entries.retain(|d| d.code != group);
        }
        let matched = self.entries.len() != before || group == 0x00FF_FFFF;
        if matched {
            self.persist();
        }
        matched
    }

    /// Number of stored DTCs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no DTC is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn encode(entries: &[Dtc]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for d in entries {
        let [_, a, b, c] = d.code.to_be_bytes();
        out.extend_from_slice(&[a, b, c, d.status, d.occurrences]);
    }
    out
}

fn decode(bytes: &[u8]) -> Option<Vec<Dtc>> {
    let body = bytes.strip_prefix(MAGIC)?;
    if body.len() % 5 != 0 {
        return None;
    }
    Some(
        body.chunks_exact(5)
            .filter_map(|c| match *c {
                [a, b, cc, status, occurrences] => Some(Dtc {
                    code: u32::from_be_bytes([0, a, b, cc]),
                    status: status & status::AVAILABILITY_MASK,
                    occurrences,
                }),
                _ => None,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_merges_status_bits() {
        let mut m = DtcMemory::new();
        m.report(0x0012_3456, status::TEST_FAILED);
        m.report(0xFF12_3456, status::CONFIRMED); // top byte ignored
        assert_eq!(m.len(), 1);
        let d = m.matching(0xFF).next().unwrap();
        assert_eq!(d.status, status::TEST_FAILED | status::CONFIRMED);
        assert_eq!(d.occurrences, 1);
    }

    #[test]
    fn matching_and_clear() {
        let mut m = DtcMemory::new();
        m.report(1, status::PENDING);
        m.report(2, status::CONFIRMED);
        assert_eq!(m.matching(status::CONFIRMED).count(), 1);
        assert!(m.clear(1));
        assert!(!m.clear(1));
        assert!(m.clear(0x00FF_FFFF));
        assert!(m.is_empty());
    }

    #[test]
    fn operation_cycles_confirm_and_heal() {
        use status::{CONFIRMED, PENDING, TEST_FAILED, TEST_FAILED_THIS_CYCLE};
        let mut m = DtcMemory::new();
        m.record_result(0x42, false);
        assert!(m.is_empty(), "passing results do not create entries");

        m.record_result(0x42, true);
        m.record_result(0x42, true); // same cycle: one occurrence
        let d = *m.get(0x42).unwrap();
        assert_eq!(
            (d.status, d.occurrences),
            (TEST_FAILED | TEST_FAILED_THIS_CYCLE | PENDING, 1)
        );
        m.record_result(0x42, false);
        assert_eq!(
            m.get(0x42).unwrap().status,
            TEST_FAILED_THIS_CYCLE | PENDING
        );

        m.start_operation_cycle();
        assert_eq!(
            m.get(0x42).unwrap().status,
            PENDING,
            "failed last cycle: still pending"
        );
        m.record_result(0x42, true);
        let d = *m.get(0x42).unwrap();
        assert_eq!(d.occurrences, 2);
        assert_eq!(
            d.status,
            TEST_FAILED | TEST_FAILED_THIS_CYCLE | PENDING | CONFIRMED
        );

        m.record_result(0x42, false);
        m.start_operation_cycle();
        m.start_operation_cycle();
        assert_eq!(
            m.get(0x42).unwrap().status,
            CONFIRMED,
            "a clean cycle clears pending only"
        );
    }

    #[test]
    fn recording_can_be_switched_off() {
        let mut m = DtcMemory::new();
        m.set_recording(false);
        m.record_result(7, true);
        m.report(8, status::CONFIRMED);
        assert!(m.is_empty());
        m.set_recording(true);
        m.record_result(7, true);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn content_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("ap-diag-dtc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dtc.kv");
        let _ = std::fs::remove_file(&path);
        {
            let mut m = DtcMemory::with_store(PerDtcStore::open(&path).unwrap()).unwrap();
            assert!(m.is_empty());
            m.record_result(0x00C0_FFEE, true);
            m.report(0x0012_3456, status::CONFIRMED);
            assert!(m.store_error().is_none());
        }
        let mut m = DtcMemory::with_store(PerDtcStore::open(&path).unwrap()).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(0x00C0_FFEE).unwrap().occurrences, 1);
        assert!(m.clear(0x0012_3456));
        drop(m);
        let m = DtcMemory::with_store(PerDtcStore::open(&path).unwrap()).unwrap();
        assert_eq!(m.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn codec_rejects_garbage() {
        let entries = vec![Dtc {
            code: 0x00AB_CDEF,
            status: 0x09,
            occurrences: 3,
        }];
        assert_eq!(decode(&encode(&entries)), Some(entries));
        assert_eq!(decode(b"DTC1\x01\x02"), None);
        assert_eq!(decode(b"XXXX"), None);
        assert_eq!(decode(b"DTC1"), Some(vec![]));
    }
}

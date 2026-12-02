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

/// A diagnostic trouble code with its status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dtc {
    /// Three byte DTC number (the top byte of the `u32` is ignored).
    pub code: u32,
    /// Status byte, see [`status`].
    pub status: u8,
}

/// Fault memory.
#[derive(Debug, Default)]
pub struct DtcMemory {
    entries: Vec<Dtc>,
}

impl DtcMemory {
    /// An empty memory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a fault: ORs `status_bits` into the DTC's status, adding the DTC if new.
    pub fn report(&mut self, code: u32, status_bits: u8) {
        let code = code & 0x00FF_FFFF;
        let bits = status_bits & status::AVAILABILITY_MASK;
        match self.entries.iter_mut().find(|d| d.code == code) {
            Some(d) => d.status |= bits,
            None => self.entries.push(Dtc { code, status: bits }),
        }
    }

    /// DTCs whose status has at least one bit in common with `mask`.
    pub fn matching(&self, mask: u8) -> impl Iterator<Item = &Dtc> {
        self.entries.iter().filter(move |d| d.status & mask != 0)
    }

    /// Clears the DTC `code`, or all DTCs for group `0xFF_FFFF`. Returns whether anything matched.
    pub fn clear(&mut self, group: u32) -> bool {
        let before = self.entries.len();
        if group == 0x00FF_FFFF {
            self.entries.clear();
        } else {
            self.entries.retain(|d| d.code != group);
        }
        self.entries.len() != before || group == 0x00FF_FFFF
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
}

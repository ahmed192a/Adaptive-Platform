//! End-to-end protection, AUTOSAR E2E profile 4.
//!
//! The protector writes a 12-byte header at a configured offset of each payload:
//!
//! ```text
//! offset+0  length  u16   total length of the protected payload
//! offset+2  counter u16   incremented for every message, wrapping at 0xFFFF
//! offset+4  data id u32   identifies the data element
//! offset+8  CRC     u32   CRC-32P4 over the payload without the CRC field
//! ```
//!
//! All fields are big endian. The checker validates the header and classifies the counter jump, so
//! a receiver detects corruption, masquerading (wrong data id), loss, repetition and reordering.

use std::fmt;

/// Size of the profile 4 header.
pub const HEADER_LEN: usize = 12;

const fn crc_table() -> [u32; 256] {
    // CRC-32P4: polynomial 0xF4ACFB13, reflected (0xC8DF352F).
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 {
                0xC8DF_352F ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        #[allow(clippy::indexing_slicing)] // i < 256
        {
            table[i] = c;
        }
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

fn crc_update(mut c: u32, data: &[u8]) -> u32 {
    for &b in data {
        let idx = usize::from((c ^ u32::from(b)).to_le_bytes()[0]);
        c = CRC_TABLE.get(idx).copied().unwrap_or(0) ^ (c >> 8);
    }
    c
}

/// CRC-32P4 (AUTOSAR CRC library), check value `0x1697_D06A` for `"123456789"`.
#[must_use]
pub fn crc32p4(data: &[u8]) -> u32 {
    !crc_update(0xFFFF_FFFF, data)
}

/// Configuration of one protected data element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Unique id of the data element.
    pub data_id: u32,
    /// Byte offset of the header in the payload.
    pub offset: usize,
    /// Smallest valid payload length (header included).
    pub min_len: usize,
    /// Largest valid payload length.
    pub max_len: usize,
    /// Largest counter increment still accepted as `OkSomeLost`.
    pub max_delta_counter: u16,
}

impl Config {
    /// A configuration with the header at offset 0 and lengths from 12 bytes to 4 KiB.
    #[must_use]
    pub fn new(data_id: u32) -> Self {
        Self {
            data_id,
            offset: 0,
            min_len: HEADER_LEN,
            max_len: 4096,
            max_delta_counter: 1,
        }
    }
}

/// Why a payload cannot be protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LengthError(pub usize);

impl fmt::Display for LengthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "payload length {} is outside the configured range",
            self.0
        )
    }
}

impl std::error::Error for LengthError {}

fn crc_of(payload: &[u8], offset: usize) -> u32 {
    let before = payload.get(..offset + 8).unwrap_or_default();
    let after = payload.get(offset + HEADER_LEN..).unwrap_or_default();
    !crc_update(crc_update(0xFFFF_FFFF, before), after)
}

/// Adds the E2E header to outgoing payloads.
#[derive(Debug, Clone)]
pub struct Protector {
    cfg: Config,
    counter: u16,
}

impl Protector {
    /// A protector starting at counter 0.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        Self { cfg, counter: 0 }
    }

    /// Inserts the header into `data` at the configured offset and returns the protected payload.
    pub fn protect(&mut self, data: &[u8]) -> Result<Vec<u8>, LengthError> {
        let total = data.len() + HEADER_LEN;
        if total < self.cfg.min_len || total > self.cfg.max_len || data.len() < self.cfg.offset {
            return Err(LengthError(total));
        }
        let len16 = u16::try_from(total).map_err(|_| LengthError(total))?;
        let (head, tail) = data.split_at(self.cfg.offset);
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(head);
        out.extend_from_slice(&len16.to_be_bytes());
        out.extend_from_slice(&self.counter.to_be_bytes());
        out.extend_from_slice(&self.cfg.data_id.to_be_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(tail);
        let crc = crc_of(&out, self.cfg.offset);
        if let Some(field) = out.get_mut(self.cfg.offset + 8..self.cfg.offset + HEADER_LEN) {
            field.copy_from_slice(&crc.to_be_bytes());
        }
        self.counter = self.counter.wrapping_add(1);
        Ok(out)
    }
}

/// Result of checking one received payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    /// Valid and the next expected counter.
    Ok,
    /// Valid; some messages were lost but within `max_delta_counter`.
    OkSomeLost,
    /// No new payload was received.
    NoNewData,
    /// The same counter as the previous message.
    Repeated,
    /// The counter jumped further than allowed (or backwards).
    WrongSequence,
    /// Length, data id or CRC is wrong.
    Error,
}

/// Validates incoming payloads.
#[derive(Debug, Clone)]
pub struct Checker {
    cfg: Config,
    last: Option<u16>,
}

impl Checker {
    /// A checker that accepts any counter for the first message.
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        Self { cfg, last: None }
    }

    /// Checks `payload` (`None` when nothing was received this cycle). On success also returns the
    /// payload without the header.
    pub fn check(&mut self, payload: Option<&[u8]>) -> (CheckStatus, Option<Vec<u8>>) {
        let Some(p) = payload else {
            return (CheckStatus::NoNewData, None);
        };
        let o = self.cfg.offset;
        let field = |r: std::ops::Range<usize>| p.get(r).map(<[u8]>::to_vec);
        let (Some(len), Some(ctr), Some(id), Some(crc)) = (
            field(o..o + 2),
            field(o + 2..o + 4),
            field(o + 4..o + 8),
            field(o + 8..o + HEADER_LEN),
        ) else {
            return (CheckStatus::Error, None);
        };
        let be16 = |b: &[u8]| u16::from_be_bytes(b.try_into().unwrap_or([0; 2]));
        let be32 = |b: &[u8]| u32::from_be_bytes(b.try_into().unwrap_or([0; 4]));
        let valid = p.len() >= self.cfg.min_len
            && p.len() <= self.cfg.max_len
            && usize::from(be16(&len)) == p.len()
            && be32(&id) == self.cfg.data_id
            && be32(&crc) == crc_of(p, o);
        if !valid {
            return (CheckStatus::Error, None);
        }
        let counter = be16(&ctr);
        let status = match self.last {
            None => CheckStatus::Ok,
            Some(last) => match counter.wrapping_sub(last) {
                0 => CheckStatus::Repeated,
                1 => CheckStatus::Ok,
                d if d <= self.cfg.max_delta_counter => CheckStatus::OkSomeLost,
                _ => CheckStatus::WrongSequence,
            },
        };
        if status != CheckStatus::Repeated {
            self.last = Some(counter);
        }
        let mut data = p.get(..o).unwrap_or_default().to_vec();
        data.extend_from_slice(p.get(o + HEADER_LEN..).unwrap_or_default());
        (
            status,
            matches!(status, CheckStatus::Ok | CheckStatus::OkSomeLost).then_some(data),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_autosar_check_value() {
        assert_eq!(crc32p4(b"123456789"), 0x1697_D06A);
        assert_eq!(
            crc32p4(&[0x00, 0x0E, 0x00, 0x05, 0x12, 0x34, 0x56, 0x78, 0xAA, 0xBB]),
            0x930D_F985
        );
    }

    #[test]
    fn protected_payloads_check_ok_in_sequence() {
        let cfg = Config {
            offset: 2,
            max_delta_counter: 2,
            ..Config::new(0x1234_5678)
        };
        let (mut tx, mut rx) = (Protector::new(cfg), Checker::new(cfg));
        let p = tx.protect(b"\x01\x02speed=88").unwrap();
        assert_eq!(&p[2..4], &u16::try_from(p.len()).unwrap().to_be_bytes());
        assert_eq!(&p[6..10], &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(
            rx.check(Some(&p)),
            (CheckStatus::Ok, Some(b"\x01\x02speed=88".to_vec()))
        );
        assert_eq!(rx.check(Some(&p)).0, CheckStatus::Repeated);
        let p1 = tx.protect(b"ab").unwrap();
        assert_eq!(rx.check(Some(&p1)).0, CheckStatus::Ok);
        tx.protect(b"lost").unwrap();
        let p3 = tx.protect(b"cd").unwrap();
        assert_eq!(rx.check(Some(&p3)).0, CheckStatus::OkSomeLost);
        for _ in 0..3 {
            tx.protect(b"lost").unwrap();
        }
        assert_eq!(
            rx.check(Some(&tx.protect(b"ef").unwrap())).0,
            CheckStatus::WrongSequence
        );
        assert_eq!(rx.check(None).0, CheckStatus::NoNewData);
    }

    #[test]
    fn corruption_and_masquerading_are_errors() {
        let cfg = Config::new(7);
        let mut tx = Protector::new(cfg);
        let good = tx.protect(b"brake").unwrap();
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x10;
            assert_eq!(
                Checker::new(cfg).check(Some(&bad)).0,
                CheckStatus::Error,
                "flip at {i}"
            );
        }
        assert_eq!(
            Checker::new(Config::new(8)).check(Some(&good)).0,
            CheckStatus::Error
        );
        assert_eq!(
            Checker::new(cfg).check(Some(&good[..5])).0,
            CheckStatus::Error
        );
    }

    #[test]
    fn counter_wraps_and_lengths_are_enforced() {
        let cfg = Config {
            max_len: 20,
            ..Config::new(1)
        };
        let mut tx = Protector {
            cfg,
            counter: 0xFFFF,
        };
        let mut rx = Checker::new(cfg);
        assert_eq!(
            rx.check(Some(&tx.protect(b"a").unwrap())).0,
            CheckStatus::Ok
        );
        assert_eq!(
            rx.check(Some(&tx.protect(b"b").unwrap())).0,
            CheckStatus::Ok,
            "0xFFFF -> 0"
        );
        assert_eq!(tx.protect(&[0; 9]), Err(LengthError(21)));
        let short = Config { offset: 4, ..cfg };
        assert!(Protector::new(short).protect(b"ab").is_err());
    }
}

//! CAN frames with timestamps, and the capture formats the models are trained on.
//!
//! * `candump -l` logs, as in the ROAD dataset: `(1612534522.123456) can0 316#052168092121006F`;
//! * the Car Hacking Dataset's attack files: `1478198376.389427,0316,8,05,21,68,09,21,21,00,6f,R`
//!   (the last field is `R` for a regular frame, `T` for an injected one);
//! * its attack-free file: `Timestamp: 1479121434.850202  ID: 0350  000  DLC: 8  05 28 84 66 6d 00 00 a2`.
//!
//! [`parse_line`] detects the format per line and returns the label when the format has one.

use std::fmt;
use std::fmt::Write as _;

/// One received CAN frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    /// Reception time in seconds.
    pub time: f64,
    /// Identifier (11 or 29 bit).
    pub id: u32,
    /// Data length code, 0 to 8.
    pub dlc: u8,
    /// Data bytes; bytes after `dlc` are zero.
    pub data: [u8; 8],
}

impl Frame {
    /// A frame with `payload` (at most eight bytes are used).
    #[must_use]
    pub fn new(time: f64, id: u32, payload: &[u8]) -> Self {
        let mut data = [0; 8];
        let n = payload.len().min(8);
        if let (Some(dst), Some(src)) = (data.get_mut(..n), payload.get(..n)) {
            dst.copy_from_slice(src);
        }
        Self {
            time,
            id,
            dlc: u8::try_from(n).unwrap_or(8),
            data,
        }
    }

    /// The `candump -l` line of the frame (interface `can0`).
    #[must_use]
    pub fn to_candump(&self) -> String {
        let mut line = format!("({:.6}) can0 {:03X}#", self.time, self.id);
        for b in self.data.iter().take(usize::from(self.dlc)) {
            let _ = write!(line, "{b:02X}");
        }
        line
    }
}

/// A parsed capture line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Labelled {
    /// The frame.
    pub frame: Frame,
    /// `Some(true)` for an injected frame, when the format carries labels.
    pub attack: Option<bool>,
}

/// Why a line was not understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn hex_byte(s: &str) -> Option<u8> {
    u8::from_str_radix(s, 16).ok()
}

fn bad(line: &str) -> ParseError {
    let mut shown: String = line.chars().take(60).collect();
    if shown.len() < line.len() {
        shown.push('…');
    }
    ParseError(format!("not a CAN capture line: `{shown}`"))
}

fn candump(line: &str) -> Option<Labelled> {
    let mut parts = line.split_whitespace();
    let time = parts
        .next()?
        .strip_prefix('(')?
        .strip_suffix(')')?
        .parse()
        .ok()?;
    let _interface = parts.next()?;
    let (id, data) = parts.next()?.split_once('#')?;
    let id = u32::from_str_radix(id, 16).ok()?;
    if data.len() % 2 != 0 || data.len() > 16 {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..data.len())
        .step_by(2)
        .map(|i| data.get(i..i + 2).and_then(hex_byte))
        .collect();
    Some(Labelled {
        frame: Frame::new(time, id, &bytes?),
        attack: None,
    })
}

fn car_hacking_csv(line: &str) -> Option<Labelled> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    let [time, id, dlc, rest @ ..] = fields.as_slice() else {
        return None;
    };
    let (flag, bytes) = rest.split_last()?;
    let attack = match *flag {
        "T" => true,
        "R" => false,
        _ => return None,
    };
    let dlc: usize = dlc.parse().ok().filter(|d| *d <= 8 && *d <= bytes.len())?;
    let data: Option<Vec<u8>> = bytes.iter().take(dlc).map(|b| hex_byte(b)).collect();
    let mut frame = Frame::new(
        time.parse().ok()?,
        u32::from_str_radix(id, 16).ok()?,
        &data?,
    );
    frame.dlc = u8::try_from(dlc).ok()?;
    Some(Labelled {
        frame,
        attack: Some(attack),
    })
}

fn car_hacking_normal(line: &str) -> Option<Labelled> {
    let s: Vec<&str> = line.split_whitespace().collect();
    let ["Timestamp:", time, "ID:", id, _, "DLC:", dlc, bytes @ ..] = s.as_slice() else {
        return None;
    };
    let dlc: usize = dlc.parse().ok().filter(|d| *d <= 8 && *d <= bytes.len())?;
    let data: Option<Vec<u8>> = bytes.iter().take(dlc).map(|b| hex_byte(b)).collect();
    let mut frame = Frame::new(
        time.parse().ok()?,
        u32::from_str_radix(id, 16).ok()?,
        &data?,
    );
    frame.dlc = u8::try_from(dlc).ok()?;
    Some(Labelled {
        frame,
        attack: Some(false),
    })
}

/// Parses one line of any supported format. Blank lines give `Ok(None)`.
pub fn parse_line(line: &str) -> Result<Option<Labelled>, ParseError> {
    let t = line.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let parsed = if t.starts_with('(') {
        candump(t)
    } else if t.starts_with("Timestamp:") {
        car_hacking_normal(t)
    } else {
        car_hacking_csv(t)
    };
    parsed.map(Some).ok_or_else(|| bad(t))
}

/// Parses a whole capture; returns the frames and the number of lines skipped as malformed.
#[must_use]
pub fn parse_capture(text: &str) -> (Vec<Labelled>, usize) {
    let mut frames = Vec::new();
    let mut skipped = 0;
    for line in text.lines() {
        match parse_line(line) {
            Ok(Some(f)) => frames.push(f),
            Ok(None) => {}
            Err(_) => skipped += 1,
        }
    }
    (frames, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_formats() {
        let c = parse_line("(1612534522.123456) can0 316#052168092121006F")
            .unwrap()
            .unwrap();
        assert_eq!((c.frame.id, c.frame.dlc, c.attack), (0x316, 8, None));
        assert_eq!(
            c.frame.data,
            [0x05, 0x21, 0x68, 0x09, 0x21, 0x21, 0x00, 0x6F]
        );
        assert!((c.frame.time - 1_612_534_522.123_456).abs() < 1e-6);

        let a = parse_line("1478198376.389427,0316,8,05,21,68,09,21,21,00,6f,T")
            .unwrap()
            .unwrap();
        assert_eq!((a.frame.id, a.attack), (0x316, Some(true)));
        let short = parse_line("1478198376.4,02c0,2,14,00,R").unwrap().unwrap();
        assert_eq!(
            (short.frame.dlc, short.frame.data[..3].to_vec()),
            (2, vec![0x14, 0, 0])
        );

        let n = parse_line(
            "Timestamp: 1479121434.850202        ID: 0350    000    DLC: 8    05 28 84 66 6d 00 00 a2",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (n.frame.id, n.frame.data[7], n.attack),
            (0x350, 0xA2, Some(false))
        );
    }

    #[test]
    fn round_trip_and_errors() {
        let f = Frame::new(12.5, 0x7DF, &[2, 1, 0x0D]);
        let back = parse_line(&f.to_candump()).unwrap().unwrap().frame;
        assert_eq!(back, f);
        assert_eq!(parse_line("   ").unwrap(), None);
        for bad_line in [
            "(x) can0 316#00",
            "(1.0) can0 316#0",
            "(1.0) can0 ZZZ#00",
            "1.0,0316,9,00,R",
            "1.0,0316,1,00,Q",
            "Timestamp: 1.0 ID: 0350 000 DLC: 2 05",
            "garbage",
        ] {
            assert!(parse_line(bad_line).is_err(), "{bad_line}");
        }
        let (frames, skipped) = parse_capture("(1.0) can0 001#00\nnoise\n\n(2.0) can0 002#\n");
        assert_eq!((frames.len(), skipped), (2, 1));
        assert_eq!(frames[1].frame.dlc, 0);
    }
}

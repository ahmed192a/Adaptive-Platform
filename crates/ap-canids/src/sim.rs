//! A simulated vehicle bus for demos and tests, with the attacks of the Car Hacking Dataset.
//!
//! 27 periodic messages (10, 20 and 100 ms, about 1,900 frames/s) carry a simple vehicle model
//! (throttle, speed, engine speed, gear, steering, temperatures) with rolling counters and
//! checksums, and small timing jitter. The attacks follow the data set's description: `DoS`
//! (ID 0x000 every 0.3 ms), fuzzy (random IDs and data every 0.5 ms), gear spoofing (ID 0x43F) and
//! RPM spoofing (ID 0x316) every 1 ms, plus a ROAD-style masquerade in which the gear messages
//! themselves are replaced, so timing and ID frequencies stay normal.

use std::fmt;

use crate::frame::{Frame, Labelled};

/// An attack the simulator can inject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Attack {
    /// Flood of the highest-priority ID.
    Dos,
    /// Random IDs and payloads.
    Fuzzy,
    /// Forged transmission messages added to the real ones.
    GearSpoofing,
    /// Forged engine messages added to the real ones.
    RpmSpoofing,
    /// The real transmission messages replaced by forged ones.
    Masquerade,
}

impl Attack {
    /// Every attack.
    pub const ALL: [Self; 5] = [
        Self::Dos,
        Self::Fuzzy,
        Self::GearSpoofing,
        Self::RpmSpoofing,
        Self::Masquerade,
    ];

    /// Short name used on the command line and in the console.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Dos => "dos",
            Self::Fuzzy => "fuzzy",
            Self::GearSpoofing => "gear",
            Self::RpmSpoofing => "rpm",
            Self::Masquerade => "masquerade",
        }
    }

    /// Parses a short name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == s)
    }

    fn period(self) -> Option<f64> {
        match self {
            Self::Dos => Some(0.0003),
            Self::Fuzzy => Some(0.0005),
            Self::GearSpoofing | Self::RpmSpoofing => Some(0.001),
            Self::Masquerade => None,
        }
    }
}

impl fmt::Display for Attack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

const GEAR_ID: u32 = 0x43F;
const RPM_ID: u32 = 0x316;

/// (ID, period in ms)
const MESSAGES: [(u32, u32); 27] = [
    (0x002, 10),
    (0x0A0, 20),
    (0x0A1, 20),
    (0x130, 10),
    (0x131, 10),
    (0x140, 10),
    (0x153, 10),
    (0x18F, 10),
    (0x1F1, 20),
    (0x260, 10),
    (0x2A0, 10),
    (0x2B0, 10),
    (0x2C0, 20),
    (RPM_ID, 10),
    (0x329, 10),
    (0x350, 10),
    (0x370, 10),
    (0x430, 100),
    (GEAR_ID, 10),
    (0x440, 10),
    (0x4B1, 20),
    (0x4F0, 20),
    (0x545, 20),
    (0x5A0, 100),
    (0x5A2, 100),
    (0x5F0, 100),
    (0x690, 100),
];

#[derive(Debug, Clone)]
struct Vehicle {
    throttle: f64,
    speed: f64,
    rpm: f64,
    gear: u8,
    steering: f64,
    coolant: f64,
    updated: f64,
}

/// The simulated bus.
#[derive(Debug, Clone)]
pub struct Simulator {
    rng: u64,
    next: Vec<f64>,
    counters: Vec<u8>,
    vehicle: Vehicle,
    attack: Option<Attack>,
    attack_next: f64,
    now: f64,
}

impl Simulator {
    /// A bus whose randomness is fixed by `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut s = Self {
            rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            next: Vec::new(),
            counters: vec![0; MESSAGES.len()],
            vehicle: Vehicle {
                throttle: 0.2,
                speed: 30.0,
                rpm: 1500.0,
                gear: 3,
                steering: 0.0,
                coolant: 88.0,
                updated: 0.0,
            },
            attack: None,
            attack_next: 0.0,
            now: 0.0,
        };
        s.next = MESSAGES
            .iter()
            .map(|&(_, p)| s.uniform() * f64::from(p) / 1000.0)
            .collect();
        s
    }

    fn bits(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    fn uniform(&mut self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        let v = (self.bits() >> 11) as f64 / (1u64 << 53) as f64;
        v
    }

    fn gauss(&mut self) -> f64 {
        let (a, b) = (self.uniform().max(1e-12), self.uniform());
        (-2.0 * a.ln()).sqrt() * (2.0 * std::f64::consts::PI * b).cos()
    }

    /// Time of the last frame.
    #[must_use]
    pub fn time(&self) -> f64 {
        self.now
    }

    /// The running attack.
    #[must_use]
    pub fn attack(&self) -> Option<Attack> {
        self.attack
    }

    /// Starts injecting `attack` (replacing a running one).
    pub fn start_attack(&mut self, attack: Attack) {
        self.attack = Some(attack);
        self.attack_next = self.now + 0.0001;
    }

    /// Stops the attack.
    pub fn stop_attack(&mut self) {
        self.attack = None;
    }

    fn drive(&mut self, t: f64) {
        while self.vehicle.updated + 0.01 <= t {
            self.vehicle.updated += 0.01;
            let g = self.gauss();
            let v = &mut self.vehicle;
            v.throttle = (v.throttle + 0.01 * g).clamp(0.0, 1.0);
            let target = 160.0 * v.throttle;
            v.speed += (target - v.speed) * 0.002;
            v.gear = match v.speed {
                s if s < 15.0 => 1,
                s if s < 30.0 => 2,
                s if s < 50.0 => 3,
                s if s < 75.0 => 4,
                s if s < 100.0 => 5,
                _ => 6,
            };
            let ratio = [0.0, 120.0, 70.0, 48.0, 36.0, 29.0, 24.0]
                .get(usize::from(v.gear))
                .copied()
                .unwrap_or(24.0);
            v.rpm = (800.0 + v.speed * ratio).min(6500.0);
            v.steering = (v.steering * 0.995 + 0.4 * g).clamp(-540.0, 540.0);
            v.coolant = (v.coolant + 0.001 * (90.0 - v.coolant)).clamp(70.0, 105.0);
        }
    }

    fn payload(&mut self, index: usize, id: u32) -> [u8; 8] {
        let counter = self.counters.get(index).copied().unwrap_or(0);
        if let Some(c) = self.counters.get_mut(index) {
            *c = c.wrapping_add(1) & 0x0F;
        }
        let v = &self.vehicle;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (speed, rpm, throttle) = (
            (v.speed * 100.0) as u16,
            (v.rpm * 4.0) as u16,
            (v.throttle * 255.0) as u8,
        );
        #[allow(clippy::cast_possible_truncation)]
        let steering = (v.steering * 10.0) as i16;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let coolant = (v.coolant + 40.0) as u8;
        let [s0, s1] = speed.to_le_bytes();
        let [r0, r1] = rpm.to_le_bytes();
        let [a0, a1] = steering.to_le_bytes();
        let mut d = match id {
            RPM_ID => [0x05, r0, r1, throttle, 0x21, 0x21, 0x00, 0],
            GEAR_ID => [v.gear, 0x45, 0x60, 0xFF, 0x6B, 0x00, 0x00, 0],
            0x153 | 0x18F => [s0, s1, s0, s1, 0x00, 0x00, counter, 0],
            0x2B0 => [a0, a1, 0x07, counter, 0x00, 0x00, 0x00, 0],
            0x329 => [coolant, 0xB6, 0x7F, throttle, 0x11, 0x20, 0x00, 0],
            0x130 | 0x131 | 0x140 => [throttle / 2, 0x80, s1, 0x00, 0x00, counter << 4, 0x00, 0],
            0x260 | 0x2A0 => [0x0B, 0x21, r1, 0x30, 0x00, 0x00, counter, 0],
            _ => {
                let [i0, i1, ..] = id.to_le_bytes();
                [i0, i1, 0x00, 0x00, counter, 0x00, 0x00, 0]
            }
        };
        d[7] = d[..7].iter().fold(counter, |a, b| a ^ b);
        d
    }

    /// The next frame on the bus, in time order.
    pub fn next_frame(&mut self) -> Labelled {
        let (index, t) = self
            .next
            .iter()
            .copied()
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((0, self.now));
        if let Some(attack) = self.attack {
            if let Some(period) = attack.period() {
                if self.attack_next <= t {
                    let at = self.attack_next;
                    self.attack_next += period;
                    self.now = at;
                    return Labelled {
                        frame: self.injected(attack, at),
                        attack: Some(true),
                    };
                }
            }
        }
        self.drive(t);
        let (id, period) = MESSAGES.get(index).copied().unwrap_or((0x7FF, 100));
        let jitter = 1.0 + 0.01 * self.gauss();
        if let Some(n) = self.next.get_mut(index) {
            *n += f64::from(period) / 1000.0 * jitter.clamp(0.95, 1.05);
        }
        self.now = t;
        let mut data = self.payload(index, id);
        let masquerade = self.attack == Some(Attack::Masquerade) && id == GEAR_ID;
        if masquerade {
            // A plausible but wrong gear, with a valid checksum.
            let real = data[0];
            data[0] = if self.vehicle.gear >= 4 { 1 } else { 6 };
            data[7] ^= real ^ data[0];
        }
        Labelled {
            frame: Frame::new(t, id, &data),
            attack: Some(masquerade),
        }
    }

    fn injected(&mut self, attack: Attack, t: f64) -> Frame {
        match attack {
            Attack::Dos => Frame::new(t, 0x000, &[0; 8]),
            Attack::Fuzzy => {
                let id = u32::try_from(self.bits() % 0x800).unwrap_or(0);
                let data = self.bits().to_le_bytes();
                Frame::new(t, id, &data)
            }
            Attack::GearSpoofing => Frame::new(
                t,
                GEAR_ID,
                &[0x01, 0x45, 0x60, 0xFF, 0x6B, 0x00, 0x00, 0x00],
            ),
            Attack::RpmSpoofing | Attack::Masquerade => {
                Frame::new(t, RPM_ID, &[0x05, 0xFF, 0xFF, 0xFF, 0x21, 0x21, 0x00, 0x6F])
            }
        }
    }

    /// Frames up to time `t`.
    pub fn run_until(&mut self, t: f64) -> Vec<Labelled> {
        let mut out = Vec::new();
        loop {
            let f = self.next_frame();
            let done = f.frame.time >= t;
            out.push(f);
            if done {
                return out;
            }
        }
    }

    /// A capture of `seconds` with `attack` injected in bursts of 4 s every 10 s (starting at
    /// 3 s), as in the Car Hacking Dataset's attack captures.
    #[must_use]
    pub fn capture(seed: u64, seconds: f64, attack: Option<Attack>) -> Vec<Labelled> {
        let mut sim = Self::new(seed);
        let mut out = Vec::new();
        let mut t = 0.0;
        while t < seconds {
            let phase = t % 10.0;
            match (attack, (3.0..7.0).contains(&phase)) {
                (Some(a), true) if sim.attack.is_none() => sim.start_attack(a),
                (_, false) if sim.attack.is_some() => sim.stop_attack(),
                _ => {}
            }
            t = (t + 0.05).min(seconds);
            out.extend(sim.run_until(t));
        }
        out
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
mod tests {
    use super::*;

    #[test]
    fn normal_traffic_rates_and_order() {
        let mut sim = Simulator::new(1);
        let frames = sim.run_until(10.0);
        let rate = frames.len() as f64 / 10.0;
        assert!((1800.0..2000.0).contains(&rate), "{rate} frames/s");
        assert!(
            frames
                .windows(2)
                .all(|w| w[0].frame.time <= w[1].frame.time)
        );
        assert!(frames.iter().all(|f| f.attack == Some(false)));
        let ids: std::collections::BTreeSet<u32> = frames.iter().map(|f| f.frame.id).collect();
        assert_eq!(ids.len(), 27);
    }

    #[test]
    fn attacks_have_their_rates_and_labels() {
        for (attack, per_second) in [
            (Attack::Dos, 3333.0),
            (Attack::Fuzzy, 2000.0),
            (Attack::GearSpoofing, 1000.0),
            (Attack::RpmSpoofing, 1000.0),
        ] {
            let mut sim = Simulator::new(2);
            let _ = sim.run_until(1.0);
            sim.start_attack(attack);
            let frames = sim.run_until(2.0);
            let injected = frames.iter().filter(|f| f.attack == Some(true)).count() as f64;
            assert!(
                (injected - per_second).abs() < per_second * 0.02,
                "{attack}: {injected}"
            );
            sim.stop_attack();
            assert!(sim.run_until(3.0).iter().all(|f| f.attack == Some(false)));
        }
        let mut sim = Simulator::new(3);
        sim.start_attack(Attack::Masquerade);
        let frames = sim.run_until(1.0);
        let forged: Vec<&Labelled> = frames.iter().filter(|f| f.attack == Some(true)).collect();
        assert!(forged.iter().all(|f| f.frame.id == GEAR_ID));
        assert!(
            (95..=105).contains(&forged.len()),
            "masquerade keeps the 10 ms period: {}",
            forged.len()
        );
        assert!((1800..2000).contains(&frames.len()), "no extra frames");
    }

    #[test]
    fn captures_are_reproducible_and_bursty() {
        let a = Simulator::capture(9, 12.0, Some(Attack::GearSpoofing));
        let b = Simulator::capture(9, 12.0, Some(Attack::GearSpoofing));
        assert_eq!(a, b);
        let first = a
            .iter()
            .find(|f| f.attack == Some(true))
            .unwrap()
            .frame
            .time;
        let last = a
            .iter()
            .rev()
            .find(|f| f.attack == Some(true))
            .unwrap()
            .frame
            .time;
        assert!(
            (2.9..3.2).contains(&first) && (6.8..7.1).contains(&last),
            "{first} {last}"
        );
        assert_eq!(Attack::parse("rpm"), Some(Attack::RpmSpoofing));
        assert_eq!(Attack::parse("x"), None);
    }
}

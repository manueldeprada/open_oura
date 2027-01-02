//! Charger state from the ring's `battery_level_changed` events (`debug_data` `0x24`).
//!
//! The ring writes a level every 10 to 60 minutes and at each charger transition. Each
//! event carries `charging` and `in_charger` (see [`BatteryLevelChanged`]), so charging
//! does not have to be inferred from a rising percentage. Times are in any unit the
//! caller uses (Unix seconds, ring time), as long as they are comparable.
use crate::events::BatteryLevelChanged;

/// One battery event with its time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChargeSample {
    pub at: f64,
    pub pct: u8,
    pub charging: bool,
    pub in_charger: bool,
}

impl ChargeSample {
    /// From a `debug_data` body. `None` for other subtypes and for the four-byte form
    /// that has no flags byte.
    pub fn from_body(at: f64, body: &[u8]) -> Option<Self> {
        let b = BatteryLevelChanged::parse(body)?;
        Some(Self {
            at,
            pct: b.battery_pct,
            charging: b.charging?,
            in_charger: b.in_charger?,
        })
    }

    /// The ring is on the charger, charging or full.
    pub fn on_charger(&self) -> bool {
        self.charging || self.in_charger
    }
}

/// A stay on the charger.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChargeSession {
    /// Time and level of the first sample on the charger.
    pub start: f64,
    pub start_pct: u8,
    /// First sample with `in_charger` set and `charging` clear (charge complete), if any.
    pub full_at: Option<f64>,
    /// First sample after the ring left the charger. `None` while it is still seated.
    pub end: Option<f64>,
    /// Level of the last sample on the charger.
    pub end_pct: u8,
}

fn sorted(samples: &[ChargeSample]) -> Vec<ChargeSample> {
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.at.total_cmp(&b.at));
    s
}

/// The newest sample, which gives the present state of the charger.
pub fn latest(samples: &[ChargeSample]) -> Option<ChargeSample> {
    samples.iter().copied().max_by(|a, b| a.at.total_cmp(&b.at))
}

/// Charger stays in time order. A stay starts at the first sample with either flag set
/// and ends at the next sample with both clear.
pub fn sessions(samples: &[ChargeSample]) -> Vec<ChargeSession> {
    let mut out = Vec::new();
    let mut open: Option<ChargeSession> = None;
    for s in sorted(samples) {
        match (&mut open, s.on_charger()) {
            (None, true) => {
                open = Some(ChargeSession {
                    start: s.at,
                    start_pct: s.pct,
                    full_at: (!s.charging).then_some(s.at),
                    end: None,
                    end_pct: s.pct,
                });
            }
            (Some(c), true) => {
                c.end_pct = s.pct;
                if c.full_at.is_none() && !s.charging {
                    c.full_at = Some(s.at);
                }
            }
            (Some(c), false) => {
                c.end = Some(s.at);
                out.push(*c);
                open = None;
            }
            (None, false) => {}
        }
    }
    out.extend(open);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(at: f64, pct: u8, flags: u8) -> ChargeSample {
        ChargeSample::from_body(at, &[0x24, pct, 0x68, 0x10, flags]).unwrap()
    }

    #[test]
    fn sessions_and_latest() {
        // off, contact (flags 2), charging (3), full and seated (1), removed, off, new contact
        let v = [
            s(0.0, 40, 0),
            s(100.0, 40, 2),
            s(700.0, 60, 3),
            s(1300.0, 99, 3),
            s(1900.0, 100, 1),
            s(2500.0, 100, 1),
            s(3000.0, 100, 0),
            s(9000.0, 95, 0),
            s(9100.0, 95, 2),
        ];
        let got = sessions(&v);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            ChargeSession {
                start: 100.0,
                start_pct: 40,
                full_at: Some(1900.0),
                end: Some(3000.0),
                end_pct: 100
            }
        );
        assert_eq!(got[1].end, None);
        assert_eq!(got[1].full_at, None);
        assert!(latest(&v).unwrap().charging);
        assert!(!latest(&v[..8]).unwrap().on_charger());
    }

    #[test]
    fn unordered_input_and_no_flags() {
        let v = [s(30.0, 50, 0), s(10.0, 50, 3), s(20.0, 51, 3)];
        let got = sessions(&v);
        assert_eq!((got[0].start, got[0].end), (10.0, Some(30.0)));
        assert!(ChargeSample::from_body(0.0, &[0x24, 50, 0x68, 0x10]).is_none());
        assert!(sessions(&[]).is_empty());
        assert!(latest(&[]).is_none());
    }
}

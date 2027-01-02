//! Battery capacity per charge and cycle count, from the fuel gauge records.
//!
//! The gauge reports its state of charge as a fraction of its full capacity and the remaining
//! capacity in microamp-hours (`0x14` `fuel_gauge_statistics`, written every 600 s and at each
//! charge start and end). A charge from state of charge `a` to `b` that adds `dq` uAh therefore
//! measures the full capacity as `dq / ((b - a) / 100)`. On the reference ring charges of 15, 43
//! and 54 points give 24.5, 24.4 and 24.4 mAh, close to the 24.1 mAh full-capacity register of
//! the `0x21` record. A 12-point charge gave 22.5 mAh because both quantities are quantized
//! (5 uAh), so estimates need a rise of [`MIN_SOC_RISE`] points.
use crate::charging::{sessions, ChargeSample, ChargeSession};
use crate::events::{boot_segments, RawEvent};

/// Smallest state-of-charge rise (percentage points) that gives a usable capacity estimate.
pub const MIN_SOC_RISE: f64 = 20.0;

/// One `0x14` record. Times are ring seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FuelGaugeSample {
    pub at: f64,
    /// Gauge state of charge, percent of full capacity (about 1/1.38 of the `0x24` level).
    pub soc_pct: f64,
    pub avg_mv: u16,
    /// Signed microamps, negative while discharging.
    pub current_ua: i32,
    pub remaining_uah: u16,
}

impl FuelGaugeSample {
    pub fn from_body(at: f64, b: &[u8]) -> Option<Self> {
        if b.len() < 14 || b[0] != 0x14 {
            return None;
        }
        Some(Self {
            at,
            soc_pct: u16::from_le_bytes([b[1], b[2]]) as f64 / 256.0,
            avg_mv: u16::from_le_bytes([b[3], b[4]]),
            current_ua: i32::from_le_bytes([b[5], b[6], b[7], b[8]]),
            remaining_uah: u16::from_le_bytes([b[9], b[10]]),
        })
    }
}

/// All `0x14` records of the `0x61` events, in time order (one boot, see [`charge_sessions`]).
pub fn fuel_gauge_samples(events: &[RawEvent]) -> Vec<FuelGaugeSample> {
    let mut v: Vec<_> = events
        .iter()
        .filter(|e| e.tag == 0x61)
        .filter_map(|e| FuelGaugeSample::from_body(e.ring_ds as f64 / 10.0, e.body))
        .collect();
    v.sort_by(|a, b| a.at.total_cmp(&b.at));
    v
}

/// Charger stays from the `0x24` flags of the `0x61` events (times in ring seconds). Times only
/// compare inside one boot: pass one segment of `events::boot_segments`, or use
/// [`capacity_estimates`].
pub fn charge_sessions(events: &[RawEvent]) -> Vec<ChargeSession> {
    let samples: Vec<ChargeSample> = events
        .iter()
        .filter(|e| e.tag == 0x61)
        .filter_map(|e| ChargeSample::from_body(e.ring_ds as f64 / 10.0, e.body))
        .collect();
    sessions(&samples)
}

/// Full capacity measured over one completed charge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapacityEstimate {
    pub start_at: f64,
    pub end_at: f64,
    pub soc_start: f64,
    pub soc_end: f64,
    /// Remaining capacity added over the charge.
    pub delta_uah: f64,
    /// `delta_uah / ((soc_end - soc_start) / 100)`.
    pub full_capacity_uah: f64,
}

fn nearest(samples: &[FuelGaugeSample], at: f64, max_offset_s: f64) -> Option<&FuelGaugeSample> {
    samples
        .iter()
        .min_by(|a, b| (a.at - at).abs().total_cmp(&(b.at - at).abs()))
        .filter(|s| (s.at - at).abs() <= max_offset_s)
}

/// One estimate per completed charge session whose start and end each have a `0x14` record
/// within `max_offset_s` and whose state of charge rose by at least [`MIN_SOC_RISE`] points.
pub fn capacity_per_charge(
    samples: &[FuelGaugeSample],
    charges: &[ChargeSession],
    max_offset_s: f64,
) -> Vec<CapacityEstimate> {
    charges
        .iter()
        .filter_map(|c| {
            let end = c.end?;
            let (a, b) = (
                nearest(samples, c.start, max_offset_s)?,
                nearest(samples, end, max_offset_s)?,
            );
            let rise = b.soc_pct - a.soc_pct;
            if rise < MIN_SOC_RISE {
                return None;
            }
            let dq = b.remaining_uah as f64 - a.remaining_uah as f64;
            Some(CapacityEstimate {
                start_at: a.at,
                end_at: b.at,
                soc_start: a.soc_pct,
                soc_end: b.soc_pct,
                delta_uah: dq,
                full_capacity_uah: dq / (rise / 100.0),
            })
        })
        .collect()
}

/// Capacity estimates of every boot segment of `events`: gauge records and charger stays are
/// matched inside each boot, with a 600 s tolerance. See [`capacity_per_charge`].
pub fn capacity_estimates(events: &[RawEvent]) -> Vec<CapacityEstimate> {
    boot_segments(events)
        .into_iter()
        .flat_map(|seg| capacity_per_charge(&fuel_gauge_samples(seg), &charge_sessions(seg), 600.0))
        .collect()
}

/// Charge cycles of the newest `0x21` `fuel_gauge_logging_registers` record (the register has a
/// 1% LSB, so 4213 is 42.13 cycles) and its full-capacity register in uAh (5 uAh per count).
pub fn cycles_and_full_capacity(events: &[RawEvent]) -> Option<(f64, f64)> {
    let e = events
        .iter()
        .rev()
        .find(|e| e.tag == 0x61 && e.body.first() == Some(&0x21) && e.body.len() >= 11)?;
    let r = |i: usize| u16::from_le_bytes([e.body[i], e.body[i + 1]]) as f64;
    Some((r(1) / 100.0, r(3) * 5.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gauge(soc: f64, remaining: u16) -> Vec<u8> {
        let mut b = vec![0x14];
        b.extend(((soc * 256.0) as u16).to_le_bytes());
        b.extend(4000u16.to_le_bytes());
        b.extend(0i32.to_le_bytes());
        b.extend(remaining.to_le_bytes());
        b.extend([0, 0, 0]);
        b
    }
    fn battery(flags: u8) -> Vec<u8> {
        vec![0x24, 50, 0x68, 0x10, flags]
    }

    #[test]
    fn capacity_from_a_charge() {
        // 24 mAh cell: 26% (6240 uAh) to 70% (16800 uAh) over one charge, then a short top-up
        let bodies = [
            (1_000i64, gauge(26.0, 6240)),
            (1_001, battery(2)),
            (1_002, battery(3)),
            (30_000, gauge(70.0, 16800)),
            (30_001, battery(0)),
            (60_000, gauge(71.0, 17000)),
            (60_001, battery(2)),
            (61_000, gauge(75.0, 18000)),
            (61_001, battery(0)),
        ];
        let events: Vec<RawEvent> = bodies
            .iter()
            .map(|(d, b)| RawEvent {
                ring_ds: *d,
                tag: 0x61,
                body: b,
            })
            .collect();
        let samples = fuel_gauge_samples(&events);
        assert_eq!(samples.len(), 4);
        assert_eq!(samples[0].soc_pct, 26.0);
        let charges = charge_sessions(&events);
        assert_eq!(charges.len(), 2);
        let est = capacity_per_charge(&samples, &charges, 600.0);
        // the 4-point top-up is below the minimum rise
        assert_eq!(est.len(), 1);
        assert!(
            (est[0].full_capacity_uah - 24_000.0).abs() < 1.0,
            "{}",
            est[0].full_capacity_uah
        );
        assert_eq!(est[0].delta_uah, 10_560.0);
        // no record near a session: no estimate
        assert!(capacity_per_charge(&samples[1..], &charges, 1.0).is_empty());
    }

    #[test]
    fn estimates_stay_inside_a_boot() {
        // two boots with the same ring times: a session in boot 2 must not match gauge records of boot 1
        let (g1, g2) = (gauge(26.0, 6240), gauge(70.0, 16800));
        let (b_on, b_off) = (battery(3), battery(0));
        let boot = vec![0x41u8; 14];
        let ev = [
            RawEvent {
                ring_ds: 0,
                tag: 0x41,
                body: &boot,
            },
            RawEvent {
                ring_ds: 1_000,
                tag: 0x61,
                body: &g1,
            },
            RawEvent {
                ring_ds: 1_001,
                tag: 0x61,
                body: &b_on,
            },
            RawEvent {
                ring_ds: 30_000,
                tag: 0x61,
                body: &g2,
            },
            RawEvent {
                ring_ds: 30_001,
                tag: 0x61,
                body: &b_off,
            },
            RawEvent {
                ring_ds: 0,
                tag: 0x41,
                body: &boot,
            },
            // boot 2: a charge with no gauge records of its own
            RawEvent {
                ring_ds: 1_001,
                tag: 0x61,
                body: &b_on,
            },
            RawEvent {
                ring_ds: 30_001,
                tag: 0x61,
                body: &b_off,
            },
        ];
        let est = capacity_estimates(&ev);
        assert_eq!(est.len(), 1);
        assert!((est[0].full_capacity_uah - 24_000.0).abs() < 1.0);
    }

    #[test]
    fn cycles_from_logging_registers() {
        let mut b = vec![0x21];
        for v in [4213u16, 4821, 3339, 0x44c6, 0x6772] {
            b.extend(v.to_le_bytes());
        }
        let e = [RawEvent {
            ring_ds: 1,
            tag: 0x61,
            body: &b,
        }];
        let (cycles, cap) = cycles_and_full_capacity(&e).unwrap();
        assert!((cycles - 42.13).abs() < 1e-9);
        assert_eq!(cap, 24_105.0);
        assert!(cycles_and_full_capacity(&[]).is_none());
    }
}

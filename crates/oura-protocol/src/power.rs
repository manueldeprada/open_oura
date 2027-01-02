//! Battery drain by cause, from the ring's own power records.
//!
//! Four `debug_data` records give what is needed:
//!
//! * `0x14` `fuel_gauge_statistics`: average gauge current in microamps every 600 s,
//! * `0x0c` `period_info_statistics`: the power state that just ended and how long it lasted,
//!   so the records tile time into state intervals,
//! * `0x33` `open_afe_ppg_settings_data`: the PPG LED configuration. Description id 10 is the
//!   high-current set that runs during SpO2,
//! * `0x0d` `ble_usage_statistics`: ticks in fast connection mode, advertising and slow mode.
//!
//! Between two `0x14` records the ring drew `current * duration` microamp-hours. Each interval is
//! a row of a regression `charge = sum over categories (current_c * hours_in_c)` with one column
//! per power state and non-negative coefficients, solved by non-negative least squares. Intervals
//! that touch the charger (state 8 or a positive current) and gaps over [`MAX_INTERVAL_S`] are
//! dropped. The SpO2 configuration and the fast connection mode are overlay columns: they overlap
//! the states, so their coefficients are the extra current while they are active. Ring time
//! restarts at a reboot, so rows are built per boot segment and pooled.
//!
//! On 17.5 days of one ring (3401 intervals, R2 0.75, day-blocked cross-validated R2 0.70): about
//! 59 uA in state 3 (user active, no HR measurement, 206 h, 90% bootstrap interval 32 to 60), 169
//! uA in state 5 (HR user active, 101 h, 132 to 165), 189 uA in state 6 (HR user in rest, 104 h,
//! 165 to 200), 34 uA extra for the SpO2 configuration (22 to 37) and 0.3 to 1.4 mA while in fast
//! connection mode (1.1 h in total, 2% of the charge). LED pulse counts and flash write time add
//! nothing stable. The mean discharge is 131 uA.
//!
//! The gauge current misses a constant drain: remaining capacity falls by the integrated current
//! plus about [`UNMEASURED_DRAIN_UA`] (bootstrap interval 10 to 17 uA; scale 1.03, interval 1.00 to
//! 1.06). A total drain is the fitted current plus that constant.
use crate::events::{boot_segments, ring_state_name, RawEvent};

/// Longest gap between two `0x14` records that still counts as one interval.
pub const MAX_INTERVAL_S: f64 = 12_000.0;

/// Drain that the gauge current does not show, in microamps: over 3381 discharge intervals the
/// remaining capacity falls by `1.033 * integrated current + 13 uAh per hour` (bootstrap 90%
/// interval 10 to 17 uA).
pub const UNMEASURED_DRAIN_UA: f64 = 13.0;

/// What a drain share is attributed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainKind {
    /// One power state (`pfsm_state` of `0x09` and `0x0c`, numbered like `state_change`).
    State(u8),
    /// The high-current SpO2 LED configuration, overlapping the states.
    Spo2Config,
    /// Time in fast BLE connection mode (a sync), overlapping the states.
    BleFastMode,
}

/// One category's result.
#[derive(Clone, Debug)]
pub struct DrainShare {
    pub kind: DrainKind,
    pub label: String,
    /// Time in this category over the fitted intervals.
    pub hours: f64,
    /// Fitted current while in this category (for the overlay, the extra current).
    pub mean_current_ua: f64,
    /// `mean_current_ua * hours`.
    pub charge_uah: f64,
    /// Share of the total charge of the state categories (the overlay is not in the total).
    pub share: f64,
}

#[derive(Clone, Debug)]
pub struct DrainReport {
    /// State categories by charge, largest first, then the overlay if present.
    pub shares: Vec<DrainShare>,
    /// Intervals used in the fit.
    pub intervals: usize,
    /// Coefficient of determination of the fit.
    pub r2: f64,
    /// Total charge over the state hours of the intervals, in microamps.
    pub mean_discharge_ua: f64,
}

impl DrainReport {
    /// `mean_discharge_ua` plus [`UNMEASURED_DRAIN_UA`].
    pub fn total_discharge_ua(&self) -> f64 {
        self.mean_discharge_ua + UNMEASURED_DRAIN_UA
    }
}

fn overlap(a: f64, b: f64, wins: &[(f64, f64)]) -> f64 {
    wins.iter()
        .map(|&(x, y)| (b.min(y) - a.max(x)).max(0.0))
        .sum()
}

fn solve(mut m: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for i in 0..n {
        let p = (i..n).max_by(|&r, &s| m[r][i].abs().total_cmp(&m[s][i].abs()))?;
        if m[p][i].abs() < 1e-12 {
            return None;
        }
        m.swap(i, p);
        b.swap(i, p);
        for r in 0..n {
            if r != i {
                let f = m[r][i] / m[i][i];
                for k in i..n {
                    m[r][k] -= f * m[i][k];
                }
                b[r] -= f * b[i];
            }
        }
    }
    Some((0..n).map(|i| b[i] / m[i][i]).collect())
}

/// Non-negative least squares (Lawson and Hanson) on the normal equations `xtx`, `xty`.
pub fn nnls(xtx: &[Vec<f64>], xty: &[f64]) -> Vec<f64> {
    let n = xty.len();
    let mut x = vec![0.0; n];
    let mut passive: Vec<usize> = Vec::new();
    for _ in 0..(10 * n + 10) {
        let w: Vec<f64> = (0..n)
            .map(|i| xty[i] - (0..n).map(|j| xtx[i][j] * x[j]).sum::<f64>())
            .collect();
        let Some(t) = (0..n)
            .filter(|i| !passive.contains(i) && w[*i] > 1e-9)
            .max_by(|&a, &b| w[a].total_cmp(&w[b]))
        else {
            break;
        };
        passive.push(t);
        loop {
            let idx = passive.clone();
            let sub: Vec<Vec<f64>> = idx
                .iter()
                .map(|&i| idx.iter().map(|&j| xtx[i][j]).collect())
                .collect();
            let rhs: Vec<f64> = idx.iter().map(|&i| xty[i]).collect();
            let Some(s) = solve(sub, rhs) else {
                passive.pop();
                break;
            };
            if s.iter().all(|&v| v > 0.0) {
                x = vec![0.0; n];
                for (&i, &v) in idx.iter().zip(&s) {
                    x[i] = v;
                }
                break;
            }
            let alpha = idx
                .iter()
                .zip(&s)
                .filter(|(_, &v)| v <= 0.0)
                .map(|(&i, &v)| x[i] / (x[i] - v))
                .fold(f64::INFINITY, f64::min);
            for (&i, &v) in idx.iter().zip(&s) {
                x[i] += alpha * (v - x[i]);
            }
            passive.retain(|&i| x[i] > 1e-12);
            for i in 0..n {
                if !passive.contains(&i) {
                    x[i] = 0.0;
                }
            }
        }
    }
    x
}

struct Segment {
    gauge: Vec<(f64, f64)>,
    states: Vec<(f64, f64, u8)>,
    spo2: Vec<(f64, f64)>,
    ble_fast: Vec<(f64, f64)>,
}

fn parse_segment(seg: &[RawEvent]) -> Segment {
    let mut gauge: Vec<(f64, f64)> = Vec::new(); // (seconds, current uA)
    let mut states: Vec<(f64, f64, u8)> = Vec::new();
    let mut configs: Vec<(f64, bool)> = Vec::new();
    let mut ble_fast: Vec<(f64, f64)> = Vec::new(); // (seconds, fast-mode hours)
    for e in seg.iter().filter(|e| e.tag == 0x61) {
        let (b, t) = (e.body, e.ring_ds as f64 / 10.0);
        match b.first() {
            Some(0x14) if b.len() >= 14 => {
                gauge.push((t, i32::from_le_bytes([b[5], b[6], b[7], b[8]]) as f64))
            }
            Some(0x0c) if b.len() >= 10 => {
                let dur = u32::from_le_bytes([b[5], b[6], b[7], b[8]]) as f64 / 10.0;
                states.push((t - dur, t, b[9]));
            }
            Some(0x0d) if b.len() >= 13 => {
                let ticks = u32::from_le_bytes([b[1], b[2], b[3], b[4]]) as f64;
                ble_fast.push((t, ticks / 32768.0 / 3600.0));
            }
            Some(0x33) if b.len() >= 8 && b[1] == 1 => {
                let high = b[2..].chunks_exact(6).take(2).any(|p| p[0] >> 4 == 10);
                configs.push((t, high));
            }
            _ => {}
        }
    }
    gauge.sort_by(|a, b| a.0.total_cmp(&b.0));
    configs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut spo2: Vec<(f64, f64)> = Vec::new();
    let mut open: Option<f64> = None;
    for &(t, high) in &configs {
        match (high, open) {
            (true, None) => open = Some(t),
            (false, Some(s)) => {
                spo2.push((s, t));
                open = None;
            }
            _ => {}
        }
    }
    Segment {
        gauge,
        states,
        spo2,
        ble_fast,
    }
}

/// Fit the drain by power state (and the SpO2 and fast-connection overlays) from the `0x61` events
/// of a store, in storage order. `None` when there are fewer than 10 usable intervals.
pub fn drain_by_state(events: &[RawEvent]) -> Option<DrainReport> {
    let segments: Vec<Segment> = boot_segments(events)
        .into_iter()
        .map(parse_segment)
        .collect();
    let mut kinds: Vec<u8> = segments
        .iter()
        .flat_map(|s| s.states.iter().map(|x| x.2))
        .filter(|&s| s != 8)
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    let with_spo2 = segments.iter().any(|s| !s.spo2.is_empty());
    let with_ble = segments
        .iter()
        .any(|s| s.ble_fast.iter().any(|x| x.1 > 0.0));
    let cols = kinds.len() + usize::from(with_spo2) + usize::from(with_ble);
    let mut rows: Vec<Vec<f64>> = Vec::new();
    let mut y: Vec<f64> = Vec::new();
    for seg in &segments {
        let charging: Vec<(f64, f64)> = seg
            .states
            .iter()
            .filter(|s| s.2 == 8)
            .map(|s| (s.0, s.1))
            .collect();
        let wins: Vec<Vec<(f64, f64)>> = kinds
            .iter()
            .map(|&k| {
                seg.states
                    .iter()
                    .filter(|s| s.2 == k)
                    .map(|s| (s.0, s.1))
                    .collect()
            })
            .collect();
        for w in seg.gauge.windows(2) {
            let ((t0, _), (t1, i1)) = (w[0], w[1]);
            let d = t1 - t0;
            if d <= 0.0 || d > MAX_INTERVAL_S || i1 > 0.0 || overlap(t0, t1, &charging) > 0.0 {
                continue;
            }
            let mut row: Vec<f64> = wins.iter().map(|ws| overlap(t0, t1, ws) / 3600.0).collect();
            if with_spo2 {
                row.push(overlap(t0, t1, &seg.spo2) / 3600.0);
            }
            if with_ble {
                row.push(
                    seg.ble_fast
                        .iter()
                        .filter(|x| x.0 > t0 && x.0 <= t1)
                        .map(|x| x.1)
                        .sum(),
                );
            }
            rows.push(row);
            y.push(-i1 * d / 3600.0);
        }
    }
    if rows.len() < 10 || cols == 0 {
        return None;
    }
    let xtx: Vec<Vec<f64>> = (0..cols)
        .map(|i| {
            (0..cols)
                .map(|j| rows.iter().map(|r| r[i] * r[j]).sum())
                .collect()
        })
        .collect();
    let xty: Vec<f64> = (0..cols)
        .map(|i| rows.iter().zip(&y).map(|(r, v)| r[i] * v).sum())
        .collect();
    let coef = nnls(&xtx, &xty);
    let ybar = y.iter().sum::<f64>() / y.len() as f64;
    let ss_tot: f64 = y.iter().map(|v| (v - ybar).powi(2)).sum();
    let ss_res: f64 = rows
        .iter()
        .zip(&y)
        .map(|(r, v)| (v - r.iter().zip(&coef).map(|(a, b)| a * b).sum::<f64>()).powi(2))
        .sum();
    let hours: Vec<f64> = (0..cols).map(|i| rows.iter().map(|r| r[i]).sum()).collect();
    let state_hours: f64 = hours[..kinds.len()].iter().sum();
    let state_charge: f64 = (0..kinds.len()).map(|i| coef[i] * hours[i]).sum();
    let share = |c: f64| {
        if state_charge > 0.0 {
            c / state_charge
        } else {
            0.0
        }
    };
    let mut shares: Vec<DrainShare> = kinds
        .iter()
        .enumerate()
        .map(|(i, &k)| DrainShare {
            kind: DrainKind::State(k),
            label: ring_state_name(k)
                .map(str::to_string)
                .unwrap_or_else(|| format!("state_{k}")),
            hours: hours[i],
            mean_current_ua: coef[i],
            charge_uah: coef[i] * hours[i],
            share: share(coef[i] * hours[i]),
        })
        .collect();
    shares.sort_by(|a, b| b.charge_uah.total_cmp(&a.charge_uah));
    let mut next = kinds.len();
    for (present, kind, label) in [
        (with_spo2, DrainKind::Spo2Config, "spo2_led_config"),
        (with_ble, DrainKind::BleFastMode, "ble_fast_mode"),
    ] {
        if present {
            shares.push(DrainShare {
                kind,
                label: label.to_string(),
                hours: hours[next],
                mean_current_ua: coef[next],
                charge_uah: coef[next] * hours[next],
                share: share(coef[next] * hours[next]),
            });
            next += 1;
        }
    }
    Some(DrainReport {
        shares,
        intervals: rows.len(),
        r2: if ss_tot > 0.0 {
            1.0 - ss_res / ss_tot
        } else {
            0.0
        },
        mean_discharge_ua: if state_hours > 0.0 {
            y.iter().sum::<f64>() / state_hours
        } else {
            0.0
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gauge_body(current_ua: i32) -> Vec<u8> {
        let mut b = vec![0x14, 0, 0, 0, 0];
        b.extend(current_ua.to_le_bytes());
        b.extend([0; 5]);
        b
    }
    fn state_body(duration_s: f64, state: u8) -> Vec<u8> {
        let mut b = vec![0x0c, 0, 0, 0, 0];
        b.extend(((duration_s * 10.0) as u32).to_le_bytes());
        b.push(state);
        b
    }

    #[test]
    fn nnls_matches_known_solutions() {
        // y = 2 a + 3 b exactly
        let rows = [[1.0, 0.0], [0.0, 1.0], [1.0, 1.0], [2.0, 1.0]];
        let y = [2.0, 3.0, 5.0, 7.0];
        let xtx: Vec<Vec<f64>> = (0..2)
            .map(|i| {
                (0..2)
                    .map(|j| rows.iter().map(|r| r[i] * r[j]).sum())
                    .collect()
            })
            .collect();
        let xty: Vec<f64> = (0..2)
            .map(|i| rows.iter().zip(&y).map(|(r, v)| r[i] * v).sum())
            .collect();
        let x = nnls(&xtx, &xty);
        assert!((x[0] - 2.0).abs() < 1e-9 && (x[1] - 3.0).abs() < 1e-9);
        // the unconstrained solution has a negative coefficient: it is clipped to 0
        let rows = [[1.0, 1.0], [1.0, 2.0], [1.0, 3.0]];
        let y = [3.0, 2.0, 1.0]; // y = 4 - b, so a = 4 and b = -1 unconstrained
        let xtx: Vec<Vec<f64>> = (0..2)
            .map(|i| {
                (0..2)
                    .map(|j| rows.iter().map(|r| r[i] * r[j]).sum())
                    .collect()
            })
            .collect();
        let xty: Vec<f64> = (0..2)
            .map(|i| rows.iter().zip(&y).map(|(r, v)| r[i] * v).sum())
            .collect();
        let x = nnls(&xtx, &xty);
        assert!(x[1].abs() < 1e-9 && x[0] > 0.0);
    }

    #[test]
    fn recovers_state_currents() {
        // alternating 20 min in state 3 (50 uA) and 10 min in state 5 (200 uA), gauge every 30 min
        // with a varying mix so both columns are identifiable; a charge (state 8) is dropped
        let mut bodies: Vec<(i64, Vec<u8>)> = Vec::new();
        let mut t = 0.0;
        for k in 0..60 {
            let (a, b) = if k % 3 == 0 {
                (1200.0, 600.0)
            } else if k % 3 == 1 {
                (600.0, 1200.0)
            } else {
                (1800.0, 0.0)
            };
            let mut end = t;
            for (dur, st) in [(a, 3u8), (b, 5u8)] {
                if dur > 0.0 {
                    end += dur;
                    bodies.push(((end * 10.0) as i64, state_body(dur, st)));
                }
            }
            let uah = (50.0 * a + 200.0 * b) / 3600.0;
            let current = -(uah * 3600.0 / (a + b)).round() as i32;
            bodies.push(((end * 10.0) as i64 + 1, gauge_body(current)));
            t = end;
        }
        // a charge interval: state 8 and a positive current
        bodies.push((((t + 1000.0) * 10.0) as i64, state_body(1000.0, 8)));
        bodies.push((((t + 1000.0) * 10.0) as i64 + 1, gauge_body(18_000)));
        let events: Vec<RawEvent> = bodies
            .iter()
            .map(|(d, b)| RawEvent {
                ring_ds: *d,
                tag: 0x61,
                body: b,
            })
            .collect();
        let r = drain_by_state(&events).unwrap();
        let get = |s: u8| {
            r.shares
                .iter()
                .find(|x| x.kind == DrainKind::State(s))
                .unwrap()
        };
        assert!(
            (get(3).mean_current_ua - 50.0).abs() < 1.0,
            "{}",
            get(3).mean_current_ua
        );
        assert!(
            (get(5).mean_current_ua - 200.0).abs() < 1.0,
            "{}",
            get(5).mean_current_ua
        );
        assert!(r.r2 > 0.99);
        assert!(r.shares.iter().all(|s| s.kind != DrainKind::State(8)));
        assert!(r.shares[0].share > r.shares[1].share);
        assert!(drain_by_state(&events[..5]).is_none());
        assert!((r.total_discharge_ua() - r.mean_discharge_ua - UNMEASURED_DRAIN_UA).abs() < 1e-9);
    }

    fn pool(boots: usize) -> Vec<(i64, Vec<u8>)> {
        // the same 60-interval pattern per boot, ring time restarting at 0 each time
        let mut bodies: Vec<(i64, Vec<u8>)> = Vec::new();
        for _ in 0..boots {
            bodies.push((0, vec![0x41; 14]));
            let mut t = 0.0;
            for k in 0..30 {
                let (a, b) = if k % 3 == 0 {
                    (1200.0, 600.0)
                } else if k % 3 == 1 {
                    (600.0, 1200.0)
                } else {
                    (1800.0, 0.0)
                };
                let mut end = t;
                for (dur, st) in [(a, 3u8), (b, 5u8)] {
                    if dur > 0.0 {
                        end += dur;
                        bodies.push(((end * 10.0) as i64, state_body(dur, st)));
                    }
                }
                let current = -(((50.0 * a + 200.0 * b) / (a + b)).round() as i32);
                bodies.push(((end * 10.0) as i64 + 1, gauge_body(current)));
                t = end;
            }
        }
        bodies
    }

    #[test]
    fn rows_do_not_cross_a_reboot() {
        // sorted by ring time the second boot would interleave with the first and break the fit
        let bodies = pool(2);
        let events: Vec<RawEvent> = bodies
            .iter()
            .map(|(d, b)| RawEvent {
                ring_ds: *d,
                tag: if b[0] == 0x41 { 0x41 } else { 0x61 },
                body: b,
            })
            .collect();
        let r = drain_by_state(&events).unwrap();
        let get = |s: u8| {
            r.shares
                .iter()
                .find(|x| x.kind == DrainKind::State(s))
                .unwrap()
        };
        assert!((get(3).mean_current_ua - 50.0).abs() < 1.0);
        assert!((get(5).mean_current_ua - 200.0).abs() < 1.0);
        assert_eq!(
            r.intervals,
            2 * 29,
            "one interval per gauge pair inside each boot"
        );
    }

    #[test]
    fn fast_connection_overlay() {
        // state 3 at 50 uA; every 10th interval has 5 min in fast connection mode at +1000 uA
        let mut bodies: Vec<(i64, Vec<u8>)> = Vec::new();
        let mut t = 0.0;
        for k in 0..80 {
            let fast_h = if k % 10 == 0 { 300.0 / 3600.0 } else { 0.0 };
            let dur = 1800.0;
            t += dur;
            bodies.push(((t * 10.0) as i64, state_body(dur, 3)));
            let mut ble = vec![0x0d];
            ble.extend(((fast_h * 3600.0 * 32768.0) as u32).to_le_bytes());
            ble.extend([0; 8]);
            bodies.push(((t * 10.0) as i64, ble));
            let uah = 50.0 * dur / 3600.0 + 1000.0 * fast_h;
            bodies.push((
                (t * 10.0) as i64 + 1,
                gauge_body(-(uah * 3600.0 / dur).round() as i32),
            ));
        }
        let events: Vec<RawEvent> = bodies
            .iter()
            .map(|(d, b)| RawEvent {
                ring_ds: *d,
                tag: 0x61,
                body: b,
            })
            .collect();
        let r = drain_by_state(&events).unwrap();
        let ble = r
            .shares
            .iter()
            .find(|s| s.kind == DrainKind::BleFastMode)
            .unwrap();
        assert!(
            (ble.mean_current_ua - 1000.0).abs() < 20.0,
            "{}",
            ble.mean_current_ua
        );
        let idle_state = r
            .shares
            .iter()
            .find(|s| s.kind == DrainKind::State(3))
            .unwrap();
        assert!(
            (idle_state.mean_current_ua - 50.0).abs() < 2.0,
            "{}",
            idle_state.mean_current_ua
        );
    }
}

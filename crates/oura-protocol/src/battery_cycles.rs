//! Battery discharge cycles, the mean discharge curve and the time left, from `(unix s, percent)`
//! readings of `debug_data.battery_level_changed` and the charger stays of [`crate::charging`].
use crate::charging::ChargeSession;
use serde::Serialize;

/// `[unix_s, percent]` battery readings, oldest first, limited to the `days` before the
/// newest one so the payload can't grow without bound. The ring reports a level roughly
/// every 10-60 min (`debug_data.battery_level_changed`), so a fortnight is a few hundred
/// points. Charging shows as the percentage rising; no flag is needed to see it.
pub fn history(readings: &[(f64, i64)], days: i64) -> Vec<[f64; 2]> {
    let mut out: Vec<[f64; 2]> = readings.iter().map(|&(at, pct)| [at, pct as f64]).collect();
    out.sort_by(|a, b| a[0].total_cmp(&b[0]));
    if let Some(newest) = out.last().map(|p| p[0]) {
        let cut = newest - (days * 86_400) as f64;
        out.retain(|p| p[0] >= cut);
    }
    out
}

/// A rise of this many points over the lowest level of a discharge ends the cycle.
/// Readings are whole percents and wobble by one or two, so a smaller rise is noise.
const CHARGE_RISE: i64 = 5;
/// Width of the discharge-curve bands in percentage points.
const BAND: i64 = 10;

/// One discharge run: the reading at the top of the charge and the lowest one before the
/// next charge began. `ongoing` is true for the run that has no later charge yet.
#[derive(Debug, Clone, PartialEq)]
pub struct BatteryCycle {
    pub readings: Vec<(f64, i64)>,
    pub ongoing: bool,
}

/// Split time-ordered readings into discharge runs. A run starts at the peak of a charge
/// and ends at its minimum once the level has risen `CHARGE_RISE` points above it.
/// The flag is true when the newest reading belongs to a charge.
pub fn cycles(readings: &[(f64, i64)]) -> (Vec<BatteryCycle>, bool) {
    let mut r: Vec<(f64, i64)> = readings.to_vec();
    r.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut cycles = Vec::new();
    let mut run: Vec<(f64, i64)> = Vec::new();
    let mut charging = false;
    for &(t, p) in &r {
        if charging {
            // the peak of the charge is the last point before the level falls again
            match run.last() {
                // the last reading at the top, so time sitting full on the charger is not counted
                Some(&(_, top)) if p >= top => run = vec![(t, p)],
                Some(&(_, top)) if p <= top - 2 => {
                    charging = false;
                    run.push((t, p));
                }
                None => run.push((t, p)),
                _ => {}
            }
            continue;
        }
        let low = run.iter().map(|x| x.1).min().unwrap_or(p);
        if !run.is_empty() && p >= low + CHARGE_RISE {
            // charging began at the minimum; drop the points after it
            let at = run.iter().rposition(|x| x.1 == low).unwrap_or(run.len() - 1);
            run.truncate(at + 1);
            cycles.push(BatteryCycle { readings: std::mem::take(&mut run), ongoing: false });
            run.push((t, p));
            charging = true;
        } else {
            run.push((t, p));
        }
    }
    if !charging && run.len() >= 2 {
        cycles.push(BatteryCycle { readings: run, ongoing: true });
    }
    (cycles, charging)
}

/// Discharge runs between the ring's own charger stays: a run starts when the ring leaves the
/// charger and ends when it is put back. The flag is true while the newest stay is open.
pub fn cycles_by_sessions(
    readings: &[(f64, i64)],
    sessions: &[ChargeSession],
) -> (Vec<BatteryCycle>, bool) {
    let mut r: Vec<(f64, i64)> = readings.to_vec();
    r.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut cycles = Vec::new();
    let mut from = f64::NEG_INFINITY;
    for s in sessions {
        let run: Vec<(f64, i64)> = r.iter().copied().filter(|x| x.0 > from && x.0 < s.start).collect();
        if run.len() >= 2 {
            cycles.push(BatteryCycle { readings: run, ongoing: false });
        }
        from = s.end.unwrap_or(f64::INFINITY);
    }
    if from.is_finite() {
        let run: Vec<(f64, i64)> = r.iter().copied().filter(|x| x.0 > from).collect();
        if run.len() >= 2 {
            cycles.push(BatteryCycle { readings: run, ongoing: true });
        }
    }
    (cycles, sessions.last().is_some_and(|s| s.end.is_none()))
}

/// Time of the first reading at or below `level`, interpolated between the two readings
/// that straddle it. `None` if the run never reaches it or starts below it.
pub fn crossing(c: &BatteryCycle, level: i64) -> Option<f64> {
    let first = c.readings.first()?;
    if first.1 < level {
        return None;
    }
    let mut prev = *first;
    for &(t, p) in &c.readings {
        if p <= level {
            if prev.1 == p {
                return Some(t);
            }
            let f = (prev.1 - level) as f64 / (prev.1 - p) as f64;
            return Some(prev.0 + f * (t - prev.0));
        }
        prev = (t, p);
    }
    None
}

/// Hours per `BAND`-point band, averaged over the runs that cross the whole band.
/// The band `lo..hi` covers `100 - (i + 1) * BAND` to `100 - i * BAND` for band `i`. Runs under 12 hours are
/// skipped: they are a ring taken off the charger early, not a discharge curve.
pub fn curve(cycles: &[BatteryCycle]) -> Vec<Band> {
    let n_bands = 100 / BAND;
    (0..n_bands)
        .filter_map(|i| {
            let hi = 100 - i * BAND;
            let lo = hi - BAND;
            let hours: Vec<f64> = cycles
                .iter()
                .filter_map(|c| {
                    let a = crossing(c, hi)?;
                    let b = crossing(c, lo)?;
                    (b > a).then_some((b - a) / 3600.0)
                })
                .collect();
            (!hours.is_empty())
                .then(|| Band { lo, hi, hours: hours.iter().sum::<f64>() / hours.len() as f64, cycles: hours.len() })
        })
        .collect()
}

/// Hours of battery left at `pct`, from the mean band times. Bands the ring never
/// reached are filled with the mean hours per point of the bands that were measured.
pub fn remaining_hours(pct: i64, bands: &[Band]) -> Option<f64> {
    let measured_pts: i64 = bands.iter().map(|b| b.hi - b.lo).sum();
    if measured_pts == 0 {
        return None;
    }
    let per_pt = bands.iter().map(|b| b.hours).sum::<f64>() / measured_pts as f64;
    let mut hours = 0.0;
    for lo in (0..100 / BAND).map(|i| i * BAND) {
        let hi = lo + BAND;
        let in_band = (pct.min(hi) - lo).max(0) as f64;
        let band_per_pt = bands
            .iter()
            .find(|b| b.lo == lo)
            .map_or(per_pt, |b| b.hours / BAND as f64);
        hours += in_band * band_per_pt;
    }
    Some(hours)
}

/// One band of the mean discharge curve: the hours the ring took to fall from `hi` to `lo`
/// percent, averaged over `cycles` runs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Band {
    pub lo: i64,
    pub hi: i64,
    pub hours: f64,
    pub cycles: usize,
}

/// The latest discharge run of [`stats`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LatestCycle {
    pub start: f64,
    pub start_pct: i64,
    pub end: f64,
    pub end_pct: i64,
    /// Run length rounded to 0.1 h.
    pub hours: f64,
    /// Percentage points per day rounded to 0.1, `None` for a zero-length run.
    pub pct_per_day: Option<f64>,
    pub ongoing: bool,
}

/// The ring card's battery numbers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stats {
    pub cycle: Option<LatestCycle>,
    /// Runs of at least 12 h that ended on a charge, behind the curve.
    pub curve_cycles: usize,
    /// Hours from 100 percent to empty, rounded to 0.1.
    pub full_hours: Option<f64>,
    pub bands: Vec<Band>,
    pub charging: bool,
    /// Seated on the charger with the charge complete.
    pub charge_full: Option<bool>,
    /// Hours left at the newest reading, rounded to 0.1.
    pub remaining_hours: Option<f64>,
}

/// The latest run, the mean curve and the estimate at the newest reading.
///
/// `charger` is the `(charging, in_charger)` pair of the newest `battery_level_changed` event
/// that carries the flags. When it is present it decides `charging` (on the charger, charging
/// or full); the rising level is only the fallback for rings whose events have no flags.
pub fn stats(
    readings: &[(f64, i64)],
    now: f64,
    charger: Option<(bool, bool)>,
    sessions: &[ChargeSession],
) -> Stats {
    let (cycles, inferred) = if sessions.is_empty() {
        cycles(readings)
    } else {
        cycles_by_sessions(readings, sessions)
    };
    let charging = charger.map_or(inferred, |(c, i)| c || i);
    let full: Vec<BatteryCycle> = cycles
        .iter()
        .filter(|c| {
            let (a, b) = (c.readings.first().unwrap(), c.readings.last().unwrap());
            !c.ongoing && b.0 - a.0 >= 12.0 * 3600.0
        })
        .cloned()
        .collect();
    let bands = curve(&full);
    let latest_reading = readings.iter().max_by(|a, b| a.0.total_cmp(&b.0)).copied();
    let cycle = cycles.iter().rev().find(|c| c.readings.len() >= 2).map(|c| {
        let (a, b) = (c.readings.first().unwrap(), c.readings.last().unwrap());
        let hours = (b.0 - a.0) / 3600.0;
        LatestCycle {
            start: a.0,
            start_pct: a.1,
            end: b.0,
            end_pct: b.1,
            hours: (hours * 10.0).round() / 10.0,
            pct_per_day: (hours > 0.0).then(|| ((a.1 - b.1) as f64 / hours * 240.0).round() / 10.0),
            ongoing: c.ongoing,
        }
    });
    let remaining = latest_reading
        // a reading older than a day says nothing about the ring now (it may have been charged)
        .filter(|&(t, _)| !charging && now - t <= 86_400.0)
        .and_then(|(t, p)| remaining_hours(p, &bands).map(|h| (h - (now - t) / 3600.0).max(0.0)))
        .map(|h| (h * 10.0).round() / 10.0);
    let full_hours = remaining_hours(100, &bands).map(|h| (h * 10.0).round() / 10.0);
    Stats {
        cycle,
        curve_cycles: full.len(),
        full_hours,
        bands: bands.into_iter().map(|b| Band { hours: (b.hours * 10.0).round() / 10.0, ..b }).collect(),
        charging,
        charge_full: charger.map(|(c, i)| i && !c),
        remaining_hours: remaining,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_curve_and_remaining() {
        let h = 3600.0;
        // two 100 -> 20 discharges, 8 points per 10 h, each followed by a charge
        let mut r: Vec<(f64, i64)> = Vec::new();
        for c in 0..2 {
            let t0 = c as f64 * 120.0 * h;
            if c > 0 {
                r.push((t0 - 2.0 * h, 99)); // sat on the charger
            }
            for k in 0..=8 {
                r.push((t0 + k as f64 * 10.0 * h, 100 - 10 * k));
            }
            r.push((t0 + 85.0 * h, 40)); // charging
            r.push((t0 + 86.0 * h, 90));
            r.push((t0 + 87.0 * h, 100));
        }
        // third run still discharging, at 70% after 30 h
        for k in 0..=3 {
            r.push((240.0 * h + k as f64 * 10.0 * h, 100 - 10 * k));
        }
        let (cycles, charging) = cycles(&r);
        assert!(!charging);
        assert_eq!(cycles.len(), 3);
        assert!(!cycles[0].ongoing && cycles[2].ongoing);
        let bands = curve(&cycles[..2]);
        assert_eq!(bands.len(), 8); // 100..20, nothing observed under 20%
        assert!(bands.iter().all(|b| (b.hours - 10.0).abs() < 1e-9 && b.cycles == 2));
        // 70% left at 1 h per point: 10 h per 10 points, so 70 h, none of it from the gap fill
        let left = remaining_hours(70, &bands).unwrap();
        assert!((left - 70.0).abs() < 1e-9);
        // the unobserved 0-20% bands take the mean rate (1 h per point)
        assert!((remaining_hours(100, &bands).unwrap() - 100.0).abs() < 1e-9);
        let st = stats(&r, 270.0 * h + 5.0 * h, None, &[]);
        assert_eq!(st.cycle.unwrap().ongoing, true);
        assert_eq!(st.curve_cycles, 2);
        assert_eq!(st.remaining_hours, Some(65.0)); // 70 h at the reading, 5 h elapsed
        // a reading from two days ago gives no estimate
        assert!(stats(&r, 400.0 * h, None, &[]).remaining_hours.is_none());
        // a rising newest reading is a charge: no estimate
        r.push((271.0 * h, 95));
        let st = stats(&r, 272.0 * h, None, &[]);
        assert_eq!(st.charging, true);
        assert!(st.remaining_hours.is_none());
        // the ring's own flags win over the rising level: off the charger at the top
        let st = stats(&r, 272.0 * h, Some((false, false)), &[]);
        assert_eq!(st.charging, false);
        assert_eq!(st.charge_full, Some(false));
        // seated and full: charging stays true, the charge is complete
        let st = stats(&r, 272.0 * h, Some((false, true)), &[]);
        assert_eq!((st.charging, st.charge_full), (true, Some(true)));
    }

    #[test]
    fn discharge_runs_are_cut_at_the_charger_stays() {
        let stay = |start: f64, end: Option<f64>| ChargeSession { start, start_pct: 0, full_at: None, end, end_pct: 100 };
        // 100 down to 70 over three readings, a stay (10..20), 100 down to 90, then the ring is on the charger again
        let r = [(1.0, 100), (2.0, 85), (3.0, 70), (11.0, 80), (21.0, 100), (22.0, 95), (23.0, 90)];
        let (cycles, charging) = cycles_by_sessions(&r, &[stay(10.0, Some(20.0)), stay(30.0, None)]);
        assert_eq!(cycles.len(), 2);
        assert_eq!(cycles[0].readings.len(), 3);
        assert!(!cycles[0].ongoing);
        assert_eq!(cycles[1].readings.len(), 3);
        assert!(!cycles[1].ongoing);
        assert!(charging);
        // after the last stay ended the newest run is open
        let (cycles, charging) = cycles_by_sessions(&r, &[stay(10.0, Some(20.0))]);
        assert!(cycles.last().unwrap().ongoing);
        assert!(!charging);
    }

    #[test]
    fn history_is_time_ordered_and_windowed() {
        let day = 86_400.0;
        // readings across three days, deliberately out of order
        let mut raw = vec![
            (3.0 * day, 70),
            (1.0 * day, 90),
            (2.0 * day, 80),
            (3.0 * day + 60.0, 71),
        ];
        raw.reverse();
        let got = history(&raw, 2);
        // windowed to the last 2 days from the newest reading, oldest first
        assert_eq!(
            got,
            vec![
                [2.0 * day, 80.0],
                [3.0 * day, 70.0],
                [3.0 * day + 60.0, 71.0]
            ]
        );
        assert!(history(&[], 14).is_empty());
    }
}

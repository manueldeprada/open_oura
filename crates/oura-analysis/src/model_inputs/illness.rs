//! Inputs of the illness detection network ("Symptom Radar"): a 7 x 30 matrix of nightly
//! biometrics and 12 scalars (demographics and long-term baselines).
//!
//! The matrix is row-major with columns in this order: breathing rate, average heart rate,
//! lowest heart rate, HRV (RMSSD), temperature deviation, sedentary seconds, resting seconds.
//! Index 0 of each row is the latest wake day, index 29 the oldest. A missing night or day is NaN.
//! The scalars are age, BMI, sex (-1 female, 0 other, 1 male), day of week (Monday is 0), then the
//! baselines: lowest heart rate average and deviation, HRV average and deviation, skin
//! temperature average and deviation, sedentary seconds average and deviation.
//!
//! A night is a bedtime window of at least one hour. A wake day (local date of the window's end)
//! takes its longest window that has at least three 5-minute HRV records with a heart rate.
//! Heart rate and HRV are medians of the night's records, the lowest heart rate is the smallest
//! record, and skin temperature is the median of the night's readings above 20 degrees. The
//! breathing rate is the ported night average ([`crate::night_breathing`]), which needs a night
//! of at least three hours. Temperature deviation is the night's skin temperature minus the
//! median over the 30 nights. Each night pairs with the sedentary and resting seconds of the
//! full day before it (MET below 1.05 is resting, below 2.0 is sedentary).
//!
//! Only nights that are over count ([`crate::night_end`]): during a night and until the wearer is up,
//! index 0 stays the previous wake day, so the inputs do not change with every rewritten window.

use crate::night_breathing::{beats_from_event, night as night_breathing, Beat};
use crate::night_end;
use oura_protocol::ring_clock::zones::Zones;
use oura_protocol::ring_clock::{civil, offset_seconds, RingClock};
use serde_json::Value;

/// Days of history in the matrix.
pub const DAYS: usize = 30;
const DAY: f64 = 86_400.0;
/// Event rows `(ring ds, tag, decoded json, captured unix)`.
pub type Row = (i64, u8, String, i64);

pub const TAG_BEDTIME: u8 = 0x76;
pub const TAG_HRV: u8 = 0x5D;
pub const TAG_TEMPERATURE: [u8; 3] = [0x46, 0x69, 0x75];
pub const TAG_IBI: [u8; 2] = [0x60, 0x80];
pub const TAG_MOTION: u8 = 0x47;
pub const TAG_MET: u8 = 0x50;

/// Demographics the network takes.
#[derive(Clone, Copy, Debug)]
pub struct Profile {
    /// `'M'`, `'F'` or `'O'`.
    pub sex: char,
    pub age: f64,
    pub height_m: f64,
    pub weight_kg: f64,
}

impl Default for Profile {
    fn default() -> Self {
        Profile { sex: 'M', age: 30.0, height_m: 1.70, weight_kg: 75.0 }
    }
}

/// A bedtime window in Unix seconds.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub start: f64,
    pub end: f64,
}

/// The bedtime windows of a store and the capture time from which the other rows are needed.
#[derive(Clone, Debug, Default)]
pub struct Windows {
    /// Windows of at least one hour that end within the matrix's reach, in the order the ring wrote them.
    pub windows: Vec<Window>,
    /// Rows captured before this Unix time cannot reach the matrix. `None` without a night.
    pub read_from_captured: Option<i64>,
}

pub(super) fn local_day(unix: f64, zones: &Zones) -> i64 {
    ((unix + offset_seconds(zones.at(unix)) as f64) / DAY).floor() as i64
}

/// Reads the bedtime windows from the bedtime rows.
pub fn windows(bedtime_rows: &[Row], clock: &RingClock, zones: &Zones) -> Windows {
    let mut all: Vec<Window> = Vec::new();
    for (ds, tag, json, cu) in bedtime_rows {
        if *tag != TAG_BEDTIME || clock.dated_unix_s(*ds, *cu).is_none() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(json) else { continue };
        let (Some(s), Some(e)) = (v["bedtime_start_ds"].as_i64(), v["bedtime_end_ds"].as_i64()) else { continue };
        if e <= s {
            continue;
        }
        let (start, end) = (clock.unix_s(s, *cu), clock.unix_s(e, *cu));
        if end - start >= 3600.0 {
            all.push(Window { start, end });
        }
    }
    let Some(latest) = all.iter().map(|w| w.end).max_by(f64::total_cmp) else { return Windows::default() };
    let latest_day = local_day(latest, zones);
    // one extra day for the lagged activity, one more for clock error
    let cutoff = (latest_day - DAYS as i64 - 2) as f64 * DAY - offset_seconds(zones.at(latest)) as f64;
    all.retain(|w| w.end >= cutoff);
    Windows { windows: all, read_from_captured: Some(cutoff as i64 - 86_400) }
}

/// One night's values. Breathing rate and skin temperature are NaN when the night has none.
#[derive(Clone, Copy, Debug)]
pub struct Night {
    pub breath: f64,
    pub avg_hr: f64,
    pub low_hr: f64,
    pub hrv: f64,
    pub skin_temp: f64,
    pub duration_s: f64,
}

#[derive(Clone, Debug)]
pub struct Inputs {
    /// 7 x 30, row-major.
    pub series: Vec<f32>,
    pub scalars: [f32; 12],
    /// Local date of index 0, `YYYY-MM-DD`.
    pub date: String,
    /// Nights with a temperature deviation.
    pub days_with_data: usize,
}

#[derive(Clone, Debug)]
pub enum Outcome {
    /// No night with heart rate and HRV records.
    NoNights,
    /// The latest night has no skin temperature deviation.
    MissingLastNight,
    /// More than 7 of the last 14 nights have no skin temperature deviation.
    MissingSleepData,
    Ready(Inputs),
}

fn median(a: &mut [f64]) -> f64 {
    if a.is_empty() {
        return f64::NAN;
    }
    a.sort_by(f64::total_cmp);
    let n = a.len();
    if n % 2 == 1 { a[n / 2] } else { (a[n / 2 - 1] + a[n / 2]) / 2.0 }
}

/// Indices of `t` (sorted) in `[lo, hi]`.
fn span<T>(items: &[T], key: impl Fn(&T) -> f64, lo: f64, hi: f64) -> std::ops::Range<usize> {
    items.partition_point(|x| key(x) < lo)..items.partition_point(|x| key(x) <= hi)
}

fn average(a: &[f64], default: f64) -> f64 {
    if a.is_empty() { default } else { a.iter().sum::<f64>() / a.len() as f64 }
}

fn deviation(a: &[f64], default: f64) -> f64 {
    if a.len() < 2 {
        return default;
    }
    let m = a.iter().sum::<f64>() / a.len() as f64;
    (a.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / a.len() as f64).sqrt()
}

/// Builds the inputs from the rows captured from [`Windows::read_from_captured`] on (tags
/// [`TAG_HRV`], [`TAG_TEMPERATURE`], [`TAG_IBI`], [`TAG_MOTION`] and [`TAG_MET`]; others are ignored).
pub fn build(rows: &[Row], found: &Windows, clock: &RingClock, zones: &Zones, profile: &Profile) -> Outcome {
    let mut hrv: Vec<(f64, f64, f64)> = Vec::new(); // time, RMSSD, heart rate
    let mut temp: Vec<(f64, f64)> = Vec::new();
    let mut beats: Vec<Beat> = Vec::new();
    let mut motion: Vec<(f64, f64)> = Vec::new();
    let mut sed: std::collections::HashMap<i64, f64> = Default::default();
    let mut rest: std::collections::HashMap<i64, f64> = Default::default();
    let mut steps: Vec<(f64, f64)> = Vec::new();
    let mut newest = f64::NEG_INFINITY;
    for (ds, tag, json, cu) in rows {
        let Some(base) = clock.dated_unix_s(*ds, *cu) else { continue };
        let tag = *tag;
        if !(tag == TAG_HRV || tag == TAG_MOTION || tag == TAG_MET || TAG_TEMPERATURE.contains(&tag) || TAG_IBI.contains(&tag)) {
            continue;
        }
        newest = newest.max(base);
        let Ok(v) = serde_json::from_str::<Value>(json) else { continue };
        if tag == TAG_HRV {
            let Some(rm) = v["rmssd_ms"].as_array() else { continue };
            let hb = v["hr_bpm"].as_array();
            let step = v["interval_min"].as_f64().unwrap_or(5.0) * 60.0;
            // the event's time is its last average; earlier ones lie `step` apart before it
            for (i, x) in rm.iter().enumerate() {
                let r = x.as_f64().unwrap_or(0.0);
                if r > 0.0 {
                    let h = hb.and_then(|h| h.get(i)).and_then(Value::as_f64).unwrap_or(f64::NAN);
                    hrv.push((base - (rm.len() - 1 - i) as f64 * step, r, h));
                }
            }
        } else if tag == TAG_MOTION {
            if let Some(s) = v["motion_seconds"].as_f64() {
                motion.push((base, s));
            }
        } else if tag == TAG_MET {
            if let Some(n) = v["step_count"].as_f64() {
                steps.push((base, n));
            }
            let Some(met) = v["met"].as_array() else { continue };
            for (i, x) in met.iter().enumerate() {
                let m = x.as_f64().unwrap_or(1.0);
                let t = base + i as f64 * 60.0;
                let d = local_day(t, zones);
                if m < 1.05 {
                    *rest.entry(d).or_default() += 60.0;
                } else if m < 2.0 {
                    *sed.entry(d).or_default() += 60.0;
                }
            }
        } else if TAG_IBI.contains(&tag) {
            let Some(ibi) = v["ibi_ms"].as_array() else { continue };
            let ibi: Vec<u16> = ibi.iter().map(|x| x.as_u64().unwrap_or(0).min(65535) as u16).collect();
            let quality = v["quality"].as_array();
            beats.extend(beats_from_event(base, &ibi, |k| quality.map_or(true, |q| q.get(k).and_then(Value::as_u64) == Some(1))));
        } else if let Some(arr) = v["temps_c"].as_array() {
            temp.extend(arr.iter().filter_map(Value::as_f64).filter(|t| *t > 20.0).map(|t| (base, t)));
        }
    }
    hrv.sort_by(|a, b| a.0.total_cmp(&b.0));
    temp.sort_by(|a, b| a.0.total_cmp(&b.0));
    motion.sort_by(|a, b| a.0.total_cmp(&b.0));
    beats.sort_by_key(|b| b.0);
    steps.sort_by(|a, b| a.0.total_cmp(&b.0));

    let spans: Vec<(f64, f64)> = found.windows.iter().map(|w| (w.start, w.end)).collect();
    let over: Vec<night_end::Night> =
        night_end::nights(&spans).into_iter().filter(|n| n.is_over(&steps, newest)).collect();
    let is_over = |w: &Window| over.iter().any(|n| w.start >= n.start && w.end <= n.end());

    // wake day -> windows, longest first (ties in the order the ring wrote them)
    let mut by_day: std::collections::BTreeMap<i64, Vec<Window>> = Default::default();
    for w in found.windows.iter().filter(|w| is_over(w)) {
        by_day.entry(local_day(w.end, zones)).or_default().push(*w);
    }
    let mut per_day: std::collections::BTreeMap<i64, Night> = Default::default();
    for (day, mut ws) in by_day {
        ws.sort_by(|a, b| (b.end - b.start).total_cmp(&(a.end - a.start)));
        for w in ws {
            let h = &hrv[span(&hrv, |x| x.0, w.start, w.end)];
            let mut hrs: Vec<f64> = h.iter().map(|x| x.2).filter(|x| x.is_finite()).collect();
            if h.len() < 3 || hrs.len() < 3 {
                continue;
            }
            let low_hr = hrs.iter().copied().fold(f64::INFINITY, f64::min);
            let avg_hr = median(&mut hrs);
            let hrv_med = median(&mut h.iter().map(|x| x.1).collect::<Vec<_>>());
            let t = &temp[span(&temp, |x| x.0, w.start, w.end)];
            let skin = median(&mut t.iter().map(|x| x.1).collect::<Vec<_>>());
            let b = &beats[beats.partition_point(|b| b.0 < (w.start * 1000.0) as i64 - 60_000)
                ..beats.partition_point(|b| b.0 <= (w.end * 1000.0) as i64 + 60_000)];
            let m: Vec<(f64, f64)> = motion[span(&motion, |x| x.0, w.start, w.end)].to_vec();
            let breath = night_breathing(w.start, w.end, b, &m).map_or(f64::NAN, |r| r.0);
            per_day.insert(day, Night { breath, avg_hr, low_hr, hrv: hrv_med, skin_temp: skin, duration_s: w.end - w.start });
            break;
        }
    }
    let Some(&anchor) = per_day.keys().next_back() else { return Outcome::NoNights };

    let col = |pick: &dyn Fn(&Night) -> f64| -> Vec<f32> {
        (0..DAYS as i64).map(|i| per_day.get(&(anchor - i)).map_or(f32::NAN, |n| pick(n) as f32)).collect()
    };
    let breath = col(&|n| n.breath);
    let avg_hr = col(&|n| n.avg_hr);
    let low_hr = col(&|n| n.low_hr);
    let hrv_c = col(&|n| n.hrv);
    let skin: Vec<f64> = (0..DAYS as i64).map(|i| per_day.get(&(anchor - i)).map_or(f64::NAN, |n| n.skin_temp)).collect();
    let mut finite_skin: Vec<f64> = skin.iter().copied().filter(|x| x.is_finite()).collect();
    let base_temp = median(&mut finite_skin.clone());
    let temp_dev: Vec<f32> =
        skin.iter().map(|&s| if s.is_finite() && base_temp.is_finite() { (s - base_temp) as f32 } else { f32::NAN }).collect();
    let lagged = |m: &std::collections::HashMap<i64, f64>| -> Vec<f32> {
        (0..DAYS as i64).map(|i| m.get(&(anchor - i - 1)).map_or(f32::NAN, |&x| x as f32)).collect()
    };
    let sed_c = lagged(&sed);
    let rest_c = lagged(&rest);

    if !temp_dev[0].is_finite() {
        return Outcome::MissingLastNight;
    }
    if temp_dev[..14].iter().filter(|x| !x.is_finite()).count() > 7 {
        return Outcome::MissingSleepData;
    }
    let fin = |a: &[f32]| -> Vec<f64> { a.iter().map(|&x| x as f64).filter(|x| x.is_finite()).collect() };
    let (rhr, hrv_f, sed_f) = (fin(&low_hr), fin(&hrv_c), fin(&sed_c));
    let bmi = profile.weight_kg / (profile.height_m * profile.height_m);
    let sex = match profile.sex.to_ascii_uppercase() {
        'F' => -1.0,
        'O' => 0.0,
        _ => 1.0,
    };
    let (y, mo, d) = civil(anchor);
    // the day of the Unix epoch was a Thursday
    let dow = (anchor + 3).rem_euclid(7) as f32;
    finite_skin.retain(|x| x.is_finite());
    let scalars = [
        profile.age as f32,
        bmi as f32,
        sex,
        dow,
        average(&rhr, 55.0) as f32,
        deviation(&rhr, 3.0) as f32,
        average(&hrv_f, 45.0) as f32,
        deviation(&hrv_f, 6.0) as f32,
        if base_temp.is_finite() { base_temp as f32 } else { 36.0 },
        deviation(&finite_skin, 0.2) as f32,
        average(&sed_f, 30_000.0) as f32,
        deviation(&sed_f, 4_000.0) as f32,
    ];
    let days_with_data = temp_dev.iter().filter(|x| x.is_finite()).count();
    let mut series = Vec::with_capacity(7 * DAYS);
    for c in [&breath, &avg_hr, &low_hr, &hrv_c, &temp_dev, &sed_c, &rest_c] {
        series.extend_from_slice(c);
    }
    Outcome::Ready(Inputs { series, scalars, date: format!("{y:04}-{mo:02}-{d:02}"), days_with_data })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ring ds 0 is this Unix time
    const T0: i64 = 1_800_000_000;

    fn rows_for(nights: usize, ibi_night: Option<usize>) -> (Vec<Row>, Vec<Row>) {
        rows_until(nights, ibi_night, true)
    }

    fn rows_until(nights: usize, ibi_night: Option<usize>, up_after_last: bool) -> (Vec<Row>, Vec<Row>) {
        let mut bed: Vec<Row> = Vec::new();
        let mut rows: Vec<Row> = Vec::new();
        for n in 0..nights {
            // night n: an 8 h window, one per day
            let start = (n as i64) * 864_000 + 100_000;
            let end = start + 288_000;
            bed.push((end, 0x76, json!({ "bedtime_start_ds": start, "bedtime_end_ds": end }).to_string(), T0 + end / 10));
            for k in 0..12 {
                let ds = start + 20_000 + k * 3_000 * 6;
                rows.push((ds, 0x5D, json!({ "interval_min": 5, "rmssd_ms": [40 + n, 41, 42, 43, 44, 45], "hr_bpm": [50 + n, 52, 54, 56, 58, 60] }).to_string(), T0 + ds / 10));
            }
            rows.push((start + 30_000, 0x46, json!({ "temps_c": [34.0 + n as f64 * 0.1, 34.2] }).to_string(), T0 + start / 10));
            // a full day of MET before the wake day: 600 resting and 300 sedentary minutes
            let day_ds = end - 864_000 + 100_000;
            rows.push((day_ds, 0x50, json!({ "met": vec![1.0; 600].into_iter().chain(vec![1.5; 300]).collect::<Vec<f64>>() }).to_string(), T0 + day_ds / 10));
            // up after the night: 400 steps ten minutes after the end, which closes the night
            if up_after_last || n + 1 < nights {
                rows.push((end + 6_000, 0x50, json!({ "met": [], "step_count": 400 }).to_string(), T0 + (end + 6_000) / 10));
            }
            if Some(n) == ibi_night {
                let mut t = start + 10;
                while t < end - 10 {
                    let ibis: Vec<u32> = (0..6).map(|k| (1000.0 + 80.0 * ((t as f64 / 10.0 + k as f64) * 2.0 * std::f64::consts::PI * 0.25).sin()) as u32).collect();
                    rows.push((t, 0x60, json!({ "ibi_ms": ibis }).to_string(), T0 + t / 10));
                    t += 60;
                }
            }
        }
        (bed, rows)
    }

    fn clock() -> RingClock {
        RingClock::from_events(&[(0, 0x42, json!({ "unix_time": T0 }).to_string(), T0)])
    }

    #[test]
    fn matrix_layout_and_baselines() {
        let (bed, rows) = rows_for(10, None);
        let zones = Zones::fixed(3.0);
        let clock = clock();
        let found = windows(&bed, &clock, &zones);
        assert_eq!(found.windows.len(), 10);
        let Outcome::Ready(inp) = build(&rows, &found, &clock, &zones, &Profile::default()) else { panic!("not ready") };
        assert_eq!(inp.series.len(), 7 * DAYS);
        let col = |c: usize, i: usize| inp.series[c * DAYS + i];
        // index 0 is the newest night (n = 9), index 9 the oldest (n = 0)
        assert_eq!(col(2, 0), 52.0); // lowest heart rate: the smallest of 59, 52, 54, 56, 58, 60
        assert_eq!(col(2, 9), 50.0);
        assert_eq!(col(3, 0), 43.5); // median of 49, 41, 42, 43, 44, 45
        assert!(col(0, 0).is_nan()); // no beats: no breathing rate
        assert!(col(2, 10).is_nan()); // only 10 nights
        // night n has skin temperature 34.1 + 0.05 n; the median over the ten nights is 34.325
        assert!((col(4, 0) - 0.225).abs() < 1e-4 && (col(4, 9) + 0.225).abs() < 1e-4);
        // the full day before each wake day: 600 resting and 300 sedentary minutes
        assert_eq!(col(5, 0), 18_000.0);
        assert_eq!(col(6, 0), 36_000.0);
        assert_eq!(inp.days_with_data, 10);
        assert_eq!(inp.scalars[2], 1.0);
        assert!((inp.scalars[1] - 75.0 / (1.70 * 1.70)).abs() < 1e-4);
    }

    #[test]
    fn breathing_rate_of_a_modulated_night() {
        let (bed, rows) = rows_for(10, Some(9));
        let zones = Zones::fixed(3.0);
        let clock = clock();
        let found = windows(&bed, &clock, &zones);
        let Outcome::Ready(inp) = build(&rows, &found, &clock, &zones, &Profile::default()) else { panic!("not ready") };
        let b = inp.series[0];
        assert!((10.0..20.0).contains(&b), "breathing rate {b}");
        assert!(inp.series[DAYS].is_finite());
    }

    #[test]
    fn a_night_in_progress_waits() {
        let zones = Zones::fixed(3.0);
        let clock = clock();
        // the last night has no steps after it and the ring's newest record is its last HRV record
        let (bed, rows) = rows_until(10, None, false);
        let found = windows(&bed, &clock, &zones);
        let Outcome::Ready(waiting) = build(&rows, &found, &clock, &zones, &Profile::default()) else { panic!("not ready") };
        let (bed, rows) = rows_until(10, None, true);
        let Outcome::Ready(up) = build(&rows, &windows(&bed, &clock, &zones), &clock, &zones, &Profile::default()) else { panic!("not ready") };
        // index 0 is the night before, a day earlier
        assert!(waiting.date < up.date, "{} {}", waiting.date, up.date);
        assert_eq!((waiting.days_with_data, up.days_with_data), (9, 10));
    }

    #[test]
    fn too_few_nights() {
        let (bed, rows) = rows_for(1, None);
        let zones = Zones::fixed(3.0);
        let clock = clock();
        let found = windows(&bed, &clock, &zones);
        assert!(matches!(build(&rows, &found, &clock, &zones, &Profile::default()), Outcome::MissingSleepData));
        assert!(matches!(build(&[], &found, &clock, &zones, &Profile::default()), Outcome::NoNights));
        assert!(windows(&[], &clock, &zones).read_from_captured.is_none());
    }
}

//! The daily heart rate: awake heart rate statistics of a day, the same statistics over 30-minute
//! bins, and the restorative time. The rows are one to three rows per daytime heart-rate session
//! (source awake, see [`crate::ported::daytime_hr::awake_rows`]), five-minute rows at night (source rest, see
//! [`crate::ported::daytime_hr::rest_rows`]), and live readings.
//!
//! - Day: local midnight to the next local midnight, both ends inclusive.
//! - Awake: rows of source awake or live, without a quality filter.
//! - 30 min: 48 bins `[start, start + 30 min)` from local midnight over the rows of every source; a
//!   bin's value is the mean of its rows that are not bad (quality bad or absent counts as bad),
//!   else the mean of all its rows; empty bins are dropped; the statistics run on the bin means,
//!   stamped at the bin starts.
//! - Statistics: a stable sort by value of the rows in time order; the minimum is the first (the
//!   earliest of ties) and the maximum the last; the plain mean; the median of the two middle values
//!   for an even count; percentiles by nearest rank, `sorted[min(floor(p / 100 * n), n - 1)]`.
//! - Restorative time: rows flagged restorative, 5-minute windows from `max(first, day start)` to
//!   `last + 1 ms` plus one trailing window, 300 s per window that holds a row.

use std::collections::BTreeMap;

use serde::Serialize;

pub const SOURCE_AWAKE: u8 = 0;
pub const SOURCE_REST: u8 = 2;
pub const SOURCE_LIVE: u8 = 5;
pub const QUALITY_BAD: u8 = 2;
const DAY_MS: i64 = 86_400_000;
const BIN_MS: i64 = 1_800_000;
const WINDOW_MS: i64 = 300_000;

/// One heart-rate row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HrRow {
    pub unix_ms: i64,
    pub bpm: f64,
    pub source: u8,
    /// Good 0, average 1, bad 2; absent for rest rows.
    pub quality: Option<u8>,
    pub restorative: bool,
}

/// Statistics of a set of `(value, unix ms)` pairs.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stats {
    pub average: f64,
    pub median: f64,
    pub minimum: f64,
    pub minimum_unix_ms: i64,
    pub maximum: f64,
    pub maximum_unix_ms: i64,
    pub p5: f64,
    pub p95: f64,
    pub count: usize,
}

/// The statistics of one day. A statistic is `None` when the day has no row for it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DailyHr {
    pub awake: Option<Stats>,
    pub awake_30min: Option<Stats>,
    pub restorative_s: i64,
}

/// Statistics of `(value, unix ms)` pairs in time order, or `None` without a finite value.
pub fn aggregate(pairs: &[(f64, i64)]) -> Option<Stats> {
    let mut s: Vec<(f64, i64)> = pairs.iter().copied().filter(|p| p.0.is_finite()).collect();
    if s.is_empty() {
        return None;
    }
    s.sort_by(|a, b| a.0.total_cmp(&b.0)); // stable: ties keep time order
    let n = s.len();
    let v = |i: usize| s[i].0;
    let pct = |q: f64| v(((q / 100.0 * n as f64).floor() as usize).min(n - 1));
    let median = if n % 2 == 1 { v(n / 2) } else { (v(n / 2 - 1) + v(n / 2)) / 2.0 };
    Some(Stats {
        average: s.iter().map(|p| p.0).sum::<f64>() / n as f64,
        median,
        minimum: s[0].0,
        minimum_unix_ms: s[0].1,
        maximum: s[n - 1].0,
        maximum_unix_ms: s[n - 1].1,
        p5: pct(5.0),
        p95: pct(95.0),
        count: n,
    })
}

/// The 48 half-hour bin values from `start_ms`, `NaN` for an empty bin.
fn bins_30min(rows: &[HrRow], start_ms: i64) -> Vec<(f64, i64)> {
    (0..48)
        .map(|i| {
            let b0 = start_ms + i * BIN_MS;
            let in_bin: Vec<&HrRow> = rows.iter().filter(|r| b0 <= r.unix_ms && r.unix_ms < b0 + BIN_MS).collect();
            let good: Vec<&&HrRow> = in_bin.iter().filter(|r| r.quality.is_some_and(|q| q != QUALITY_BAD)).collect();
            let mean = |xs: &mut dyn Iterator<Item = f64>, n: usize| if n == 0 { f64::NAN } else { xs.sum::<f64>() / n as f64 };
            let value = if good.is_empty() {
                mean(&mut in_bin.iter().map(|r| r.bpm), in_bin.len())
            } else {
                mean(&mut good.iter().map(|r| r.bpm), good.len())
            };
            (value, b0)
        })
        .collect()
}

/// Seconds of restorative time from the rows flagged restorative.
fn restorative_seconds(rows: &[HrRow], start_ms: i64) -> i64 {
    let ts: Vec<i64> = rows.iter().filter(|r| r.restorative).map(|r| r.unix_ms).collect();
    let (Some(&first), Some(&last)) = (ts.first(), ts.last()) else { return 0 };
    let (lo, hi) = (first.max(start_ms), last + 1);
    let mut windows: Vec<(i64, i64)> = (0..).map(|k| lo + k * WINDOW_MS).take_while(|a| *a < hi).map(|a| (a, a + WINDOW_MS)).collect();
    let tail = windows.last().map_or(lo, |w| w.1);
    windows.push((tail, hi));
    300 * windows.iter().filter(|(a, b)| ts.iter().any(|t| a <= t && t < b)).count() as i64
}

/// The day starting at local midnight `start_ms` from heart-rate rows in time order. A statistic
/// is `None` when it has no row.
pub fn daily(rows: &[HrRow], start_ms: i64) -> DailyHr {
    let day: Vec<HrRow> = rows.iter().copied().filter(|r| start_ms <= r.unix_ms && r.unix_ms <= start_ms + DAY_MS).collect();
    let awake: Vec<(f64, i64)> = day
        .iter()
        .filter(|r| r.source == SOURCE_AWAKE || r.source == SOURCE_LIVE)
        .map(|r| (r.bpm, r.unix_ms))
        .collect();
    DailyHr {
        awake: aggregate(&awake),
        awake_30min: aggregate(&bins_30min(&day, start_ms)),
        restorative_s: restorative_seconds(&day, start_ms),
    }
}

/// The days that have a statistic, as `{ "<local date>": DailyHr }`, for the `days` local dates up
/// to the one after the newest unix second `newest_unix`. `day_offset_h` gives the zone offset in
/// hours of a local date (`YYYY-MM-DD`). Days that start after `newest_unix` are skipped.
pub fn by_day(rows: &[HrRow], newest_unix: f64, days: i64, day_offset_h: &dyn Fn(&str) -> f64) -> BTreeMap<String, DailyHr> {
    let mut out = BTreeMap::new();
    let newest_day = (newest_unix / 86_400.0).floor() as i64 + 1;
    for day in (newest_day - days..=newest_day).rev().take(days as usize + 1) {
        let (y, m, d) = oura_protocol::ring_clock::civil(day);
        let ymd = format!("{y:04}-{m:02}-{d:02}");
        let start_ms = ((day * 86_400) as f64 - day_offset_h(&ymd) * 3600.0) as i64 * 1000;
        if start_ms > newest_unix as i64 * 1000 {
            continue;
        }
        let v = daily(rows, start_ms);
        if v.awake.is_some() || v.awake_30min.is_some() {
            out.insert(ymd, v);
        }
        if out.len() as i64 >= days {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(min: i64, bpm: f64, source: u8, quality: Option<u8>) -> HrRow {
        HrRow { unix_ms: min * 60_000, bpm, source, quality, restorative: false }
    }

    #[test]
    fn statistics_follow_the_rules() {
        // ties: the minimum is the earliest, the maximum the latest; even count: mean of the middle two
        let a = aggregate(&[(60.0, 1), (50.0, 2), (70.0, 3), (50.0, 4), (70.0, 5), (55.0, 6)]).unwrap();
        assert_eq!((a.minimum, a.minimum_unix_ms), (50.0, 2));
        assert_eq!((a.maximum, a.maximum_unix_ms), (70.0, 5));
        assert_eq!(a.median, 57.5);
        // nearest rank: floor(0.05 * 6) = 0, floor(0.95 * 6) = 5
        assert_eq!((a.p5, a.p95), (50.0, 70.0));
        assert!(aggregate(&[(f64::NAN, 1)]).is_none());
    }

    #[test]
    fn awake_takes_awake_and_live_rows_and_bins_prefer_rows_that_are_not_bad() {
        let rows = vec![
            row(10, 60.0, SOURCE_AWAKE, Some(0)),
            row(20, 90.0, SOURCE_AWAKE, Some(QUALITY_BAD)),
            row(40, 50.0, SOURCE_REST, None),
            row(45, 52.0, SOURCE_REST, None),
            row(70, 80.0, SOURCE_LIVE, Some(1)),
            row(1440, 100.0, SOURCE_AWAKE, Some(0)), // next midnight: both ends are inclusive
            row(1441, 200.0, SOURCE_AWAKE, Some(0)),
        ];
        let d = daily(&rows, 0);
        let awake = d.awake.as_ref().unwrap();
        assert_eq!(awake.count, 4);
        assert_eq!(awake.average, (60.0 + 90.0 + 80.0 + 100.0) / 4.0);
        // bins: [0,30) good 60 only; [30,60) rest rows have no quality, so their mean; [60,90) 80;
        // the row at 24:00 falls in no bin
        let b = d.awake_30min.as_ref().unwrap();
        assert_eq!(b.count, 3);
        assert_eq!(b.minimum, 51.0);
        assert_eq!(b.maximum, 80.0);
        assert_eq!(d.restorative_s, 0);
    }

    #[test]
    fn restorative_time_counts_windows_holding_a_flagged_row() {
        let mut rows: Vec<HrRow> = [0, 1, 2, 11, 30].iter().map(|&m| row(m, 50.0, SOURCE_REST, None)).collect();
        for r in rows.iter_mut() {
            r.restorative = true;
        }
        // windows from minute 0: [0,5) [5,10) [10,15) [15,20) [20,25) [25,30) and the tail [30,30:00.001)
        assert_eq!(daily(&rows, 0).restorative_s, 300 * 3);
    }

    #[test]
    fn by_day_keeps_days_with_a_statistic_and_serializes_nulls() {
        // 1970-01-02 holds one awake row at 01:00 UTC; the zone is UTC+0 everywhere
        let rows = vec![HrRow { unix_ms: (86_400 + 3_600) * 1000, bpm: 64.0, source: SOURCE_AWAKE, quality: Some(0), restorative: false }];
        let days = by_day(&rows, 86_400.0 + 7_200.0, 3, &|_| 0.0);
        assert_eq!(days.keys().collect::<Vec<_>>(), vec!["1970-01-02"]);
        let v = serde_json::to_value(&days["1970-01-02"]).unwrap();
        assert_eq!(v["awake"]["count"], 1);
        assert_eq!(v["awake_30min"]["average"], 64.0);
        let empty = serde_json::to_value(daily(&rows, 0)).unwrap();
        assert!(empty["awake"].is_null());
    }
}

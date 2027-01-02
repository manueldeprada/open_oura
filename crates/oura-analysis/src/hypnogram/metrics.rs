//! Numbers derived from a night's hypnogram: sleep metrics, the stage-resolved autonomic means.
//! Stage codes are 1=deep 2=light 3=rem 4=wake.
use serde_json::{json, Value};

/// Mean HR / HRV within each sleep stage, mapping each timestamped sample to the
/// hypnogram epoch it falls in (stages tile [start_ds, end_ds] uniformly). Codes
/// 1=deep 2=light 3=rem; wake is excluded (not recovery). Returns per-stage means where
/// samples exist, else `null`.
///
/// Per-stage means (especially deep-sleep HRV, the cleanest recovery signal) stand in for a
/// single overnight HRV slope: nocturnal HRV is stage-driven (deep up, REM down), so a slope
/// mostly tracks stage ordering, not recovery.
pub fn autonomic_by_stage(
    hrv_t: &[(i64, f64)],
    hr_t: &[(i64, f64)],
    stages: &[i64],
    start_ds: i64,
    end_ds: i64,
) -> Value {
    if stages.is_empty() {
        return Value::Null;
    }
    let span = (end_ds - start_ds).max(1) as f64;
    let n = stages.len();
    let stage_at = |time_ds: i64| -> Option<i64> {
        let f = (time_ds - start_ds) as f64 / span;
        if !(0.0..=1.0).contains(&f) {
            return None;
        }
        Some(stages[((f * n as f64) as usize).min(n - 1)])
    };
    // per stage code: (hrv_sum, hrv_n, hr_sum, hr_n)
    let mut acc: std::collections::HashMap<i64, (f64, u32, f64, u32)> = Default::default();
    for &(t, v) in hrv_t {
        if let Some(s) = stage_at(t) {
            let e = acc.entry(s).or_default();
            e.0 += v;
            e.1 += 1;
        }
    }
    for &(t, v) in hr_t {
        if let Some(s) = stage_at(t) {
            let e = acc.entry(s).or_default();
            e.2 += v;
            e.3 += 1;
        }
    }
    let hrv = |c: i64| {
        acc.get(&c)
            .filter(|e| e.1 > 0)
            .map(|e| (e.0 / e.1 as f64).round())
    };
    let hr = |c: i64| {
        acc.get(&c)
            .filter(|e| e.3 > 0)
            .map(|e| (e.2 / e.3 as f64).round())
    };
    json!({
        "hrv_deep": hrv(1), "hrv_light": hrv(2), "hrv_rem": hrv(3),
        "hr_deep":  hr(1),  "hr_light":  hr(2),  "hr_rem":  hr(3),
    })
}

/// Count maximal runs of `code` at least `min_len` epochs long.
pub fn count_bouts(seq: &[i64], code: i64, min_len: usize) -> u32 {
    let mut count = 0;
    let mut run = 0usize;
    for &c in seq {
        if c == code {
            run += 1;
        } else {
            if run >= min_len {
                count += 1;
            }
            run = 0;
        }
    }
    if run >= min_len {
        count += 1;
    }
    count
}

/// Count periods of `code`, merging two runs separated by fewer than `merge_gap`
/// non-`code` epochs into one, then keeping only merged periods of at least `min_len`.
pub fn count_periods(seq: &[i64], code: i64, merge_gap: usize, min_len: usize) -> u32 {
    // collect (start,end) runs of the code
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < seq.len() {
        if seq[i] == code {
            let start = i;
            while i < seq.len() && seq[i] == code {
                i += 1;
            }
            runs.push((start, i));
        } else {
            i += 1;
        }
    }
    if runs.is_empty() {
        return 0;
    }
    // merge runs closer than merge_gap
    let mut merged: Vec<(usize, usize)> = vec![runs[0]];
    for &(s, e) in &runs[1..] {
        let last = merged.last_mut().unwrap();
        if s - last.1 < merge_gap {
            last.1 = e;
        } else {
            merged.push((s, e));
        }
    }
    merged.iter().filter(|(s, e)| e - s >= min_len).count() as u32
}

/// Science-based per-night sleep metrics derived from the model hypnogram (per-epoch
/// codes 1=deep 2=light 3=rem 4=wake). The epoch length is inferred from the night's
/// in-bed window so we never hardcode the model's 30 s cadence. Returns clinical
/// readouts (onset latency, REM latency, WASO, awakenings, cycles, fragmentation) plus
/// the deep/REM front-vs-back-half split, and the asleep seconds used for sleep debt.
pub fn sleep_metrics(stages: &[i64], in_bed_s: f64) -> (Value, i32) {
    let n = stages.len();
    if n == 0 || stages.iter().any(|c| !(1..=4).contains(c)) {
        return (Value::Null, 0);
    }
    let epoch_min = in_bed_s / 60.0 / n as f64;
    let is_sleep = |c: i64| (1..=3).contains(&c);
    let onset = stages.iter().position(|&c| is_sleep(c));
    let final_sleep = stages.iter().rposition(|&c| is_sleep(c));
    let (Some(onset), Some(final_sleep)) = (onset, final_sleep) else {
        return (Value::Null, 0);
    };
    let sleep_span = &stages[onset..=final_sleep];
    let asleep_epochs = stages.iter().filter(|&&c| is_sleep(c)).count();
    let asleep_min = asleep_epochs as f64 * epoch_min;

    // WASO + awakenings: wake epochs strictly inside the sleep period. An awakening is
    // a wake bout of at least ~1 min (min_wake epochs) so brief scoring flicker doesn't
    // inflate the count.
    let waso_epochs = sleep_span.iter().filter(|&&c| c == 4).count();
    let min_wake = (1.0 / epoch_min).ceil() as usize; // ≥ ~1 minute
    let awakenings = count_bouts(sleep_span, 4, min_wake.max(1));

    let rem_latency = stages[onset..]
        .iter()
        .position(|&c| c == 3)
        .map(|i| i as f64 * epoch_min);

    // Sleep cycles ≈ REM periods: a REM period is a run of REM, merging gaps shorter
    // than ~15 min and requiring the period to reach a few minutes, otherwise 30 s
    // REM flecks read as dozens of "cycles".
    let merge_gap = (15.0 / epoch_min).round() as usize;
    let min_rem = (3.0 / epoch_min).ceil() as usize;
    let cycles = count_periods(sleep_span, 3, merge_gap.max(1), min_rem.max(1));

    // fragmentation: stage changes per hour of sleep.
    let transitions = sleep_span.windows(2).filter(|w| w[0] != w[1]).count();
    let frag_index = if asleep_min > 0.0 {
        transitions as f64 / (asleep_min / 60.0)
    } else {
        0.0
    };

    // deep/REM concentration: share of each stage that falls in the first half of the
    // sleep period (healthy sleep front-loads deep, back-loads REM).
    let mid = onset + (final_sleep - onset) / 2;
    let half_pct = |code: i64| -> Option<f64> {
        let total = stages.iter().filter(|&&c| c == code).count();
        if total == 0 {
            return None;
        }
        let first = stages[onset..=mid].iter().filter(|&&c| c == code).count();
        Some((first as f64 / total as f64 * 100.0).round())
    };

    let round1 = |x: f64| (x * 10.0).round() / 10.0;
    let metrics = json!({
        "asleep_min": round1(asleep_min),
        "sol_min": round1(onset as f64 * epoch_min),
        "rem_latency_min": rem_latency.map(round1),
        "waso_min": round1(waso_epochs as f64 * epoch_min),
        "awakenings": awakenings,
        "cycles": cycles,
        "frag_index": round1(frag_index),
        "deep_first_half_pct": half_pct(1),
        "rem_first_half_pct": half_pct(3),
    });
    (metrics, (asleep_min * 60.0) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypnogram::stages::smooth_stages;

    #[test]
    fn unknown_epochs_give_no_metrics() {
        let stages: Vec<i64> = [0; 480].into_iter().chain([2; 480]).collect();
        assert_eq!(sleep_metrics(&smooth_stages(&stages, 5), 8.0 * 3600.0), (Value::Null, 0));
        assert_eq!(sleep_metrics(&[], 3600.0), (Value::Null, 0));
        assert_eq!(sleep_metrics(&[4; 40], 1200.0), (Value::Null, 0));
    }

    #[test]
    fn metrics_of_a_night_with_an_hour_of_latency() {
        // 8 h in 960 epochs of 30 s: 1 h awake, then light
        let stages: Vec<i64> = [4; 120].into_iter().chain([2; 840]).collect();
        let (metrics, asleep) = sleep_metrics(&stages, 8.0 * 3600.0);
        assert_eq!(metrics["sol_min"], 60.0);
        assert_eq!(metrics["asleep_min"], 420.0);
        assert_eq!(metrics["waso_min"], 0.0);
        assert_eq!(metrics["awakenings"], 0);
        assert_eq!(metrics["cycles"], 0);
        assert!(metrics["rem_latency_min"].is_null());
        assert!(metrics["deep_first_half_pct"].is_null());
        assert_eq!(asleep, 7 * 3600);
    }

    #[test]
    fn metrics_count_awakenings_cycles_and_first_half_shares() {
        // 30 s epochs: 10 light, 4 wake (2 min), 10 light, 20 rem, 20 deep, 10 light
        let mut stages = vec![2; 10];
        stages.extend([4; 4]);
        stages.extend([2; 10]);
        stages.extend([3; 20]);
        stages.extend([1; 20]);
        stages.extend([2; 10]);
        let (metrics, asleep) = sleep_metrics(&stages, stages.len() as f64 * 30.0);
        assert_eq!(metrics["sol_min"], 0.0);
        assert_eq!(metrics["waso_min"], 2.0);
        assert_eq!(metrics["awakenings"], 1);
        assert_eq!(metrics["cycles"], 1);
        assert_eq!(metrics["rem_latency_min"], 12.0);
        // 5 stage changes (2->4, 4->2, 2->3, 3->1, 1->2) over 35 min asleep: 8.57 per hour
        assert_eq!(metrics["frag_index"], 8.6);
        assert_eq!(metrics["asleep_min"], 35.0);
        // the first half of the sleep span is epochs 0..=36: the 20 rem epochs sit at 24..44, 13 of them in it
        assert_eq!(metrics["rem_first_half_pct"], 65.0);
        assert_eq!(metrics["deep_first_half_pct"], 0.0);
        assert_eq!(asleep, 35 * 60);
    }

    #[test]
    fn bouts_and_periods() {
        let seq = [4, 4, 2, 4, 4, 4, 2, 2, 4];
        assert_eq!(count_bouts(&seq, 4, 2), 2);
        assert_eq!(count_bouts(&seq, 4, 3), 1);
        assert_eq!(count_bouts(&seq, 4, 1), 3);
        // rem runs at 0..2, 3..6 and 9..10: the first two are one epoch apart
        let rem = [3, 3, 2, 3, 3, 3, 2, 2, 2, 3];
        assert_eq!(count_periods(&rem, 3, 2, 4), 1);
        assert_eq!(count_periods(&rem, 3, 1, 3), 1);
        assert_eq!(count_periods(&rem, 3, 1, 5), 0);
        assert_eq!(count_periods(&[2, 2], 3, 2, 1), 0);
    }

    #[test]
    fn autonomic_means_follow_the_stage_at_each_sample_time() {
        // 4 epochs over [0, 4000): light light rem rem
        let stages = [2, 2, 3, 3];
        let hr_t = [(500, 60.0), (1500, 62.0), (2500, 50.0), (3500, 52.0), (5000, 99.0)];
        let hrv_t = [(500, 40.0), (2500, 80.0), (3500, 84.0)];
        let a = autonomic_by_stage(&hrv_t, &hr_t, &stages, 0, 4000);
        assert_eq!(a["hr_light"], 61.0);
        assert_eq!(a["hr_rem"], 51.0);
        assert_eq!(a["hrv_light"], 40.0);
        assert_eq!(a["hrv_rem"], 82.0);
        assert!(a["hr_deep"].is_null());
        assert!(a["hrv_deep"].is_null());
        assert!(autonomic_by_stage(&hrv_t, &hr_t, &[], 0, 4000).is_null());
    }
}

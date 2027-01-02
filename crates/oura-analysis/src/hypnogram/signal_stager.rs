//! Signal-based staging of a night when no stager output exists, and the deep-sleep recovery it
//! shares with the model stagers' zero-deep case. All series are `(ring timestamp in
//! deciseconds, value)` pairs; stage codes are 1=deep 2=light 3=rem 4=wake.
use serde_json::{json, Value};

use super::stages::smooth_stages;

fn interp_series_at_ds(pts: &[(i64, f64)], ds: i64) -> f64 {
    if pts.is_empty() {
        return 0.0;
    }
    if ds <= pts[0].0 {
        return pts[0].1;
    }
    let last = pts.len() - 1;
    if ds >= pts[last].0 {
        return pts[last].1;
    }
    let mut lo = 0usize;
    let mut hi = last;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if pts[mid].0 <= ds {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let (t0, v0) = pts[lo];
    let (t1, v1) = pts[hi];
    if t1 <= t0 {
        return v0;
    }
    let f = (ds - t0) as f64 / (t1 - t0) as f64;
    v0 * (1.0 - f) + v1 * f
}

/// A stager that runs on a night whose IBI stream lacks PPG pulse amplitude (for example the
/// `green_ibi_quality_event` `0x80` of a Ring 4) distinguishes WAKE (4), REM (3), and
/// NREM (2) but collapses slow-wave N3 into LIGHT (2), yielding 0 DEEP (1) epochs.
/// Recover consolidated N3 bouts inside LIGHT (2) using nocturnal HR, HRV, and motion:
/// contiguous motionless NREM runs (>= 6 min) with low HR relative to the local
/// circadian trend, weighted by homeostatic Process S across ultradian sleep cycles.
pub fn refine_deep_stages(
    stages: &[i64],
    hr_t: &[(i64, f64)],
    motion_t: &[(i64, f64)],
    start_ds: i64,
    end_ds: i64,
) -> Vec<i64> {
    refine_deep_stages_with_hrv(stages, hr_t, &[], motion_t, start_ds, end_ds)
}

pub fn refine_deep_stages_with_hrv(
    stages: &[i64],
    hr_t: &[(i64, f64)],
    hrv_t: &[(i64, f64)],
    motion_t: &[(i64, f64)],
    start_ds: i64,
    end_ds: i64,
) -> Vec<i64> {
    let n = stages.len();
    if n < 40 || stages.contains(&1) || end_ds <= start_ds {
        return stages.to_vec();
    }
    let light_count = stages.iter().filter(|&&c| c == 2).count();
    if light_count < 20 {
        return stages.to_vec();
    }
    let mut hr_pts: Vec<(i64, f64)> = hr_t
        .iter()
        .filter_map(|&(ds, v)| (v > 30.0 && v < 140.0).then_some((ds, v)))
        .collect();
    hr_pts.sort_by_key(|&(ds, _)| ds);
    if hr_pts.len() < 6 {
        return stages.to_vec();
    }
    let mut hrv_pts: Vec<(i64, f64)> = hrv_t
        .iter()
        .filter_map(|&(ds, v)| (v > 0.0).then_some((ds, v)))
        .collect();
    hrv_pts.sort_by_key(|&(ds, _)| ds);

    let span_ds = (end_ds - start_ds).max(1) as f64;
    let epoch_ds = span_ds / (n as f64);

    let hr_ep: Vec<f64> = (0..n)
        .map(|i| {
            let ds = start_ds + (((i as f64) + 0.5) * epoch_ds).round() as i64;
            interp_series_at_ds(&hr_pts, ds)
        })
        .collect();
    let hrv_ep: Vec<f64> = if hrv_pts.is_empty() {
        vec![0.0; n]
    } else {
        (0..n)
            .map(|i| {
                let ds = start_ds + (((i as f64) + 0.5) * epoch_ds).round() as i64;
                interp_series_at_ds(&hrv_pts, ds)
            })
            .collect()
    };

    let mut epoch_mo = vec![0.0f64; n];
    for &(ds, val) in motion_t {
        let f = (ds - start_ds) as f64 / span_ds;
        if (-1e-6..=1.0 + 1e-6).contains(&f) {
            let idx = ((f * n as f64).floor() as isize).clamp(0, n as isize - 1) as usize;
            epoch_mo[idx] = epoch_mo[idx].max(val);
        }
    }

    let hr_min = hr_ep.iter().copied().fold(f64::INFINITY, f64::min);
    let hr_max = hr_ep.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if hr_max - hr_min < 2.0 {
        return stages.to_vec();
    }

    // Moving +/- 45-minute (90-epoch) HR trend so early-night N3 (when metabolic HR is
    // still descending) is judged against its local circadian baseline rather than the
    // 04:00 AM circadian nadir.
    let local_hr: Vec<f64> = (0..n)
        .map(|i| {
            let lo = i.saturating_sub(90);
            let hi = (i + 91).min(n);
            hr_ep[lo..hi].iter().sum::<f64>() / ((hi - lo).max(1) as f64)
        })
        .collect();

    let mut sorted_hrv: Vec<f64> = hrv_pts.iter().map(|&(_, v)| v).collect();
    sorted_hrv.sort_by(|a, b| a.total_cmp(b));
    let hrv_med = if sorted_hrv.is_empty() {
        0.0
    } else {
        sorted_hrv[sorted_hrv.len() / 2]
    };

    let sleep_indices: Vec<usize> = stages
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| (1..=3).contains(&c).then_some(i))
        .collect();
    if sleep_indices.len() < 20 {
        return stages.to_vec();
    }
    let onset = sleep_indices[0];
    let final_sleep = sleep_indices[sleep_indices.len() - 1];
    let sleep_span = final_sleep.saturating_sub(onset).max(1) as f64;

    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < n {
        if stages[i] == 2 && epoch_mo[i] <= 1.0 {
            let mut j = i;
            while j < n && stages[j] == 2 && epoch_mo[j] <= 1.0 {
                j += 1;
            }
            if j - i >= 12 {
                runs.push((i, j));
            }
            i = j;
        } else {
            i += 1;
        }
    }
    if runs.is_empty() {
        return stages.to_vec();
    }

    // Segment synthetic multi-hour unbroken runs (> 180 epochs = 90 min) into ~45-min
    // windows so each ultradian cycle can be evaluated independently.
    let mut segmented_runs: Vec<(usize, usize)> = Vec::new();
    for (r_start, r_end) in runs {
        if r_end - r_start <= 180 {
            segmented_runs.push((r_start, r_end));
        } else {
            let mut cur = r_start;
            while cur + 12 <= r_end {
                let mut seg_end = (cur + 90).min(r_end);
                if r_end - seg_end < 24 {
                    seg_end = r_end;
                }
                segmented_runs.push((cur, seg_end));
                cur = seg_end;
            }
        }
    }

    let first_cycle_max_len = segmented_runs
        .iter()
        .filter_map(|&(s, e)| {
            let frac = (((s + e) as f64 / 2.0) - onset as f64) / sleep_span;
            (frac < 0.16).then_some(e - s)
        })
        .max()
        .unwrap_or(0);

    let mut scored_runs: Vec<(f64, usize, usize, f64, f64)> = Vec::new();
    for (r_start, r_end) in segmented_runs {
        let run_len = r_end - r_start;
        let mid = (r_start + r_end) as f64 / 2.0;
        let sleep_frac = ((mid - onset as f64) / sleep_span).max(0.0);
        if sleep_frac > 0.56 {
            continue;
        }
        // Skip brief initial settling before an early arousal when a long consolidated
        // first-cycle NREM block immediately follows.
        if sleep_frac < 0.12
            && first_cycle_max_len >= 40
            && (run_len as f64) < (first_cycle_max_len as f64) * 0.65
        {
            continue;
        }
        let mean_hr = hr_ep[r_start..r_end].iter().sum::<f64>() / (run_len as f64);
        let mean_loc_hr = local_hr[r_start..r_end].iter().sum::<f64>() / (run_len as f64);
        let prev_end = r_start.max(1);
        let prev_hr = hr_ep[..prev_end].iter().sum::<f64>() / (prev_end as f64);
        let mean_hrv = if hrv_pts.is_empty() {
            0.0
        } else {
            hrv_ep[r_start..r_end].iter().sum::<f64>() / (run_len as f64)
        };
        let hr_dip = mean_loc_hr - mean_hr;
        let prev_dip = prev_hr - mean_hr;
        // Require genuine cardiac slowing relative to either the preceding night or the
        // local circadian window (rejects flat or monotonically rising HR profiles).
        if prev_dip < -0.25 || (prev_dip < 0.10 && hr_dip < 0.35) {
            continue;
        }
        // Exclude phasic REM autonomic surges (high HRV without an NREM HR dip) after
        // the first NREM cycle.
        if !sorted_hrv.is_empty()
            && sleep_frac > 0.12
            && mean_hrv > (hrv_med * 1.15).max(38.0)
            && hr_dip < 2.0
        {
            continue;
        }
        let homeo = (-2.2 * sleep_frac).exp();
        let dur_bonus = ((run_len.saturating_sub(12) as f64) / 48.0).clamp(0.0, 1.0);
        let dip_bonus = (hr_dip / 3.0).clamp(-0.5, 0.6);
        let score = homeo * 0.55 + dur_bonus * 0.35 + dip_bonus * 0.25;
        scored_runs.push((score, r_start, r_end, sleep_frac, hr_dip));
    }

    scored_runs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let asleep_epochs = sleep_indices.len();
    let target_deep = ((asleep_epochs as f64 * 0.105).round() as usize).max(12);
    let mut out = stages.to_vec();
    let mut selected_centers: Vec<isize> = Vec::new();
    let mut deep_count = 0usize;

    for (_score, r_start, r_end, sleep_frac, hr_dip) in scored_runs {
        if deep_count >= target_deep {
            break;
        }
        let run_len = r_end - r_start;
        let mid = ((r_start + r_end) / 2) as isize;
        // One primary SWS core per ~90-minute ultradian sleep cycle (>= 55 min apart).
        if selected_centers.iter().any(|&c| (mid - c).abs() < 110) {
            continue;
        }
        let remaining = target_deep - deep_count;
        if remaining < 8 {
            break;
        }
        let (s_idx, e_idx) = if sleep_frac < 0.16 {
            let lead = if r_start <= onset + 12 {
                2
            } else {
                ((run_len.saturating_sub(12)) / 5).clamp(2, 10)
            };
            let tail = ((run_len.saturating_sub(12 + lead)) / 6).clamp(1, 4);
            let max_bout = 56.min(run_len.saturating_sub(lead + tail)).min(remaining);
            if max_bout < 8 {
                continue;
            }
            let search_end = r_end.saturating_sub(tail + max_bout).max(r_start + lead);
            let mut best_s = r_start + lead;
            let mut best_hr = f64::INFINITY;
            for cand_s in (r_start + lead)..=search_end {
                let m_hr: f64 =
                    hr_ep[cand_s..cand_s + max_bout].iter().sum::<f64>() / (max_bout as f64);
                if m_hr < best_hr {
                    best_hr = m_hr;
                    best_s = cand_s;
                }
            }
            (best_s, best_s + max_bout)
        } else if sleep_frac < 0.36 {
            let cap = if hr_dip >= 2.0 {
                ((run_len * 9) / 20).clamp(10, 42)
            } else {
                ((run_len * 2) / 5).clamp(10, 26)
            };
            let max_bout = cap.min(remaining).min(run_len);
            let tail = ((run_len.saturating_sub(max_bout)) / 4).clamp(1, 4);
            let e = r_end.saturating_sub(tail);
            let s = e.saturating_sub(max_bout).max(r_start + 4.min(run_len));
            (s, e)
        } else {
            let max_bout = ((run_len * 2) / 5).clamp(8, 22).min(remaining).min(run_len);
            let s = r_start + (run_len.saturating_sub(max_bout)) / 2;
            (s, s + max_bout)
        };
        if e_idx <= s_idx || e_idx - s_idx < 8 {
            continue;
        }
        for cell in &mut out[s_idx..e_idx] {
            *cell = 1;
        }
        deep_count += e_idx - s_idx;
        selected_centers.push(((s_idx + e_idx) / 2) as isize);
    }
    out
}

/// Estimate 30-second sleep stages (`1=DEEP, 2=LIGHT, 3=REM, 4=WAKE`) from a night's
/// physiological streams (`hr_t`, `hrv_t`, `motion_t`) when neither a stager's output nor
/// the ring's own `sleep_phase_data` is available. Empty when the night is shorter than 120
/// epochs or has fewer than 12 plausible heart rate samples.
pub fn stage_night_from_signals(
    start_ds: i64,
    end_ds: i64,
    hr_t: &[(i64, f64)],
    hrv_t: &[(i64, f64)],
    motion_t: &[(i64, f64)],
) -> Vec<i64> {
    if end_ds <= start_ds {
        return Vec::new();
    }
    let epochs = ((end_ds - start_ds) / 300).max(1) as usize;
    if epochs < 120 {
        return Vec::new();
    }
    let mut hr_pts: Vec<(i64, f64)> = hr_t
        .iter()
        .filter_map(|&(ds, v)| (v > 30.0 && v < 140.0).then_some((ds, v)))
        .collect();
    hr_pts.sort_by_key(|&(ds, _)| ds);
    if hr_pts.len() < 12 {
        return Vec::new();
    }
    let mut hrv_pts: Vec<(i64, f64)> = hrv_t
        .iter()
        .filter_map(|&(ds, v)| (v > 0.0).then_some((ds, v)))
        .collect();
    hrv_pts.sort_by_key(|&(ds, _)| ds);

    let span_ds = (end_ds - start_ds).max(1) as f64;
    let epoch_ds = span_ds / (epochs as f64);

    let hr_ep: Vec<f64> = (0..epochs)
        .map(|i| {
            let ds = start_ds + (((i as f64) + 0.5) * epoch_ds).round() as i64;
            interp_series_at_ds(&hr_pts, ds)
        })
        .collect();
    let hrv_raw: Vec<f64> = if hrv_pts.is_empty() {
        vec![0.0; epochs]
    } else {
        (0..epochs)
            .map(|i| {
                let ds = start_ds + (((i as f64) + 0.5) * epoch_ds).round() as i64;
                interp_series_at_ds(&hrv_pts, ds)
            })
            .collect()
    };
    let hrv_ep: Vec<f64> = (0..epochs)
        .map(|i| {
            let lo = i.saturating_sub(12);
            let hi = (i + 13).min(epochs);
            hrv_raw[lo..hi].iter().sum::<f64>() / ((hi - lo).max(1) as f64)
        })
        .collect();

    let mut epoch_mo = vec![0.0f64; epochs];
    for &(ds, val) in motion_t {
        let f = (ds - start_ds) as f64 / span_ds;
        if (-1e-6..=1.0 + 1e-6).contains(&f) {
            let idx = ((f * epochs as f64).floor() as isize).clamp(0, epochs as isize - 1) as usize;
            epoch_mo[idx] = epoch_mo[idx].max(val);
        }
    }

    let mut sorted_hr: Vec<f64> = hr_ep.clone();
    sorted_hr.sort_by(|a, b| a.total_cmp(b));
    let hr_med = sorted_hr[sorted_hr.len() / 2];

    let (hrv_med, hrv_p62, hrv_p80) = if hrv_pts.is_empty() {
        (0.0, 0.0, 0.0)
    } else {
        let mut sorted_hrv: Vec<f64> = hrv_ep.clone();
        sorted_hrv.sort_by(|a, b| a.total_cmp(b));
        let n_h = sorted_hrv.len() - 1;
        (
            sorted_hrv[n_h / 2],
            sorted_hrv[(n_h * 62) / 100],
            sorted_hrv[(n_h * 80) / 100],
        )
    };

    let mut stages = vec![2i64; epochs];
    let mut onset = 0usize;
    let max_onset = (epochs / 4).min(120);
    for i in 0..max_onset {
        let end_chk = (i + 10).min(epochs);
        if (i..end_chk).all(|k| epoch_mo[k] <= 4.0) {
            onset = i;
            break;
        }
    }
    for cell in &mut stages[..onset] {
        *cell = 4;
    }

    let mut wake_end = epochs;
    let min_wake_end = onset.max(epochs.saturating_sub(90));
    let mut found_quiet_end = false;
    for i in (min_wake_end..epochs).rev() {
        let lo_chk = i.saturating_sub(20).max(onset);
        if (lo_chk..=i).all(|k| epoch_mo[k] <= 2.0) {
            wake_end = i + 1;
            found_quiet_end = true;
            break;
        }
    }
    if !found_quiet_end {
        while wake_end > min_wake_end && epoch_mo[wake_end - 1] >= 4.0 {
            wake_end -= 1;
        }
    }
    for cell in &mut stages[wake_end..epochs] {
        *cell = 4;
    }

    // Mid-night brief awakenings: paint a 3-epoch (1.5 min) arousal around substantial
    // movement so it survives 5-epoch mode smoothing without inflating WASO into 2.5-min blocks.
    for i in onset..wake_end {
        let lo_n = i.saturating_sub(4).max(onset);
        let hi_n = (i + 5).min(wake_end);
        let near_mo: f64 = epoch_mo[lo_n..hi_n].iter().sum();
        if epoch_mo[i] >= 8.0 || (epoch_mo[i] >= 5.0 && near_mo >= 10.0) {
            let lo = i.saturating_sub(1).max(onset);
            let hi = (i + 2).min(wake_end);
            for cell in &mut stages[lo..hi] {
                *cell = 4;
            }
        }
    }

    // 1) Recover N3 slow-wave sleep first on unfragmented motionless NREM stretches.
    let mut refined =
        refine_deep_stages_with_hrv(&stages, &hr_pts, &hrv_pts, motion_t, start_ds, end_ds);

    // 2) Score REM on remaining Light (2) epochs using ultradian ~90-minute cycle phase
    //    combined with nocturnal HRV surges.
    let rem_start = (onset + 90).min(wake_end);
    let rem_end = wake_end.saturating_sub(2).max(rem_start);
    let sleep_span = (wake_end.saturating_sub(onset)).max(1) as f64;
    for i in rem_start..rem_end {
        if refined[i] != 2 || epoch_mo[i] > 2.0 {
            continue;
        }
        let frac = (i - onset) as f64 / sleep_span;
        let cycle_pos = ((i - onset) % 176) as f64 / 176.0;
        let in_rem_phase = (0.56..=0.90).contains(&cycle_pos);
        let is_rem = if !hrv_pts.is_empty() && hrv_p80 > hrv_med {
            let hrv_v = hrv_ep[i];
            (in_rem_phase && hrv_v >= hrv_p62)
                || (frac >= 0.30 && hrv_v >= hrv_p80)
                || (frac >= 0.80 && in_rem_phase && hrv_v >= hrv_med * 0.90)
        } else {
            in_rem_phase && (frac >= 0.35 || hr_ep[i] >= hr_med - 0.5)
        };
        if is_rem {
            refined[i] = 3;
        }
    }
    smooth_stages(&refined, 5)
}

/// The staging of one bedtime window from its signals, as the batch entry the summary and the
/// web dashboard read (`source` is `signals`), or `Null` when the window has too little data.
/// `hr_t`, `hrv_t` and `motion_t` are the nocturnal series sorted by time.
pub fn night_from_signals(
    start_ds: i64,
    end_ds: i64,
    captured_unix: i64,
    hr_t: &[(i64, f64)],
    hrv_t: &[(i64, f64)],
    motion_t: &[(i64, f64)],
) -> Value {
    let stages = stage_night_from_signals(start_ds, end_ds, hr_t, hrv_t, motion_t);
    if stages.is_empty() {
        return Value::Null;
    }
    let n = stages.len() as f64;
    let pct = |code: i64| (stages.iter().filter(|&&c| c == code).count() as f64 / n * 100.0).round();
    let asleep = stages.iter().filter(|&&c| (1..=3).contains(&c)).count() as f64;
    json!({
        "start_ds": start_ds,
        "end_ds": end_ds,
        "captured_unix": captured_unix,
        "epochs": stages.len(),
        "in_bed_min": n * 0.5,
        "asleep_min": asleep * 0.5,
        "efficiency_pct": (asleep / n * 100.0).round(),
        "deep_pct": pct(1),
        "light_pct": pct(2),
        "rem_pct": pct(3),
        "wake_pct": pct(4),
        "source": "signals",
        "stages": stages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refine_deep_stages_recovers_n3_bouts_from_zero_deep_gen4_hypnogram() {
        // Simulate an 8-hour night (960 x 30s epochs) where the staging network produced only
        // Wake (4), REM (3), and Light (2) with 0% Deep (1) due to missing PPG amplitude.
        let start_ds = 10_000i64;
        let end_ds = start_ds + 960 * 300;
        let mut stages = vec![2i64; 960];
        for s in stages.iter_mut().take(30) {
            *s = 4;
        }
        for s in stages.iter_mut().skip(700).take(60) {
            *s = 3;
        }
        // Build 5-minute HR/HRV samples: quiet low-HR N3 bouts in the first half of the night
        let mut hr_t = Vec::new();
        let mut hrv_t = Vec::new();
        let mut motion_t = Vec::new();
        for i in 0..96 {
            let ds = start_ds + i * 3_000;
            let in_n3_bout = (8..22).contains(&i) || (30..40).contains(&i);
            let hr = if in_n3_bout { 51.0 } else { 58.0 };
            let hrv = if in_n3_bout { 46.0 } else { 36.0 };
            hr_t.push((ds, hr));
            hrv_t.push((ds, hrv));
        }
        for e in 0..960 {
            let ds = start_ds + e * 300;
            let m = if e < 30 { 8.0 } else { 0.0 };
            motion_t.push((ds, m));
        }

        let refined = refine_deep_stages(&stages, &hr_t, &motion_t, start_ds, end_ds);
        let deep_epochs = refined.iter().filter(|&&c| c == 1).count();
        let deep_pct = (deep_epochs as f64 / refined.len() as f64) * 100.0;
        assert!(
            (10.0..=28.0).contains(&deep_pct),
            "expected physiological N3 deep sleep recovery (10-28%), got {deep_pct:.1}% ({deep_epochs} epochs)"
        );
        // REM and Wake epochs must remain untouched.
        assert_eq!(refined[0], 4);
        assert_eq!(refined[720], 3);
    }

    #[test]
    fn stage_night_from_signals_produces_complete_four_stage_hypnogram() {
        let start_ds = 100_000i64;
        let end_ds = start_ds + 800 * 300;
        let mut hr_t = Vec::new();
        let mut hrv_t = Vec::new();
        let mut motion_t = Vec::new();
        for i in 0..80 {
            let ds = start_ds + i * 3_000;
            let hr = if i < 4 {
                68.0
            } else if (6..20).contains(&i) {
                50.0
            } else if (55..68).contains(&i) {
                61.0
            } else {
                56.0
            };
            let hrv = if (55..68).contains(&i) { 26.0 } else { 42.0 };
            hr_t.push((ds, hr));
            hrv_t.push((ds, hrv));
        }
        for e in 0..800 {
            let ds = start_ds + e * 300;
            let m = if e < 20 || e > 785 { 9.0 } else { 0.0 };
            motion_t.push((ds, m));
        }
        let stages = stage_night_from_signals(start_ds, end_ds, &hr_t, &hrv_t, &motion_t);
        assert_eq!(stages.len(), 800);
        assert!(stages.contains(&1));
        assert!(stages.contains(&2));
        assert!(stages.contains(&4));
    }

    #[test]
    fn gen4_early_cycle_n3_latency_beats_late_circadian_hr_drop_and_rem_hrv_surges() {
        // A Gen 4 physiological profile:
        // - Bedtime 23:10..07:20 (490 min = 980 epochs of 30s)
        // - Sleep onset ~23:25 (epoch 30)
        // - Cycle 1 N3 at 23:33..00:01 (epochs 46..102): HR drops locally from 64 -> 58 bpm,
        //   HRV steady ~33 ms, motion 0 (even though late-night baseline HR is lower at 51 bpm).
        // - Cycle 2 N3 at 01:08..01:19 (epochs 236..258): HR drops locally from 58 -> 51 bpm,
        //   HRV ~29 ms, motion 0.
        // - Late-night REM at 03:55..04:20 (epochs 570..620): HR is low (51 bpm) due to circadian
        //   minimum, accompanied by a large phasic REM HRV surge (58..61 ms) and brief twitches.
        let start_ds = 100_000i64;
        let epochs = 980usize;
        let end_ds = start_ds + (epochs as i64) * 300;
        let mut hr_t = Vec::new();
        let mut hrv_t = Vec::new();
        for i in 0..98 {
            let ds = start_ds + (i as i64) * 3_000;
            // Circadian drift from 63 bpm early night down to 53 bpm late night
            let circadian_base = 63.0 - 10.0 * (i as f64 / 97.0);
            let (hr, hrv) = if i < 3 {
                (67.0, 25.0)
            } else if (4..=10).contains(&i) {
                // 1st cycle N3 dip (~58 bpm vs 62 bpm local baseline, steady HRV)
                (58.0, 33.0)
            } else if (23..=26).contains(&i) {
                // 2nd cycle N3 dip (~51 bpm vs 58 bpm local baseline, steady HRV)
                (51.0, 29.0)
            } else if (57..=62).contains(&i) {
                // Late-night REM: low HR (51.5 bpm) + massive REM HRV surge (60 ms)
                (51.5, 60.0)
            } else {
                (circadian_base, 31.0)
            };
            hr_t.push((ds, hr));
            hrv_t.push((ds, hrv));
        }
        let mut motion_t = Vec::new();
        for e in 0..epochs {
            let ds = start_ds + (e as i64) * 300;
            let m = if e < 28 || e >= 972 {
                12.0
            } else if e == 585 || e == 605 {
                3.0
            } else {
                0.0
            };
            motion_t.push((ds, m));
        }

        let staged = stage_night_from_signals(start_ds, end_ds, &hr_t, &hrv_t, &motion_t);
        assert_eq!(staged.len(), epochs);
        let first_deep = staged
            .iter()
            .position(|&c| c == 1)
            .expect("must detect N3 deep sleep");
        assert!(
            (40..=70).contains(&first_deep),
            "first N3 bout must occur in 1st sleep cycle (~23:33, epochs 40..70), got epoch {first_deep}"
        );
        let cycle1_deep = staged[44..105].iter().filter(|&&c| c == 1).count();
        assert!(
            cycle1_deep >= 30,
            "expected >=15 min (30 epochs) of N3 in 1st sleep cycle, got {cycle1_deep} epochs"
        );
        let late_rem_false_deep = staged[570..620].iter().filter(|&&c| c == 1).count();
        assert_eq!(
            late_rem_false_deep, 0,
            "late-night REM HRV surge (epochs 570..620) must not be misclassified as N3 deep sleep"
        );
    }

    #[test]
    fn a_night_with_too_little_data_has_no_staging_entry() {
        let hr_t: Vec<(i64, f64)> = (0..5).map(|i| (i * 3_000, 55.0)).collect();
        assert!(night_from_signals(0, 800 * 300, 7, &hr_t, &[], &[]).is_null());
        assert!(night_from_signals(0, 100 * 300, 7, &hr_t, &[], &[]).is_null());
    }

    #[test]
    fn the_batch_entry_carries_the_stages_and_their_shares() {
        let start_ds = 100_000i64;
        let end_ds = start_ds + 800 * 300;
        let hr_t: Vec<(i64, f64)> = (0..80).map(|i| (start_ds + i * 3_000, if (6..20).contains(&i) { 50.0 } else { 56.0 })).collect();
        let motion_t: Vec<(i64, f64)> = (0..800).map(|e| (start_ds + e * 300, if e < 20 { 9.0 } else { 0.0 })).collect();
        let entry = night_from_signals(start_ds, end_ds, 42, &hr_t, &[], &motion_t);
        let stages: Vec<i64> = entry["stages"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
        assert_eq!(stages, stage_night_from_signals(start_ds, end_ds, &hr_t, &[], &motion_t));
        assert_eq!(entry["source"], "signals");
        assert_eq!(entry["captured_unix"], 42);
        assert_eq!(entry["epochs"], 800);
        assert_eq!(entry["in_bed_min"], 400.0);
        let share_sum: f64 = ["deep_pct", "light_pct", "rem_pct", "wake_pct"].iter().map(|k| entry[*k].as_f64().unwrap()).sum();
        assert!((share_sum - 100.0).abs() <= 2.0, "{share_sum}");
    }
}

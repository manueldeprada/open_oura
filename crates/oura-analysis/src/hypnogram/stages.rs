//! Operations on a stage sequence: which hypnograms are used as staged, the 5-minute chart
//! blocks and the majority filter.

/// Hypnograms that come from the ring or the staging classifier and are used as staged, with no smoothing and
/// no deep-sleep recovery: `nssa` (the sleep staging classifier's output) and `ring` (the ring's
/// own `sleep_phase_data`).
pub fn is_oura_staging(source: Option<&str>) -> bool {
    matches!(source, Some("nssa") | Some("ring"))
}

/// The 5-minute blocks of the official sleep chart: drop codes outside 1..=4, cut into
/// 10-epoch windows (the last one partial), skip windows under 5 epochs, AWAKE when it holds
/// >= 4 awake epochs, otherwise the most frequent stage with ties going AWAKE > DEEP > REM > LIGHT.
pub fn aggregate_30s_to_5min(stages: &[i64]) -> Vec<i64> {
    let codes: Vec<i64> = stages
        .iter()
        .copied()
        .filter(|c| (1..=4).contains(c))
        .collect();
    codes
        .chunks(10)
        .filter(|w| w.len() >= 5)
        .map(|w| {
            let mut counts = [0usize; 5];
            for &c in w {
                counts[c as usize] += 1;
            }
            if counts[4] >= 4 {
                return 4;
            }
            let max = counts[1..].iter().copied().max().unwrap_or(0);
            [4, 1, 3, 2]
                .into_iter()
                .find(|&c| counts[c as usize] >= max)
                .unwrap_or(4)
        })
        .collect()
}

/// Mode filter over a centered odd window: removes single-epoch flicker from a model hypnogram
/// so cycle and awakening counts reflect real architecture, not 30 s noise. Unknown (0) epochs
/// stay unknown.
pub fn smooth_stages(vals: &[i64], win: usize) -> Vec<i64> {
    if vals.len() < win || win < 3 {
        return vals.to_vec();
    }
    let half = win / 2;
    (0..vals.len())
        .map(|i| {
            if vals[i] == 0 {
                return 0;
            }
            let a = i.saturating_sub(half);
            let b = (i + half + 1).min(vals.len());
            let mut counts = [0u32; 5];
            for &s in &vals[a..b] {
                if (1..=4).contains(&s) {
                    counts[s as usize] += 1;
                }
            }
            (1..=4)
                .max_by_key(|&k| counts[k as usize])
                .unwrap_or(vals[i])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_minute_blocks_follow_the_official_chart() {
        // 4 awake epochs force AWAKE even when light dominates.
        assert_eq!(aggregate_30s_to_5min(&[2, 2, 2, 2, 2, 2, 4, 4, 4, 4]), vec![4]);
        // ties go AWAKE > DEEP > REM > LIGHT; 3 awake epochs do not force AWAKE.
        assert_eq!(aggregate_30s_to_5min(&[2, 2, 2, 1, 1, 1, 4, 4, 4, 3]), vec![4]);
        assert_eq!(aggregate_30s_to_5min(&[2, 2, 2, 1, 1, 1, 4, 4, 3, 3]), vec![1]);
        assert_eq!(aggregate_30s_to_5min(&[2, 2, 2, 2, 3, 3, 3, 3, 1, 4]), vec![3]);
        // a trailing window keeps >= 5 epochs, shorter tails are dropped, and
        // unknown (0) epochs are removed before windowing.
        let mut night = vec![1; 10];
        night.extend([0, 0]);
        night.extend([3; 5]);
        assert_eq!(aggregate_30s_to_5min(&night), vec![1, 3]);
        assert_eq!(aggregate_30s_to_5min(&[2; 14]), vec![2]);
        assert!(aggregate_30s_to_5min(&[]).is_empty());
    }

    #[test]
    fn oura_hypnograms_are_not_smoothed_or_refined() {
        assert!(is_oura_staging(Some("nssa")));
        assert!(is_oura_staging(Some("ring")));
        assert!(!is_oura_staging(Some("signals")));
        assert!(!is_oura_staging(None));
    }

    #[test]
    fn smoothing_removes_single_epoch_flicker_and_keeps_unknown_epochs() {
        assert_eq!(smooth_stages(&[2, 2, 3, 2, 2], 5), vec![2, 2, 2, 2, 2]);
        assert_eq!(smooth_stages(&[2, 2, 3, 2, 2, 2, 2], 5), vec![2; 7]);
        // equal counts go to the higher stage code
        assert_eq!(smooth_stages(&[2, 2, 3, 3, 1], 5)[2], 3);
        // a series shorter than the window and a window under 3 pass through
        assert_eq!(smooth_stages(&[2, 3, 2], 5), vec![2, 3, 2]);
        assert_eq!(smooth_stages(&[2, 3, 2, 2], 1), vec![2, 3, 2, 2]);
        let stages: Vec<i64> = [0; 6].into_iter().chain([2; 6]).collect();
        let smoothed = smooth_stages(&stages, 5);
        assert!(smoothed[..6].iter().all(|&c| c == 0));
        assert!(smoothed[6..].iter().all(|&c| c == 2));
    }
}

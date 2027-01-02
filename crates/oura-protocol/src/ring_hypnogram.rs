//! The ring's own hypnogram, assembled from its `sleep_phase_data` pages (tag `0x5a`).
//!
//! The ring analyzes a sleep after waking and writes the result as a burst of pages with a
//! `sleep_summary_1` stating the window just before. [`ring_sleep_runs`] joins the pages into
//! runs and places them in time, [`ring_hypnograms`] paints them onto bedtime windows.
use serde_json::{json, Value};

/// Largest difference (seconds) between the wall times two boot-relative stamps resolve to, for
/// them to belong to the same boot epoch.
pub const EPOCH_ALIGNMENT_SLACK_S: f64 = 5.0 * 60.0;

/// A bedtime window of the summary, as the ring hypnogram is laid onto it.
#[derive(Clone, Copy, Debug, Default)]
pub struct BedWindow {
    pub start_ds: i64,
    pub end_ds: i64,
    pub captured_unix: i64,
    /// The user set the window by hand.
    pub manual_bedtime: bool,
}

/// One sleep the ring analyzed and staged: a contiguous `sleep_phase_data` page burst,
/// placed in time by [`ring_sleep_runs`].
#[derive(Clone, Debug)]
pub struct RingSleep {
    pub start_ds: i64,
    pub end_ds: i64,
    pub captured_unix: i64,
    pub codes: Vec<i64>,
}

/// Assemble `sleep_phase_data` pages into analyzed sleeps and place them in time.
///
/// Pages arrive as a burst with `header` counting up from zero, so a header that does
/// not follow the previous one starts a new sleep. A page carries only the `ds` at
/// which the ring emitted it (writing happens when analysis finishes, i.e. at the end
/// of the sleep), so a run ends at its last page and runs back at 30 s an epoch.
///
/// Where the ring states the window, the run fills it. The ring writes whole
/// [`RING_PAGE_EPOCHS`] pages: it pads a final page that is mostly full and drops one that is
/// mostly empty, leaving the hypnogram short of the window. A shortfall under a quarter page is
/// that dropped page. It closes a bedtime that ends when you get up and the staged epochs before
/// it are mostly wake, so it counts as wake.
pub fn ring_sleep_runs(
    pages: &[HypnogramPage],
    windows: &[SleepWindowStatement],
) -> Vec<RingSleep> {
    let epoch_ds = (RING_STAGE_EPOCH_S * 10.0) as i64;
    let mut runs: Vec<RingSleep> = Vec::new();
    let mut previous_page = -1i64;
    for (ds, captured, page, codes) in pages {
        match runs.last_mut() {
            Some(run) if *page == previous_page + 1 => {
                run.end_ds = *ds;
                run.captured_unix = *captured;
                run.codes.extend_from_slice(codes);
            }
            _ => runs.push(RingSleep {
                start_ds: *ds,
                end_ds: *ds,
                captured_unix: *captured,
                codes: codes.clone(),
            }),
        }
        previous_page = *page;
    }
    for run in &mut runs {
        let Some((start_ds, end_ds)) = stated_window(run.start_ds, windows) else {
            run.start_ds = run.end_ds - run.codes.len() as i64 * epoch_ds;
            continue;
        };
        (run.start_ds, run.end_ds) = (start_ds, end_ds);
        let window_epochs = ((end_ds - start_ds) / epoch_ds) as usize;
        if (1..RING_PAGE_EPOCHS / 4).contains(&window_epochs.saturating_sub(run.codes.len())) {
            run.codes.resize(window_epochs, 4);
        }
    }
    runs
}

/// Stage epochs per `sleep_phase_data` page.
pub const RING_PAGE_EPOCHS: usize = 52;

/// A `sleep_summary_1` event: the ring's statement of the sleep it just analyzed, as
/// minutes back from the event's own stamp to the window start and end.
#[derive(Clone, Copy)]
pub struct SleepWindowStatement {
    pub stamp_ds: i64,
    pub start_min: i64,
    pub end_min: i64,
}

/// The window stated by the `sleep_summary_1` the ring emitted just before the
/// hypnogram page burst that begins at `first_page_ds` (seconds earlier; a minute is
/// allowed).
fn stated_window(first_page_ds: i64, windows: &[SleepWindowStatement]) -> Option<(i64, i64)> {
    windows
        .iter()
        .filter(|w| (first_page_ds - 600..=first_page_ds).contains(&w.stamp_ds))
        .max_by_key(|w| w.stamp_ds)
        .filter(|w| w.start_min > w.end_min)
        .map(|w| (w.stamp_ds - w.start_min * 600, w.stamp_ds - w.end_min * 600))
}

/// One `sleep_phase_data` stage epoch, in the codes the rest of the pipeline speaks:
/// 0=unknown 1=deep 2=light 3=rem 4=wake.
pub fn stage_code(phase: &str) -> i64 {
    match phase {
        "deep" => 1,
        "light" => 2,
        "rem" => 3,
        "awake" => 4,
        _ => 0,
    }
}

impl SleepWindowStatement {
    /// The statement in a decoded `sleep_summary_1` event stamped `stamp_ds`, when it has both offsets.
    pub fn from_decoded(stamp_ds: i64, decoded: &Value) -> Option<Self> {
        Some(SleepWindowStatement {
            stamp_ds,
            start_min: decoded["start_offset_min"].as_i64()?,
            end_min: decoded["end_offset_min"].as_i64()?,
        })
    }
}

/// One `sleep_phase_data` page as [`ring_sleep_runs`] takes it: `(ring timestamp, captured unix,
/// page number, stage codes)`.
pub type HypnogramPage = (i64, i64, i64, Vec<i64>);

/// The page in a decoded `sleep_phase_data` event, when it has a `header` and `phases`. Phase
/// entries that are not strings are skipped.
pub fn hypnogram_page(ds: i64, captured_unix: i64, decoded: &Value) -> Option<HypnogramPage> {
    let page = decoded["header"].as_i64()?;
    let phases = decoded["phases"].as_array()?;
    Some((ds, captured_unix, page, phases.iter().filter_map(|p| p.as_str().map(stage_code)).collect()))
}

/// Seconds of sleep per `sleep_phase_data` epoch.
pub const RING_STAGE_EPOCH_S: f64 = 30.0;
const RING_STAGE_EPOCH_DS: i64 = (RING_STAGE_EPOCH_S * 10.0) as i64;

/// The ring's stage codes on a window's 30 s grid, 0 where no run covers it. `None`
/// when no run of the window's boot epoch reaches into it.
fn paint_ring_stages(
    runs: &[RingSleep],
    start_ds: i64,
    end_ds: i64,
    captured_unix: i64,
    unix_s_at: impl Fn(i64, i64) -> f64,
) -> Option<Vec<i64>> {
    let span_ds = end_ds - start_ds;
    if span_ds <= 0 {
        return None;
    }
    let cells = (span_ds / RING_STAGE_EPOCH_DS).max(1) as usize;
    let mut stages = vec![0i64; cells];
    let mut painted = false;
    for run in runs {
        // Relative counters overlap across boots; reject runs from other epochs.
        if (unix_s_at(run.end_ds, run.captured_unix) - unix_s_at(run.end_ds, captured_unix))
            .abs()
            > EPOCH_ALIGNMENT_SLACK_S
        {
            continue;
        }
        // keep a run that lies within this window (either end may hang over)
        if run.end_ds <= start_ds || run.start_ds >= end_ds {
            continue;
        }
        for (i, code) in run.codes.iter().enumerate() {
            let at = run.start_ds + i as i64 * RING_STAGE_EPOCH_DS;
            if at < start_ds || at >= end_ds {
                continue;
            }
            stages[(((at - start_ds) / RING_STAGE_EPOCH_DS) as usize).min(cells - 1)] = *code;
            painted = true;
        }
    }
    painted.then_some(stages)
}


/// Longest unstaged edge gap (2 minutes) counted as wake on an automatic bedtime window.
const AUTO_EDGE_GAP_EPOCHS: usize = 4;

/// The ring's OWN hypnogram, assembled from `sleep_phase_data` (tag `0x5a`).
///
/// Upstream lists this event as "not emitted yet"; a Gen 3 emits it: 52
/// epochs per 14-byte page, pages numbered by the `header` byte, the whole set written
/// in one burst when the ring finishes analyzing a sleep. The ring's staging is
/// available with no model at all, and this is what fills the hypnogram in a
/// model-free build.
///
/// **Placing it in time.** The pages carry no timestamp of their own, and every event
/// of the ring's post-sleep analysis is stamped when the analysis finishes (hours after
/// waking), not when you slept. The `sleep_summary_1`
/// emitted just before the pages states the window as minute offsets from its stamp
/// (see [`stated_window`]); it matches the declared bedtime to within a minute.
/// Without one, the run ends at its last page's emission and runs back at
/// 30 s an epoch, which holds only when the ring analyzes right at waking.
///
/// Unanalyzed epochs are unknown (0), not evidence of wakefulness. Partial
/// coverage must not manufacture sleep latency, efficiency or sleep debt.
pub fn ring_hypnograms(
    runs: &[RingSleep],
    nights: &[BedWindow],
    unix_s_at: impl Fn(i64, i64) -> f64,
) -> Vec<((i64, i64), Value)> {
    let mut out = Vec::new();
    for night in nights {
        let Some(mut stages) = paint_ring_stages(
            runs,
            night.start_ds,
            night.end_ds,
            night.captured_unix,
            &unix_s_at,
        ) else {
            continue;
        };
        // Unstaged epochs at either end of the window are in bed and awake. A manually
        // widened window declares any amount; an automatic one only a short gap, where
        // the stated window overhangs the staged run by part of an epoch.
        let cells = stages.len();
        let max_gap = if night.manual_bedtime { cells } else { AUTO_EDGE_GAP_EPOCHS };
        let first = stages.iter().position(|&c| c != 0).unwrap_or(0);
        let last = stages.iter().rposition(|&c| c != 0).unwrap_or(0);
        if first <= max_gap {
            stages[..first].fill(4);
        }
        if cells - 1 - last <= max_gap {
            stages[last + 1..].fill(4);
        }
        let share = |code: i64| {
            let n = stages.iter().filter(|&&c| c == code).count();
            (n as f64 / stages.len() as f64 * 1000.0).round() / 10.0
        };
        let asleep = stages.iter().filter(|&&c| (1..=3).contains(&c)).count();
        let complete = stages.iter().all(|c| (1..=4).contains(c));
        out.push((
            (night.start_ds, night.captured_unix),
            json!({
                "start_ds": night.start_ds,
                "stages": stages,
                "deep_pct": share(1),
                "light_pct": share(2),
                "rem_pct": share(3),
                "wake_pct": share(4),
                "efficiency_pct": complete.then(|| (asleep as f64 / stages.len() as f64 * 1000.0).round() / 10.0),
                "source": "ring",
            }),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn night(start_ds: i64, end_ds: i64, captured_unix: i64) -> BedWindow {
        BedWindow { start_ds, end_ds, captured_unix, manual_bedtime: false }
    }

    #[test]
    fn identical_relative_starts_in_different_boots_keep_distinct_hypnograms() {
        let nights = [night(0, 36000, 1), night(0, 36000, 86401)];
        let runs = [
            RingSleep { start_ds: 0, end_ds: 36000, captured_unix: 1, codes: vec![1; 120] },
            RingSleep { start_ds: 0, end_ds: 36000, captured_unix: 86401, codes: vec![3; 120] },
        ];
        let hyps: std::collections::HashMap<_, _> =
            ring_hypnograms(&runs, &nights, |ds, cu| ds as f64 / 10.0 + cu as f64).into_iter().collect();
        assert_eq!(hyps.len(), 2);
        assert_eq!(hyps[&(0, 1)]["stages"][0], 1);
        assert_eq!(hyps[&(0, 86401)]["stages"][0], 3);
    }

    #[test]
    fn hypnogram_is_placed_by_the_window_the_ring_states_not_by_its_emission() {
        // 8 h window ending 235 min before the stamp of a summary emitted 7 s ahead of the pages.
        let stamp = 1_000_000;
        let stated = SleepWindowStatement { stamp_ds: stamp, start_min: 715, end_min: 235 };
        let pages = [(stamp + 70, 1, 0, vec![2; 52]), (stamp + 71, 1, 1, vec![2; 52])];
        let runs = ring_sleep_runs(&pages, &[stated]);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].start_ds, runs[0].end_ds), (stamp - 715 * 600, stamp - 235 * 600));

        // No summary near the burst: end at the last page and run back 30 s per epoch.
        let runs = ring_sleep_runs(&pages, &[]);
        assert_eq!(runs[0].end_ds, stamp + 71);
        assert_eq!(runs[0].start_ds, stamp + 71 - 104 * 300);
        // A summary from another burst is not used.
        let other = SleepWindowStatement { stamp_ds: stamp - 100_000, ..stated };
        assert_eq!(ring_sleep_runs(&pages, &[other])[0].end_ds, stamp + 71);
    }

    #[test]
    fn a_dropped_partial_last_page_closes_the_window_as_wake() {
        // 18 full pages under a 471-minute window: the ring dropped a 6-epoch last page
        let stamp = 1_000_000;
        let pages: Vec<_> = (0..18).map(|p| (stamp + 70 + p, 1, p, vec![2; 52])).collect();
        let window = |start_min| SleepWindowStatement { stamp_ds: stamp, start_min, end_min: 6 };
        let runs = ring_sleep_runs(&pages, &[window(477)]);
        assert_eq!(runs[0].codes.len(), 942);
        assert!(runs[0].codes[936..].iter().all(|&c| c == 4));
        // a quarter page or more missing is not a dropped page: leave it unstaged
        let runs = ring_sleep_runs(&pages, &[window(484)]);
        assert_eq!(runs[0].codes.len(), 936);
    }

    #[test]
    fn missing_ring_stages_are_not_wake_or_sleep_latency() {
        let run = RingSleep { start_ds: 4 * 36000, end_ds: 8 * 36000, captured_unix: 1, codes: vec![2; 480] };
        let hyp = ring_hypnograms(&[run], &[night(0, 8 * 36000, 1)], |ds, _| ds as f64 / 10.0);
        let stages: Vec<i64> = hyp[0].1["stages"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
        assert!(stages[..480].iter().all(|&c| c == 0));
        assert!(stages[480..].iter().all(|&c| c == 2));
        assert!(hyp[0].1["efficiency_pct"].is_null());
    }

    #[test]
    fn manual_window_wider_than_the_run_counts_the_edges_as_wake() {
        let manual = BedWindow { manual_bedtime: true, ..night(0, 8 * 36000, 1) };
        let run = RingSleep { start_ds: 600, end_ds: 8 * 36000 - 600, captured_unix: 1, codes: vec![2; 956] };
        let hyp = ring_hypnograms(&[run], &[manual], |ds, _| ds as f64 / 10.0);
        assert_eq!(hyp[0].1["stages"][0], 4);
        assert_eq!(hyp[0].1["stages"][959], 4);
        assert_eq!(hyp[0].1["efficiency_pct"], 99.6);
    }

    #[test]
    fn automatic_window_counts_only_a_short_edge_gap_as_wake() {
        let staged = |lead_epochs: i64, codes: usize| RingSleep {
            start_ds: lead_epochs * 300,
            end_ds: 8 * 36000,
            captured_unix: 1,
            codes: vec![2; codes],
        };
        let short = ring_hypnograms(&[staged(1, 959)], &[night(0, 8 * 36000, 1)], |ds, _| ds as f64 / 10.0);
        assert_eq!(short[0].1["stages"][0], 4);
        assert_eq!(short[0].1["efficiency_pct"], 99.9);
        let long = ring_hypnograms(&[staged(20, 940)], &[night(0, 8 * 36000, 1)], |ds, _| ds as f64 / 10.0);
        assert_eq!(long[0].1["stages"][0], 0);
        assert!(long[0].1["efficiency_pct"].is_null());
    }

    #[test]
    fn measured_wake_is_preserved_and_complete_nights_get_an_efficiency() {
        let mut codes = vec![4; 120];
        codes.extend(vec![2; 840]);
        let run = RingSleep { start_ds: 0, end_ds: 8 * 36000, captured_unix: 1, codes };
        let hyp = ring_hypnograms(&[run], &[night(0, 8 * 36000, 1)], |ds, _| ds as f64 / 10.0);
        assert_eq!(hyp[0].1["stages"][0], 4);
        assert_eq!(hyp[0].1["stages"][120], 2);
        assert_eq!(hyp[0].1["efficiency_pct"], 87.5);
    }

    #[test]
    fn ring_stages_do_not_leak_between_boots_with_overlapping_counters() {
        let run = RingSleep { start_ds: 0, end_ds: 36000, captured_unix: 86401, codes: vec![2; 120] };
        assert!(ring_hypnograms(&[run], &[night(0, 36000, 1)], |ds, cu| ds as f64 / 10.0 + cu as f64).is_empty());
    }

    #[test]
    fn decoded_events_become_pages_and_statements() {
        let page = serde_json::json!({ "header": 3, "phases": ["deep", "light", "rem", "awake", "other", 7] });
        assert_eq!(hypnogram_page(50, 9, &page), Some((50, 9, 3, vec![1, 2, 3, 4, 0])));
        assert_eq!(hypnogram_page(50, 9, &serde_json::json!({ "header": 3 })), None);
        let summary = serde_json::json!({ "start_offset_min": 480, "end_offset_min": 6 });
        let stated = SleepWindowStatement::from_decoded(70, &summary).unwrap();
        assert_eq!((stated.stamp_ds, stated.start_min, stated.end_min), (70, 480, 6));
        assert!(SleepWindowStatement::from_decoded(70, &serde_json::json!({ "start_offset_min": 480 })).is_none());
    }
}

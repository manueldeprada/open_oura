//! Sleep windows from the bedtime detector replayed sync by sync, for the mode in which the
//! detector's periods are the sleep windows: after
//! each sync the detector (`ported::bedtime_inputs`) runs on that sync's batch, and the
//! periods it stored are the sleeps. A night's window depends on the batches: the bins start at the
//! first event after the window start, which lies at a stored period, so the same events synced at
//! other times can give a night that starts minutes, at times an hour, apart.
//!
//! The batches are the phone's syncs, told apart by gaps in the capture time
//! ([`SYNC_GAP_S`]). A build keeps the detector's state after the syncs that are over
//! ([`BedtimeState`], in the summary cache), so a build replays only the syncs after it. A
//! capture of served batches can instead name its sync cuts ([`set_sync_cuts`]), to replay
//! the batches it served.

use oura_protocol::ring_clock::RingClock;
use super::bedtime::PreviousRule;
use super::bedtime_inputs::{is_batch_event, window_start, Batch, Events, SyncDetector, SETTLE_MS, SYNC_GAP_S};
use super::sleepstaging::events::AppClock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

/// A detector period placed for a night: Unix ms, ring time, and the capture time of the sync that
/// stored it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start_ms: i64,
    pub end_ms: i64,
    pub start_ds: i64,
    pub end_ds: i64,
    pub captured_unix: i64,
}

/// What the detector keeps from one build to the next.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BedtimeState {
    /// Stored periods `(start ms, end ms, capture time of the sync that stored it)`.
    pub detected: Vec<(i64, i64, i64)>,
    /// Periods of the last sync that ran which had not settled.
    pub interim: Vec<(i64, i64)>,
    /// End of the last sync that ran (the detector's gate).
    pub last_end_ms: Option<i64>,
    /// Capture time of the newest event of the last sync replayed: the next build starts after it.
    pub done_cu: Option<i64>,
    /// Capture time from which the next syncs' windows can read events (a day before the window
    /// the detector would open next): the cache keeps the detector's events from here on.
    pub keep_from: i64,
}

static SYNC_CUTS: Mutex<Option<Vec<i64>>> = Mutex::new(None);

/// Replays a capture's sync batches instead of the phone's: each batch holds the events whose ring
/// time lies after the previous cut and up to this one,
/// and the detector stores periods append only. For tools that compare with such a
/// capture; a build with cuts set keeps no detector state.
pub fn set_sync_cuts(cuts: Option<Vec<i64>>) {
    *SYNC_CUTS.lock().unwrap() = cuts;
}

static PREVIOUS_RULE: Mutex<PreviousRule> = Mutex::new(PreviousRule::Grow);

/// Sets the detector's rule for previous bedtimes, for tools that compare with a capture made under the
/// earlier one. A build under another rule than the default keeps no detector state.
pub fn set_previous_rule(rule: PreviousRule) {
    *PREVIOUS_RULE.lock().unwrap() = rule;
}

fn sync_cuts() -> Option<Vec<i64>> {
    SYNC_CUTS.lock().unwrap().clone()
}

/// The detector's windows over `events` (`(ds, tag, json, captured_unix)` in capture order: every
/// event on a full read, else the kept rows and the new ones), continuing from `state`. Returns the
/// windows of all stored periods and the open ones, and the state to keep: the one after the last
/// sync whose newest event lies more than [`SYNC_GAP_S`] before `cut`, since a later event can still
/// belong to a newer one.
pub fn replay(
    events: &[(i64, u8, String, i64)],
    clock: &RingClock,
    state: Option<BedtimeState>,
    cut: i64,
) -> (Vec<Window>, Option<BedtimeState>) {
    let app = AppClock::from_events(events);
    let fallback = |ds: i64, cu: i64| (clock.unix_s(ds, cu) * 1000.0).round() as i64;
    let unix_ms = |ds: i64, cu: i64| app.ring_order(ds, ds).map_or_else(|| fallback(ds, cu), |s| (s * 1000.0).round() as i64);
    let ev = Events::from_decoded(events, &unix_ms);
    let cuts = sync_cuts();
    let previous_rule = *PREVIOUS_RULE.lock().unwrap();
    // periods found under another rule or in a capture's batches are not the phone's
    let stateless = cuts.is_some() || previous_rule != PreviousRule::default();
    let state = if stateless { BedtimeState::default() } else { state.unwrap_or_default() };
    let mut det = SyncDetector {
        detected: state.detected.iter().map(|p| (p.0, p.1)).collect(),
        interim: state.interim.clone(),
        last_end_ms: state.last_end_ms,
        gated: true,
        append_only: cuts.is_some(),
        previous_rule,
        settle_ms: SETTLE_MS,
        ..Default::default()
    };
    let mut stored_by: HashMap<(i64, i64), i64> = state.detected.iter().map(|p| ((p.0, p.1), p.2)).collect();
    let mut newest_cu = state.done_cu.unwrap_or(i64::MIN);
    let mut kept = None;
    let syncs: Vec<Vec<&(i64, u8, String, i64)>> = match &cuts {
        Some(cuts) => {
            let mut lo = i64::MIN;
            cuts.iter()
                .map(|&cut_ds| {
                    let part = events.iter().filter(|e| lo < e.0 && e.0 <= cut_ds && is_batch_event(e)).collect();
                    lo = cut_ds;
                    part
                })
                .collect()
        }
        None => {
            let done = state.done_cu.unwrap_or(i64::MIN);
            let mut newer: Vec<&(i64, u8, String, i64)> = events.iter().filter(|e| e.3 > done && is_batch_event(e)).collect();
            newer.sort_by_key(|e| (e.3, e.0));
            newer.chunk_by(|a, b| b.3 - a.3 <= SYNC_GAP_S).map(|c| c.to_vec()).collect()
        }
    };
    for part in syncs {
        let Some(cu) = part.iter().map(|e| e.3).max() else { continue };
        if let Some(batch) = one_batch(&part, &unix_ms) {
            det.sync(&ev, &batch);
            for p in &det.detected {
                stored_by.entry(*p).or_insert(cu);
            }
            stored_by.retain(|p, _| det.detected.contains(p));
        }
        newest_cu = newest_cu.max(cu);
        if !stateless && cu < cut - SYNC_GAP_S {
            kept = Some(BedtimeState {
                detected: det.detected.iter().map(|p| (p.0, p.1, stored_by[p])).collect(),
                interim: det.interim.clone(),
                last_end_ms: det.last_end_ms,
                done_cu: Some(cu),
                keep_from: 0,
            });
        }
    }
    let kept = if stateless {
        None
    } else {
        // the next windows open at a stored main sleep, or 28 days back without one
        kept.or(Some(state)).map(|mut s| {
            let pairs: Vec<(i64, i64)> = s.detected.iter().map(|p| (p.0, p.1)).collect();
            let at = s.done_cu.map_or(0, |cu| cu * 1000);
            s.keep_from = (window_start(&pairs, &[], true, 0.0, at, at) / 1000 - 86_400).max(0);
            s
        })
    };
    let place = |ms: i64| app.ring_order_ds(ms as f64 / 1000.0);
    let mut out: Vec<Window> = det
        .detected
        .iter()
        .map(|p| (*p, stored_by.get(p).copied().unwrap_or(newest_cu)))
        .chain(det.interim.iter().map(|p| (*p, newest_cu)))
        .filter_map(|((s, e), cu)| {
            Some(Window { start_ms: s, end_ms: e, start_ds: place(s)?, end_ds: place(e)?, captured_unix: cu })
        })
        .collect();
    out.sort_by_key(|w| (w.start_ms, w.end_ms));
    (out, kept)
}

/// The batch of one sync's events, as `bedtime_inputs::batches` builds it: the span of
/// its motion and temperature events and its newest event. `None` when it holds no motion or
/// temperature event.
fn one_batch(part: &[&(i64, u8, String, i64)], unix_ms: &dyn Fn(i64, i64) -> i64) -> Option<Batch> {
    let mut span: Option<(i64, i64)> = None;
    let mut last = i64::MIN;
    for e in part {
        let t = unix_ms(e.0, e.3);
        last = last.max(t);
        if matches!(e.1, 0x46 | 0x47) {
            span = Some(span.map_or((t, t), |(a, b)| (a.min(t), b.max(t))));
        }
    }
    span.map(|(start_ms, end_ms)| Batch { start_ms, end_ms, last_event_ms: last })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_keeps_its_serialized_form() {
        let state = BedtimeState {
            detected: vec![(1, 2, 3)],
            interim: vec![(4, 5)],
            last_end_ms: Some(6),
            done_cu: Some(7),
            keep_from: 8,
        };
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(json, r#"{"detected":[[1,2,3]],"interim":[[4,5]],"last_end_ms":6,"done_cu":7,"keep_from":8}"#);
        assert_eq!(serde_json::from_str::<BedtimeState>(&json).unwrap(), state);
    }

    #[test]
    fn no_events_give_no_windows() {
        let clock = RingClock::from_events(&[]);
        let (windows, state) = replay(&[], &clock, None, 1_000_000);
        assert!(windows.is_empty());
        assert_eq!(state.unwrap().detected, Vec::new());
    }
}

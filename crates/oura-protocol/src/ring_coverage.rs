//! Stretches in which the ring was off because its battery ran out, sat on the charger, was not on
//! a finger, or sent data the phone never received, and whether a night or a day can be judged
//! from what was recorded and received ([`night_data`], [`day_data`]). Data that is missing or not
//! yet received is never read as short sleep or little activity.
//!
//! A stretch counts once, under the first cause in the order `off_battery`, `charging`,
//! `not_worn`, `not_received` that covers it ([`settle`]).
//!
//! Sources, all from stored events: `state_change` (tag 69) and `wear_event` (83) for power and
//! finger states (state 9, low-power hibernation, counts as off), `alert_event` (86) for the shutdown, `time_sync` (66) and `ring_start` (65) for
//! the restart, `battery_level_changed` (`debug_data` subtype 0x24) for the charger flags. The
//! ring clock stops while the ring is off, so a shutdown and its restart are adjacent in ring
//! time and are dated by [`RingClock`] through the time sync after the restart.
use crate::ring_clock::RingClock;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Shortest stretch inside a window that is reported, seconds.
pub const MIN_REPORT_S: f64 = 600.0;
/// Ring time without any stored event that counts as lost data, deciseconds. The ring logs a
/// temperature event every minute while it is on.
pub const HOLE_MIN_DS: i64 = 6_000;
/// Events the ring writes about every 30 s while in sleep mode: `sleep_period_information_2` and
/// `sleep_acm_period`. A [`Runs`] built from these alone ends where sleep mode ended.
pub const SLEEP_MODE_TAGS: [u8; 2] = [0x6a, 0x72];
/// Time without a sleep-mode event after which the ring has left sleep mode, seconds. On 79 nights
/// of one wearer, 6 had a pause this long before their end.
pub const SLEEP_PAUSE_S: f64 = 600.0;
/// A sleep window with at least this much time unknown does not tell how long the night was.
pub const INTERRUPTED_MIN_S: f64 = 45.0 * 60.0;
/// A sleep shorter than this share of the wearer's usual one that ends as the data stops or the
/// ring comes off is cut there. A longer one is judged: the ring can die minutes before waking.
pub const SHORT_NIGHT_SHARE: f64 = 0.75;
/// A ring taken off as sleep mode ends cuts the night when it then stays off for this much of the
/// usual sleep. A wearer who charges the ring after getting up overlapped it by 49 minutes at most.
pub const REMOVED_CUT_MIN_S: f64 = 2.0 * 3600.0;
/// Unknown time outside sleep from which a day's activity is not judged, seconds. A day's charging
/// and finger-off time was at most 1.7 h on 84 days of one wearer; the days with a dead ring had
/// 7 h or more.
pub const DAY_UNKNOWN_MIN_S: f64 = 3.0 * 3600.0;
/// Stretches of one cause closer than this are one stretch, seconds.
const MERGE_S: f64 = 300.0;
/// Power-off events closer than this in ring time are one shutdown, deciseconds.
const SHUTDOWN_CLUSTER_DS: i64 = 6_000;
/// Events after a restart searched for the charger, and the ring time they may span.
const RESTART_SCAN_EVENTS: usize = 400;
const RESTART_SCAN_DS: i64 = 3_000;
/// A battery reading this close to a shutdown (ring time, deciseconds) is its level.
const BATTERY_NEAR_DS: i64 = 3_000;
/// A download time this far before an estimated event time rejects the estimate, seconds.
const FUTURE_SLACK_S: f64 = 120.0;


/// A decoded event `(ring ds, tag, decoded json, captured_unix)` in list order.
pub type Ev = (i64, u8, String, i64);

/// Causes in the order that settles a stretch several of them cover.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Cause {
    OffBattery,
    Charging,
    NotWorn,
    NotReceived,
}

impl Cause {
    pub fn code(self) -> &'static str {
        match self {
            Cause::OffBattery => "off_battery",
            Cause::Charging => "charging",
            Cause::NotWorn => "not_worn",
            Cause::NotReceived => "not_received",
        }
    }
}

/// What a stretch carries besides its times.
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    None,
    /// A shutdown: whether the ring restarted, whether the restart was on the charger (when the
    /// events after it say), and the battery level near the shutdown.
    Shutdown { restarted: bool, restart_on_charger: Option<bool>, battery_pct: Option<u8> },
    /// Lost data: the ring time of the events on either side of the hole.
    Hole { ring_ts_start: i64, ring_ts_end: i64 },
}

/// A stretch of wall-clock time (Unix seconds) with its cause.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub cause: Cause,
    pub start: f64,
    pub end: f64,
    /// Still going at the newest event.
    pub ongoing: bool,
    pub detail: Detail,
}

enum Kind {
    /// Power-off record: `state_change`/`wear_event` state 7 or the `shutdown_out_of_power` alert.
    Off,
    Boot,
    Sync(f64),
    State(i64),
    Battery { pct: u8, charger: Option<bool> },
    Other,
}

struct P {
    ds: i64,
    cu: i64,
    kind: Kind,
}

/// The events that say something about power, charging or wear, in list order.
fn parse(events: &[Ev]) -> Vec<P> {
    events
        .iter()
        .filter_map(|(ds, tag, json, cu)| {
            let kind = match *tag {
                0x41 => Kind::Boot,
                0x42 => serde_json::from_str::<Value>(json)
                    .ok()
                    .filter(|v| v["source"].as_str() != Some("phone"))
                    .and_then(|v| v["unix_time"].as_f64())
                    .map_or(Kind::Other, Kind::Sync),
                0x45 | 0x53 => match serde_json::from_str::<Value>(json).ok().and_then(|v| v["state"].as_i64()) {
                    Some(7) => Kind::Off,
                    Some(s) if *tag == 0x45 => Kind::State(s),
                    _ => Kind::Other,
                },
                0x56 => {
                    let off = serde_json::from_str::<Value>(json)
                        .ok()
                        .is_some_and(|v| v["alert_name"].as_str() == Some("shutdown_out_of_power"));
                    if off { Kind::Off } else { Kind::Other }
                }
                0x61 if json.contains("battery_level_changed") => serde_json::from_str::<Value>(json)
                    .ok()
                    .and_then(|v| {
                        let pct = v["battery_pct"].as_u64()? as u8;
                        let charger = match (v["in_charger"].as_bool(), v["charging"].as_bool()) {
                            (Some(a), Some(b)) => Some(a || b),
                            (Some(a), None) | (None, Some(a)) => Some(a),
                            _ => None,
                        };
                        Some(Kind::Battery { pct, charger })
                    })
                    .unwrap_or(Kind::Other),
                _ => Kind::Other,
            };
            (!matches!(kind, Kind::Other)).then_some(P { ds: *ds, cu: *cu, kind })
        })
        .collect()
}

/// Dates ring time from the time sync just before it. The ring clock keeps counting while the
/// ring is off, so a shutdown and its restart are a few seconds apart in ring time and the time
/// sync after the restart is hours later in wall-clock time. [`RingClock`] picks the nearest
/// anchor and dates the events before a power-off with the sync after it, so the shutdown would
/// land at the restart. Here an event takes the newest anchor at or before its ring time (the
/// oldest anchor for the first events), and falls back to the clock when that would put it after
/// its own download time, which happens when ring time restarts at a new boot.
struct Dater<'a> {
    clock: &'a RingClock,
    /// `(ring ds, unix)` of the time syncs, by ring time.
    anchors: Vec<(i64, f64)>,
}

impl<'a> Dater<'a> {
    fn new(events: &[Ev], clock: &'a RingClock) -> Self {
        let mut anchors: Vec<(i64, f64)> = events
            .iter()
            .filter(|e| e.1 == 0x42)
            .filter_map(|e| Some((e.0, serde_json::from_str::<Value>(&e.2).ok()?["unix_time"].as_f64()?)))
            .collect();
        anchors.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        Dater { clock, anchors }
    }

    fn unix(&self, ds: i64, captured: i64) -> Option<f64> {
        let at = self.anchors.partition_point(|a| a.0 <= ds);
        let (a_ds, a_unix) = *self.anchors.get(at.saturating_sub(1))?;
        let est = a_unix + (ds - a_ds) as f64 / 10.0;
        if est <= captured as f64 + FUTURE_SLACK_S {
            Some(est)
        } else {
            self.clock.dated_unix_s(ds, captured)
        }
    }
}

/// Shutdowns from the power-off records to the next time sync or ring start.
fn off_spans(ps: &[P], dater: &Dater, last_unix: f64) -> Vec<Span> {
    let mut out = Vec::new();
    let mut last: Option<i64> = None;
    for (i, p) in ps.iter().enumerate() {
        if !matches!(p.kind, Kind::Off) {
            continue;
        }
        if last.is_some_and(|d| (p.ds - d).abs() <= SHUTDOWN_CLUSTER_DS) {
            continue;
        }
        last = Some(p.ds);
        let Some(start) = dater.unix(p.ds, p.cu) else { continue };
        let restart = ps[i + 1..].iter().enumerate().find_map(|(k, q)| match q.kind {
            Kind::Sync(unix) => Some((i + 1 + k, unix)),
            Kind::Boot => dater.unix(q.ds, q.cu).map(|u| (i + 1 + k, u)),
            _ => None,
        });
        // readings before the restart: the ring is charging afterwards
        let restart_at = restart.map_or(ps.len(), |r| r.0);
        let battery_pct = ps[i.saturating_sub(60)..restart_at.min(i + 60).min(ps.len())]
            .iter()
            .filter(|q| (q.ds - p.ds).abs() <= BATTERY_NEAR_DS)
            .filter_map(|q| match q.kind {
                Kind::Battery { pct, .. } => Some(((q.ds - p.ds).abs(), pct)),
                _ => None,
            })
            .min_by_key(|x| x.0)
            .map(|x| x.1);
        let (end, ongoing, restarted, on_charger) = match restart {
            Some((j, end)) if end >= start => {
                let ds_j = ps[j].ds;
                let on_charger = ps[j..]
                    .iter()
                    .take(RESTART_SCAN_EVENTS)
                    .take_while(|q| q.ds - ds_j <= RESTART_SCAN_DS)
                    .find_map(|q| match q.kind {
                        Kind::State(8) => Some(true),
                        Kind::Battery { charger: Some(c), .. } => Some(c),
                        Kind::State(1..=6) => Some(false),
                        _ => None,
                    });
                (end, false, true, on_charger)
            }
            Some(_) => continue,
            None => (last_unix.max(start), true, false, None),
        };
        out.push(Span {
            cause: Cause::OffBattery,
            start,
            end,
            ongoing,
            detail: Detail::Shutdown { restarted, restart_on_charger: on_charger, battery_pct },
        });
    }
    out
}

/// Stretches on the charger and stretches off the finger, from the state and charger records.
fn state_spans(ps: &[P], dater: &Dater, last_unix: f64) -> Vec<Span> {
    // (unix, event); the sort keeps the list order of simultaneous events
    #[derive(Clone, Copy, PartialEq)]
    enum E {
        ChargerOn,
        ChargerOff,
        Worn,
        NotWorn,
        PowerOff,
        Hibernate,
    }
    let mut evs: Vec<(f64, E)> = Vec::new();
    for p in ps {
        let e = match p.kind {
            // low-power hibernation: the ring logs the clock and debug records but measures nothing
            Kind::State(9) => E::Hibernate,
            Kind::State(8) => E::ChargerOn,
            Kind::Battery { charger: Some(true), .. } => E::ChargerOn,
            Kind::Battery { charger: Some(false), .. } => E::ChargerOff,
            Kind::State(3..=6) => E::Worn,
            Kind::State(1 | 2) => E::NotWorn,
            Kind::Off => E::PowerOff,
            _ => continue,
        };
        if let Some(u) = dater.unix(p.ds, p.cu) {
            evs.push((u, e));
        }
    }
    evs.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut out = Vec::new();
    let mut charging: Option<f64> = None;
    let mut not_worn: Option<f64> = None;
    let mut hibernating: Option<f64> = None;
    let close = |out: &mut Vec<Span>, cause, start: f64, end: f64, ongoing| {
        out.push(Span { cause, start, end, ongoing, detail: Detail::None })
    };
    for (u, e) in evs {
        // a battery reading without charger is not a state: the ring hibernates on
        if !matches!(e, E::Hibernate | E::ChargerOff) {
            if let Some(s) = hibernating.take() {
                close(&mut out, Cause::OffBattery, s, u, false);
            }
        }
        match e {
            E::Hibernate => {
                hibernating.get_or_insert(u);
                if let Some(s) = charging.take() {
                    close(&mut out, Cause::Charging, s, u, false);
                }
                if let Some(s) = not_worn.take() {
                    close(&mut out, Cause::NotWorn, s, u, false);
                }
            }
            E::ChargerOn => {
                charging.get_or_insert(u);
                if let Some(s) = not_worn.take() {
                    close(&mut out, Cause::NotWorn, s, u, false);
                }
            }
            E::ChargerOff | E::PowerOff => {
                if let Some(s) = charging.take() {
                    close(&mut out, Cause::Charging, s, u, false);
                }
                if matches!(e, E::PowerOff) {
                    if let Some(s) = not_worn.take() {
                        close(&mut out, Cause::NotWorn, s, u, false);
                    }
                }
            }
            E::Worn => {
                if let Some(s) = charging.take() {
                    close(&mut out, Cause::Charging, s, u, false);
                }
                if let Some(s) = not_worn.take() {
                    close(&mut out, Cause::NotWorn, s, u, false);
                }
            }
            E::NotWorn => {
                if let Some(s) = charging.take() {
                    close(&mut out, Cause::Charging, s, u, false);
                }
                not_worn.get_or_insert(u);
            }
        }
    }
    if let Some(s) = charging {
        close(&mut out, Cause::Charging, s, last_unix.max(s), true);
    }
    if let Some(s) = not_worn {
        close(&mut out, Cause::NotWorn, s, last_unix.max(s), true);
    }
    if let Some(s) = hibernating {
        close(&mut out, Cause::OffBattery, s, last_unix.max(s), true);
    }
    out
}

/// Ring time without a stored event, apart from a shutdown or a restart. Events are ordered by
/// ring time alone: the clock's boot epochs split one boot into many when history arrives out of
/// order, and a real ring-time reset would only interleave two boots, which hides a hole and
/// never invents one.
fn hole_spans(runs: &Runs, dater: &Dater) -> Vec<Span> {
    let edges: Vec<&(Edge, Edge)> = runs.0.values().collect();
    let mut out = Vec::new();
    for w in edges.windows(2) {
        let (a, b) = (&w[0].1, &w[1].0);
        if a.off || b.tag == 0x41 {
            continue;
        }
        let (Some(s), Some(e)) = (dater.unix(a.ds, a.cu), dater.unix(b.ds, b.cu)) else { continue };
        if e <= s {
            continue;
        }
        out.push(Span {
            cause: Cause::NotReceived,
            start: s,
            end: e,
            ongoing: false,
            detail: Detail::Hole { ring_ts_start: a.ds, ring_ts_end: b.ds },
        });
    }
    out
}

/// An event at the edge of a run.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Edge {
    ds: i64,
    cu: i64,
    tag: u8,
    off: bool,
}

/// The stretches of ring time with no gap above [`HOLE_MIN_DS`] between two events, each with its
/// first and last event when all events are sorted by ring time, keeping list order on a tie.
/// Holes are the gaps between runs, so a summary need not sort millions of events to find them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Runs(std::collections::BTreeMap<i64, (Edge, Edge)>);

impl Runs {
    /// Events must come in list order.
    pub fn add(&mut self, ds: i64, tag: u8, json: &str, cu: i64) {
        let off = match tag {
            0x45 | 0x53 => serde_json::from_str::<Value>(json).ok().and_then(|v| v["state"].as_i64()) == Some(7),
            0x56 => serde_json::from_str::<Value>(json).ok().is_some_and(|v| v["alert_name"].as_str() == Some("shutdown_out_of_power")),
            _ => false,
        };
        let e = Edge { ds, cu, tag, off };
        let next = self.0.range(ds + 1..).next().map(|(k, v)| (*k, v.1));
        let joins_next = next.filter(|(k, _)| k - ds <= HOLE_MIN_DS);
        match self.0.range_mut(..=ds).next_back().filter(|(_, run)| ds - run.1.ds <= HOLE_MIN_DS) {
            Some((_, run)) => {
                if ds >= run.1.ds {
                    run.1 = e;
                }
                let end = run.1.ds;
                if let Some((k, last)) = next.filter(|(k, _)| k - end <= HOLE_MIN_DS) {
                    run.1 = last;
                    self.0.remove(&k);
                }
            }
            None => {
                let last = match joins_next {
                    Some((k, last)) => {
                        self.0.remove(&k);
                        last
                    }
                    None => e,
                };
                self.0.insert(ds, (e, last));
            }
        }
    }

    /// The last event `(ring ds, captured_unix)` of the latest run with an event between `from_ds`
    /// and `to_ds`, or starting before `to_ds` and ending after `from_ds`.
    pub fn end_near(&self, from_ds: i64, to_ds: i64) -> Option<(i64, i64)> {
        let (_, (_, last)) = self.0.range(..=to_ds).next_back()?;
        (last.ds >= from_ds).then_some((last.ds, last.cu))
    }

    pub fn from_events(events: &[Ev]) -> Self {
        let mut runs = Runs::default();
        for (ds, tag, json, cu) in events {
            runs.add(*ds, *tag, json, *cu);
        }
        runs
    }
}

/// Joins stretches of one cause that touch or lie within [`MERGE_S`] of each other. A merged
/// stretch keeps the ring-time range of the hole spans it joins.
fn merge(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort_by(|a, b| (a.cause, a.start).partial_cmp(&(b.cause, b.start)).unwrap());
    let mut out: Vec<Span> = Vec::new();
    for s in spans {
        match out.last_mut() {
            // hibernation that ends in the shutdown is one stretch, with the shutdown's detail
            Some(m) if m.cause == Cause::OffBattery && s.cause == m.cause && m.detail == Detail::None && s.start <= m.end + MERGE_S => {
                m.end = m.end.max(s.end);
                m.ongoing |= s.ongoing;
                m.detail = s.detail;
            }
            Some(m) if m.cause == s.cause && m.cause != Cause::OffBattery && s.start <= m.end + MERGE_S => {
                m.end = m.end.max(s.end);
                m.ongoing |= s.ongoing;
                if let (Detail::Hole { ring_ts_end, .. }, Detail::Hole { ring_ts_end: next_end, .. }) = (&mut m.detail, &s.detail) {
                    *ring_ts_end = *next_end;
                }
            }
            _ => out.push(s),
        }
    }
    out
}

fn subtract(pieces: Vec<(f64, f64)>, cut: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut cur = pieces;
    for &(cs, ce) in cut {
        cur = cur
            .into_iter()
            .flat_map(|(s, e)| {
                if ce <= s || cs >= e {
                    vec![(s, e)]
                } else {
                    let mut v = Vec::new();
                    if cs > s {
                        v.push((s, cs));
                    }
                    if ce < e {
                        v.push((ce, e));
                    }
                    v
                }
            })
            .collect();
    }
    cur
}

/// Every stretch of power, charging, wear or lost data found in `events`, merged per cause, oldest
/// first within a cause.
pub fn spans(events: &[Ev], runs: &Runs, clock: &RingClock) -> Vec<Span> {
    let ps = parse(events);
    let last_unix = clock.latest_unix() as f64;
    let dater = Dater::new(events, clock);
    let mut spans = off_spans(&ps, &dater, last_unix);
    spans.extend(state_spans(&ps, &dater, last_unix));
    spans.extend(hole_spans(runs, &dater));
    merge(spans)
}

/// The spans inside the window `[start, end]` (Unix seconds) of at least `MIN_REPORT_S`, with their
/// seconds inside it, oldest first. Where causes overlap, a piece counts once, under the earlier
/// cause of the order below.
pub fn settle(spans: &[Span], start: f64, end: f64) -> Vec<(&Span, f64)> {
    let mut taken: Vec<(f64, f64)> = Vec::new();
    let mut found: Vec<(&Span, f64)> = Vec::new();
    for cause in [Cause::OffBattery, Cause::Charging, Cause::NotWorn, Cause::NotReceived] {
        let mut cause_pieces: Vec<(f64, f64)> = Vec::new();
        for s in spans.iter().filter(|s| s.cause == cause) {
            let (cs, ce) = (s.start.max(start), s.end.min(end));
            if ce <= cs {
                continue;
            }
            let kept = subtract(vec![(cs, ce)], &taken);
            let secs: f64 = kept.iter().map(|p| p.1 - p.0).sum();
            if secs >= MIN_REPORT_S {
                found.push((s, secs));
            }
            cause_pieces.extend(kept);
        }
        taken.extend(cause_pieces);
    }
    found.sort_by(|a, b| a.0.start.total_cmp(&b.0.start));
    found
}

/// Whether a sleep period or a day can be judged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DataState {
    Complete,
    /// The data received so far ends inside it: the rest can still arrive.
    Pending,
    /// Part of it was not recorded or not received.
    Missing(Cause),
}

/// A sleep period and what is known around it. Times are Unix seconds.
#[derive(Clone, Copy, Debug)]
pub struct Sleep {
    pub start: f64,
    pub end: f64,
    /// Last sleep-mode event of the run the period ends in ([`SLEEP_MODE_TAGS`]).
    pub sleep_mode_end: Option<f64>,
    /// The newest event received from the ring.
    pub newest: f64,
    /// When the wearer usually wakes from the night that ends on this date.
    pub usual_end: Option<f64>,
    /// How long the wearer's usual night is, seconds.
    pub usual_len: Option<f64>,
}

/// The cause that covers most of the settled stretches.
fn main_cause(found: &[(&Span, f64)]) -> Option<Cause> {
    found.iter().max_by(|a, b| a.1.total_cmp(&b.1)).map(|x| x.0.cause)
}

/// Whether a sleep period is all there. `up_by(t)` says whether the wearer was seen up between the
/// period's end and `t`.
///
/// Missing: [`INTERRUPTED_MIN_S`] unknown inside it; or the sleep is short ([`SHORT_NIGHT_SHARE`])
/// and, while the ring was still in sleep mode, it ran out of battery or its data stops at a hole,
/// or it came off then and stayed off for [`REMOVED_CUT_MIN_S`] of the usual sleep. Pending: the data ends less than [`SLEEP_PAUSE_S`] after
/// the ring's last sleep-mode event and the wearer was not seen up.
pub fn night_data(spans: &[Span], night: &Sleep, up_by: impl Fn(f64) -> bool) -> DataState {
    let inside = settle(spans, night.start, night.end);
    if inside.iter().map(|x| x.1).sum::<f64>() >= INTERRUPTED_MIN_S {
        if let Some(cause) = main_cause(&inside) {
            return DataState::Missing(cause);
        }
    }
    let asleep_until = night.sleep_mode_end.map_or(night.end, |t| t.max(night.end));
    let mut after: Vec<&Span> = spans
        .iter()
        .filter(|s| s.start > night.start && s.start < asleep_until + SLEEP_PAUSE_S && s.end - night.end >= MIN_REPORT_S)
        .collect();
    after.sort_by(|a, b| a.start.total_cmp(&b.start));
    let short = night.usual_len.is_none_or(|l| night.end - night.start < SHORT_NIGHT_SHARE * l);
    for s in after {
        if !short || up_by(s.start) {
            continue;
        }
        let cuts = match s.cause {
            Cause::OffBattery | Cause::NotReceived => true,
            Cause::Charging | Cause::NotWorn => {
                night.usual_end.is_some_and(|u| s.end.min(u) - s.start.max(night.end) >= REMOVED_CUT_MIN_S)
            }
        };
        if cuts {
            return DataState::Missing(s.cause);
        }
    }
    if night.newest - asleep_until < SLEEP_PAUSE_S && !up_by(night.newest) {
        return DataState::Pending;
    }
    DataState::Complete
}

/// Whether the day from `start` to `end` is all there outside its `sleeps`, as far as it has passed
/// by `now`. Time after `newest`, the newest event received, is not there yet. A day with
/// [`DAY_UNKNOWN_MIN_S`] unknown is pending when most of it can still arrive.
pub fn day_data(spans: &[Span], start: f64, end: f64, sleeps: &[(f64, f64)], newest: f64, now: f64) -> DataState {
    let mut parts = vec![(start, end.min(now))];
    for &sleep in sleeps {
        parts = subtract(parts, &[sleep]);
    }
    let mut found: Vec<(&Span, f64)> = Vec::new();
    let mut to_come = 0.0;
    for (a, b) in parts {
        if b <= a {
            continue;
        }
        found.extend(settle(spans, a, b.min(newest.max(a))));
        to_come += (b - a.max(newest)).max(0.0);
    }
    let lost: f64 = found.iter().map(|x| x.1).sum();
    if lost + to_come < DAY_UNKNOWN_MIN_S {
        return DataState::Complete;
    }
    match main_cause(&found) {
        Some(cause) if lost > to_come => DataState::Missing(cause),
        _ => DataState::Pending,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_give_the_holes_of_sorting_every_event() {
        // the gaps above the limit between neighbors when every event is sorted by ring time
        fn sorted_holes(events: &[Ev]) -> Vec<((i64, i64, u8), (i64, i64, u8))> {
            let mut sorted: Vec<&Ev> = events.iter().collect();
            sorted.sort_by_key(|e| e.0); // stable: list order on a tie
            sorted
                .windows(2)
                .filter(|w| w[1].0 - w[0].0 > HOLE_MIN_DS)
                .map(|w| ((w[0].0, w[0].3, w[0].1), (w[1].0, w[1].3, w[1].1)))
                .collect()
        }
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = |range: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % range
        };
        for trial in 0..200 {
            let span = [20_000, 100_000, 1_000_000][trial % 3];
            let events: Vec<Ev> = (0..400)
                .map(|i| (next(span) as i64, [0x46u8, 0x47, 0x41][next(3) as usize], "{}".to_string(), i as i64))
                .collect();
            let mut runs = Runs::default();
            for (i, e) in events.iter().enumerate() {
                runs.add(e.0, e.1, &e.2, e.3);
                // in between too: runs are read and then extended
                if i % 37 == 0 {
                    let edges: Vec<_> = runs.0.values().collect();
                    let got: Vec<_> = edges.windows(2).map(|w| ((w[0].1.ds, w[0].1.cu, w[0].1.tag), (w[1].0.ds, w[1].0.cu, w[1].0.tag))).collect();
                    assert_eq!(got, sorted_holes(&events[..=i]), "trial {trial} after {i}");
                }
            }
        }
    }

    const T0: i64 = 1_790_000_000;

    fn log() -> Vec<Ev> {
        vec![(0, 0x42, serde_json::json!({ "unix_time": T0, "timezone_s": 0 }).to_string(), T0)]
    }

    fn push(l: &mut Vec<Ev>, ds: i64, tag: u8, v: Value) {
        l.push((ds, tag, v.to_string(), T0 + ds / 10));
    }

    fn temps(l: &mut Vec<Ev>, from_ds: i64, to_ds: i64) {
        let mut ds = from_ds;
        while ds <= to_ds {
            push(l, ds, 0x46, serde_json::json!({ "temps_c": [34.0] }));
            ds += 600;
        }
    }

    fn found(l: &[Ev]) -> Vec<Span> {
        spans(l, &Runs::from_events(l), &RingClock::from_events(l))
    }

    #[test]
    fn a_hole_is_a_not_received_span_with_its_ring_time_range() {
        let mut l = log();
        temps(&mut l, 600, 36_000);
        temps(&mut l, 36_000 + 24_000, 80_000);
        let s = found(&l);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(s[0].cause, Cause::NotReceived);
        assert_eq!(s[0].detail, Detail::Hole { ring_ts_start: 36_000, ring_ts_end: 60_000 });
        assert_eq!((s[0].end - s[0].start).round(), 2400.0);
        assert_eq!(settle(&s, s[0].start - 100.0, s[0].start + 1000.0)[0].1.round(), 1000.0);
        assert!(settle(&s, s[0].start - 100.0, s[0].start + 300.0).is_empty());
    }

    #[test]
    fn charger_then_finger_stretches() {
        let mut l = log();
        temps(&mut l, 600, 80_000);
        let state = |l: &mut Vec<Ev>, ds: i64, st: i64| push(l, ds, 0x45, serde_json::json!({ "state": st }));
        state(&mut l, 36_000, 8);
        state(&mut l, 36_000 + 18_000, 3);
        state(&mut l, 36_000 + 18_000 + 10, 1);
        state(&mut l, 36_000 + 18_000 + 24_000, 3);
        let s = found(&l);
        let causes: Vec<Cause> = s.iter().map(|x| x.cause).collect();
        assert_eq!(causes, [Cause::Charging, Cause::NotWorn]);
        assert_eq!((s[0].end - s[0].start).round(), 1800.0);
        assert_eq!((s[1].end - s[1].start).round(), 2399.0);
    }

    const H: f64 = 3600.0;

    fn span(cause: Cause, start: f64, end: f64) -> Span {
        Span { cause, start: start * H, end: end * H, ongoing: false, detail: Detail::None }
    }

    /// A night from 0 h to `end` h, in sleep mode to its end, with data up to `newest` h and a
    /// usual wake at 7 h.
    fn sleep(end: f64, newest: f64) -> Sleep {
        Sleep {
            start: 0.0,
            end: end * H,
            sleep_mode_end: Some(end * H),
            newest: newest * H,
            usual_end: Some(7.0 * H),
            usual_len: Some(7.0 * H),
        }
    }

    fn state(spans: &[Span], night: Sleep) -> DataState {
        night_data(spans, &night, |_| false)
    }

    #[test]
    fn a_night_at_the_edge_of_the_data_is_pending() {
        assert_eq!(state(&[], sleep(3.0, 3.0)), DataState::Pending);
        // nine minutes past sleep mode is still inside a pause of one night
        assert_eq!(state(&[], sleep(7.0, 7.15)), DataState::Pending);
        assert_eq!(state(&[], sleep(7.0, 7.2)), DataState::Complete);
        // seen up: over at once
        assert_eq!(night_data(&[], &sleep(7.0, 7.1), |_| true), DataState::Complete);
        // sleep mode went on after the window's end
        let night = Sleep { sleep_mode_end: Some(8.0 * H), ..sleep(7.0, 8.05) };
        assert_eq!(state(&[], night), DataState::Pending);
    }

    #[test]
    fn a_ring_that_stops_during_sleep_leaves_the_night_missing() {
        let dead = [span(Cause::OffBattery, 3.05, 11.0)];
        assert_eq!(state(&dead, sleep(3.0, 12.0)), DataState::Missing(Cause::OffBattery));
        let hole = [span(Cause::NotReceived, 3.0, 9.0)];
        assert_eq!(state(&hole, sleep(3.0, 12.0)), DataState::Missing(Cause::NotReceived));
        // dead an hour after sleep mode ended: the night is whole
        let later = [span(Cause::OffBattery, 8.0, 16.0)];
        assert_eq!(state(&later, sleep(7.0, 17.0)), DataState::Complete);
        // most of the usual night was recorded when the ring died
        let near_the_end = [span(Cause::OffBattery, 5.5, 16.0)];
        assert_eq!(state(&near_the_end, sleep(5.5, 17.0)), DataState::Complete);
    }

    #[test]
    fn the_charger_after_waking_is_normal_and_a_charge_through_the_night_is_not() {
        // up an hour early, straight to the charger
        let morning = [span(Cause::Charging, 6.0, 7.5)];
        assert_eq!(state(&morning, sleep(6.0, 8.0)), DataState::Complete);
        // off at 3 h and charged until past the usual wake
        let night = [span(Cause::Charging, 3.0, 7.0)];
        assert_eq!(state(&night, sleep(3.0, 12.0)), DataState::Missing(Cause::Charging));
    }

    #[test]
    fn a_long_unknown_stretch_inside_the_night_leaves_it_missing() {
        let spans = [span(Cause::Charging, 2.0, 3.0)];
        assert_eq!(state(&spans, sleep(7.0, 9.0)), DataState::Missing(Cause::Charging));
        let short = [span(Cause::Charging, 2.0, 2.5)];
        assert_eq!(state(&short, sleep(7.0, 9.0)), DataState::Complete);
    }

    #[test]
    fn a_day_with_hours_unknown_is_not_judged() {
        let day = |spans: &[Span], newest: f64, now: f64| day_data(spans, 0.0, 24.0 * H, &[(0.0, 7.0 * H)], newest * H, now * H);
        assert_eq!(day(&[span(Cause::Charging, 9.0, 10.5)], 30.0, 30.0), DataState::Complete);
        assert_eq!(day(&[span(Cause::OffBattery, 9.0, 16.0)], 30.0, 30.0), DataState::Missing(Cause::OffBattery));
        // today, synced a few minutes ago, and then not for four hours
        assert_eq!(day(&[], 13.9, 14.0), DataState::Complete);
        assert_eq!(day(&[], 10.0, 14.0), DataState::Pending);
        // yesterday's evening has not arrived
        assert_eq!(day(&[], 18.0, 30.0), DataState::Pending);
    }

    #[test]
    fn low_power_hibernation_is_off_until_the_next_state() {
        let mut l = log();
        temps(&mut l, 600, 36_000);
        push(&mut l, 36_000, 0x45, serde_json::json!({ "state": 9 }));
        push(&mut l, 40_000, 0x61, serde_json::json!({ "kind": "battery_level_changed", "battery_pct": 3, "in_charger": false }));
        temps(&mut l, 36_600, 60_000);
        push(&mut l, 60_000, 0x45, serde_json::json!({ "state": 3 }));
        let s = found(&l);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(s[0].cause, Cause::OffBattery);
        assert_eq!((s[0].end - s[0].start).round(), 2400.0);
    }

    #[test]
    fn sleep_mode_events_give_the_end_of_sleep_mode() {
        let mut runs = Runs::default();
        for i in 0..100 {
            runs.add(i * 300, 0x6a, "{}", 0);
        }
        runs.add(100_000, 0x6a, "{}", 0);
        // the run of the window's end, not the later one
        assert_eq!(runs.end_near(28_000, 29_700 + 3_000), Some((29_700, 0)));
        assert_eq!(runs.end_near(40_000, 50_000), None);
    }
}

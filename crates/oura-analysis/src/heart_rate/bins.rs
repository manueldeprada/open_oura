//! Heart-rate bars per local-clock slot: which beats count and the percentile band of each slot.
//!
//! The ring reports beats, not a heart-rate series. Two streams are used:
//!
//! * `green_ibi_quality_event` (`0x80`): only the pulse estimates the firmware's own quality gate
//!   accepted (`quality == 1`). Inside the ring's own sleep windows (`bedtime_period`) the bars
//!   keep the beats with motion validity 0 (`hr_bpm_strict`). Outside them they keep every
//!   validity except the flagged class 7 (`hr_bpm_unflagged`): strict would drop 18% of daytime
//!   beats, the ones at higher rates during motion, and bias the day low (see
//!   `docs/heart-rate-day-helpers.md`).
//! * `hrv_event`: the firmware's `interval_min`-minute averages.
//!
//! `ibi_and_amplitude_event` (`0x60`) is not used. It is the raw beat-to-beat stream with no
//! quality flag, and on a Gen 3 ring 13% of its beats land above 100 bpm during
//! sleep, up to 176.
//!
//! A slot's band is the 5th to 95th percentile of its beats, so one misdetected beat does not
//! become the peak. True `min` and `max` are kept for the detail readout. Percentiles come from
//! a per-slot histogram, so memory stays flat however many beats a slot holds. Only `hrv_event`
//! carries per-sample spacing (`interval_min`); the beat streams have no per-sample timestamps
//! and sit at their event's time.
//!
//! `latest` is the newest quality-gated green-LED estimate.

use std::collections::BTreeMap;

use oura_protocol::packed_samples::{hrv_step_ds, packed_series};
use oura_protocol::ring_clock::{offset_seconds, zones::Zones, RingClock};
use serde::Serialize;
use serde_json::Value;

/// Event tags the bars read: `time_sync` (zones), `bedtime_period`, `hrv_event`, and
pub const TAGS: [u8; 4] = [0x42, 0x76, 0x5d, 0x80];

/// Physiologically plausible range for a wrist or finger PPG beat estimate, so a garbage IBI
/// cannot stretch a bar.
const MIN_BPM: f64 = 30.0;
const MAX_BPM: f64 = 240.0;

const HOUR: i64 = 3600;

/// One histogram bin per whole bpm from 0 to [`MAX_BPM`], so a slot costs a fixed ~1 KB whether
/// it holds ten beats or ten thousand.
const BINS: usize = MAX_BPM as usize + 1;

struct Bar {
    hist: Vec<u32>,
    min: f64,
    max: f64,
    count: u64,
    /// How many of `count` are `hrv_event` averages rather than beats.
    averages: u64,
}

impl Default for Bar {
    fn default() -> Self {
        Bar { hist: vec![0; BINS], min: f64::MAX, max: f64::MIN, count: 0, averages: 0 }
    }
}

impl Bar {
    fn add(&mut self, bpm: f64) {
        self.min = self.min.min(bpm);
        self.max = self.max.max(bpm);
        self.hist[(bpm.round() as usize).min(BINS - 1)] += 1;
        self.count += 1;
    }

    /// Nearest-rank percentile over the histogram (`p` in 0..=100).
    fn percentile(&self, p: f64) -> f64 {
        let rank = ((p / 100.0) * self.count as f64).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (bpm, n) in self.hist.iter().enumerate() {
            seen += *n as u64;
            if seen >= rank {
                return bpm as f64;
            }
        }
        self.max
    }
}

/// One slot of beats.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HrBin {
    /// UTC start of the slot in unix seconds.
    pub unix: i64,
    /// Local date of the slot start.
    pub ymd: String,
    pub hour: i64,
    /// Start of the slot within its hour, in minutes.
    pub minute: i64,
    /// 5th percentile.
    pub low: f64,
    /// 95th percentile.
    pub high: f64,
    pub median: f64,
    pub min: f64,
    pub max: f64,
    pub count: u64,
    pub beats: u64,
    pub averages: u64,
}

/// The newest green-LED estimate.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LatestBeat {
    pub bpm: f64,
    pub unix: i64,
}

/// The slots, oldest first, and the newest beat.
#[derive(Clone, Debug, PartialEq)]
pub struct HrBins {
    pub bins: Vec<HrBin>,
    pub latest: Option<LatestBeat>,
}

/// The `(start, end)` unix seconds of every `bedtime_period` the ring wrote, placed through the
/// event's own ring time. These are the windows where the strict beats are used.
fn rest_windows(events: &[(i64, u8, String, i64)], clock: &RingClock) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for (ds, tag, jstr, cu) in events {
        if oura_protocol::events::event_name(*tag) != "bedtime_period" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(jstr) else {
            continue;
        };
        let (Some(start), Some(end)) = (v["bedtime_start_ds"].as_i64(), v["bedtime_end_ds"].as_i64()) else {
            continue;
        };
        let at = clock.unix_s(*ds, *cu);
        out.push((at + (start - ds) as f64 / 10.0, at + (end - ds) as f64 / 10.0));
    }
    out
}

/// The beats of a `green_ibi_quality_event` row for a time inside or outside a rest window:
/// strict inside, unflagged outside. Rows decoded before those fields existed keep every
/// `quality == 1` beat (`hr_bpm`). A field that is present but empty stays empty.
fn green_beats(v: &Value, in_rest: bool) -> Option<&Vec<Value>> {
    let field = if in_rest { "hr_bpm_strict" } else { "hr_bpm_unflagged" };
    v[field].as_array().or_else(|| v["hr_bpm"].as_array())
}

/// Heart-rate bars per local-clock slot of `minutes` (a divisor of 60), oldest first.
///
/// `events` are the decoded rows `(ring ds, tag, json, captured unix)` of [`TAGS`] in capture
/// order, `clock` the ring clock and `zones` the zone in force at each instant. `days` caps the
/// window to that many days back from the newest slot, 0 for everything. Each sample is bucketed
/// on the wall clock of the zone the ring was in at that time.
pub fn hr_bins(events: &[(i64, u8, String, i64)], clock: &RingClock, zones: &Zones, minutes: u32, days: u32) -> HrBins {
    let span = minutes as i64 * 60;
    let rest = rest_windows(events, clock);
    let mut bins: BTreeMap<i64, Bar> = BTreeMap::new();
    let mut latest: Option<(f64, f64)> = None; // (unix, bpm)

    for (ds, tag, jstr, cu) in events {
        let name = oura_protocol::events::event_name(*tag);
        if !matches!(name, "green_ibi_quality_event" | "hrv_event") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(jstr) else {
            continue;
        };
        // `hrv_event` averages carry one field; green beats pick strict or unflagged by where
        // their event falls (they all share its time)
        let bpms = if name == "hrv_event" {
            v["hr_bpm"].as_array()
        } else {
            let at = clock.unix_s(*ds, *cu);
            green_beats(&v, rest.iter().any(|&(a, b)| (a..=b).contains(&at)))
        };
        let Some(bpms) = bpms else {
            continue;
        };
        // hrv_event packs `interval_min`-minute averages that walk back from the event's ring
        // timestamp (its last sample); green beat estimates all share the stamp (step 0)
        let is_avg = name == "hrv_event";
        let step_ds = if is_avg { hrv_step_ds(&v) } else { 0 };
        for (sample_ds, bpm) in packed_series(*ds, bpms, step_ds) {
            if !(MIN_BPM..=MAX_BPM).contains(&bpm) {
                continue;
            }
            let at = clock.unix_s(sample_ds, *cu);
            let bar = bins.entry(bucket_start(at, zones.at(at), span)).or_default();
            bar.add(bpm);
            if is_avg {
                bar.averages += 1;
            }
            if !is_avg && latest.map_or(true, |(current, _)| at > current) {
                latest = Some((at, bpm));
            }
        }
    }

    if days > 0 {
        if let Some(newest) = bins.keys().next_back().copied() {
            let cut = newest - days as i64 * 86_400;
            bins.retain(|start, _| *start >= cut);
        }
    }

    let bins = bins
        .iter()
        .map(|(start, bar)| {
            let zone = zones.at(*start as f64);
            let (ymd, hour) = local_ymd_hour(*start, zone);
            HrBin {
                unix: *start,
                ymd,
                hour,
                minute: (start + offset_seconds(zone)).rem_euclid(HOUR) / 60,
                low: bar.percentile(5.0),
                high: bar.percentile(95.0),
                median: bar.percentile(50.0),
                min: bar.min,
                max: bar.max,
                count: bar.count,
                beats: bar.count - bar.averages,
                averages: bar.averages,
            }
        })
        .collect();
    HrBins { bins, latest: latest.map(|(at, bpm)| LatestBeat { bpm, unix: at.round() as i64 }) }
}

/// UTC start of the local-clock slot of `span` seconds (a divisor of an hour) a sample falls in.
/// Bucketing in local time makes "3 am" mean 3 am on the wearer's wall clock; the key stays UTC
/// so a chart's x-axis needs no second conversion.
fn bucket_start(unix: f64, tz: f64, span: i64) -> i64 {
    let local = unix + offset_seconds(tz) as f64;
    (local / span as f64).floor() as i64 * span - offset_seconds(tz)
}

/// `(YYYY-MM-DD, hour)` of a bucket start, in the wearer's local clock, including fractional-hour
/// offsets.
fn local_ymd_hour(bucket_start_unix: i64, tz: f64) -> (String, i64) {
    let local = bucket_start_unix + offset_seconds(tz);
    let days = local.div_euclid(86_400);
    let hour = local.rem_euclid(86_400) / HOUR;
    let (y, m, d) = oura_protocol::ring_clock::civil(days);
    (format!("{y:04}-{m:02}-{d:02}"), hour)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fractional_offsets_align_the_local_slots_and_midnight() {
        assert_eq!(bucket_start(0.0, 5.75, 3600), -2700);
        assert_eq!(local_ymd_hour(-20700, 5.75), ("1970-01-01".to_string(), 0));
        assert_eq!(local_ymd_hour(12600, -3.5), ("1970-01-01".to_string(), 0));
    }

    #[test]
    fn civil_date_matches_known_instants() {
        // 2026-09-13T00:00:00Z = 1789257600; at tz=+3 that is 03:00 local the same day.
        assert_eq!(local_ymd_hour(1_789_257_600, 3.0), ("2026-09-13".to_string(), 3));
        // epoch itself, and a pre-epoch instant (negative days must not panic).
        assert_eq!(local_ymd_hour(0, 0.0), ("1970-01-01".to_string(), 0));
        assert_eq!(local_ymd_hour(-86_400, 0.0), ("1969-12-31".to_string(), 0));
    }

    #[test]
    fn buckets_floor_to_the_local_hour() {
        let tz = 3.0;
        let start = bucket_start(1_789_257_600.0 + 1_900.0, tz, HOUR);
        assert_eq!(start, 1_789_257_600);
        assert_eq!(bucket_start(1_789_257_600.0 + 3_601.0, tz, HOUR), 1_789_261_200);
        // a sample before the epoch must floor down, not toward zero
        assert_eq!(bucket_start(-1.0, 0.0, HOUR), -3600);
    }

    #[test]
    fn buckets_floor_to_the_local_quarter_hour() {
        let tz = 3.0;
        let hour = 1_789_257_600.0; // a local-hour boundary at tz=+3
        assert_eq!(bucket_start(hour + 899.0, tz, 900), 1_789_257_600);
        assert_eq!(bucket_start(hour + 900.0, tz, 900), 1_789_257_600 + 900);
        assert_eq!(bucket_start(hour + 1_900.0, tz, 900), 1_789_257_600 + 1_800);
    }

    #[test]
    fn percentile_band_ignores_a_lone_bad_beat() {
        let mut bar = Bar::default();
        for _ in 0..99 {
            bar.add(60.0);
        }
        bar.add(176.0); // one misdetected beat, as the raw IBI stream emits
        assert_eq!(bar.max, 176.0, "the outlier is still recorded");
        assert_eq!(bar.percentile(95.0), 60.0, "but it must not become the band top");
        assert_eq!(bar.percentile(50.0), 60.0);
        assert_eq!(bar.count, 100);
    }

    #[test]
    fn percentiles_split_a_known_spread() {
        let mut bar = Bar::default();
        for bpm in 1..=100 {
            bar.add(bpm as f64);
        }
        assert_eq!(bar.percentile(5.0), 5.0);
        assert_eq!(bar.percentile(50.0), 50.0);
        assert_eq!(bar.percentile(95.0), 95.0);
        assert_eq!(bar.min, 1.0);
        assert_eq!(bar.max, 100.0);
    }

    fn row(ds: i64, tag: u8, v: Value, cu: i64) -> (i64, u8, String, i64) {
        (ds, tag, v.to_string(), cu)
    }

    /// Three sources in three hours, one bar each, with the clock anchored by a time sync.
    #[test]
    fn groups_beats_into_local_hours_and_gates_the_range() {
        let anchor = 1_790_000_000;
        let events = vec![
            row(0, 0x42, json!({ "unix_time": anchor }), anchor),
            // +1 h: two daytime beats in one event
            row(36_000, 0x80, json!({ "hr_bpm": [60, 70] }), anchor + 3_600),
            // +2 h: one beat, and an implausible value the gate drops
            row(72_000, 0x80, json!({ "hr_bpm": [50, 500] }), anchor + 7_200),
            // +3:05 stamp: the averages [40, 45] walk back to +3:00 and +3:05
            row(111_000, 0x5d, json!({ "interval_min": 5, "hr_bpm": [40, 45] }), anchor + 11_100),
            // raw beat-to-beat is ignored
            row(108_100, 0x60, json!({ "hr_bpm": [170, 172] }), anchor + 10_810),
        ];
        let clock = RingClock::from_events(&events);
        let out = hr_bins(&events, &clock, &Zones::fixed(0.0), 60, 0);
        assert_eq!(out.bins.len(), 3, "{:?}", out.bins);
        assert_eq!((out.bins[0].min, out.bins[0].max, out.bins[0].count), (60.0, 70.0, 2));
        assert_eq!((out.bins[1].min, out.bins[1].max), (50.0, 50.0));
        assert_eq!((out.bins[2].min, out.bins[2].max, out.bins[2].averages), (40.0, 45.0, 2));
        assert_eq!(out.bins[1].unix - out.bins[0].unix, HOUR);
        // `latest` is the newest green-LED estimate only
        assert_eq!(out.latest.unwrap().bpm, 50.0);
        // `days` keeps the slots within that many days of the newest one
        assert_eq!(hr_bins(&events, &clock, &Zones::fixed(0.0), 60, 1).bins.len(), 3);
    }

    #[test]
    fn beats_inside_a_rest_window_use_the_strict_field() {
        let anchor = 1_790_000_000;
        let events = vec![
            row(0, 0x42, json!({ "unix_time": anchor }), anchor),
            row(36_000, 0x76, json!({ "bedtime_start_ds": 35_000, "bedtime_end_ds": 40_000 }), anchor + 3_600),
            row(
                36_000,
                0x80,
                json!({ "hr_bpm": [55, 56], "hr_bpm_strict": [55], "hr_bpm_unflagged": [55, 56] }),
                anchor + 3_600,
            ),
            row(
                72_000,
                0x80,
                json!({ "hr_bpm": [65, 66], "hr_bpm_strict": [65], "hr_bpm_unflagged": [65, 66] }),
                anchor + 7_200,
            ),
        ];
        let clock = RingClock::from_events(&events);
        let out = hr_bins(&events, &clock, &Zones::fixed(0.0), 60, 0);
        assert_eq!(out.bins[0].count, 1, "{:?}", out.bins);
        assert_eq!(out.bins[1].count, 2);
    }
}

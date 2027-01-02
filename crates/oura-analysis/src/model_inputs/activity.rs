//! Inputs of the automatic activity detection network, one array set per local day.
//!
//! A day holds the MET, motion, skin temperature and heart rate series of the ring's minute
//! buckets (rows of tags `0x50`, `0x47`, `0x46`, `0x80`), the step-motion rows decoded from the
//! real-step records, and the demographics. Each array is row-major. Column 0 of every series is
//! the minute since the day's local midnight; a day with a daylight saving change has 1380 or 1500
//! minutes.
//!
//! | Array | Columns after the minute |
//! |---|---|
//! | `met` | MET |
//! | `step` | the 11 step-motion features in the network's order |
//! | `motion` | orientation, motion seconds, average x, y and z, NaN (regular motion has no source), low and high intensity |
//! | `temp` | skin temperature in degrees Celsius (first reading of the record) |
//! | `hr` | mean of the record's heart rates |
//!
//! `context` is year, month, day and weekday (Monday is 0). `user` is age, sex (male 1, otherwise
//! 0), height in meters, weight in kilograms and ten NaN.
//!
//! A row's minute is its dated Unix time in minutes, rounded, so the few seconds of jitter of the
//! epoch anchors are gone. A record of an undated boot has no day. The ring may send a MET minute
//! twice: the value of the row captured last stays.
//!
//! A series without a sample inside the day's MET span is dropped by the network's valid-time
//! clipping, after which the network indexes an empty tensor. A NaN row at the first MET minute
//! keeps the series present. The step array starts and ends with a NaN row at the first and last
//! MET minute, so the network's valid window equals the MET day.
//!
//! [`Status`] tells whether the network can run on the day. A day without step-motion rows has no
//! sessions, because the ring sends them only with real steps on. A day whose valid window
//! collapses (fewer than 10 worn MET minutes before the last motion sample) makes the network
//! throw, so it yields none either.

use std::collections::BTreeMap;
use std::collections::HashMap;

use oura_protocol::events::pair_real_steps;
use oura_protocol::ring_clock::zones::Zones;
use oura_protocol::ring_clock::{civil, offset_seconds, RingClock};
use serde_json::Value;

use super::illness::{local_day, Profile, Row};
use crate::ported::step_counter::stepmotion_from_decoder;
use crate::ported::steps_motion_decoder::decode;

/// Tags of the minute series: MET, motion, temperature and heart rate.
pub const TAGS: [u8; 4] = [0x50, 0x47, 0x46, 0x80];
/// Tags of the two real-step records of one gait row.
pub const TAG_REAL_STEPS: [u8; 2] = [0x7e, 0x7f];

const DAY_S: f64 = 86_400.0;
/// A day's rows are captured after it ends; one day of margin covers clock error.
const CAPTURE_MARGIN_S: i64 = 86_400;
const NON_WEAR_MET: f32 = 0.2;
const MIN_VALID_METS: usize = 10;
const ACCEPTABLE_LAST_HR_MISSING_MINUTES: f32 = 5.0;

/// Which days to build.
#[derive(Clone, Copy, Debug, Default)]
pub struct Request<'a> {
    /// Only the days from the local day of this Unix time on.
    pub from_unix: Option<f64>,
    /// Only this local day, `YYYY-MM-DD`.
    pub only_day: Option<&'a str>,
}

/// The capture time from which the rows of the requested days can come. `None` reads everything.
pub fn captured_since(request: &Request, zones: &Zones) -> Option<i64> {
    let day = match (request.only_day.and_then(parse_day), request.from_unix) {
        (Some(d), _) => d,
        (None, Some(t)) => local_day(t, zones),
        _ => return None,
    };
    Some(day_start(day, zones) as i64 - CAPTURE_MARGIN_S)
}

/// Whether the network can run on a day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ready,
    /// The day has no step-motion rows.
    NoStepMotion,
    /// The day has no valid wear window for the network.
    NoWearWindow,
}

/// One local day's arrays.
#[derive(Clone, Debug)]
pub struct Day {
    /// Local date, `YYYY-MM-DD`.
    pub key: String,
    /// Unix seconds of the day's local midnight.
    pub start_unix: f64,
    pub status: Status,
    pub context: [f32; 4],
    /// `[n x 2]`.
    pub met: Vec<f32>,
    /// `[n x 12]`.
    pub step: Vec<f32>,
    /// `[n x 9]`.
    pub motion: Vec<f32>,
    /// `[n x 2]`.
    pub temp: Vec<f32>,
    /// `[n x 2]`.
    pub hr: Vec<f32>,
}

#[derive(Clone, Debug)]
pub struct Inputs {
    /// Age, sex, height, weight and ten NaN.
    pub user: [f32; 14],
    /// Local date of [`Request::from_unix`], `YYYY-MM-DD`, when it is set.
    pub from_day: Option<String>,
    /// Newest day first.
    pub days: Vec<Day>,
}

/// Dates the real-step records `(tag, ring ds, captured unix, body)`: the events that fit the ring
/// timestamp range, and the Unix time (ms) of each ring timestamp. A record of an undated boot has
/// no day, and a ring timestamp reused by another boot keeps its first date.
pub fn dated_records(
    rows: Vec<(u8, i64, i64, Vec<u8>)>,
    clock: &RingClock,
) -> (Vec<(u8, u32, Vec<u8>)>, HashMap<u32, i64>) {
    let mut events: Vec<(u8, u32, Vec<u8>)> = Vec::new();
    let mut unix_ms: HashMap<u32, i64> = HashMap::new();
    for (tag, ds, cu, body) in rows {
        if !(0..=u32::MAX as i64).contains(&ds) {
            continue;
        }
        let Some(t) = clock.dated_unix_s(ds, cu) else { continue };
        unix_ms.entry(ds as u32).or_insert((t * 1000.0).round() as i64);
        events.push((tag, ds as u32, body));
    }
    (events, unix_ms)
}

/// The step-motion rows, one per 10 s of walking-gait features, as `(unix ms, 11 features in the
/// network's column order)`, from the paired real-step records.
pub fn stepmotion_from_records(events: &[(u8, u32, Vec<u8>)], unix_ms: &HashMap<u32, i64>) -> Vec<(i64, [f32; 11])> {
    let mut gait: Vec<(i64, [u16; 27])> = pair_real_steps(events.iter().map(|(t, d, b)| (*t, *d, b.as_slice())))
        .into_iter()
        .map(|r| (unix_ms.get(&r.timestamp).copied().unwrap_or(0), r.columns))
        .collect();
    gait.sort_by_key(|g| g.0);
    let (ts, records): (Vec<i64>, Vec<[u16; 27]>) = gait.into_iter().unzip();
    decode(&ts, &records).into_iter().map(|r| (r.timestamp, stepmotion_from_decoder(&r.features))).collect()
}

fn parse_day(key: &str) -> Option<i64> {
    let mut parts = key.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // days since 1970-01-01 of a proleptic Gregorian date
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Unix seconds of local midnight at the start of `day` (days since 1970-01-01).
fn day_start(day: i64, zones: &Zones) -> f64 {
    let base = day as f64 * DAY_S;
    let mut start = base - offset_seconds(zones.at(base)) as f64;
    for _ in 0..2 {
        start = base - offset_seconds(zones.at(start)) as f64;
    }
    start
}

/// A series sorted by minute: `(minute, values)`.
type Series<const N: usize> = Vec<(f64, [f32; N])>;

struct Series4 {
    met: Series<1>,
    motion: Series<8>,
    temp: Series<1>,
    hr: Series<1>,
}

fn numbers(v: &Value) -> Option<Vec<f32>> {
    v.as_array()?.iter().map(|x| x.as_f64().map(|f| f as f32)).collect()
}

fn read_series(rows: &[Row], clock: &RingClock) -> Series4 {
    let mut ordered: Vec<&Row> = rows.iter().filter(|r| TAGS.contains(&r.1)).collect();
    ordered.sort_by_key(|r| r.3);
    let mut s = Series4 { met: Vec::new(), motion: Vec::new(), temp: Vec::new(), hr: Vec::new() };
    for (ds, tag, json, cu) in ordered {
        let Some(seconds) = clock.dated_unix_s(*ds, *cu) else { continue };
        let minute = (seconds / 60.0).round();
        let Ok(v) = serde_json::from_str::<Value>(json) else { continue };
        let number = |key: &str| v[key].as_f64().unwrap_or(0.0) as f32;
        match *tag {
            0x50 => {
                if let Some(values) = numbers(&v["met"]) {
                    for (i, m) in values.into_iter().enumerate() {
                        s.met.push((minute + i as f64, [m]));
                    }
                }
            }
            0x47 => s.motion.push((
                minute,
                [
                    number("orientation"),
                    number("motion_seconds"),
                    number("avg_x"),
                    number("avg_y"),
                    number("avg_z"),
                    f32::NAN,
                    number("low_intensity"),
                    number("high_intensity"),
                ],
            )),
            0x46 => {
                if let Some(t) = numbers(&v["temps_c"]).and_then(|t| t.first().copied()) {
                    s.temp.push((minute, [t]));
                }
            }
            0x80 => {
                if let Some(h) = numbers(&v["hr_bpm"]).filter(|h| !h.is_empty()) {
                    s.hr.push((minute, [h.iter().fold(0.0f32, |a, b| a + b) / h.len() as f32]));
                }
            }
            _ => {}
        }
    }
    s.met.sort_by(|a, b| a.0.total_cmp(&b.0));
    s.motion.sort_by(|a, b| a.0.total_cmp(&b.0));
    s.temp.sort_by(|a, b| a.0.total_cmp(&b.0));
    s.hr.sort_by(|a, b| a.0.total_cmp(&b.0));
    s
}

/// The rows with `lo <= minute < hi` of a series sorted by minute.
fn within<T>(rows: &[(f64, T)], lo: f64, hi: f64) -> &[(f64, T)] {
    let a = rows.partition_point(|r| r.0 < lo);
    let b = rows.partition_point(|r| r.0 < hi);
    &rows[a..b]
}

fn flatten<const N: usize>(rows: &[(f64, [f32; N])], lo: f64) -> Vec<f32> {
    let mut out = Vec::with_capacity(rows.len() * (N + 1));
    for (t, values) in rows {
        out.push((*t - lo) as f32);
        out.extend_from_slice(values);
    }
    out
}

/// The day's rows of a series, with a NaN row at `first_met` when none falls inside the MET span.
fn matrix<const N: usize>(rows: &[(f64, [f32; N])], lo: f64, hi: f64, first_met: f64, last_met: f64) -> Vec<f32> {
    let mut selected = within(rows, lo, hi).to_vec();
    if !selected.iter().any(|r| r.0 >= first_met && r.0 <= last_met) {
        let at = selected.partition_point(|r| r.0 <= first_met);
        selected.insert(at, (first_met, [f32::NAN; N]));
    }
    flatten(&selected, lo)
}

/// Last minute column of a row-major array with `columns` columns, 0 when empty.
fn last_time(flat: &[f32], columns: usize) -> f32 {
    if flat.is_empty() { 0.0 } else { flat[(flat.len() / columns - 1) * columns] }
}

/// Whether the network's last-valid-time step collapses the day's window to minute 0, after which it
/// throws: fewer than [`MIN_VALID_METS`] worn MET minutes before the last motion sample.
fn is_degenerate(met: &[f32], motion: &[f32], temp: &[f32], hr: &[f32]) -> bool {
    let last_motion = last_time(motion, 9).ceil();
    let mut last_worn = None;
    let mut worn = 0;
    for row in met.chunks_exact(2) {
        if row[1] > NON_WEAR_MET && row[0] <= last_motion {
            worn += 1;
            last_worn = Some(row[0]);
        }
    }
    let Some(last_worn) = last_worn.filter(|_| worn >= MIN_VALID_METS) else { return met[0] > 0.0 };
    let last_hr = last_time(hr, 2).ceil() + ACCEPTABLE_LAST_HR_MISSING_MINUTES;
    let last_temp = last_time(temp, 2).ceil();
    // the step boundary row sits on the last MET minute
    let last_step = last_time(met, 2);
    let last_valid = last_worn.min(last_motion).min(last_hr).min(last_step).min(last_temp);
    met[0] > last_valid
}

/// The network's `user` input: age, sex (male 1, otherwise 0), height in meters, weight in
/// kilograms and ten NaN.
pub fn user_vector(profile: &Profile) -> [f32; 14] {
    let mut user = [f32::NAN; 14];
    user[..4].copy_from_slice(&[
        profile.age as f32,
        if profile.sex == 'M' { 1.0 } else { 0.0 },
        profile.height_m as f32,
        profile.weight_kg as f32,
    ]);
    user
}

/// Builds the arrays of the requested days, newest first.
///
/// `rows` are the decoded rows of [`TAGS`], `steps` the step-motion rows (see
/// [`stepmotion_from_records`]); both from [`captured_since`] on.
pub fn build(
    rows: &[Row],
    steps: &[(i64, [f32; 11])],
    clock: &RingClock,
    zones: &Zones,
    profile: &Profile,
    request: &Request,
) -> Inputs {
    let nan = f32::NAN;
    let user = user_vector(profile);
    let series = read_series(rows, clock);
    let from_day = request.from_unix.map(|t| local_day(t, zones));
    let from_key = from_day.map(|d| {
        let (y, m, d) = civil(d);
        format!("{y:04}-{m:02}-{d:02}")
    });
    let only_day = request.only_day.and_then(parse_day);
    let mut days: Vec<i64> = series
        .met
        .iter()
        .map(|r| local_day(r.0 * 60.0, zones))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|d| from_day.map_or(true, |f| *d >= f) && only_day.map_or(true, |o| *d == o))
        .collect();
    days.reverse();

    let mut step_rows: Vec<(f64, [f32; 11])> = steps.iter().map(|(ms, f)| (*ms as f64 / 60_000.0, *f)).collect();
    step_rows.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut out = Vec::new();
    for day in days {
        let start = day_start(day, zones);
        let lo = start / 60.0;
        let hi = day_start(day + 1, zones) / 60.0;
        // the ring may resend a MET minute: the series keeps the last of them
        let met_by_minute: BTreeMap<i64, f32> =
            within(&series.met, lo, hi).iter().map(|(t, v)| (t.round() as i64, v[0])).collect();
        let (Some((&first, _)), Some((&last, _))) = (met_by_minute.first_key_value(), met_by_minute.last_key_value())
        else {
            continue;
        };
        let (first_met, last_met) = (first as f64, last as f64);
        let met_rows: Series<1> = met_by_minute.iter().map(|(t, v)| (*t as f64, [*v])).collect();
        let met = flatten(&met_rows, lo);
        let motion = matrix(&series.motion, lo, hi, first_met, last_met);
        let temp = matrix(&series.temp, lo, hi, first_met, last_met);
        let hr = matrix(&series.hr, lo, hi, first_met, last_met);

        let day_steps = within(&step_rows, lo, hi);
        let nan_row = |minute: f64| {
            let mut r = [nan; 12];
            r[0] = (minute - lo) as f32;
            r
        };
        let mut step: Vec<f32> = nan_row(first_met).to_vec();
        for (t, f) in day_steps {
            step.push((*t - lo) as f32);
            step.extend_from_slice(f);
        }
        step.extend_from_slice(&nan_row(last_met));

        let status = if day_steps.is_empty() {
            Status::NoStepMotion
        } else if is_degenerate(&met, &motion, &temp, &hr) {
            Status::NoWearWindow
        } else {
            Status::Ready
        };
        let (y, m, d) = civil(day);
        let weekday = (day + 3).rem_euclid(7);
        let key = format!("{y:04}-{m:02}-{d:02}");
        out.push(Day {
            key,
            start_unix: start,
            status,
            context: [y as f32, m as f32, d as f32, weekday as f32],
            met,
            step,
            motion,
            temp,
            hr,
        });
    }
    Inputs { user, from_day: from_key, days: out }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ring ds 0 is this Unix time: 2027-01-15 08:00 UTC, which is 11:00 in UTC+3
    const T0: i64 = 1_800_000_000;
    const ZONE: f64 = 3.0;

    fn clock() -> RingClock {
        RingClock::from_events(&[(0, 0x42, json!({ "unix_time": T0 }).to_string(), T0)])
    }

    fn row(ds: i64, tag: u8, v: Value) -> Row {
        (ds, tag, v.to_string(), T0 + ds / 10)
    }

    /// Local midnight of the day of T0, in Unix seconds.
    fn midnight() -> i64 {
        let local = T0 + 3 * 3600;
        local - local.rem_euclid(86_400) - 3 * 3600
    }

    /// Ring ds of the given minute after local midnight.
    fn ds_at(minute: i64) -> i64 {
        (midnight() + minute * 60 - T0) * 10
    }

    fn day_rows(met_minutes: usize) -> Vec<Row> {
        let mut rows = vec![row(ds_at(600), 0x50, json!({ "met": vec![1.5; met_minutes] }))];
        for k in 0..met_minutes as i64 {
            rows.push(row(ds_at(600 + k), 0x47, json!({ "orientation": 1, "motion_seconds": 20, "avg_x": 3, "avg_y": -4, "avg_z": 5, "low_intensity": 2, "high_intensity": 1 })));
            rows.push(row(ds_at(600 + k), 0x80, json!({ "hr_bpm": [60, 70] })));
        }
        rows.push(row(ds_at(600), 0x46, json!({ "temps_c": [33.5, 34.0] })));
        rows
    }

    fn steps_at(minute: i64) -> Vec<(i64, [f32; 11])> {
        vec![((midnight() + minute * 60) * 1000, [1.0; 11])]
    }

    fn build_day(rows: &[Row], steps: &[(i64, [f32; 11])], request: &Request) -> Inputs {
        build(rows, steps, &clock(), &Zones::fixed(ZONE), &Profile::default(), request)
    }

    #[test]
    fn day_arrays_are_relative_to_local_midnight() {
        let inp = build_day(&day_rows(20), &steps_at(605), &Request::default());
        assert_eq!(inp.days.len(), 1);
        let d = &inp.days[0];
        assert_eq!(d.key, "2027-01-15");
        assert_eq!(d.start_unix as i64, midnight());
        assert_eq!(d.status, Status::Ready);
        // Monday is 0, so day-of-week 4 is the fifth day of the week
        assert_eq!(d.context, [2027.0, 1.0, 15.0, 4.0]);
        assert_eq!(&d.met[..4], &[600.0, 1.5, 601.0, 1.5]);
        assert_eq!(d.met.len(), 40);
        assert_eq!(d.motion[..5], [600.0, 1.0, 20.0, 3.0, -4.0]);
        assert_eq!(d.motion[5], 5.0);
        assert!(d.motion[6].is_nan());
        assert_eq!(d.motion[7..9], [2.0, 1.0]);
        assert_eq!(d.hr[..2], [600.0, 65.0]);
        assert_eq!(d.temp, vec![600.0, 33.5]);
        // boundary rows on the first and last MET minute around the one gait row
        assert_eq!(d.step.len(), 3 * 12);
        assert_eq!((d.step[0], d.step[12], d.step[24]), (600.0, 605.0, 619.0));
        assert!(d.step[1].is_nan() && d.step[13] == 1.0);
        assert_eq!(inp.user[..4], [30.0, 1.0, 1.70, 75.0]);
        assert!(inp.user[4..].iter().all(|x| x.is_nan()));
    }

    #[test]
    fn a_resent_met_minute_keeps_the_row_captured_last() {
        let mut rows = day_rows(20);
        let mut later = row(ds_at(605), 0x50, json!({ "met": [4.0] }));
        later.3 += 100;
        rows.push(later);
        let d = &build_day(&rows, &steps_at(605), &Request::default()).days[0];
        assert_eq!(d.met.len(), 40);
        assert_eq!(d.met[2 * 5 + 1], 4.0);
    }

    #[test]
    fn a_series_outside_the_met_span_gets_a_nan_row() {
        let mut rows = day_rows(20);
        rows.retain(|r| r.1 != 0x46);
        rows.push(row(ds_at(100), 0x46, json!({ "temps_c": [33.0] })));
        let d = &build_day(&rows, &steps_at(605), &Request::default()).days[0];
        // the early sample stays and a placeholder joins at the first MET minute
        assert_eq!(d.temp.len(), 4);
        assert_eq!((d.temp[0], d.temp[2]), (100.0, 600.0));
        assert!(d.temp[3].is_nan());
    }

    #[test]
    fn status_follows_step_motion_and_wear_window() {
        let none = build_day(&day_rows(20), &[], &Request::default());
        assert_eq!(none.days[0].status, Status::NoStepMotion);
        // 5 MET minutes with motion only for two of them: the window collapses while MET starts at 600
        let mut rows = day_rows(5);
        rows.retain(|r| !(r.1 == 0x47 && r.0 >= ds_at(602)));
        let short = build_day(&rows, &steps_at(603), &Request::default());
        assert_eq!(short.days[0].status, Status::NoWearWindow);
    }

    #[test]
    fn requests_select_days_and_the_capture_floor() {
        let mut rows = day_rows(20);
        let next = day_rows(20).into_iter().map(|(ds, t, j, cu)| (ds + 864_000, t, j, cu + 86_400)).collect::<Vec<_>>();
        rows.extend(next);
        let all = build_day(&rows, &[], &Request::default());
        assert_eq!(all.days.iter().map(|d| d.key.as_str()).collect::<Vec<_>>(), ["2027-01-16", "2027-01-15"]);
        let from = build_day(&rows, &[], &Request { from_unix: Some(midnight() as f64 + 90_000.0), only_day: None });
        assert_eq!(from.days.len(), 1);
        assert_eq!(from.from_day.as_deref(), Some("2027-01-16"));
        let only = build_day(&rows, &[], &Request { from_unix: None, only_day: Some("2027-01-15") });
        assert_eq!(only.days[0].key, "2027-01-15");
        let zones = Zones::fixed(ZONE);
        assert_eq!(captured_since(&Request::default(), &zones), None);
        let floor = captured_since(&Request { from_unix: None, only_day: Some("2027-01-15") }, &zones).unwrap();
        assert_eq!(floor, midnight() - 86_400);
    }

    #[test]
    fn a_day_with_a_clock_change_has_23_hours() {
        // UTC+3 until 02:00 local on `day`, UTC+4 after
        let day = parse_day("2027-03-28").unwrap();
        let before = day as f64 * 86_400.0 - 10_800.0;
        let sync = (0, 0x42, json!({ "unix_time": 1_000_000, "timezone_s": 10800 }).to_string(), 1_000_000);
        let zones = Zones::from_events(&[sync], 3.0).with_phone_steps(vec![(0.0, 3.0), (before + 7200.0, 4.0)]);
        assert_eq!(day_start(day, &zones), before);
        assert_eq!(day_start(day + 1, &zones) - before, 82_800.0);
    }

    #[test]
    fn dates_parse_to_day_numbers() {
        assert_eq!(parse_day("1970-01-01"), Some(0));
        assert_eq!(parse_day("2027-01-15"), Some((midnight() + 3 * 3600) / 86_400));
        assert_eq!(parse_day("2027-13-01"), None);
    }
}

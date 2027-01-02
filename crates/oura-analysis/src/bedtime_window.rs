//! Recommended bedtime window for the coming night: the recent sleep midpoint, moved earlier by half
//! the sleep need. This is open_oura's own rule, not a port.

use std::f64::consts::TAU;

const DAY_S: f64 = 86_400.0;
/// Time of day from which a bedtime center counts as the evening before midnight.
const EVENING_START_S: f64 = 18.0 * 3600.0;
/// Nights considered, counted back from the most recent night.
pub const WINDOW_NIGHTS: i64 = 14;
/// Fewest nights in the window needed to give a recommendation.
pub const MIN_NIGHTS: usize = 5;
/// The newest night must be at most this many days before the evening being planned.
pub const MAX_STALE_DAYS: i64 = 3;
/// The window extends this far on each side of its center.
pub const HALF_WIDTH_S: i64 = 30 * 60;

/// One night's main sleep period, in local wall-clock seconds since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Night {
    pub start_local_s: i64,
    pub end_local_s: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Fewer than `MIN_NIGHTS` nights in the last `WINDOW_NIGHTS` days.
    NotEnoughNights,
    /// The newest night is more than `MAX_STALE_DAYS` days old.
    NotEnoughRecentNights,
}

/// A window in seconds relative to local midnight at the end of `today`. Evening times are
/// negative (21:00 is -10800).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub start_offset_s: i64,
    pub end_offset_s: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Recommendation {
    pub status: Status,
    pub window: Option<Window>,
}

/// `nights` in any order. `today` is the local day number (days since the Unix epoch) of the
/// evening being planned. `need_s` is the sleep need in seconds.
pub fn recommend(nights: &[Night], today: i64, need_s: i32) -> Recommendation {
    let first_day = today - WINDOW_NIGHTS;
    let recent: Vec<&Night> = nights
        .iter()
        .filter(|n| n.end_local_s > n.start_local_s)
        .filter(|n| (n.end_local_s as f64 / DAY_S).floor() as i64 >= first_day)
        .collect();
    if recent.len() < MIN_NIGHTS {
        return Recommendation { status: Status::NotEnoughNights, window: None };
    }
    let newest_day = recent.iter().map(|n| (n.end_local_s as f64 / DAY_S).floor() as i64).max().unwrap();
    if today - newest_day > MAX_STALE_DAYS {
        return Recommendation { status: Status::NotEnoughRecentNights, window: None };
    }
    // Circular mean of the midpoint's time of day, so midpoints either side of midnight
    // average correctly.
    let (mut sin_sum, mut cos_sum) = (0.0, 0.0);
    for n in &recent {
        let mid = (n.start_local_s + n.end_local_s) as f64 / 2.0;
        let angle = (mid.rem_euclid(DAY_S) / DAY_S) * TAU;
        sin_sum += angle.sin();
        cos_sum += angle.cos();
    }
    let mean_mid = (sin_sum.atan2(cos_sum).rem_euclid(TAU) / TAU) * DAY_S;
    let center = (mean_mid - need_s as f64 / 2.0).rem_euclid(DAY_S);
    // Offset from the coming midnight: centers from 18:00 on are the evening before it
    // (negative), earlier ones fall after it.
    let offset = if center >= EVENING_START_S { center - DAY_S } else { center }.round() as i64;
    Recommendation {
        status: Status::Ok,
        window: Some(Window { start_offset_s: offset - HALF_WIDTH_S, end_offset_s: offset + HALF_WIDTH_S }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3600;

    /// Night `d` days before day `today`: sleeps `start_h` hours after the previous midnight
    /// of that night's day (negative is the evening before), for `len_h` hours.
    fn night(day: i64, start_h: f64, len_h: f64) -> Night {
        let start = day * 86_400 + (start_h * H as f64) as i64;
        Night { start_local_s: start, end_local_s: start + (len_h * H as f64) as i64 }
    }

    fn week(today: i64, start_h: f64, len_h: f64, count: i64) -> Vec<Night> {
        (1..=count).map(|i| night(today - i, start_h, len_h)).collect()
    }

    #[test]
    fn midpoint_minus_half_need() {
        // Sleep 23:00 to 07:00 (midpoint 03:00); need 8 h gives center 23:00, i.e. -1 h.
        let today = 20_000;
        let r = recommend(&week(today, -1.0, 8.0, 7), today, 8 * 3600);
        assert_eq!(r.status, Status::Ok);
        let w = r.window.unwrap();
        assert_eq!(w.start_offset_s, -H - HALF_WIDTH_S);
        assert_eq!(w.end_offset_s, -H + HALF_WIDTH_S);
    }

    #[test]
    fn longer_need_moves_window_earlier() {
        let today = 20_000;
        let n = week(today, -1.0, 8.0, 7);
        let a = recommend(&n, today, 8 * 3600).window.unwrap();
        let b = recommend(&n, today, 9 * 3600).window.unwrap();
        assert_eq!(a.start_offset_s - b.start_offset_s, 1800);
    }

    #[test]
    fn midpoints_across_midnight_average() {
        // 8 h nights starting 19:30 and 20:30 have midpoints 23:30 and 00:30. Their circular
        // mean is 00:00 (a plain mean would give 12:00), so with a need of 8 h the center
        // is 20:00, or -4 h.
        let today = 20_000;
        let mut n: Vec<Night> = (1..=3).map(|i| night(today - i, -4.5, 8.0)).collect();
        n.extend((4..=6).map(|i| night(today - i, -3.5, 8.0)));
        let w = recommend(&n, today, 8 * 3600).window.unwrap();
        assert_eq!(w.start_offset_s, -4 * H - HALF_WIDTH_S);
    }

    #[test]
    fn too_few_nights() {
        let today = 20_000;
        let r = recommend(&week(today, -1.0, 8.0, 4), today, 8 * 3600);
        assert_eq!(r, Recommendation { status: Status::NotEnoughNights, window: None });
    }

    #[test]
    fn old_nights_are_ignored() {
        let today = 20_000;
        let n: Vec<Night> = (20..30).map(|i| night(today - i, -1.0, 8.0)).collect();
        assert_eq!(recommend(&n, today, 8 * 3600).status, Status::NotEnoughNights);
    }

    #[test]
    fn stale_history() {
        let today = 20_000;
        let n: Vec<Night> = (5..12).map(|i| night(today - i, -1.0, 8.0)).collect();
        assert_eq!(recommend(&n, today, 8 * 3600).status, Status::NotEnoughRecentNights);
    }
}

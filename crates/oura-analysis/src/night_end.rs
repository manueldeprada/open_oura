//! Whether a night is over, from the ring's bedtime windows and the steps after them.
//!
//! While the wearer is in bed the ring writes a new bedtime window every 15 minutes to a few hours,
//! with the same start and a later end, and often a second window that starts 30 s later. Nothing in
//! the ring's data marks the last one, and the time since the last window does not tell the end
//! either, because the ring can go hours between two windows of one night.
//!
//! A night is over when the wearer is up or the ring has stayed quiet long enough:
//!
//! - **Up.** At least [`UP_STEPS`] steps within [`UP_SPAN_S`], after the end of one of its windows
//!   and before the end of the next one, once the night has lasted [`MIN_UP_NIGHT_S`] to that end.
//!   Steps before the next window are those of a wearer who did not lie down again.
//! - **Quiet.** The ring's newest record is at least [`QUIET_S`] after the night's last end.
//!
//! Both tests look only at data that later syncs keep, so a night that is over stays over. The
//! thresholds and how they were checked: `docs/night-end.md`.

use oura_protocol::ring_clock::RingClock;

/// Steps that show the wearer is up.
pub const UP_STEPS: f64 = 150.0;
/// Span in which the steps count.
pub const UP_SPAN_S: f64 = 3600.0;
/// Shortest night the steps can end: a shorter window followed by a walk is a night interrupted.
pub const MIN_UP_NIGHT_S: f64 = 3.0 * 3600.0;
/// Time without a later window after which the night is over regardless of steps.
pub const QUIET_S: f64 = 4.0 * 3600.0;

/// Overlapping windows `(start, end)` in Unix seconds, merged into nights, ordered by start. Each
/// night keeps the ends of its windows, ascending.
pub fn nights(windows: &[(f64, f64)]) -> Vec<Night> {
    let mut sorted: Vec<(f64, f64)> = windows.iter().copied().filter(|w| w.1 > w.0).collect();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut out: Vec<Night> = Vec::new();
    for (start, end) in sorted {
        match out.last_mut() {
            Some(n) if start <= n.end() => n.ends.push(end),
            _ => out.push(Night { start, ends: vec![end] }),
        }
    }
    for n in &mut out {
        n.ends.sort_by(f64::total_cmp);
        n.ends.dedup();
    }
    out
}

/// One night: its earliest start and the ends of its windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Night {
    pub start: f64,
    pub ends: Vec<f64>,
}

impl Night {
    pub fn end(&self) -> f64 {
        self.ends.last().copied().unwrap_or(self.start)
    }

    /// Whether the night is over. `steps` holds `(unix, steps)` records sorted by time (a record's
    /// time is that of its first minute); `newest` is the time of the ring's newest record.
    pub fn is_over(&self, steps: &[(f64, f64)], newest: f64) -> bool {
        if newest >= self.end() + QUIET_S {
            return true;
        }
        self.ends.iter().enumerate().any(|(i, &end)| {
            if end - self.start < MIN_UP_NIGHT_S {
                return false;
            }
            let until = self.ends.get(i + 1).copied().unwrap_or(f64::INFINITY);
            let after = &steps[steps.partition_point(|s| s.0 <= end)..steps.partition_point(|s| s.0 <= until)];
            let (mut first, mut sum) = (0, 0.0);
            after.iter().any(|&(t, n)| {
                sum += n;
                while after[first].0 < t - UP_SPAN_S {
                    sum -= after[first].1;
                    first += 1;
                }
                sum >= UP_STEPS
            })
        })
    }
}

/// The steps of MET records (tag `0x50`, rows `(ring ds, tag, decoded json, captured unix)`) as
/// `(unix, steps)`, sorted by time. Rows of other tags or without a date are left out.
pub fn steps(rows: &[(i64, u8, String, i64)], clock: &RingClock) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = rows
        .iter()
        .filter(|r| r.1 == 0x50)
        .filter_map(|(ds, _, json, cu)| {
            let t = clock.dated_unix_s(*ds, *cu)?;
            let v: serde_json::Value = serde_json::from_str(json).ok()?;
            Some((t, v["step_count"].as_f64()?))
        })
        .collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

/// Whether the sleep from `start` to `end` is over: the night of `nights` it overlaps, or the sleep
/// alone when it overlaps none.
pub fn sleep_is_over(nights: &[Night], start: f64, end: f64, steps: &[(f64, f64)], newest: f64) -> bool {
    match nights.iter().find(|n| n.start < end && start < n.end()) {
        Some(n) => n.is_over(steps, newest),
        None => Night { start, ends: vec![end] }.is_over(steps, newest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: f64 = 3600.0;

    #[test]
    fn overlapping_windows_are_one_night() {
        // a window rewritten twice, its 30 s twin, and a nap the next afternoon
        let n = nights(&[(0.0, 2.0 * H), (0.0, 6.0 * H), (30.0, 4.0 * H), (0.0, 7.0 * H), (30.0, 7.0 * H), (20.0 * H, 21.5 * H)]);
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].start, 0.0);
        assert_eq!(n[0].ends, vec![2.0 * H, 4.0 * H, 6.0 * H, 7.0 * H]);
        assert_eq!(n[1].end(), 21.5 * H);
    }

    #[test]
    fn steps_after_an_end_close_the_night() {
        let n = &nights(&[(0.0, 5.0 * H), (0.0, 7.0 * H)])[0];
        // still asleep: a few steps after the end
        assert!(!n.is_over(&[(7.0 * H + 600.0, 40.0)], 8.0 * H));
        // up: 160 steps within an hour, starting 50 minutes after the last end
        assert!(n.is_over(&[(7.0 * H + 3000.0, 100.0), (7.0 * H + 4800.0, 60.0)], 8.5 * H));
        // the same steps spread over more than an hour
        assert!(!n.is_over(&[(7.0 * H + 600.0, 100.0), (7.0 * H + 4800.0, 60.0)], 8.5 * H));
        // a walk between two windows: the wearer got up, and the night then is 5 h long
        assert!(n.is_over(&[(5.0 * H + 300.0, 400.0)], 7.5 * H));
        // steps after the next window count for that window, not for the earlier one
        let short = &nights(&[(0.0, 5.0 * H), (0.0, 5.2 * H), (0.0, 7.0 * H)])[0];
        assert!(!short.is_over(&[(5.0 * H + 300.0, 100.0), (5.3 * H, 100.0)], 6.0 * H));
    }

    #[test]
    fn a_walk_early_in_the_night_does_not_end_it() {
        let n = &nights(&[(0.0, 2.0 * H)])[0];
        assert!(!n.is_over(&[(2.0 * H + 300.0, 800.0)], 3.0 * H));
    }

    #[test]
    fn four_quiet_hours_end_the_night() {
        let n = &nights(&[(0.0, 7.0 * H)])[0];
        assert!(!n.is_over(&[], 10.9 * H));
        assert!(n.is_over(&[], 11.0 * H));
    }
}

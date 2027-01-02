//! Sleep debt. Ported from `sleep_debt_calculate` (7.27.0): a linear-decay
//! weighted sum of nightly shortfall (need - actual), clamped, then rounded to a step.
//! Index 0 = most recent night. The weight of night `d` is `1 - d * 0.75 / (n - 1)`, where
//! `n` is the window length including invalid slots: pass 14 slots and mark missing
//! nights `i32::MAX`.

use std::collections::BTreeMap;

/// Tunable config (defaults from `sleep_debt_get_default_config`).
#[derive(Clone, Copy, Debug)]
pub struct SleepDebtConfig {
    /// Fewer valid nights than this: cumulative debt is `i32::MAX`.
    pub min_valid_days: u32,
    pub max_debt_s: i32,
    pub rounding_step_s: i32,
    /// `valid` requires a rounded cumulative debt of at least this many seconds.
    pub min_debt_for_valid_s: i32,
    /// `valid` requires at least this many valid nights.
    pub min_valid_days_for_valid: u32,
    /// `valid` requires this percentage of valid nights with shortfall above `day_threshold_s`.
    pub min_short_night_pct: f32,
    pub day_threshold_s: i32,
}

impl Default for SleepDebtConfig {
    fn default() -> Self {
        Self {
            min_valid_days: 5,
            max_debt_s: 36_000,    // 10 h
            rounding_step_s: 600, // 10 min
            min_debt_for_valid_s: 14_400,
            min_valid_days_for_valid: 7,
            min_short_night_pct: 70.0,
            day_threshold_s: 2700,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct SleepDebt {
    pub debt_s: i32,
    pub recent_shortfall_s: i32,
    pub valid: bool,
}

const SENTINEL: i32 = i32::MAX;

/// Sleep debt from per-day actual and needed sleep (seconds), index 0 = most
/// recent. Days with actual/need of 0 or `i32::MAX` are treated as invalid.
/// `recent_shortfall_s` is need - actual of day 0.
pub fn sleep_debt(actual_s: &[i32], need_s: &[i32], cfg: &SleepDebtConfig) -> SleepDebt {
    let n = actual_s.len().min(need_s.len());
    let invalid = SleepDebt {
        debt_s: SENTINEL,
        recent_shortfall_s: SENTINEL,
        valid: false,
    };
    if n == 0 {
        return invalid;
    }
    let shortfall = |d: usize| -> Option<f64> {
        let (a, need) = (actual_s[d], need_s[d]);
        if a == 0 || a == SENTINEL || need == 0 || need == SENTINEL {
            None
        } else {
            Some(need as f64 - a as f64)
        }
    };
    let decay = if n == 1 { 0.0 } else { 0.75 / (n as f64 - 1.0) };
    let mut debt = 0.0;
    let mut valid = 0u32;
    let mut short_nights = 0u32;
    for d in 0..n {
        if let Some(sf) = shortfall(d) {
            valid += 1;
            debt += (1.0 - decay * d as f64) * sf;
            if sf > cfg.day_threshold_s as f64 {
                short_nights += 1;
            }
        }
    }
    let recent = shortfall(0).map_or(SENTINEL, |v| v.round() as i32);
    if valid < cfg.min_valid_days {
        return SleepDebt {
            debt_s: SENTINEL,
            recent_shortfall_s: recent,
            valid: false,
        };
    }
    let mut d = debt.max(0.0).min(cfg.max_debt_s as f64).round() as i32;
    let step = cfg.rounding_step_s;
    if step != 0 {
        d = (d + step / 2) / step * step;
    }
    let pct = short_nights as f32 / valid as f32 * 100.0;
    let ok = valid > 0
        && d != SENTINEL
        && d >= cfg.min_debt_for_valid_s
        && valid >= cfg.min_valid_days_for_valid
        && pct >= cfg.min_short_night_pct;
    SleepDebt {
        debt_s: d,
        recent_shortfall_s: recent,
        valid: ok,
    }
}

/// Calendar days of the debt window.
pub const WINDOW_DAYS: i64 = 14;

/// Sleep need in seconds from the long-term sleep-time baseline mean (minutes times 8, item 1 of
/// `daily::DailyScorer::means`), rounded down. The baseline's lower limit depends on the age
/// (`baseline::mean_min_table`), so short nights cannot lower the need below it.
pub fn need_from_baseline(sleep_time_mean: u16) -> i32 {
    sleep_time_mean as i32 * 60 / 8
}

/// The sleep need on `day`: the baseline stored for the newest day at or before it, or `initial`
/// (the baseline mean before the first scored day).
pub fn need_on(baselines: &BTreeMap<i64, u16>, initial: u16, day: i64) -> i32 {
    need_from_baseline(baselines.range(..=day).next_back().map_or(initial, |(_, &m)| m))
}

/// The debt at the end of one calendar day.
#[derive(Clone, Copy, Debug)]
pub struct DebtDay {
    pub day: i64,
    /// Sleep that ended on the day, seconds. `None` without a recorded sleep.
    pub slept_s: Option<i32>,
    pub need_s: i32,
    /// Days of the window with a recorded sleep.
    pub valid_days: u32,
    pub debt: SleepDebt,
}

/// The debt of each of the last [`WINDOW_DAYS`] days up to the newest in `slept_s` (seconds asleep by
/// day number), oldest first. Each day is scored over its own window, with the need of every night
/// in it taken from `need`. A night longer than the need lowers the debt of the nights around it.
pub fn daily_debt(slept_s: &BTreeMap<i64, i32>, need: &dyn Fn(i64) -> i32) -> Vec<DebtDay> {
    let Some(&newest) = slept_s.keys().next_back() else { return Vec::new() };
    (newest - (WINDOW_DAYS - 1)..=newest)
        .map(|day| {
            let window = || (day - (WINDOW_DAYS - 1)..=day).rev();
            let actual: Vec<i32> = window().map(|d| slept_s.get(&d).copied().unwrap_or(0)).collect();
            let needs: Vec<i32> = window().map(need).collect();
            DebtDay {
                day,
                slept_s: slept_s.get(&day).copied(),
                need_s: needs[0],
                valid_days: actual.iter().filter(|&&s| s > 0).count() as u32,
                debt: sleep_debt(&actual, &needs, &SleepDebtConfig::default()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    const S: i32 = i32::MAX;

    fn window(v: &[i32]) -> Vec<i32> {
        let mut w = v.to_vec();
        w.resize(14, S);
        w
    }

    /// Synthetic nights against a 27000 s need. The weighted sums are 11226.9, 19465.4 and
    /// 24438.5 s, rounded to the nearest 600 s.
    #[test]
    fn weights_recent_nights_and_rounds() {
        let cfg = SleepDebtConfig::default();
        let r = sleep_debt(&window(&[30000, 21600, 23400, 19800, 27000]), &[27000; 14], &cfg);
        assert_eq!((r.debt_s, r.recent_shortfall_s, r.valid), (11400, -3000, false));
        let r = sleep_debt(&window(&[18000, 30000, 21600, 23400, 19800, 27000]), &[27000; 14], &cfg);
        assert_eq!((r.debt_s, r.recent_shortfall_s, r.valid), (19200, 9000, false));
        // 8 valid nights, 6 of them (75%) short by more than 2700 s
        let mut need = [27000; 14];
        need[0] = 28800;
        let act = window(&[21600, 21600, 21600, 27000, 27000, 21600, 21600, 21600]);
        let r = sleep_debt(&act, &need, &cfg);
        assert!(r.valid);
    }

    #[test]
    fn fewer_than_five_nights_is_unset() {
        let act = window(&[21600, 19800, 27000]);
        let r = sleep_debt(&act, &[27000; 14], &SleepDebtConfig::default());
        assert_eq!(r.debt_s, S);
        assert!(!r.valid);
    }

    #[test]
    fn need_follows_the_stored_baseline() {
        assert_eq!(need_from_baseline(3491), 26182); // 436.375 min, half seconds rounded down
        let stored = BTreeMap::from([(10, 3520), (12, 3600)]);
        assert_eq!(need_on(&stored, 3491, 9), 26182);
        assert_eq!(need_on(&stored, 3491, 11), 26400);
        assert_eq!(need_on(&stored, 3491, 20), 27000);
    }

    #[test]
    fn daily_debt_scores_each_day_over_its_own_window() {
        let slept: BTreeMap<i64, i32> = (100..110).map(|d| (d, 25_200)).chain([(111, 36_000)]).collect();
        let days = daily_debt(&slept, &|_| 27_000);
        assert_eq!((days.len(), days[0].day, days[13].day), (14, 98, 111));
        // 4 nights are too few, the fifth gives 1800 * (1 + 49/52 + 46/52 + 43/52 + 40/52) = 7961.5
        assert_eq!(days[5].debt.debt_s, i32::MAX);
        assert_eq!((days[6].valid_days, days[6].debt.debt_s), (5, 7800));
        // a day without a sleep keeps a debt; a long night then lowers it
        assert_eq!(days[12].slept_s, None);
        assert!(days[13].debt.debt_s < days[12].debt.debt_s);
        assert!(daily_debt(&BTreeMap::new(), &|_| 27_000).is_empty());
    }
}

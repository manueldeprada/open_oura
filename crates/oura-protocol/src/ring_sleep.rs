//! The ring's own sleep summary for each bedtime window.
//!
//! After every `bedtime_period` (`0x76`) the ring writes `sleep_summary_2` (`0x4c`),
//! `sleep_summary_3` (`0x4f`) and `sleep_summary_4` (`0x58`) within about 110 ds (see
//! `events::decode_sleep_summary_2` for the layouts). [`join_sleep_summaries`] collects them
//! per window. The ring stages sleep itself, so its durations differ from other stagers':
//! against logged sleep inputs on 5 nights the ring's lowest heart rate is 0 to 2 bpm higher, latency 30 to
//! 120 s shorter, midpoint 5 to 18 minutes earlier and restless periods 7 to 35 fewer.
use crate::events::RawEvent;

/// How long after a `bedtime_period` its summaries are looked for (observed 1 to 109 ds).
pub const JOIN_WINDOW_DS: i64 = 600;

/// The seven score contributors of `0x58`, 0 to 100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contributors {
    pub total_sleep: u8,
    pub deep_sleep: u8,
    pub rem_sleep: u8,
    pub efficiency: u8,
    pub latency: u8,
    pub disturbances: u8,
    pub circadian_alignment: u8,
}

/// One bedtime window with the ring's summaries.
#[derive(Clone, Debug, PartialEq)]
pub struct RingSleepSummary {
    pub bedtime_start_ds: i64,
    pub bedtime_end_ds: i64,
    pub wake_s: u32,
    pub rem_s: u32,
    pub light_s: u32,
    pub deep_s: u32,
    pub lowest_hr: u8,
    /// Time of the lowest heart rate, seconds after the window start.
    pub lowest_hr_at_s: u32,
    pub sleep_quality_score: u8,
    pub wake_up_count: u8,
    pub latency_s: u32,
    /// From `0x4f`, when present.
    pub average_breath_rate: Option<u8>,
    pub std_dev_breath_rate: Option<u8>,
    pub average_heart_rate: Option<u8>,
    pub midpoint_of_sleep_min: Option<u16>,
    pub restless_period_count: Option<u16>,
    /// From `0x58`, when present.
    pub contributors: Option<Contributors>,
}

impl RingSleepSummary {
    /// Rem, light and deep sleep together.
    pub fn total_sleep_s(&self) -> u32 {
        self.rem_s + self.light_s + self.deep_s
    }

    /// Length of the bedtime window.
    pub fn window_s(&self) -> f64 {
        (self.bedtime_end_ds - self.bedtime_start_ds) as f64 / 10.0
    }

    /// Sleep over window length, 0 to 1.
    pub fn efficiency(&self) -> f64 {
        let w = self.window_s();
        if w > 0.0 {
            self.total_sleep_s() as f64 / w
        } else {
            0.0
        }
    }
}

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

/// Join each `bedtime_period` with the ring summaries written after it. A window needs its `0x4c`
/// record; `0x4f` and `0x58` are optional. The first record of each tag within
/// [`JOIN_WINDOW_DS`] after the window's event is used.
pub fn join_sleep_summaries(events: &[RawEvent]) -> Vec<RingSleepSummary> {
    let mut out = Vec::new();
    for (i, w) in events.iter().enumerate() {
        if w.tag != 0x76 || w.body.len() < 8 {
            continue;
        }
        let start = u32::from_le_bytes(w.body[0..4].try_into().unwrap()) as i64;
        let end = u32::from_le_bytes(w.body[4..8].try_into().unwrap()) as i64;
        let after = |tag: u8, len: usize| {
            events[i + 1..]
                .iter()
                .take_while(|e| e.ring_ds - w.ring_ds <= JOIN_WINDOW_DS)
                .find(|e| e.tag == tag && e.body.len() == len && e.ring_ds >= w.ring_ds)
                .map(|e| e.body)
        };
        let Some(sum2) = after(0x4c, 14) else {
            continue;
        };
        let sum3 = after(0x4f, 11);
        let sum4 = after(0x58, 7);
        out.push(RingSleepSummary {
            bedtime_start_ds: start,
            bedtime_end_ds: end,
            wake_s: le16(sum2, 0) as u32 * 30,
            rem_s: le16(sum2, 2) as u32 * 30,
            light_s: le16(sum2, 4) as u32 * 30,
            deep_s: le16(sum2, 6) as u32 * 30,
            lowest_hr_at_s: le16(sum2, 8) as u32 * 30,
            lowest_hr: sum2[10],
            sleep_quality_score: sum2[11],
            wake_up_count: sum2[12],
            latency_s: sum2[13] as u32 * 30,
            average_breath_rate: sum3.map(|b| b[0] >> 3),
            std_dev_breath_rate: sum3.map(|b| b[1] >> 3),
            average_heart_rate: sum3.map(|b| (le16(b, 2) >> 3) as u8),
            midpoint_of_sleep_min: sum3.map(|b| le16(b, 4)),
            restless_period_count: sum3.map(|b| le16(b, 8)),
            contributors: sum4.map(|b| Contributors {
                total_sleep: b[0],
                deep_sleep: b[1],
                rem_sleep: b[2],
                efficiency: b[3],
                latency: b[4],
                disturbances: b[5],
                circadian_alignment: b[6],
            }),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bedtime(start: u32, end: u32) -> Vec<u8> {
        let mut b = start.to_le_bytes().to_vec();
        b.extend(end.to_le_bytes());
        b
    }

    #[test]
    fn joins_summaries_to_their_window() {
        let first_win = bedtime(1_000, 1_000 + 8 * 3600 * 10);
        // 12 min wake, 100 rem, 400 light, 300 deep periods, lowest HR 50 at period 200
        let sum2 = hex::decode("1800640090012c01c8003246130a").unwrap();
        let sum3 = hex::decode("8010d001c2010000640000").unwrap();
        let sum4 = vec![80u8, 100, 49, 97, 72, 67, 48];
        let second_win = bedtime(900_000, 900_000 + 6 * 3600 * 10);
        let sum2b = hex::decode("1000500060012001640032400508").unwrap();
        let late = hex::decode("1000500060012001640032400508").unwrap();
        let ev = [
            RawEvent {
                ring_ds: 2_000,
                tag: 0x76,
                body: &first_win,
            },
            RawEvent {
                ring_ds: 2_001,
                tag: 0x4c,
                body: &sum2,
            },
            RawEvent {
                ring_ds: 2_050,
                tag: 0x4f,
                body: &sum3,
            },
            RawEvent {
                ring_ds: 2_060,
                tag: 0x58,
                body: &sum4,
            },
            RawEvent {
                ring_ds: 900_100,
                tag: 0x76,
                body: &second_win,
            },
            RawEvent {
                ring_ds: 900_101,
                tag: 0x4c,
                body: &sum2b,
            },
            // a summary far from any window is not joined
            RawEvent {
                ring_ds: 950_000,
                tag: 0x4c,
                body: &late,
            },
        ];
        let j = join_sleep_summaries(&ev);
        assert_eq!(j.len(), 2);
        let a = &j[0];
        assert_eq!(
            (a.wake_s, a.rem_s, a.light_s, a.deep_s),
            (720, 3000, 12_000, 9_000)
        );
        assert_eq!(
            (a.lowest_hr, a.lowest_hr_at_s, a.sleep_quality_score),
            (50, 6_000, 0x46)
        );
        assert_eq!(a.latency_s, 300);
        assert_eq!(
            (
                a.average_breath_rate,
                a.average_heart_rate,
                a.midpoint_of_sleep_min
            ),
            (Some(16), Some(58), Some(450))
        );
        assert_eq!(a.contributors.unwrap().efficiency, 97);
        assert_eq!(a.total_sleep_s(), 24_000);
        assert!((a.efficiency() - 24_000.0 / 28_800.0).abs() < 1e-9);
        assert!(j[1].contributors.is_none() && j[1].average_heart_rate.is_none());
    }
}

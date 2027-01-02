//! Lost-event detection from the sequence counters some events carry.
//!
//! * `motion_period` (`0x6b`): the low nibble of byte 0 is a sequence number that advances by 1
//!   mod 16 per event (330 of 330 consecutive pairs in the reference capture).
//! * `spo2_ibi_and_amplitude_event` (`0x6e`): `beat_index` (low nibble of byte 0) advances by 6
//!   mod 16 per event within a channel, one event per 6.5 s while measuring (39,096 of 39,122
//!   consecutive pairs in the reference capture).
//!
//! A counter is only comparable between two events of the same ring clock, so a `ring_start`
//! (`0x41`) between them resets the comparison. For `0x6e` the other 26 pairs fall into two groups
//! by their ring-time difference. Eight are 11 to 25 s apart with a counter step that matches the
//! time (1 to 4 lost events, 6.5 s each): these are [`GapKind::LostEvents`]. The 18 others are
//! 6 min to 20 h apart, where the counter does not continue across the pause in measurement
//! (the step is arbitrary): [`GapKind::Pause`], with no event count. Sixteen consecutive lost
//! `0x6b` events are indistinguishable from none.
use crate::events::RawEvent;

/// Why a counter did not continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapKind {
    /// Events were lost between two events that follow each other in time.
    LostEvents,
    /// The next event is more than [`LOST_MAX_S`] later: measurement paused and the counter does
    /// not continue, so the step says nothing about lost events.
    Pause,
}

/// Longest ring-time difference (seconds) at which a counter step is read as lost events. At
/// 6.5 s per `0x6e` event it keeps the smallest solution of the step unambiguous (at most 8).
pub const LOST_MAX_S: f64 = 60.0;

/// A place where a counter does not continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    /// Ring time of the first event after the gap.
    pub ring_ds: i64,
    pub tag: u8,
    /// `0x6e` channel.
    pub channel: Option<u8>,
    pub kind: GapKind,
    /// Events lost, for [`GapKind::LostEvents`] when the counter step determines it.
    pub missing_events: Option<u32>,
}

/// Gaps in the `0x6b` and `0x6e` sequences of `events`, in the order found.
pub fn find_gaps(events: &[RawEvent]) -> Vec<Gap> {
    let mut gaps = Vec::new();
    let mut prev_period: Option<u8> = None;
    let mut prev_beat: [Option<(i64, u8)>; 2] = [None, None];
    for e in events {
        match e.tag {
            0x41 => {
                prev_period = None;
                prev_beat = [None, None];
            }
            0x6b if e.body.len() >= 2 => {
                let seq = e.body[0] & 0x0f;
                if let Some(p) = prev_period {
                    let missing = seq.wrapping_sub(p).wrapping_sub(1) & 0x0f;
                    if missing > 0 {
                        gaps.push(Gap {
                            ring_ds: e.ring_ds,
                            tag: 0x6b,
                            channel: None,
                            kind: GapKind::LostEvents,
                            missing_events: Some(missing as u32),
                        });
                    }
                }
                prev_period = Some(seq);
            }
            0x6e if e.body.len() == 13 => {
                let (ch, idx) = ((e.body[0] >> 7) as usize, e.body[0] & 0x0f);
                if let Some((t, p)) = prev_beat[ch] {
                    let delta = idx.wrapping_sub(p) & 0x0f;
                    if delta != 6 {
                        let lost = (e.ring_ds - t) as f64 / 10.0 <= LOST_MAX_S;
                        gaps.push(Gap {
                            ring_ds: e.ring_ds,
                            tag: 0x6e,
                            channel: Some(ch as u8),
                            kind: if lost {
                                GapKind::LostEvents
                            } else {
                                GapKind::Pause
                            },
                            missing_events: if lost {
                                (0u32..8).find(|k| (6 * (k + 1)) % 16 == delta as u32)
                            } else {
                                None
                            },
                        });
                    }
                }
                prev_beat[ch] = Some((e.ring_ds, idx));
            }
            _ => {}
        }
    }
    gaps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn period(seq: u8) -> Vec<u8> {
        vec![seq & 0x0f, 0xff]
    }
    fn beats(ch: u8, idx: u8) -> Vec<u8> {
        let mut b = vec![ch << 7 | (idx & 0x0f)];
        b.extend([0; 12]);
        b
    }

    #[test]
    fn motion_period_sequence() {
        let seqs = [14u8, 15, 0, 1, 4, 5];
        let bodies: Vec<Vec<u8>> = seqs.iter().map(|&s| period(s)).collect();
        let events: Vec<RawEvent> = bodies
            .iter()
            .enumerate()
            .map(|(i, b)| RawEvent {
                ring_ds: i as i64,
                tag: 0x6b,
                body: b,
            })
            .collect();
        let g = find_gaps(&events);
        // wrap 15 -> 0 is fine, 1 -> 4 lost two events
        assert_eq!(
            g,
            vec![Gap {
                ring_ds: 4,
                tag: 0x6b,
                channel: None,
                kind: GapKind::LostEvents,
                missing_events: Some(2)
            }]
        );
    }

    #[test]
    fn spo2_beat_counters_per_channel_reboot_and_pause() {
        // times in ds, one event per 65 ds per channel
        let plan: [(i64, u8, u8, u8); 10] = [
            (0, 0, 0, 0x6e),
            (10, 1, 3, 0x6e),
            (65, 0, 6, 0x6e),
            (75, 1, 9, 0x6e),
            (205, 1, 5, 0x6e), // 9 -> 5 is +12 after 13 s: one lost event
            (300, 0, 0, 0x41),
            (400, 0, 3, 0x6e),
            (465, 0, 9, 0x6e),
            (100_465, 0, 4, 0x6e), // 2.8 h later with a step of 11: a pause
            (100_530, 0, 10, 0x6e),
        ];
        let bodies: Vec<Vec<u8>> = plan
            .iter()
            .map(|&(_, c, i, t)| if t == 0x41 { vec![0; 14] } else { beats(c, i) })
            .collect();
        let events: Vec<RawEvent> = plan
            .iter()
            .zip(&bodies)
            .map(|(p, b)| RawEvent {
                ring_ds: p.0,
                tag: p.3,
                body: b,
            })
            .collect();
        let g = find_gaps(&events);
        assert_eq!(g.len(), 2);
        assert_eq!(
            g[0],
            Gap {
                ring_ds: 205,
                tag: 0x6e,
                channel: Some(1),
                kind: GapKind::LostEvents,
                missing_events: Some(1)
            }
        );
        assert_eq!(
            g[1],
            Gap {
                ring_ds: 100_465,
                tag: 0x6e,
                channel: Some(0),
                kind: GapKind::Pause,
                missing_events: None
            }
        );
        // an odd step close in time cannot come from whole events
        let a = beats(0, 0);
        let b = beats(0, 5);
        let events = [
            RawEvent {
                ring_ds: 0,
                tag: 0x6e,
                body: &a,
            },
            RawEvent {
                ring_ds: 100,
                tag: 0x6e,
                body: &b,
            },
        ];
        let g = find_gaps(&events);
        assert_eq!(
            (g[0].kind, g[0].missing_events),
            (GapKind::LostEvents, None)
        );
    }
}

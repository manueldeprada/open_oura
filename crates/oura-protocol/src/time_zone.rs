//! The ring's time zone, from `time_sync` (`0x42`).
//!
//! A ring-written `time_sync` body is a `u64` UTC time followed by an `i8` zone in half-hours,
//! valid from -23 to 27 (see `events::decode_time_sync`). The zone is the phone's, so
//! it changes with travel and daylight saving. Phone anchors stored by `oura-store` (a `u32` and
//! `"phone"`) carry no zone and are ignored. Times are ring deciseconds.
use crate::events::RawEvent;

/// A zone seen in a `time_sync`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoneChange {
    pub ring_ds: i64,
    pub utc_s: u64,
    /// Offset from UTC in seconds, a multiple of 1800.
    pub timezone_s: i32,
}

/// The zone changes of `events` in ring-time order, keeping only the first record of each run of
/// equal zones.
pub fn zone_changes(events: &[RawEvent]) -> Vec<ZoneChange> {
    let mut all: Vec<ZoneChange> = events
        .iter()
        .filter(|e| e.tag == 0x42 && e.body.len() >= 9 && e.body.get(4..) != Some(b"phone"))
        .filter_map(|e| {
            let tz = e.body[8] as i8;
            (-23..=27).contains(&tz).then(|| ZoneChange {
                ring_ds: e.ring_ds,
                utc_s: u64::from_le_bytes(e.body[0..8].try_into().unwrap()),
                timezone_s: tz as i32 * 1800,
            })
        })
        .collect();
    all.sort_by_key(|z| z.ring_ds);
    all.dedup_by(|b, a| a.timezone_s == b.timezone_s);
    all
}

/// The zone in force at ring time `ring_ds`: the latest change at or before it, or the first
/// known zone for earlier times.
pub fn timezone_at(changes: &[ZoneChange], ring_ds: i64) -> Option<i32> {
    changes
        .iter()
        .rev()
        .find(|z| z.ring_ds <= ring_ds)
        .or_else(|| changes.first())
        .map(|z| z.timezone_s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(utc: u64, tz_half_hours: i8) -> Vec<u8> {
        let mut b = utc.to_le_bytes().to_vec();
        b.push(tz_half_hours as u8);
        b
    }

    #[test]
    fn zones_and_lookup() {
        let bodies = [
            body(1_000, -10),
            body(2_000, -10),
            body(3_000, 4),
            body(4_000, 50),
        ];
        let mut phone = 5_000u32.to_le_bytes().to_vec();
        phone.extend(b"phone");
        let ds = [100i64, 200, 300, 400];
        let mut events: Vec<RawEvent> = bodies
            .iter()
            .zip(ds)
            .map(|(b, d)| RawEvent {
                ring_ds: d,
                tag: 0x42,
                body: b,
            })
            .collect();
        events.push(RawEvent {
            ring_ds: 500,
            tag: 0x42,
            body: &phone,
        });
        let z = zone_changes(&events);
        // equal zones collapse, 50 is out of range, the phone anchor has no zone
        assert_eq!(
            z.iter()
                .map(|c| (c.ring_ds, c.timezone_s))
                .collect::<Vec<_>>(),
            vec![(100, -18_000), (300, 7_200)]
        );
        assert_eq!(timezone_at(&z, 250), Some(-18_000));
        assert_eq!(timezone_at(&z, 10_000), Some(7_200));
        assert_eq!(timezone_at(&z, 0), Some(-18_000));
        assert_eq!(timezone_at(&[], 0), None);
    }
}

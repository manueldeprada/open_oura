//! The ring's time zone at each moment.
//!
//! A ring-written `time_sync` (`0x42`) carries the phone's zone at the time of the sync
//! (`timezone_s`, half-hour steps). Dating every event with the phone's current zone puts the
//! days before a trip on the wrong date, so a local date or clock time is computed with the zone
//! in force at that instant. Instants at or after the newest sync use the phone's zone, which
//! follows a trip or a daylight saving change that the ring has not been told about yet.
//! Without any ring zone every instant uses the phone's zone.
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Zones {
    /// `(unix of the sync, offset in hours)` of every ring-written sync with a zone, oldest first.
    raw: Vec<(f64, f64)>,
    /// `(unix of the sync, offset in hours)` for each change, oldest first.
    changes: Vec<(f64, f64)>,
    /// The phone's zone in hours, used after the newest sync and when there are no changes.
    phone_h: f64,
    /// `(unix, offset in hours)` from which the phone's own zone changes (daylight saving),
    /// oldest first. Empty when the platform gives none.
    phone_steps: Vec<(f64, f64)>,
}

impl Zones {
    /// A single zone everywhere.
    pub fn fixed(phone_h: f64) -> Self {
        Zones { raw: Vec::new(), changes: Vec::new(), phone_h, phone_steps: Vec::new() }
    }

    /// Reads the ring-written `time_sync` rows `(ring ds, tag, json, captured unix)`. A row
    /// without `timezone_s`, or from the phone's own anchors, is ignored; only the first row of a
    /// run of equal zones is kept.
    pub fn from_events(events: &[(i64, u8, String, i64)], phone_h: f64) -> Self {
        let mut raw: Vec<(f64, f64)> = Vec::new();
        for (_, tag, json, _) in events {
            if *tag != 0x42 {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { continue };
            let Some(unix) = v["unix_time"].as_f64().filter(|u| *u > 0.0) else { continue };
            if let (None, Some(zone_s)) = (v["source"].as_str().filter(|s| *s == "phone"), v["timezone_s"].as_f64()) {
                raw.push((unix, zone_s / 3600.0));
            }
        }
        raw.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut z = Zones { raw, changes: Vec::new(), phone_h, phone_steps: Vec::new() };
        z.rebuild();
        z
    }

    /// The zone changes from the ring rows: runs of equal zones collapsed, and a change moved to a
    /// phone clock change between the two syncs that goes between the same two zones. The phone's
    /// steps follow its current zone, so after a trip they are the rules of the new place: a step
    /// of the same size there is not the ring's change.
    fn rebuild(&mut self) {
        let mut changes: Vec<(f64, f64)> = Vec::new();
        for &(unix, zone) in &self.raw {
            if changes.last().map_or(true, |c| (c.1 - zone).abs() > 1e-9) {
                changes.push((unix, zone));
            }
        }
        self.changes = changes;
        for i in 1..self.changes.len() {
            let (prev_t, prev_z) = self.changes[i - 1];
            let (t, z) = self.changes[i];
            let moved = self.phone_steps.iter().find(|(from, hours)| {
                let before = self.phone_at(from - 1.0);
                *from > prev_t && *from <= t && (before - prev_z).abs() < 1e-9 && (hours - z).abs() < 1e-9
            });
            if let Some((from, _)) = moved {
                self.changes[i].0 = *from;
            }
        }
    }

    /// Adds the phone's own zone changes `(unix, hours from then on)`. A ring zone change that
    /// matches one of them in size is moved to that instant: the ring learns the new zone at its
    /// next sync, hours after the clock changed. Instants after the newest ring sync follow the
    /// phone's zone at that instant instead of its current one.
    pub fn with_phone_steps(mut self, mut steps: Vec<(f64, f64)>) -> Self {
        steps.sort_by(|a, b| a.0.total_cmp(&b.0));
        self.phone_steps = steps;
        self.rebuild();
        self
    }

    fn phone_at(&self, unix: f64) -> f64 {
        match self.phone_steps.iter().rev().find(|s| s.0 <= unix) {
            Some(s) => s.1,
            None => self.phone_steps.first().map_or(self.phone_h, |s| s.1),
        }
    }

    /// The offset in hours that applies at `unix`.
    pub fn at(&self, unix: f64) -> f64 {
        // the newest sync, not the newest change: the ring's zone holds until then even when the
        // phone has since moved to another one
        let Some(newest) = self.raw.last() else { return self.phone_h };
        if unix >= newest.0 {
            return self.phone_at(unix);
        }
        match self.changes.iter().rev().find(|c| c.0 <= unix) {
            Some(c) => c.1,
            // before the first sync, the zone that sync reported
            None => self.changes[0].1,
        }
    }

    /// The zone in force from each instant on, as `(unix, hours)` steps oldest first, for clients
    /// that place instants themselves. The first step is at Unix 0 and also holds for earlier
    /// instants; phone clock changes are included up to `until`, and from `until` on a client uses
    /// the phone's own zone. `at(t)` is the hours of the last step at or before `t` for `t < until`.
    pub fn history(&self, until: f64) -> Vec<(f64, f64)> {
        let mut out: Vec<(f64, f64)> = Vec::new();
        let mut push = |t: f64, h: f64| {
            if out.last().map_or(true, |l: &(f64, f64)| (l.1 - h).abs() > 1e-9) {
                out.push((t, h));
            }
        };
        // without a ring zone every instant has `phone_h`, as in `at`
        let Some(&(newest, _)) = self.raw.last() else {
            push(0.0, self.phone_h);
            return out;
        };
        push(0.0, self.changes[0].1);
        for &(t, h) in self.changes[1..].iter().filter(|c| c.0 < newest) {
            push(t, h);
        }
        push(newest, self.phone_at(newest));
        for &(t, h) in self.phone_steps.iter().filter(|s| s.0 > newest && s.0 < until) {
            push(t, h);
        }
        out
    }

    /// The zone of each local date from `first_unix` to `last_unix`, keyed `YYYY-MM-DD`, when it
    /// differs from the phone's. Dates are taken at local noon.
    pub fn day_zones(&self, first_unix: f64, last_unix: f64) -> BTreeMap<String, f64> {
        let mut out = BTreeMap::new();
        if self.changes.is_empty() || !(first_unix < last_unix) {
            return out;
        }
        let mut day = ((first_unix - 86_400.0) / 86_400.0).floor() as i64;
        let end = ((last_unix + 86_400.0) / 86_400.0).floor() as i64;
        while day <= end {
            let noon = day as f64 * 86_400.0 + 43_200.0;
            let zone = self.at(noon);
            let local_day = ((noon + zone * 3600.0) / 86_400.0).floor() as i64;
            if (zone - self.phone_h).abs() > 1e-9 {
                let (y, m, d) = super::civil(local_day);
                out.insert(format!("{y:04}-{m:02}-{d:02}"), zone);
            }
            day += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(unix: i64, zone_s: i32) -> (i64, u8, String, i64) {
        (0, 0x42, format!("{{\"unix_time\":{unix},\"timezone_s\":{zone_s}}}"), unix)
    }

    #[test]
    fn zone_in_force_follows_the_syncs_and_the_phone_after_the_last() {
        // UTC-4 until the trip back, UTC+3 after
        let events = vec![sync(1_000_000, -14_400), sync(1_100_000, -14_400), sync(2_000_000, 10_800)];
        let z = Zones::from_events(&events, 3.0);
        assert_eq!(z.changes.len(), 2, "equal zones collapse");
        assert_eq!(z.at(500_000.0), -4.0, "before the first sync");
        assert_eq!(z.at(1_500_000.0), -4.0);
        assert_eq!(z.at(2_500_000.0), 3.0);
    }

    #[test]
    fn ring_zone_change_moves_to_the_phone_clock_change() {
        // ring at +2 until its sync at t=5000 reports +1; the phone's clock fell back at t=3000
        let events = vec![sync(1000, 7200), sync(5000, 3600)];
        let z = Zones::from_events(&events, 1.0).with_phone_steps(vec![(0.0, 2.0), (3000.0, 1.0)]);
        assert_eq!(z.at(2999.0), 2.0);
        assert_eq!(z.at(3000.0), 1.0, "before the ring's own sync");
        // after the newest sync, but before a clock change the phone already knows
        let events = vec![sync(1000, 7200)];
        let z = Zones::from_events(&events, 1.0).with_phone_steps(vec![(0.0, 2.0), (3000.0, 1.0)]);
        assert_eq!(z.at(2000.0), 2.0);
        assert_eq!(z.at(4000.0), 1.0);
    }

    #[test]
    fn ring_zone_holds_until_its_newest_sync_after_the_phone_moves() {
        // ring at +1 from its first sync, synced again at t=2_000_000; the phone is now at +11
        let events = vec![sync(1000, 3600), sync(2_000_000, 3600)];
        let z = Zones::from_events(&events, 11.0);
        assert_eq!(z.at(1_000_000.0), 1.0);
        assert_eq!(z.at(2_000_000.0), 11.0, "from the newest sync on, the phone's zone");
    }

    #[test]
    fn clock_change_of_another_zone_does_not_move_a_ring_change() {
        // ring at +2 until its sync at t=5000 reports +1; the phone is now at +11/+10 and its clock
        // fell back at t=3000 (-1 h, as the ring's change, but from +11)
        let events = vec![sync(1000, 7200), sync(5000, 3600)];
        let z = Zones::from_events(&events, 11.0).with_phone_steps(vec![(0.0, 11.0), (3000.0, 10.0)]);
        assert_eq!(z.at(3000.0), 2.0);
        assert_eq!(z.at(5000.0), 10.0, "after the newest sync, the phone's zone");
    }

    #[test]
    fn phone_anchors_and_rows_without_a_zone_are_ignored() {
        let events = vec![
            (0, 0x42, "{\"unix_time\":1000,\"source\":\"phone\"}".to_string(), 0),
            (0, 0x42, "{\"unix_time\":2000}".to_string(), 0),
        ];
        let z = Zones::from_events(&events, 3.0);
        assert_eq!(z.at(1_500.0), 3.0);
        assert!(z.day_zones(0.0, 1e6).is_empty());
    }

    /// `history` agrees with `at` at every instant before `until`.
    fn assert_history_matches(z: &Zones, until: f64) {
        let h = z.history(until);
        assert_eq!(h[0].0, 0.0);
        let mut t = 0.0;
        while t < until {
            let step = h.iter().rev().find(|s| s.0 <= t).unwrap();
            assert_eq!(step.1, z.at(t), "at {t}: {h:?}");
            t += 250.0;
        }
    }

    #[test]
    fn history_lists_the_zone_of_every_instant() {
        let trip = vec![sync(1_000, -14_400), sync(1_100, -14_400), sync(20_000, 10_800)];
        assert_history_matches(&Zones::from_events(&trip, 3.0), 30_000.0);
        let z = Zones::from_events(&[sync(1000, 7200), sync(5000, 3600)], 1.0).with_phone_steps(vec![(0.0, 2.0), (3000.0, 1.0)]);
        assert_history_matches(&z, 10_000.0);
        assert_eq!(z.history(10_000.0), vec![(0.0, 2.0), (3000.0, 1.0)]);
        // one sync, then the phone's zone and a clock change it already knows
        let z = Zones::from_events(&[sync(1000, 7200)], 1.0).with_phone_steps(vec![(0.0, 2.0), (3000.0, 1.0)]);
        assert_history_matches(&z, 10_000.0);
        // the phone has moved to +11 since the ring's last sync at +1
        let z = Zones::from_events(&[sync(1000, 3600), sync(20_000, 3600)], 11.0);
        assert_history_matches(&z, 30_000.0);
        assert_eq!(z.history(30_000.0), vec![(0.0, 1.0), (20_000.0, 11.0)]);
        // no ring zone: the phone's zone everywhere
        let z = Zones::fixed(1.0).with_phone_steps(vec![(0.0, 1.0), (5000.0, 2.0)]);
        assert_history_matches(&z, 10_000.0);
        assert_eq!(z.history(10_000.0), vec![(0.0, 1.0)]);
    }

    #[test]
    fn local_date_after_a_trip_uses_the_zone_of_that_time() {
        // 23:30 UTC on 1970-01-12 is 19:30 local at UTC-4 and already the 13th at UTC+3
        let events = vec![sync(1, -14_400), sync(2_000_000, 10_800)];
        let z = Zones::from_events(&events, 3.0);
        let t = 11.0 * 86_400.0 + 23.5 * 3600.0;
        assert_eq!(z.at(t), -4.0);
        let days = z.day_zones(0.0, 1_900_000.0);
        assert_eq!(days.get("1970-01-12"), Some(&-4.0));
    }
}

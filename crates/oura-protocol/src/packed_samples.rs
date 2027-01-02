//! When each sample of a packed multi-sample event was taken.
use serde_json::Value;

/// Ring deciseconds of element `i` of `len` interval-averaged samples (HR/HRV)
/// packed under ONE event whose ring timestamp `packet_ds` marks the packet.
///
/// The ring stamps the packet at its LAST (newest) sample and the averages lead up
/// to it, so the array ends, it does not start, at `packet_ds`: element `i` sits
/// `(len - 1 - i) * step_ds` deciseconds *before* it. The raw beat stream follows the same
/// rule (packet stamp = last beat, walk back). Placing the array *forward* from `packet_ds`
/// instead would put the newest sample up to a whole packet span into the future of its own
/// emission and shift the nocturnal HR/HRV series late by that span (30 min for a 7-sample
/// 5-minute packet), out of step with the motion stream and the hypnogram.
pub fn packed_sample_ds(packet_ds: i64, i: usize, len: usize, step_ds: i64) -> i64 {
    packet_ds - (len as i64 - 1 - i as i64) * step_ds
}

/// Timestamped `(sample_ds, value)` pairs for a packed HR/HRV array under one event.
///
/// Samples are `step_ds` deciseconds apart and the array *ends* at `packet_ds`
/// (walk back, see [`packed_sample_ds`]). `step_ds` is the spacing: the firmware's
/// `interval_min` averages use `interval_min * 600`; a burst that all shares the
/// packet stamp (green-LED beat estimates) passes `0`. Non-numeric entries are
/// skipped; value thresholds (e.g. `> 0`, physiologic range) stay at the call site.
pub fn packed_series<'a>(packet_ds: i64, arr: &'a [Value], step_ds: i64) -> impl Iterator<Item = (i64, f64)> + 'a {
    let len = arr.len();
    arr.iter()
        .enumerate()
        .filter_map(move |(i, x)| x.as_f64().map(|v| (packed_sample_ds(packet_ds, i, len, step_ds), v)))
}

/// Decisecond spacing of a firmware `hrv_event`'s packed averages (`interval_min`
/// minutes apart, default 5), for [`packed_series`].
pub fn hrv_step_ds(v: &Value) -> i64 {
    v["interval_min"].as_i64().unwrap_or(5).max(1) * 600
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn packed_samples_walk_back_from_the_packet_stamp() {
        // A packet's ring timestamp marks its LAST (newest) sample; earlier averages
        // precede it by one step each. The newest must land exactly on the stamp and
        // none may fall after it (a packet cannot carry a sample from its own future).
        let packet_ds = 1_000_000;
        let step_ds = 5 * 600; // a 5-minute average, in deciseconds
        let len = 7; // the nocturnal HR/HRV stream packs 7
        let placed: Vec<i64> = (0..len).map(|i| packed_sample_ds(packet_ds, i, len, step_ds)).collect();
        assert_eq!(*placed.last().unwrap(), packet_ds, "newest sample is the stamp");
        assert!(placed.iter().all(|&ds| ds <= packet_ds), "none after the stamp");
        // 7 five-minute averages span exactly 30 minutes ending at the stamp.
        assert_eq!(placed[0], packet_ds - 30 * 60 * 10);
        // A single-sample packet (or a beat event with step 0) sits on the stamp.
        assert_eq!(packed_sample_ds(packet_ds, 0, 1, step_ds), packet_ds);
        assert_eq!(packed_sample_ds(packet_ds, 0, 1, 0), packet_ds);
    }

    #[test]
    fn series_skips_non_numeric_entries_and_keeps_positions() {
        let arr = vec![json!(60), json!(null), json!(62)];
        let got: Vec<(i64, f64)> = packed_series(10_000, &arr, 600).collect();
        assert_eq!(got, vec![(8_800, 60.0), (10_000, 62.0)]);
    }

    #[test]
    fn step_defaults_to_five_minutes_and_is_at_least_one() {
        assert_eq!(hrv_step_ds(&json!({})), 3_000);
        assert_eq!(hrv_step_ds(&json!({ "interval_min": 10 })), 6_000);
        assert_eq!(hrv_step_ds(&json!({ "interval_min": 0 })), 600);
    }
}

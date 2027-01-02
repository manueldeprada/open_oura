//! What the ring says about itself besides the body signals: the Bluetooth link, the boot self
//! test, the accelerometer mode, the perfusion index of the optical channels and the fit.
//!
//! Each function takes the stored bodies of its events in ring-time order and returns JSON.
use crate::{ble_connection, debug_data, events, self_test};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// One day of ring time.
pub const DAY_DS: i64 = 864_000;
/// Days of connection records summarized.
pub const LINK_DAYS: i64 = 14;
/// The perfusion index is taken over windows of this many deciseconds.
const PI_WINDOW_DS: i64 = 60;
/// The per-test records of a boot lie this close before its summary record.
const BOOT_SPAN_DS: i64 = 200;
/// A sync of fewer bytes than this says little about throughput (the connection setup dominates).
const MIN_THROUGHPUT_BYTES: f64 = 2_000.0;
/// Fewest beats and DC samples in a window for it to count.
const PI_MIN_SAMPLES: usize = 3;

/// `(ring ds, captured unix, body)` of one event.
pub type Row = (i64, i64, Vec<u8>);
/// Places `(ring ds, captured unix)` on the calendar, or `None` when the ring clock cannot.
pub type UnixAt<'a> = &'a dyn Fn(i64, i64) -> Option<f64>;

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[v.len() / 2])
}

fn reason_name(code: u64) -> String {
    ble_connection::disconnect_reason_name(code as u8)
        .map(str::to_string)
        .unwrap_or_else(|| format!("code_{code}"))
}

/// Days of `meas_quality_event` readings that define what a usual fit is.
pub const FIT_DAYS: i64 = 14;
/// The newest this many events (12 s apart, so a few minutes) give the current fit.
const FIT_LATEST_EVENTS: usize = 15;
/// Fewest events for the current fit and for the history it is ranked against.
const FIT_MIN_LATEST: usize = 3;
const FIT_MIN_HISTORY: usize = 100;

/// How well the ring sits on the finger, from the signal quality index of `meas_quality_event`
/// (`0x6d`, closer to 0 is better) in `rows` of the last [`FIT_DAYS`] days. The index has no known
/// unit, so the current fit is ranked against the ring's own readings of those days: `good` is the
/// best third, `poor` the worst third. Null with too few readings.
pub fn fit(rows: &[Row], unix_at: UnixAt) -> Value {
    let mut readings: Vec<(f64, f64)> = Vec::new(); // (unix, mean cqi of the event)
    for (ds, cu, body) in rows {
        let Some(v) = events::decode_event_body(0x6d, body) else { continue };
        let Some(cqi) = v["cqi"].as_array() else { continue };
        let values: Vec<f64> = cqi.iter().filter_map(Value::as_f64).collect();
        if values.is_empty() {
            continue;
        }
        if let Some(at) = unix_at(*ds, *cu) {
            readings.push((at, values.iter().sum::<f64>() / values.len() as f64));
        }
    }
    if readings.len() < FIT_MIN_HISTORY {
        return Value::Null;
    }
    let tail = &readings[readings.len().saturating_sub(FIT_LATEST_EVENTS)..];
    if tail.len() < FIT_MIN_LATEST {
        return Value::Null;
    }
    let latest = tail.iter().map(|r| r.1).sum::<f64>() / tail.len() as f64;
    let worse = readings.iter().filter(|r| r.1 < latest).count();
    let share = worse as f64 / readings.len() as f64;
    let level = if share >= 2.0 / 3.0 { "good" } else if share >= 1.0 / 3.0 { "fair" } else { "poor" };
    json!({
        "level": level,
        "better_than_pct": (share * 100.0).round(),
        "days": FIT_DAYS,
        "readings": readings.len(),
        "at": tail.last().map(|r| r.0.round()),
    })
}

/// Disconnect reasons, link quality and sync throughput of the last [`LINK_DAYS`] days, from the
/// `ble_connection` events (`0x5b`) and the `debug_data` sync statistics (`0x61` subtype `0x1a`).
pub fn link(connections: &[Row], sync_records: &[Row]) -> Value {
    let mut reasons: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut disconnects, mut events_total, mut crc, mut retx, mut missed) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut rssi: Vec<f64> = Vec::new();
    for (_, _, body) in connections {
        let Some(v) = ble_connection::decode(body) else { continue };
        match v["subtype"].as_u64() {
            Some(2) => {
                disconnects += 1;
                *reasons.entry(v["disconnect_reason"].as_u64().unwrap_or(0)).or_default() += 1;
                if let Some(r) = v["average_rssi"].as_f64().filter(|&r| r != 0.0) {
                    rssi.push(r);
                }
            }
            Some(5) => {
                events_total += v["connection_event_count"].as_u64().unwrap_or(0);
                crc += v["crc_error"].as_u64().unwrap_or(0);
                retx += v["retransmissions"].as_u64().unwrap_or(0);
                missed += v["missed_connection_events"].as_u64().unwrap_or(0);
            }
            _ => {}
        }
    }
    let pct = |n: u64| (events_total > 0).then(|| (n as f64 / events_total as f64 * 10_000.0).round() / 100.0);

    let mut syncs = 0usize;
    let (mut kbps, mut bytes, mut ms, mut interval, mut mtu) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (_, _, body) in sync_records {
        let Some(v) = debug_data::decode(body) else { continue };
        let (Some(b), Some(d)) = (v["synced_bytes"].as_f64(), v["sync_duration_ms"].as_f64()) else { continue };
        syncs += 1;
        if d > 0.0 && b >= MIN_THROUGHPUT_BYTES {
            bytes.push(b);
            ms.push(d);
            kbps.push(b / d); // bytes per ms is kB/s
        }
        if let Some(i) = v["connection_interval"].as_f64() {
            interval.push(i * 1.25); // BLE connection interval units
        }
        if let Some(m) = v["mtu"].as_f64() {
            mtu.push(m);
        }
    }
    let round1 = |x: f64| (x * 10.0).round() / 10.0;
    let mut reason_list: Vec<(u64, u64)> = reasons.into_iter().collect();
    reason_list.sort_by(|a, b| b.1.cmp(&a.1));
    json!({
        "days": LINK_DAYS,
        "connections": disconnects,
        "reasons": reason_list.iter().map(|&(c, n)| json!({"code": c, "name": reason_name(c), "count": n})).collect::<Vec<_>>(),
        "rssi_dbm": median(&mut rssi),
        "connection_events": events_total,
        "crc_error_pct": pct(crc),
        "retransmission_pct": pct(retx),
        "missed_event_pct": pct(missed),
        "syncs": syncs,
        "large_syncs": bytes.len(),
        "sync_kb_per_s": median(&mut kbps).map(round1),
        "sync_median_kb": median(&mut bytes).map(|b| round1(b / 1000.0)),
        "sync_median_s": median(&mut ms).map(|m| round1(m / 1000.0)),
        "connection_interval_ms": median(&mut interval).map(round1),
        "mtu": median(&mut mtu),
    })
}

/// The newest boot self test among all `0x79` rows: which tests ran, which failed, and the readings it records.
pub fn self_test_boot(all: &[Row], unix_at: UnixAt) -> Value {
    // the newest summary record (subtype 1) and the per-test records after it, until the next one
    let Some(start) = all.iter().rposition(|(_, _, b)| b.first() == Some(&1)) else { return Value::Null };
    let boots = all.iter().filter(|(_, _, b)| b.first() == Some(&1)).count();
    let (ds, cu, body) = &all[start];
    let Some(summary) = self_test::decode(body) else { return Value::Null };
    let mut detail_codes: Vec<Value> = Vec::new();
    let (mut battery_mv, mut clock) = (None, None);
    for (_, _, b) in all[..start].iter().rev().take_while(|(t, _, _)| ds - t <= BOOT_SPAN_DS) {
        let Some(v) = self_test::decode(b) else { continue };
        let name = v["test_name"].clone();
        match v["subtype"].as_u64() {
            Some(2) if v["detail_code"].as_u64().unwrap_or(0) != 0 => {
                detail_codes.push(json!({"test": name, "code": v["detail_code"]}));
            }
            Some(3) => {
                if v["selftest_id"] == 8 {
                    battery_mv = v["battery_mv"].as_u64();
                }
                if v["selftest_id"] == 26 {
                    clock = v["clock_source"].as_str().map(str::to_string);
                }
            }
            _ => {}
        }
    }
    let failed: Vec<Value> = summary["failed"].as_array().cloned().unwrap_or_default();
    let passed: Vec<Value> = summary["executed"]
        .as_array()
        .map(|e| e.iter().filter(|t| !failed.contains(t)).cloned().collect())
        .unwrap_or_default();
    json!({
        "at": unix_at(*ds, *cu),
        "boots": boots,
        "passed": passed,
        "failed": failed,
        "detail_codes": detail_codes,
        "battery_mv": battery_mv,
        "clock_source": clock,
    })
}

/// Accelerometer modes over the last day, from the mode changes (`0x61` subtype `0x29`) from
/// `since` (ring time) to `newest` and `before`, the last change before `since`: segments
/// `[start, end, mode]` and the share of time per mode.
pub fn motion_modes(before: Option<&[u8]>, rows: &[Row], since: i64, newest: i64, unix_at: UnixAt) -> Value {
    let mut changes: Vec<(f64, Value)> = Vec::new();
    if let Some(v) = before.and_then(debug_data::decode) {
        if let Some(at) = unix_at(since, 0) {
            changes.push((at, v));
        }
    }
    for (ds, cu, body) in rows {
        if let (Some(v), Some(at)) = (debug_data::decode(body), unix_at(*ds, *cu)) {
            changes.push((at, v));
        }
    }
    if changes.is_empty() {
        return Value::Null;
    }
    let end = changes.iter().map(|c| c.0).fold(f64::MIN, f64::max);
    let end = unix_at(newest, 0).map_or(end, |n| n.max(end));
    let mut segments: Vec<Value> = Vec::new();
    let mut seconds: BTreeMap<String, f64> = BTreeMap::new();
    for (i, (at, v)) in changes.iter().enumerate() {
        let next = changes.get(i + 1).map_or(end, |c| c.0);
        if next <= *at {
            continue;
        }
        let mode = v["mode_name"].as_str().unwrap_or("unknown").to_string();
        *seconds.entry(mode.clone()).or_default() += next - at;
        segments.push(json!([at, next, mode]));
    }
    let total: f64 = seconds.values().sum();
    let mut shares: Vec<(String, f64)> = seconds.into_iter().collect();
    shares.sort_by(|a, b| b.1.total_cmp(&a.1));
    let last = &changes[changes.len() - 1].1;
    json!({
        "changes": changes.len(),
        "segments": segments,
        "shares": shares.iter().map(|(m, s)| json!({"mode": m, "share": if total > 0.0 { (s / total * 1000.0).round() / 1000.0 } else { 0.0 }})).collect::<Vec<_>>(),
        "latest": {"mode": last["mode_name"], "odr_hz": last["accelerometer_odr_hz"], "range_g": last["accelerometer_range_g"]},
    })
}

/// Perfusion index per optical channel over the last day of records: the sum of the `0x6e` amplitudes
/// over the sum of the `0x77` DC samples of the same 6 s window. Both in ring-time order.
pub fn perfusion(amp: &[Row], dc: &[Row], unix_at: UnixAt) -> Value {
    if amp.is_empty() || dc.is_empty() {
        return Value::Null;
    }
    // amplitudes: six per event, by window and channel
    let mut sums: BTreeMap<(i64, usize), (f64, usize, f64, usize)> = BTreeMap::new();
    for (ds, _, b) in amp {
        if b.len() != 13 {
            continue;
        }
        let channel = (b[0] >> 7) as usize;
        let shift = (b[0] >> 4) & 7;
        let e = sums.entry((ds / PI_WINDOW_DS, channel)).or_default();
        for &a in &b[7..13] {
            e.0 += ((a as u32) << shift) as f64;
            e.1 += 1;
        }
    }
    // DC samples: the reconstructed levels, cut back into events by their sample counts
    let bodies: Vec<&[u8]> = dc.iter().map(|r| r.2.as_slice()).collect();
    let levels = events::spo2_dc_samples(bodies.iter().copied());
    let mut taken = [0usize; 2];
    let mut started = [false; 2];
    for (ds, _, b) in dc {
        if b.is_empty() {
            continue;
        }
        let channel = (b[0] >> 7) as usize;
        let absolute = b[0] >> 6 & 1 == 1;
        let n = if absolute { b.len().saturating_sub(3) } else { b.len().saturating_sub(1) };
        started[channel] |= absolute;
        if !started[channel] {
            continue;
        }
        let end = (taken[channel] + n).min(levels[channel].len());
        let e = sums.entry((ds / PI_WINDOW_DS, channel)).or_default();
        for &level in &levels[channel][taken[channel]..end] {
            e.2 += level as f64;
            e.3 += 1;
        }
        taken[channel] = end;
    }
    if taken[0] != levels[0].len() || taken[1] != levels[1].len() {
        return Value::Null; // the sample counts disagree with the decoder: no number is better than a wrong one
    }
    let mut per_channel: [Vec<(i64, f64)>; 2] = [Vec::new(), Vec::new()];
    for (&(window, channel), &(a, na, d, nd)) in &sums {
        if na >= PI_MIN_SAMPLES && nd >= PI_MIN_SAMPLES && d > 0.0 {
            per_channel[channel].push((window, a / d * 100.0));
        }
    }
    let summarize = |v: &Vec<(i64, f64)>| {
        let mut values: Vec<f64> = v.iter().map(|x| x.1).collect();
        let latest = v.last().map(|&(w, pi)| (unix_at(w * PI_WINDOW_DS, 0), pi));
        json!({
            "median_pct": median(&mut values).map(|x| (x * 100.0).round() / 100.0),
            "latest_pct": latest.map(|l| (l.1 * 100.0).round() / 100.0),
            "latest_at": latest.and_then(|l| l.0),
            "windows": v.len(),
        })
    };
    // channel 0 is red, channel 1 infrared
    json!({ "red": summarize(&per_channel[0]), "infrared": summarize(&per_channel[1]) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ds: i64, _cu: i64) -> Option<f64> {
        Some(ds as f64 / 10.0)
    }

    fn rows_of(tag: i64, all: &[(i64, i64, Vec<u8>)]) -> Vec<Row> {
        all.iter().filter(|r| r.0 == tag).map(|r| (r.1, 0, r.2.clone())).collect()
    }

    #[test]
    fn link_reasons_quality_and_throughput() {
        let disc = |reason: u8| vec![2u8, 0, 0, 0, 0, 0, reason, 0x1e, 0, 4, 0, 0];
        let quality = |events: u32, crc: u16, retx: u16, missed: u16| {
            let mut b = vec![5u8];
            b.extend(events.to_le_bytes());
            b.extend(crc.to_le_bytes());
            b.extend(retx.to_le_bytes());
            b.extend(missed.to_le_bytes());
            b
        };
        // 20 kB in 4 s: interval 24 units (30 ms), mtu 247
        let mut sync = vec![0x1au8];
        sync.extend(24u16.to_le_bytes());
        sync.extend(20_000u32.to_le_bytes());
        sync.extend(4_000u32.to_le_bytes());
        sync.push(247);
        let rows = vec![
            (0x5b, 100, disc(19)),
            (0x5b, 101, disc(19)),
            (0x5b, 102, disc(8)),
            (0x5b, 103, quality(1000, 1, 20, 10)),
            (0x5b, 104, quality(1000, 0, 30, 30)),
            (0x61, 105, sync),
        ];
        let v = json!({ "link": link(&rows_of(0x5b, &rows), &rows_of(0x61, &rows)) });
        assert_eq!(v["link"]["connections"], 3);
        assert_eq!(v["link"]["reasons"][0]["name"], "remote_user_terminated");
        assert_eq!(v["link"]["reasons"][0]["count"], 2);
        assert_eq!(v["link"]["retransmission_pct"], 2.5);
        assert_eq!(v["link"]["missed_event_pct"], 2.0);
        assert_eq!(v["link"]["sync_kb_per_s"], 5.0);
        assert_eq!(v["link"]["connection_interval_ms"], 30.0);
    }

    #[test]
    fn fit_ranks_the_newest_readings_against_the_ring_own_history() {
        // variant 0: four signed 24-bit cqi values; every event holds one value four times
        let event = |cqi: i32| {
            let mut b = vec![0u8];
            for _ in 0..4 {
                b.extend(&cqi.to_le_bytes()[..3]);
            }
            b
        };
        // 120 events: 105 at -100 (poor), then the newest 15 at -10 (good)
        let mut rows: Vec<(i64, i64, Vec<u8>)> = (0..105).map(|i| (0x6d, 100 + i, event(-100))).collect();
        rows.extend((0..15).map(|i| (0x6d, 300 + i, event(-10))));
        let v = json!({ "fit": fit(&rows_of(0x6d, &rows), &at) });
        assert_eq!(v["fit"]["level"], "good");
        assert_eq!(v["fit"]["better_than_pct"], 88.0);
        assert_eq!(v["fit"]["readings"], 120);
        // the same readings in the other order put the newest at the bottom
        let mut rows: Vec<(i64, i64, Vec<u8>)> = (0..105).map(|i| (0x6d, 100 + i, event(-10))).collect();
        rows.extend((0..15).map(|i| (0x6d, 300 + i, event(-100))));
        assert_eq!(fit(&rows_of(0x6d, &rows), &at)["level"], "poor");
        // too little history says nothing
        assert!(fit(&rows_of(0x6d, &rows[..50]), &at).is_null());
    }

    #[test]
    fn self_test_lists_passed_and_failed() {
        // executed: acm (0) and vbat (8); failed: vbat
        let summary = vec![1u8, 0x01, 0x01, 0, 0, 0x00, 0x01, 0, 0];
        let vbat = vec![3u8, 8, 0, 0x17, 0x0f];
        let v = json!({ "self_test": self_test_boot(&[(9, 0, vbat), (10, 0, summary)], &at) });
        assert_eq!(v["self_test"]["passed"], json!(["acm"]));
        assert_eq!(v["self_test"]["failed"], json!(["vbat"]));
        assert_eq!(v["self_test"]["battery_mv"], 3863);
    }

    #[test]
    fn motion_mode_shares() {
        // movement (2) for 100 s, then activity monitoring (3) for 300 s
        let mode = |m: u8| vec![0x29u8, m, 4, 2, 0, 0, 0, 32];
        let v = json!({ "motion_modes": motion_modes(None, &[(0, 0, mode(2)), (1000, 0, mode(3)), (4000, 0, mode(3))], 0, 4000, &at) });
        let shares = v["motion_modes"]["shares"].as_array().unwrap();
        assert_eq!(shares[0]["mode"], "activity_monitoring");
        assert_eq!(v["motion_modes"]["changes"], 3);
    }

    #[test]
    fn perfusion_index_is_amplitude_over_dc() {
        // one channel-1 window: six amplitudes of 10 (shift 0) against DC samples of 1000: 1%
        let amp: Vec<u8> = [vec![0x80u8 | 0, 100, 100, 100, 100, 100, 100], vec![10; 6]].concat();
        // DC: absolute flag set, channel 1, 8-bit shift 0: absolute 1000 then five zero deltas
        let dc: Vec<u8> = vec![0x80 | 0x40, 0xe8, 0x03, 0x00, 0, 0, 0, 0, 0];
        let v = json!({ "perfusion": perfusion(&[(5, 0, amp)], &[(5, 0, dc)], &at) });
        assert_eq!(v["perfusion"]["infrared"]["median_pct"], 1.0);
    }
}

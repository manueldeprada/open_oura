//! On-demand measurement events (tags `0x62`, `0x65`, `0x66`). The decoders take
//! bodies of 1 to 8 (`0x62`), 1 to 9 (`0x65`) and 1 to 12 (`0x66`) bytes and read fields past
//! the end as 0. Here those fields are omitted.
use serde_json::{json, Value};

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

/// `0x62` `on_demand_meas`: skin temperature in 0.01 C (`0x8000` means no value), registered
/// motion periods, average HR (0.1 bpm), average HRV, average breathing rate (0.1 per
/// minute) and the raw PPG sampling rate. In the capture bytes 3 to 7 are 0 in all 43 rows
/// and `0x8000` is the temperature in 40 of them (the other three read 32.4 to 32.8 C, as
/// the `0x46` thermistors do in the same session). Byte 2 repeats the motion counts of `0x66`.
pub fn decode_meas(b: &[u8]) -> Option<Value> {
    if b.is_empty() || b.len() > 8 {
        return None;
    }
    let mut v = json!({});
    if let Some(t) = u16_at(b, 0) {
        v["skin_temp_c"] = if t == 0x8000 {
            Value::Null
        } else {
            json!(t as i16 as f64 / 100.0)
        };
    }
    if let Some(&m) = b.get(2) {
        v["registered_motion_periods"] = json!(m);
    }
    if let Some(hr) = u16_at(b, 3) {
        v["average_hr"] = json!(hr as f64 / 10.0);
    }
    if let Some(&h) = b.get(5) {
        v["average_hrv"] = json!(h);
    }
    if let Some(&r) = b.get(6) {
        v["average_breathing_rate"] = json!(r as f64 / 10.0);
    }
    if let Some(&r) = b.get(7) {
        v["raw_ppg_sampling_rate"] = json!(r);
    }
    Some(v)
}

/// Name of an `on_demand_session` subtype. The capture holds 0, 1, 0, 2
/// in ring-time order: start, end by app request (15.7 s later, after the debug text
/// `od_end_req`), start, end by timeout (188.6 s later, `od_timeout`, 3 minute cap).
pub fn session_subtype_name(subtype: u8) -> Option<&'static str> {
    Some(match subtype {
        0 => "start",
        1 => "end_app_request",
        2 => "end_timeout",
        3 => "end_low_battery",
        4 => "end_unexpected_error",
        255 => "unspecified",
        _ => return None,
    })
}

/// `0x65` `on_demand_session`: `[event subtype][skin temperature interval s][motion period
/// interval s][HR interval s][HRV interval s][breathing rate interval s][raw PPG rate Hz]
/// [u16 maximum session duration min]`. The nine-byte rows are 60, 5, 5, 5, 60 s with
/// maximums of 1 and 3 min. A start has the nine bytes; an end carries only the subtype.
pub fn decode_session(b: &[u8]) -> Option<Value> {
    if b.is_empty() || b.len() > 9 {
        return None;
    }
    let mut v = json!({ "event_subtype": b[0] });
    if let Some(n) = session_subtype_name(b[0]) {
        v["event_subtype_name"] = json!(n);
    }
    let names = [
        "skin_temp_interval_s",
        "motion_period_interval_s",
        "hr_interval_s",
        "hrv_interval_s",
        "breathing_rate_interval_s",
        "raw_ppg_rate_hz",
    ];
    for (i, n) in names.iter().enumerate() {
        if let Some(&x) = b.get(i + 1) {
            v[n] = json!(x);
        }
    }
    if let Some(m) = u16_at(b, 7) {
        v["max_session_duration_min"] = json!(m);
    }
    Some(v)
}

/// `0x66` `on_demand_motion`: one motion count per byte (0 to 50, 50 is the cap), unscaled. The
/// counts are the same series as byte 2 of `0x62`, which is stamped at flush time.
pub fn decode_motion(b: &[u8]) -> Option<Value> {
    if b.is_empty() || b.len() > 12 {
        return None;
    }
    Some(json!({ "motion_counts": b }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_demand() {
        // no temperature, 12 motion periods, nothing else
        let v = decode_meas(&[0x00, 0x80, 12, 0, 0, 0, 0, 0]).unwrap();
        assert!(v["skin_temp_c"].is_null());
        assert_eq!(v["registered_motion_periods"], 12);
        // 32.56 C, HR 61.5, HRV 40, 14.2 breaths per minute, 25 Hz
        let v = decode_meas(&[0xb8, 0x0c, 3, 0x67, 0x02, 40, 142, 25]).unwrap();
        assert_eq!(v["skin_temp_c"], 32.56);
        assert_eq!(
            (
                v["average_hr"].as_f64(),
                v["average_breathing_rate"].as_f64()
            ),
            (Some(61.5), Some(14.2))
        );
        assert!(decode_meas(&[]).is_none());
        assert!(decode_meas(&[0; 9]).is_none());
        let v = decode_session(&[0, 60, 5, 5, 5, 60, 0, 3, 0]).unwrap();
        assert_eq!(v["max_session_duration_min"], 3);
        assert_eq!(v["motion_period_interval_s"], 5);
        let v = decode_session(&[2]).unwrap();
        assert_eq!(v["event_subtype"], 2);
        assert_eq!(v["event_subtype_name"], "end_timeout");
        assert!(v.get("hr_interval_s").is_none());
        assert_eq!(
            decode_motion(&[0, 50, 3]).unwrap()["motion_counts"],
            json!([0, 50, 3])
        );
    }
}

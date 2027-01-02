//! What the ring's own power records say: the fuel gauge, the last charge and the hardware.
//!
//! The records are `debug_data` (tag `0x61`) subtypes `0x14`, `0x1e`, `0x1f`, `0x20`, `0x21` and
//! `0x24`, decoded here from the stored bodies.
use crate::{debug_data, events::BatteryLevelChanged, power::UNMEASURED_DRAIN_UA};
use serde_json::{json, Value};

/// The `debug_data` subtypes that [`power_report`] reads.
pub const SUBTYPES: [u8; 6] = [0x14, 0x1e, 0x1f, 0x20, 0x21, 0x24];

/// A gauge record: `(unix, soc_pct, mv, current_ua, remaining_uah)`.
type Gauge = (f64, f64, i64, i64, i64);

/// Capacity registers count 5 uAh.
const REGISTER_UAH: f64 = 5.0;
/// The mean drain is taken over this much of the newest discharge.
const DRAIN_WINDOW_S: f64 = 24.0 * 3600.0;
/// Fewest records and hours for the slope of the remaining capacity.
const MIN_SLOPE_RECORDS: usize = 12;
const MIN_SLOPE_HOURS: f64 = 6.0;
/// A level reading and a gauge record this close (seconds) describe the same state.
const PAIR_WINDOW_S: f64 = 300.0;
/// Level readings paired, newest first.
const PAIR_LIMIT: usize = 60;
/// Fewest gauge records for a drain estimate (one is written every 10 minutes).
const MIN_DRAIN_RECORDS: usize = 6;

/// `rows` are `(unix, body)` of the [`SUBTYPES`] in ring-time order; the time is `None` for a record
/// that the ring clock cannot place, of which only the hardware is used. Returns `gauge` (charge,
/// drain, hours left and how the shown level relates to the gauge), `last_charge` and `hardware`,
/// each null without records.
pub fn power_report(rows: &[(Option<f64>, &[u8])]) -> Value {
    let mut gauge: Vec<Gauge> = Vec::new();
    // each of these keeps the newest row: (unix, decoded)
    let mut capacity: Option<(f64, Value)> = None;
    let mut charge: Option<(f64, Value)> = None;
    let mut hardware: Option<Value> = None;
    // the level the ring shows (`0x24`), to pair with the gauge
    let mut levels: Vec<(f64, i64)> = Vec::new();
    for &(at, body) in rows {
        if body.first() == Some(&0x24) {
            if let (Some(l), Some(at)) = (BatteryLevelChanged::parse(body), at) {
                levels.push((at, l.battery_pct as i64));
            }
            continue;
        }
        let Some(v) = debug_data::decode(body) else { continue };
        let Some(at) = at else {
            if body.first() == Some(&0x1f) {
                hardware = Some(v);
            }
            continue;
        };
        match body[0] {
            0x14 => {
                if let (Some(soc), Some(mv), Some(i), Some(rem)) = (
                    v["soc_pct"].as_f64(),
                    v["average_battery_mv"].as_i64(),
                    v["average_current_ua"].as_i64(),
                    v["remaining_capacity_uah"].as_i64(),
                ) {
                    gauge.push((at, soc, mv, i, rem));
                }
            }
            0x1e | 0x21 => {
                if capacity.as_ref().map_or(true, |(t, _)| at >= *t) {
                    capacity = Some((at, v));
                }
            }
            0x20 => {
                if charge.as_ref().map_or(true, |(t, _)| at >= *t) {
                    charge = Some((at, v));
                }
            }
            0x1f => hardware = Some(v),
            _ => {}
        }
    }
    gauge.sort_by(|a, b| a.0.total_cmp(&b.0));

    let gauge_json = gauge.last().map(|&(at, soc, mv, current, remaining)| {
        // the newest stretch with the current flowing out of the cell
        let run: Vec<&Gauge> = gauge
            .iter()
            .rev()
            .take_while(|g| g.3 < 0)
            .take_while(|g| at - g.0 <= DRAIN_WINDOW_S)
            .collect();
        let drain_ua = (run.len() >= MIN_DRAIN_RECORDS)
            .then(|| run.iter().map(|g| -g.3 as f64).sum::<f64>() / run.len() as f64);
        // the same drain from the fall of the remaining capacity, which is what the level follows
        let slope_ua = capacity_slope(&run).map(|s| -s).filter(|&d| d > 0.0);
        let round1 = |x: f64| (x * 10.0).round() / 10.0;
        // the gauge current misses a constant drain, which the fall of the remaining capacity includes
        let hours_current = drain_ua
            .filter(|&d| d > 0.0 && current < 0)
            .map(|d| round1(remaining as f64 / (d + UNMEASURED_DRAIN_UA)));
        let hours_capacity = slope_ua.filter(|_| current < 0).map(|d| round1(remaining as f64 / d));
        let hours_left = hours_capacity.or(hours_current);
        let differ_pct = hours_capacity.zip(hours_current).map(|(a, b)| ((a - b) / b * 100.0).round());
        // the ring's level against the gauge, from readings that fall within minutes of each other
        let pairs = level_pairs(&levels, &gauge);
        let mut ratios: Vec<f64> = pairs.iter().filter(|p| p.0 < 100 && p.1 > 0.0).map(|p| p.0 as f64 / p.1).collect();
        let mut per_pt: Vec<f64> = pairs.iter().filter(|p| (10..100).contains(&p.0)).map(|p| p.2 as f64 / p.0 as f64).collect();
        // the remaining capacity where the ring shows 100: the charge ends at the 4.2 V cutoff, well below the gauge's full capacity
        let mut at_full: Vec<f64> = levels
            .iter()
            .filter(|l| l.1 == 100)
            .filter_map(|&(t, _)| {
                gauge.iter().filter(|g| (g.0 - t).abs() <= PAIR_WINDOW_S).min_by(|a, b| (a.0 - t).abs().total_cmp(&(b.0 - t).abs()))
            })
            .map(|g| g.4 as f64)
            .collect();
        let level_now = levels.iter().max_by(|a, b| a.0.total_cmp(&b.0)).map(|l| l.1);
        let (full, nominal, cycles) = capacity
            .as_ref()
            .map(|(_, v)| {
                let reg = |a: &str, b: &str| v[a].as_f64().or_else(|| v[b].as_f64());
                (
                    reg("full_cap_rep_register", "reg_full_cap_rep"),
                    reg("full_cap_nom_register", "reg_full_cap_nom"),
                    reg("cycles_register", "reg_cycles"),
                )
            })
            .unwrap_or((None, None, None));
        let mah = |reg: Option<f64>| reg.map(|r| (r * REGISTER_UAH / 100.0).round() / 10.0);
        json!({
            "at": at,
            "soc_pct": (soc * 10.0).round() / 10.0,
            "battery_mv": mv,
            "current_ua": current,
            "remaining_mah": (remaining as f64 / 100.0).round() / 10.0,
            "drain_ua": drain_ua.map(|d| d.round()),
            "drain_capacity_ua": slope_ua.map(|d| d.round()),
            "hours_left": hours_left,
            "hours_left_current": hours_current,
            "hours_left_capacity": hours_capacity,
            "estimates_differ_pct": differ_pct,
            "level_pct": level_now,
            "level_per_gauge": median(&mut ratios).map(|r| (r * 100.0).round() / 100.0),
            "mah_per_level_pt": median(&mut per_pt).map(|u| (u / 10.0).round() / 100.0),
            "mah_at_level_100": median(&mut at_full).map(|u| (u / 100.0).round() / 10.0),
            "unmeasured_drain_ua": UNMEASURED_DRAIN_UA,
            "full_capacity_mah": mah(full),
            "nominal_capacity_mah": mah(nominal),
            "cycles": cycles.map(|c| (c / 10.0).round() / 10.0),
        })
    });

    let charge_json = charge.map(|(at, v)| {
        json!({
            "at": at,
            "duration_min": v["charging_duration_s"].as_f64().map(|s| (s / 60.0).round()),
            "pct_start": v["battery_pct_start"],
            "pct_end": v["battery_pct_end"],
            "reason": v["ended_reason_name"],
        })
    });

    let hardware_json = hardware.map(|v| {
        json!({
            "hw_version": v["hw_version"],
            "ring_size": v["ring_size"],
            "accelerometer": v["acm_name"],
            "optical": v["afe_name"],
            "flash": v["eflash_name"],
        })
    });

    json!({ "gauge": gauge_json, "last_charge": charge_json, "hardware": hardware_json })
}

fn median(v: &mut Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[v.len() / 2])
}

/// Slope of the remaining capacity in uAh per hour (negative on discharge) over `run`, newest
/// first, by least squares. `None` below `MIN_SLOPE_RECORDS` records or `MIN_SLOPE_HOURS` hours.
fn capacity_slope(run: &[&Gauge]) -> Option<f64> {
    if run.len() < MIN_SLOPE_RECORDS {
        return None;
    }
    let t0 = run.last()?.0;
    let hours = (run.first()?.0 - t0) / 3600.0;
    if hours < MIN_SLOPE_HOURS {
        return None;
    }
    let n = run.len() as f64;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0);
    for g in run {
        let x = (g.0 - t0) / 3600.0;
        let y = g.4 as f64;
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }
    let denom = n * sxx - sx * sx;
    (denom.abs() > 1e-9).then(|| (n * sxy - sx * sy) / denom)
}

/// `(level, gauge soc, remaining uAh)` for every level reading with a discharging gauge record
/// within `PAIR_WINDOW_S`.
fn level_pairs(levels: &[(f64, i64)], gauge: &[Gauge]) -> Vec<(i64, f64, i64)> {
    levels
        .iter()
        .rev()
        .take(PAIR_LIMIT)
        .filter_map(|&(t, level)| {
            let near = gauge.iter().filter(|g| g.3 < 0 && (g.0 - t).abs() <= PAIR_WINDOW_S);
            let g = near.min_by(|a, b| (a.0 - t).abs().total_cmp(&(b.0 - t).abs()))?;
            Some((level, g.1, g.4))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows `(ring ds, body)` at 10 ds per second.
    fn report(rows: &[(i64, Vec<u8>)]) -> Value {
        let placed: Vec<(Option<f64>, &[u8])> = rows.iter().map(|(ds, b)| (Some(*ds as f64 / 10.0), b.as_slice())).collect();
        power_report(&placed)
    }

    fn gauge(soc: u16, current: i32, remaining: u16) -> Vec<u8> {
        let mut b = vec![0x14];
        b.extend((soc * 256).to_le_bytes());
        b.extend(4100u16.to_le_bytes());
        b.extend(current.to_le_bytes());
        b.extend(remaining.to_le_bytes());
        b.extend([0, 0, 0]);
        b
    }

    #[test]
    fn drain_and_hours_left_from_the_gauge() {
        // eight records, 100 uA out of the cell, 10,000 uAh left: 100 hours
        let rows: Vec<(i64, Vec<u8>)> = (0..8).map(|i| (i * 6000, gauge(80, -100, 10_000))).collect();
        let v = report(&rows);
        assert_eq!(v["gauge"]["drain_ua"], 100.0);
        // 10,000 uAh over the 100 uA measured plus the 13 uA the gauge current misses
        assert_eq!(v["gauge"]["hours_left"], 88.5);
        assert_eq!(v["gauge"]["remaining_mah"], 10.0);
    }

    #[test]
    fn capacity_slope_cross_checks_the_current() {
        // 40 records half an hour apart: 100 uA of current, but the capacity falls 40 uAh per half hour
        let mut rows: Vec<(i64, Vec<u8>)> =
            (0..40).map(|i| (i * 18_000, gauge(80, -100, 10_000 - 40 * i as u16))).collect();
        // the ring shows 80% where the gauge reads 80%
        rows.push((39 * 18_000 + 10, vec![0x24, 80, 0x10, 0x10, 0]));
        let v = report(&rows);
        let g = &v["gauge"];
        assert_eq!(g["drain_capacity_ua"], 80.0);
        assert_eq!(g["hours_left_capacity"], 105.5);
        assert_eq!(g["hours_left_current"], 74.7);
        assert_eq!(g["hours_left"], 105.5);
        assert_eq!(g["estimates_differ_pct"], 41.0);
        assert_eq!(g["level_pct"], 80);
        assert_eq!(g["level_per_gauge"], 1.0);
    }

    #[test]
    fn remaining_capacity_at_level_100_is_the_display_reference() {
        // the cell holds 18,000 uAh where the ring reads 100, below a 23,500 uAh gauge capacity
        let rows = vec![
            (0, gauge(77, 40_000, 18_000)),
            (10, vec![0x24, 100, 0x10, 0x10, 0]),
            (6000, gauge(70, -100, 16_500)),
            (6010, vec![0x24, 90, 0x10, 0x10, 0]),
        ];
        let v = report(&rows);
        assert_eq!(v["gauge"]["mah_at_level_100"], 18.0);
        assert_eq!(v["gauge"]["unmeasured_drain_ua"], 13.0);
    }

    #[test]
    fn no_estimate_while_charging_or_with_few_records() {
        let rows: Vec<(i64, Vec<u8>)> = (0..8).map(|i| (i * 6000, gauge(80, -100, 10_000))).collect();
        let mut charging = rows.clone();
        charging.push((60_000, gauge(81, 40_000, 10_100)));
        let v = report(&charging);
        assert!(v["gauge"]["hours_left"].is_null());
        let few: Vec<(i64, Vec<u8>)> = rows.into_iter().take(3).collect();
        let v = report(&few);
        assert!(v["gauge"]["hours_left"].is_null());
    }

    #[test]
    fn charge_and_hardware_records() {
        // 0x20: 23 min, 90% to 100%, reason 1; 0x1f: hw 3, size 9, battery type 1, BMI160, MAX86171, MX25
        let mut ended = vec![0x20];
        ended.extend(1380u16.to_le_bytes());
        ended.extend(600u16.to_le_bytes());
        ended.extend([90, 100]);
        ended.extend(4100u16.to_le_bytes());
        ended.extend(4300u16.to_le_bytes());
        ended.push(1);
        let hw = vec![0x1f, 3, 9, 1, 0, 0, 0, 1, 1, 2];
        let v = report(&[(10, ended), (20, hw)]);
        assert_eq!(v["last_charge"]["duration_min"], 23.0);
        assert_eq!(v["last_charge"]["pct_start"], 90);
        assert_eq!(v["last_charge"]["reason"], "done");
        assert_eq!(v["hardware"]["accelerometer"], "bmi160");
        assert_eq!(v["hardware"]["optical"], "max86171");
    }
}

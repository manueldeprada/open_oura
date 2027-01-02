//! `self_test_data_event` (tag `0x79`). The ring runs a
//! self test at boot and reports it as a sequence of records, dispatched on body length and
//! byte 0:
//!
//! | Byte 0 | Length | Content |
//! |---|---|---|
//! | 1 | 9 | `u32` executed-test mask @1, `u32` failed-test mask @5 (bit `n` is test id `n`) |
//! | 2 | 4 | test id @1, `u16` detail code @2 (`ST_DET_*`: 0 ok, 1 not run, 3 busy, 62 AFE system) |
//! | 3 | 3 to 14 | test id @1, part byte @2, test-specific bytes from @3 |
//!
//! The mask in the last subtype-1 record equals the set of test ids in the subtype-2 records of
//! the same session (16 tests, `0x045FDB07`), and equals the executed-test value logged elsewhere.
//! Every detail code in the capture is 0.
//! Subtype 3 has known detail layouts only for ids 1, 15, 25 and 26. Ids 8 and 19 carry
//! voltages that were identified from the data.
use serde_json::{json, Value};

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// Name of a self-test id.
pub fn test_name(id: u8) -> Option<&'static str> {
    Some(match id {
        0 => "acm",
        1 => "pmic",
        2 => "serial_flash",
        8 => "vbat",
        9 => "ntc",
        11 => "serial_flash_2",
        12 => "ntc_2",
        14 => "temp",
        15 => "afe",
        16 => "bb",
        17 => "ntc_3",
        18 => "ntc_4",
        19 => "fuel_gauge",
        20 => "supply",
        22 => "ntc_crosscheck",
        25 => "temp_crosscheck",
        26 => "clock",
        _ => return None,
    })
}

fn mask_names(mask: u32) -> Vec<Value> {
    (0..32)
        .filter(|n| mask >> n & 1 != 0)
        .map(|n| match test_name(n) {
            Some(s) => json!(s),
            None => json!(n),
        })
        .collect()
}

/// Decode a self-test body; `None` for other lengths and subtypes.
pub fn decode(b: &[u8]) -> Option<Value> {
    let mut v = match (*b.first()?, b.len()) {
        (1, 9) => {
            let (done, failed) = (u32_at(b, 1), u32_at(b, 5));
            json!({
                "executed_test": done, "failed_test": failed,
                "executed": mask_names(done), "failed": mask_names(failed),
            })
        }
        (2, 4) if b[1] < 0x20 => json!({ "selftest_id": b[1], "detail_code": u16_at(b, 2) }),
        (3, 3..=14) => {
            let id = b[1];
            let mut v =
                json!({ "selftest_id": id, "part": b[2] & 0x7f, "more_parts": b[2] >> 7 != 0 });
            match id {
                8 if b.len() >= 5 => v["battery_mv"] = json!(u16_at(b, 3)),
                // 12 to 25 mV above the VBAT test of the same boot
                19 if b.len() >= 9 => v["battery_mv"] = json!(u16_at(b, 7)),
                26 if b.len() >= 4 => {
                    v["clock_source"] = json!(match b[3] {
                        0 => "ilo",
                        1 => "wco",
                        2 => "altlf",
                        3 => "pilo",
                        _ => "unknown",
                    })
                }
                _ => {}
            }
            // AFE parts carry signed 24-bit samples that run across parts; keep the bytes
            v["data"] = json!(hex::encode(&b[3..]));
            v
        }
        _ => return None,
    };
    v["kind"] = json!("self_test_data");
    v["subtype"] = json!(b[0]);
    if let Some(n) = v["selftest_id"].as_u64().and_then(|i| test_name(i as u8)) {
        v["test_name"] = json!(n);
    }
    v["raw"] = json!(hex::encode(b));
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records() {
        // executed 0x045FDB07, none failed: 16 tests
        let v = decode(&[1, 0x07, 0xdb, 0x5f, 0x04, 0, 0, 0, 0]).unwrap();
        assert_eq!(v["executed_test"], 0x045F_DB07u32);
        assert_eq!(v["executed"].as_array().unwrap().len(), 16);
        assert_eq!(v["executed"][0], "acm");
        assert_eq!(v["failed"], json!([]));
        let v = decode(&[2, 15, 0, 0]).unwrap();
        assert_eq!(
            (v["test_name"].as_str(), v["detail_code"].as_u64()),
            (Some("afe"), Some(0))
        );
        assert!(decode(&[2, 0x20, 0, 0]).is_none());
        let v = decode(&[3, 8, 0, 0x17, 0x0f]).unwrap();
        assert_eq!(v["battery_mv"], 3863);
        let v = decode(&[3, 26, 0, 1]).unwrap();
        assert_eq!(v["clock_source"], "wco");
        let v = decode(&[3, 15, 0x80, 1, 2, 3, 4]).unwrap();
        assert_eq!(
            (
                v["part"].as_u64(),
                v["more_parts"].as_bool(),
                v["data"].as_str()
            ),
            (Some(0), Some(true), Some("01020304"))
        );
        let v = decode(&[3, 19, 0, 0xaa, 0x47, 0, 0, 0xe7, 0x0e]).unwrap();
        assert_eq!(v["battery_mv"], 3815);
        assert!(decode(&[4, 0, 0]).is_none());
    }
}

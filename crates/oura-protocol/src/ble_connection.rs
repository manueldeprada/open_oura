//! `ble_connection` (tag `0x5b`): link statistics the ring writes around each BLE connection.
//! Byte 0 is the subtype (0 to 5; 0 and 1 never occur
//! here). Subtypes 2 and 5 match logged connection tables on every field (90 of 90 rows); 3 and 4 have
//! no such table and take their names from the field order and value ranges.
use serde_json::{json, Value};

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// Name of a Bluetooth HCI disconnect reason. Only the three that occur are named.
pub fn disconnect_reason_name(code: u8) -> Option<&'static str> {
    Some(match code {
        8 => "connection_timeout",
        19 => "remote_user_terminated",
        21 => "remote_terminated_power_off",
        _ => return None,
    })
}

/// Decode a `ble_connection` body; `None` for unknown subtypes and short bodies.
pub fn decode(b: &[u8]) -> Option<Value> {
    match *b.first()? {
        // DisconnectedExtended: `[2][rssi i8][u32 foreground s][reason][u16 info][update state][u16 s]`
        2 if b.len() >= 12 => {
            let info = u16_at(b, 7);
            let mut v = json!({
                "kind": "ble_disconnected_extended", "subtype": 2,
                "average_rssi": b[1] as i8,
                "seconds_in_foreground_mode": u32_at(b, 2),
                "disconnect_reason": b[6],
                "info_bitfield": info,
                "event_sync_in_progress": info & 1 != 0,
                "tx_phy": info >> 1 & 1,
                "rx_phy": info >> 2 & 1,
                "link_encrypted": info >> 3 & 1 != 0,
                "ble_mode": info >> 4 & 1,
                "parameter_update_state": b[9],
                "time_last_parameter_update_s": u16_at(b, 10),
            });
            if let Some(n) = disconnect_reason_name(b[6]) {
                v["disconnect_reason_name"] = json!(n);
            }
            Some(v)
        }
        // ConnectedExtended: `[3][addr type][6-byte peer address][handle][non-bonded allowed]`
        3 if b.len() >= 10 => Some(json!({
            "kind": "ble_connected_extended", "subtype": 3,
            "peer_addr_type": b[1],
            "peer_addr": hex::encode(&b[2..8]),
            "connection_handle": b[8],
            "non_bonded_connection_allowed": b[9] != 0,
        })),
        // DisconnectedExtended2: packet sizes and byte counts of the connection
        4 if b.len() >= 13 => Some(json!({
            "kind": "ble_disconnected_extended_2", "subtype": 4,
            "tx_packet_size": u16_at(b, 1),
            "rx_packet_size": u16_at(b, 3),
            "tx_byte_count": u32_at(b, 5),
            "rx_byte_count": u32_at(b, 9),
        })),
        // DisconnectedExtendedLinkQuality
        5 if b.len() >= 11 => Some(json!({
            "kind": "ble_disconnected_link_quality", "subtype": 5,
            "connection_event_count": u32_at(b, 1),
            "crc_error": u16_at(b, 5),
            "retransmissions": u16_at(b, 7),
            "missed_connection_events": u16_at(b, 9),
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtypes_2_to_5() {
        // 3600 s foreground, reason 19, info 0x1e (tx/rx PHY, encrypted, mode), update state 4, 90 s
        let b = [2u8, 0, 0x10, 0x0e, 0, 0, 19, 0x1e, 0, 4, 90, 0];
        let v = decode(&b).unwrap();
        assert_eq!(v["seconds_in_foreground_mode"], 3600);
        assert_eq!(v["disconnect_reason_name"], "remote_user_terminated");
        assert_eq!(
            (
                v["tx_phy"].as_u64(),
                v["rx_phy"].as_u64(),
                v["link_encrypted"].as_bool()
            ),
            (Some(1), Some(1), Some(true))
        );
        assert_eq!(v["event_sync_in_progress"], false);
        assert_eq!(v["time_last_parameter_update_s"], 90);
        let v = decode(&[3, 2, 1, 2, 3, 4, 5, 6, 0, 0]).unwrap();
        assert_eq!(v["peer_addr"], "010203040506");
        let b = [4u8, 207, 0, 207, 0, 0x10, 0x27, 0, 0, 0x20, 0x4e, 0, 0];
        let v = decode(&b).unwrap();
        assert_eq!(
            (
                v["tx_packet_size"].as_u64(),
                v["tx_byte_count"].as_u64(),
                v["rx_byte_count"].as_u64()
            ),
            (Some(207), Some(10_000), Some(20_000))
        );
        let v = decode(&[5, 0x43, 0x56, 0, 0, 1, 0, 2, 0, 3, 0]).unwrap();
        assert_eq!(v["connection_event_count"], 22_083);
        assert_eq!(
            (
                v["crc_error"].as_u64(),
                v["retransmissions"].as_u64(),
                v["missed_connection_events"].as_u64()
            ),
            (Some(1), Some(2), Some(3))
        );
        assert!(decode(&[2, 0, 0]).is_none());
        assert!(decode(&[0, 1, 2]).is_none());
    }
}

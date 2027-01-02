//! Ring notifications: events the ring sends unprompted on an open link once
//! `SetNotification` (`1c`) has enabled them. Layout and ids in
//! `docs/ring-link-lifetime.md`.
//!
//! Frames: `1f 01 <id>` (an id alone), `1f <len> <id_lo> <a> <b> [<id_hi> [payload]]` for
//! 3 <= `len` < 19, and the separate `2f 02 4a <reason>` (device alert complete).

/// The mask the official app enables: every event below except `SPECIAL` and
/// `DEVICE_ALERT_COMPLETE`.
pub const APP_NOTIFICATION_MASK: u8 = 0xbf;

/// Frame tag of a ring notification.
pub const TAG: u8 = 0x1f;

/// Event ids; each is also its bit in the `SetNotification` mask.
pub mod id {
    pub const LOW_BATTERY: u16 = 0x01;
    pub const CHARGING_COMPLETED: u16 = 0x02;
    pub const USER_ACTIVE: u16 = 0x04;
    pub const BACKGROUND_SYNC: u16 = 0x08;
    pub const SITTING_ALERT: u16 = 0x10;
    pub const POWER_STATE_CHANGED: u16 = 0x20;
    pub const GESTURE: u16 = 0x80;
    pub const SPECIAL: u16 = 0x100;
    pub const DEVICE_ALERT_COMPLETE: u16 = 0x4a;
}

/// Low battery state byte of [`RingNotification::LowBattery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowBatteryState {
    Legacy,
    Low,
    Critical,
    Reserved,
    Hibernate,
    Other(u8),
}

impl From<u8> for LowBatteryState {
    fn from(b: u8) -> Self {
        match b {
            0 => Self::Legacy,
            1 => Self::Low,
            2 => Self::Critical,
            3 => Self::Reserved,
            4 => Self::Hibernate,
            other => Self::Other(other),
        }
    }
}

/// One decoded ring notification.
#[derive(Clone, Debug, PartialEq)]
pub enum RingNotification {
    /// `None` fields: the frame had no payload (the legacy form).
    LowBattery {
        level: Option<u8>,
        state: Option<LowBatteryState>,
        /// The raw byte divided by 2, as the official client does; the unit is not stated.
        time_to_empty: Option<f64>,
    },
    /// `source` is 0 when absent; the official client ignores source 1.
    ChargingCompleted { source: u8 },
    UserActive,
    /// The ring asks for a history sync.
    BackgroundSync,
    SittingAlert,
    /// Power states: 1 and 2 not on finger, 3 to 6 on finger, 8 in charger, 9 hibernate.
    /// `None` fields: the frame carried the id alone.
    PowerStateChanged { current: Option<u8>, previous: Option<u8> },
    Gesture { gesture: u16, notification_state: u8, feedback: u8 },
    Special { status: u16, id: u8 },
    DeviceAlertComplete { reason: u8 },
    /// A well-formed frame with an id this parser does not know.
    Unknown { id: u16, a: Option<u8>, b: Option<u8>, payload: Vec<u8> },
}

impl RingNotification {
    /// Short name for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::LowBattery { .. } => "low_battery",
            Self::ChargingCompleted { .. } => "charging_completed",
            Self::UserActive => "user_active",
            Self::BackgroundSync => "background_sync",
            Self::SittingAlert => "sitting_alert",
            Self::PowerStateChanged { .. } => "power_state_changed",
            Self::Gesture { .. } => "gesture",
            Self::Special { .. } => "special",
            Self::DeviceAlertComplete { .. } => "device_alert_complete",
            Self::Unknown { .. } => "unknown",
        }
    }
}

/// Whether `frame` is a ring notification and not a command reply or history event.
pub fn is_notification(frame: &[u8]) -> bool {
    parse(frame).is_some()
}

/// Decode one notification frame. `None` for anything that is not one.
pub fn parse(frame: &[u8]) -> Option<RingNotification> {
    if frame.len() == 4 && frame[..3] == [0x2f, 0x02, 0x4a] {
        return Some(RingNotification::DeviceAlertComplete { reason: frame[3] });
    }
    if frame.len() < 3 || frame[0] != TAG {
        return None;
    }
    let len = frame[1] as usize;
    if frame.len() != len + 2 {
        return None;
    }
    let body = &frame[2..];
    if len == 1 {
        // The official client reads this id as a signed byte, so ids of 0x80 and above never use it.
        let id = body[0] as u16;
        return Some(decode(id, None, None, &[]));
    }
    if !(3..19).contains(&len) {
        return None;
    }
    let (a, b) = (body[1], body[2]);
    let id_hi = if len > 3 { body[3] as u16 } else { 0 };
    let id = body[0] as u16 | id_hi << 8;
    let payload = if len > 4 { &body[4..] } else { &[] };
    Some(decode(id, Some(a), Some(b), payload))
}

fn decode(id: u16, a: Option<u8>, b: Option<u8>, payload: &[u8]) -> RingNotification {
    use RingNotification as N;
    match id {
        id::LOW_BATTERY => match payload {
            [level, state, tte, ..] => N::LowBattery {
                level: Some(*level),
                state: Some((*state).into()),
                time_to_empty: Some(*tte as i8 as f64 / 2.0),
            },
            _ => N::LowBattery { level: None, state: None, time_to_empty: None },
        },
        id::CHARGING_COMPLETED => N::ChargingCompleted { source: payload.first().copied().unwrap_or(0) },
        id::USER_ACTIVE => N::UserActive,
        id::BACKGROUND_SYNC => N::BackgroundSync,
        id::SITTING_ALERT => N::SittingAlert,
        id::POWER_STATE_CHANGED => N::PowerStateChanged { current: a, previous: b },
        id::GESTURE if payload.len() == 4 => N::Gesture {
            gesture: u16::from_le_bytes([payload[0], payload[1]]),
            notification_state: payload[2],
            feedback: payload[3],
        },
        id::SPECIAL if payload.len() >= 4 => N::Special {
            status: u16::from_be_bytes([payload[1], payload[2]]),
            id: payload[3],
        },
        _ => N::Unknown { id, a, b, payload: payload.to_vec() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(h: &str) -> Vec<u8> {
        hex::decode(h).unwrap()
    }

    #[test]
    fn short_form_ids() {
        assert_eq!(parse(&frame("1f0108")), Some(RingNotification::BackgroundSync));
        assert_eq!(parse(&frame("1f0104")), Some(RingNotification::UserActive));
        assert_eq!(parse(&frame("1f0110")), Some(RingNotification::SittingAlert));
        assert_eq!(parse(&frame("1f0102")), Some(RingNotification::ChargingCompleted { source: 0 }));
        assert_eq!(
            parse(&frame("1f0101")),
            Some(RingNotification::LowBattery { level: None, state: None, time_to_empty: None })
        );
    }

    #[test]
    fn power_state_uses_both_arguments() {
        // in charger (8) after on finger (5)
        assert_eq!(
            parse(&frame("1f03200805")),
            Some(RingNotification::PowerStateChanged { current: Some(8), previous: Some(5) })
        );
    }

    #[test]
    fn long_form_with_high_id_byte_and_payload() {
        // low battery: id 0x0001, a=b=0, payload level 9, state critical, 12 -> 6.0
        assert_eq!(
            parse(&frame("1f070100000009020c")),
            Some(RingNotification::LowBattery {
                level: Some(9),
                state: Some(LowBatteryState::Critical),
                time_to_empty: Some(6.0)
            })
        );
        // charging completed with source 1
        assert_eq!(parse(&frame("1f050200000001")), Some(RingNotification::ChargingCompleted { source: 1 }));
        // gesture: u16 LE 0x0102, state 3, feedback 4
        assert_eq!(
            parse(&frame("1f088000000002010304")),
            Some(RingNotification::Gesture { gesture: 0x0102, notification_state: 3, feedback: 4 })
        );
        // special: id 0x0100 via the high byte, status word big-endian
        assert_eq!(
            parse(&frame("1f08000000010012340a")),
            Some(RingNotification::Special { status: 0x1234, id: 0x0a })
        );
    }

    #[test]
    fn device_alert_complete_frame() {
        assert_eq!(parse(&frame("2f024a01")), Some(RingNotification::DeviceAlertComplete { reason: 1 }));
        assert_eq!(parse(&frame("2f024a0100")), None);
    }

    #[test]
    fn rejects_other_frames() {
        // command replies, history events, wrong lengths
        assert_eq!(parse(&frame("1d0100")), None);
        assert_eq!(parse(&frame("0d0364000000")), None);
        assert_eq!(parse(&frame("1f02 0800".replace(' ', "").as_str())), None);
        assert_eq!(parse(&frame("1f0308")), None);
        assert_eq!(parse(&frame("1f")), None);
        assert!(!is_notification(&frame("43086400000074657374")));
    }

    #[test]
    fn frames_from_the_removed_ring_push_parser() {
        assert_eq!(
            parse(&[0x1f, 7, 1, 0, 0, 0, 18, 1, 9]),
            Some(RingNotification::LowBattery {
                level: Some(18),
                state: Some(LowBatteryState::Low),
                time_to_empty: Some(4.5)
            })
        );
        assert_eq!(parse(&[0x1f, 5, 2, 0, 0, 0, 1]), Some(RingNotification::ChargingCompleted { source: 1 }));
        assert_eq!(parse(&[0x1f, 1, 8]), Some(RingNotification::BackgroundSync));
        // id 0x20 is power state changed; the short form carries no states
        assert_eq!(
            parse(&[0x1f, 1, 32]),
            Some(RingNotification::PowerStateChanged { current: None, previous: None })
        );
        assert_eq!(parse(&[0x2f, 1, 8]), None);
        // length rules: 1 is an id alone, 3 is id and two status bytes, 18 is the longest, 2 and 19 are rejected
        assert_eq!(parse(&[0x1f, 3, 8, 0, 0]), Some(RingNotification::BackgroundSync));
        let mut long = vec![0x1f, 18, 8, 0, 0, 0];
        long.extend([0u8; 14]);
        assert_eq!(parse(&long), Some(RingNotification::BackgroundSync));
        long[1] = 19;
        long.push(0);
        assert_eq!(parse(&long), None);
        assert_eq!(parse(&[0x1f, 2, 8, 0]), None);
    }

    #[test]
    fn unknown_ids_are_kept() {
        assert_eq!(
            parse(&frame("1f0340aabb")),
            Some(RingNotification::Unknown { id: 0x40, a: Some(0xaa), b: Some(0xbb), payload: vec![] })
        );
    }
}

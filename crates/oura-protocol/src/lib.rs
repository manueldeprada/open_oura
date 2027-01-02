//! `oura-protocol` — the Oura ring BLE wire language and decoders, pure and I/O-free.
//!
//! This is the *interpretation (low level)* layer: it defines the packet framing,
//! request builders, app-auth crypto, and the decoders that turn raw event bodies
//! into typed physiological samples. It has no Bluetooth, async, or storage deps,
//! so it is fully unit-testable.
pub mod auth;
pub mod battery_cycles;
pub mod battery_health;
pub mod ble_connection;
pub mod charging;
pub mod debug_data;
pub mod device;
pub mod events;
pub mod fuel_gauge;
pub mod gaps;
pub mod on_demand;
pub mod packed_samples;
pub mod power;
pub mod ring_coverage;
pub mod ring_hypnogram;
pub mod ring_health;
pub mod ring_notification;
pub mod ring_sleep;
pub mod self_test;
pub mod time_zone;
pub mod protocol;
pub mod ring_clock;

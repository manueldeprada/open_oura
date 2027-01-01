# Event decoders ported from the native parser — validation status

These decoders were ported from `libringeventparser.so` (the byte layouts are the
parser's ground truth) but most haven't appeared in our captures, so their field
*mapping* is confirmed by code, not by real data. Each unvalidated decoder emits
`"_status":"unvalidated"` in its JSON; drop it once a real sample confirms the
fields. The handler `@ address` is cited in `crates/oura-protocol/src/events.rs`.

## Validated (confirmed against captured bytes)

| Tag / subtype | Event | How confirmed |
| --- | --- | --- |
| `0x61`/`0x24` | `battery_level_changed` | captured: `battery_pct` 92–100 %, `voltage_mv` 4280–4391 mV (Li-ion). |
| `0x6b` | `motion_period` | decodes the captured packed 2-bit streams. |
| `0x6c` | `feature_session` | captured balanced start/stop pairs. |

## Unvalidated (layout from parser, awaiting a real sample)

| Tag | Event | Field confidence | How to trigger / validate |
| --- | --- | --- | --- |
| `0x49` | sleep_summary_1 | two u16 minute offsets; matches `bedtime_period` (see below), flag still emitted | written after a processed sleep period |
| `0x7e`/`0x7f` | real_steps_features | bit-unpacked fields, names TBD | walk with the step feature on |
| `0x86` | aohr_event | fields (bpm, quality, 1920 ms interval) | no toggle — rides on daytime HR (enabled); appears when worn |
| `0x84` | ambient_event | i16 @ 5 min, units TBD | appears with ambient sensing |
| `0x87` | atlas_metadata | start-stream control msg | **backend-gated** (`sensing_discovery/atlas` FeatureDefinition, cloud-delivered) — not enableable from an independent client |
| `0x88` | atlas_raw_bioz_data | delta-coded i32 stream | same backend gate as `0x87` |
| `0x61`/`0x11` | charging_time | u32 (units TBD) | **not emitted in normal use** — charge-end comes via `charging_ended_statistics` (0x20/0x27) instead; likely needs a full low→full cycle or is Ring-3-only |

## Ring 3 notes

- **Sleep summaries `0x49`, `0x4c`, `0x4f`, `0x58`.** Each set is written shortly after a `bedtime_period`
  (`0x76`), `0x49` one decisecond after. The two `0x49` offsets, in minutes, equal the event time minus
  `bedtime_start_ds` and `bedtime_end_ds` of the preceding `0x76`, divided by 600 ds per minute, up to the
  truncation of the fractional minute. `0x4c` holds stage durations, the lowest heart rate and its time, a
  score, the wake-up count and the latency; `0x4f` breath rate, heart rate, sleep midpoint and restless
  periods; `0x58` seven score contributors. They were compared with the computed values of 5 or 6 nights of
  one wearer, and the doc comments of their decoders give the differences.
- **`0x80` (`green_ibi_quality_event`) is written by a Ring 3** as well as a Ring 5, mostly in the daytime.
- **`0x6d` (`meas_quality_event`)**: a Ring 3 writes these rows every 12 s with four samples each, much more
  often than the 3 minutes expected for batched samples, so the samples are returned without timestamps.
- **`0x61` binary bodies.** Bodies with a known subtype are decoded as binary even when every byte is
  printable. Rows stored as `{"ascii": ...}` by an earlier version are re-decoded once when the database opens.
- **`0x6e`, `0x77`, `0x4a`, `0x62`, `0x65`, `0x66`** are decoded. `0x86` and `0x84` decoders exist; a Ring 3
  does not write these tags.

## Not decoded (low value / diagnostic only)

The `0x61` debug subtypes without a decoder (for example ppg_signal_quality `0x35`) are device diagnostics;
they keep their name and raw body (`{kind, subtype, name, raw}`). The raw-PPG streams `0x67` and `0x68` are
decoded elsewhere via the RData path or not yet needed.

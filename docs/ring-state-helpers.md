# Ring state helpers

Pure helpers over stored events that say what state the ring was in: where it lost data, how its
battery discharged, and which sleep windows the bedtime detector gives when it runs after each sync.

## Data coverage (`oura_protocol::ring_coverage`)

`spans(events, runs, clock)` returns the stretches (`Span { cause, start, end, ongoing, detail }`, Unix
seconds) in which the ring was off battery, charging, not worn, or sent data the phone never
received. `events` are `(ring ds, tag, decoded json, captured_unix)` in list order, `runs` is
`Runs::from_events(events)`, and `clock` is a `RingClock`.

- `off_battery`: from a power-off record (`state_change` or `wear_event` state 7, or the
  `shutdown_out_of_power` alert) to the next time sync or ring start. Power-off records within
  6000 ds are one shutdown. `Detail::Shutdown` carries whether the ring restarted, whether it
  restarted on the charger (read from the first state or charger flag within 3000 ds of the restart)
  and the battery level within 3000 ds of the shutdown.
- `charging` and `not_worn`: from the state and charger flags to the event that ends them.
- `not_received`: a gap of more than `HOLE_MIN_DS` (6000 ds) between neighboring events in ring
  time, other than a shutdown or a restart. `Detail::Hole` keeps the ring time on both sides.
- Dating: an event takes the newest time sync at or before its ring time. The ring clock keeps counting
  while the ring is off, so `RingClock` alone would date a shutdown at its restart. When that estimate
  lies after the event's download time (more than 120 s), the clock dates it instead.
- Stretches of one cause within 300 s of each other are one stretch, except off-battery ones.

`Runs` keeps the first and last event of each stretch of ring time without a gap above `HOLE_MIN_DS`,
so a caller finds the holes without sorting every event. It is serializable and extends as events
arrive.

`settle(spans, start, end)` lists the spans inside a window with their seconds inside it. A piece
that several causes cover counts once, under the first of `off_battery`, `charging`, `not_worn`,
`not_received`. Spans with fewer than `MIN_REPORT_S` (600) seconds inside the window are left out.

## Battery cycles (`oura_protocol::battery_cycles`)

The input is `(unix s, percent)` readings of `debug_data.battery_level_changed`.

- `cycles(readings)` splits the readings into discharge runs. A run starts at the peak of a charge
  and ends at its minimum once the level has risen 5 points above it. `cycles_by_sessions(readings,
  sessions)` cuts runs at the ring's charger stays (`charging::sessions`) instead. Both also say
  whether the newest reading belongs to a charge.
- `crossing(run, level)` is the interpolated time at which a run first reaches `level`.
- `curve(runs)` is the mean hours per 10-point band over the runs that cross the whole band.
- `remaining_hours(pct, bands)` sums the band hours below `pct`. Bands the ring never reached take
  the mean hours per point of the measured ones.
- `stats(readings, now, charger, sessions)` returns `Stats`: the latest run, the curve built from
  completed runs of at least 12 h, the full-charge hours, the charging flags and the hours left. A
  newest reading older than a day, or taken while charging, gives no estimate.
- `history(readings, days)` sorts the readings and keeps those within `days` of the newest.

## Power report (`oura_protocol::fuel_gauge`)

`power_report(rows)` takes the `debug_data` records of `fuel_gauge::SUBTYPES` as `(unix, body)` and
returns the newest gauge state with the drain of the last 24 h, the last charge and the hardware. The
hours left come from the slope of the remaining capacity, or from the mean current plus
`power::UNMEASURED_DRAIN_UA` when the discharge is too short for a slope.

## Ring health (`oura_protocol::ring_health`)

Each function takes `(ring ds, captured unix, body)` rows in ring-time order and returns JSON: `link`
(disconnect reasons, error rates, sync throughput), `self_test_boot` (the newest boot's tests),
`motion_modes` (accelerometer modes of a day), `perfusion` (amplitude over DC per optical channel) and
`fit` (the newest signal quality ranked against the ring's own last 14 days).

## Bedtime replay (`oura_analysis::ported::bedtime_replay`)

`replay(events, clock, state, cut)` runs the bedtime detector (`ported::bedtime_inputs`) after each
sync and returns the stored periods as `Window { start_ms, end_ms, start_ds, end_ds, captured_unix }`.

- A sync is a group of events (`bedtime_inputs::is_batch_event`) whose capture times differ by at
  most `SYNC_GAP_S` (120 s) from the previous one. A sync with no motion or temperature event gives
  no batch.
- `BedtimeState` is what the detector keeps from one call to the next: stored periods with the
  capture time of the sync that stored them, the unsettled periods, the gate and the capture time of the
  newest sync replayed. A call with a state replays only the syncs captured after it. The kept state is
  the one after the last sync whose newest event is more than `SYNC_GAP_S` before `cut`, because a later
  event can still belong to a newer sync. The serialized form is the cache format of the callers: keep
  the field order.
- `set_sync_cuts(Some(cuts))` replaces the capture-time split with named cuts (ring time): batch `i`
  holds the events after cut `i - 1` up to cut `i`, the detector stores periods append only, and no
  state is kept. For comparing with captures of an app that served events in batches.
- `set_previous_rule(PreviousRule::LatestEnd)` runs the detector with the earlier rule for previous
  bedtimes (a new period does not grow over the ones it overlaps), and no state is kept. For comparing
  with captures made under that rule. The default is `PreviousRule::Grow`.

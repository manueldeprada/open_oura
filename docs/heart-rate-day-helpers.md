# Heart rate day helpers

`oura_analysis::heart_rate` holds the two heart-rate computations behind the day views. Both are
pure and return typed results.

## Daily heart rate (`heart_rate::daily`)

Input rows are `HrRow { unix_ms, bpm, source, quality, restorative }`: the rows of
`ported::daytime_hr::awake_rows` (one to three per daytime heart-rate session, source awake),
`ported::daytime_hr::rest_rows` (five-minute night rows, source rest) and live readings.
`daily(rows, day_start_ms)` returns `DailyHr { awake, awake_30min, restorative_s }`;
`by_day(rows, newest_unix, days, day_offset_h)` returns the days that have a statistic, keyed by
local date.

- Day: local midnight to the next local midnight, both ends inclusive.
- `awake`: rows of source awake or live, no quality filter.
- `awake_30min`: 48 bins `[start, start + 30 min)` over the rows of every source. A bin's value is
  the mean of its rows that are not bad (quality bad or absent counts as bad), else the mean of all
  its rows. Empty bins are dropped, and the statistics run on the bin means.
- `Stats`: minimum (earliest of ties), maximum (latest of ties), mean, median (mean of the two middle
  values for an even count), and nearest-rank percentiles `sorted[min(floor(p / 100 * n), n - 1)]`
  for p5 and p95.
- `restorative_s`: rows flagged restorative, 5-minute windows from `max(first, day start)` to
  `last + 1 ms` plus one trailing window, 300 s per window that holds a row.

`lowest_hr` (the night's lowest heart rate) is a separate port and shares no code with these
statistics.

## Heart-rate bars (`heart_rate::bins`)

`hr_bins(events, clock, zones, minutes, days)` returns `HrBins { bins, latest }` from the decoded
rows of `bins::TAGS`. Each slot of `minutes` (a divisor of 60) on the local clock holds the 5th to
95th percentile band (`low`, `high`), the median, the true minimum and maximum, and the counts of
beats and of `hrv_event` averages.

- `green_ibi_quality_event` beats (quality 1) use `hr_bpm_strict` inside the ring's own
  `bedtime_period` windows and `hr_bpm_unflagged` outside them.
- `hrv_event` averages are placed with `oura_protocol::packed_samples`: the array ends at the
  event stamp and each element sits one `interval_min` earlier than the next.
- Values outside 30 to 240 bpm are dropped. `ibi_and_amplitude_event` is not read.
- Percentiles are nearest rank over a one-bpm histogram per slot. `latest` is the newest green-LED
  beat.

## Packed sample timing (`oura_protocol::packed_samples`)

`packed_sample_ds`, `packed_series` and `hrv_step_ds` give the ring time of each sample of a packed
event. A packet is stamped at its newest sample, so the array walks back from the stamp. Every
reader of a packed HR or HRV array uses them.

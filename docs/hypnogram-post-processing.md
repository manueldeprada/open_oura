# Hypnogram post-processing

Everything that turns a night's stage codes and signals into the hypnogram a client shows and the numbers derived from it.
Stage codes are 1 deep, 2 light, 3 REM, 4 wake, 0 unknown. All of it is pure code over rows the caller has read.

| Step | Code |
| --- | --- |
| The ring's own hypnogram from `sleep_phase_data` pages | `oura_protocol::ring_hypnogram` |
| Stages from heart rate, HRV and motion, and the deep-sleep recovery | `oura_analysis::hypnogram::signal_stager` |
| Sleep metrics and per-stage heart rate and HRV | `oura_analysis::hypnogram::metrics` |
| Majority filter, 5-minute blocks, which stagers are used as staged | `oura_analysis::hypnogram::stages` |

## The ring's hypnogram

The ring writes a sleep it has analyzed as a burst of `sleep_phase_data` pages (`0x5a`) of 52 epochs of 30 s each, numbered by the `header` byte.
`hypnogram_page` reads one page from a decoded event and `SleepWindowStatement::from_decoded` reads the `sleep_summary_1` that precedes the burst.

- **Runs.** `ring_sleep_runs` starts a new run whenever a page number does not follow the previous one.
- **Placement.** A page carries only the time at which the ring emitted it, which is the end of the analysis. Where a `sleep_summary_1` stamped up to 60 s before the burst states the window (minutes back from its stamp to the start and the end), the run takes that window. Otherwise it ends at its last page and runs back at 30 s per epoch.
- **Dropped last page.** The ring pads a final page that is mostly full and drops one that is mostly empty. A shortfall of 1 to 12 epochs against the stated window is that dropped page and is filled with wake.
- **Painting.** `ring_hypnograms` lays the runs of a night's boot epoch (wall times within 5 minutes) on the night's 30 s grid. Unstaged epochs stay 0. Unstaged epochs at either end count as wake when the window is manual, or when the gap is at most 4 epochs. The result carries the stage shares and an efficiency only when every epoch is staged.

## Signal stager

`stage_night_from_signals` estimates stages for a night with no stager output. It needs at least 120 epochs of 30 s and 12 heart rate samples between 30 and 140 bpm.

- **Onset.** The first epoch, within the first quarter of the night and at most the first 120 epochs, from which 10 consecutive epochs have motion of at most 4 s. Without one, epoch 0. Epochs before it are wake.
- **End.** Scanning back from the last epoch, over at most the final 90 epochs, the first epoch that closes 20 epochs of motion of at most 2 s ends the sleep. Without one, trailing epochs with motion of at least 4 s are trimmed. Epochs after the end are wake.
- **Arousals.** An epoch with motion of at least 8 s, or of at least 5 s with a total of at least 10 s in the 4 epochs before it and the 4 after, is wake together with its two neighbors.
- **Deep sleep, then REM.** `refine_deep_stages_with_hrv` recovers deep sleep, then REM is scored on the remaining light epochs from the 90-minute cycle phase and HRV percentiles. The result goes through the majority filter.
- **`night_from_signals`** wraps the stages in the batch entry (`source` `signals`).

`refine_deep_stages_with_hrv` also runs on a hypnogram from a model stager that has no deep epochs, when the stager lacks PPG pulse amplitude.
It changes nothing unless the night has at least 40 epochs, no deep epoch, at least 20 light and 20 asleep epochs, 6 heart rate samples between 30 and 140 bpm, and a heart rate range of at least 2 bpm.
Candidates are runs of at least 12 light epochs with motion of at most 1 s (runs over 90 minutes are cut into windows of about 45 minutes) whose midpoint lies in the first 56% of the sleep span.
A candidate is skipped when its heart rate does not fall below the mean before it or below the local 90-minute trend, or when its HRV is high (above 38 ms and 1.15 times the night's median) without a heart rate dip of 2 bpm.
Candidates are ranked by a score of position in the night, duration and heart rate dip. The best ones, with midpoints at least 110 epochs apart, are painted deep until 10.5% of the asleep epochs (at least 12) are deep.

## Metrics

`sleep_metrics(stages, in_bed_s)` returns `null` unless every epoch is 1 to 4 and at least one is asleep. The epoch length is `in_bed_s / n`.

- `sol_min`: epochs before the first asleep epoch.
- `rem_latency_min`: first REM epoch after sleep onset.
- `waso_min` and `awakenings`: wake inside the span from first to last asleep epoch. An awakening is a run of at least about 1 minute.
- `cycles`: REM periods, merging runs less than 15 minutes apart and requiring at least 3 minutes.
- `frag_index`: stage changes per hour asleep.
- `deep_first_half_pct`, `rem_first_half_pct`: share of the stage in the first half of the sleep span.

It also returns the asleep seconds. `autonomic_by_stage` maps each timestamped heart rate and HRV sample to the epoch it falls in and returns the rounded mean per stage (deep, light, REM). `aggregate_30s_to_5min` folds 30 s epochs into the 5-minute blocks of the official chart: it drops epochs outside 1 to 4, cuts windows of 10, skips windows under 5, and labels a window wake at 4 wake epochs or else the most frequent stage (ties wake, deep, REM, light). `smooth_stages` is a mode filter over a centered window; ties go to the higher stage code.

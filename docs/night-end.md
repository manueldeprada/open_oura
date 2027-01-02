# Night end: when a night can be judged

`oura_analysis::night_end` decides whether a night is over. The illness network's inputs
(`model_inputs::illness`) and the model-free symptom signs (`symptoms`) take a night only once it
is over, so the newest night they judge does not change while the wearer is still in bed.

## The ring rewrites its bedtime window

While the wearer is in bed the ring writes a new `bedtime_period` (`0x76`) every 15 minutes to a
few hours. Each one has the start of the first and a later end, and its event time is its end. Most
nights also have a second window that starts 30 s later and stops being extended after a few hours.
A `sleep_summary_1` to `_4` comes with every window, so nothing marks the last one.

On one wearer's 103 nights of 3 h or more, the gaps between
two consecutive windows of a night were:

| Percentile | Gap |
|---|---|
| 50 | 20 min |
| 90 | 67 min |
| 95 | 92 min |
| 99 | 169 min |
| max | 360 min |

Gaps of 1.5 to 6 hours occur in the middle of nights, so a night cannot be called over from the
time since its last window alone.

A reader that takes the longest window of each wake day judges a partial night after every sync
during the night: from the first window that ends after local midnight, its wake day is the coming
day. With the rule below the inputs take one value per wake day.

## The rule

Windows that overlap form one night. A night is over when either holds:

- **Up.** At least 150 steps within one hour, after the end of one of its windows and before the
  end of the next one, once the night has lasted 3 hours to that end. The steps are the
  `step_count` of the MET records (`0x50`), placed at each record's first minute.
- **Quiet.** The ring's newest record is at least 4 hours after the night's last end.

A walk between two windows of a night is steps of a wearer who then lay down again, so steps count
only up to the next window. Both tests read data that later syncs keep, so a night that is over
stays over, and the window that a later sync extends does not reopen it.

## Checks on the same wearer's data

73 nights of 3 h or more, the up test alone, varying the step threshold
(span one hour). "Early" counts nights the rule would have ended at a window before the last one;
the delay is from the last window's end to the step record that met the test.

| Steps | Early | Median delay | 90th percentile | Longest |
|---|---|---|---|---|
| 20 | 3 | 14 min | 55 min | 120 min |
| 80 | 1 (105 min before the last end) | 24 min | 71 min | 127 min |
| 100 | 0 | 29 min | 72 min | 129 min |
| 150 | 0 | 38 min | 80 min | 131 min |
| 300 | 0 | 49 min | 105 min | 171 min |

150 steps keeps a factor of two above the highest threshold that ended a night early. A fixed hour
right after the end, instead of any hour before the next window, met only 44 of 74 last windows at
300 steps and ended 19 earlier windows.

## Limits

- A wearer who takes the ring off or charges it right after waking makes no steps: the night is
  over 4 hours after its last window.
- A sleep of a summary that no ring window overlaps (the bedtime detector's own periods) is judged
  on its own end with the same tests.
- The thresholds come from one wearer.

## A night that is not all there

`night_end` decides when a night can be judged by a model that takes only finished nights.
`oura_protocol::ring_coverage::night_data` answers a different question, whether the data of a sleep
is complete: pending while the data ends within 10 minutes of the ring's last sleep-mode event, and
missing when the ring stopped or lost data while the wearer slept. `day_data` does the same for an
activity day. The thresholds are documented on the constants.

"""Per-day readiness orchestration of tools/score_daily_exact.py, as a reusable class.

`DailyScorer` carries the state kept between days: the long-term baseline (nine means and
deviations), the nights and activity days by date that the readiness histories read, and two day
counters. `step` takes one day's sleep periods and previous-day statistics and returns the sleep and
readiness outputs. The baseline of day D is `baseline_calc.baseline_calculate` applied to the baseline
of the previous scored day with the night and the previous-day statistics that day was scored with;
the first day uses the baseline given to the constructor (the cold-start baseline by default,
`DEFAULT_MEANS`/`DEFAULT_DEVS`). Every item steps with the day counter except the temperature, which
steps with the ring day counter: it equals the day counter unless `ring_setup` is given (see
`DailyScorer.__init__`).

The readiness histories are indexed by date: entry k holds the night of date
D - 1 - k (total sleep, RMSSD, highest temperature, temperature deviation) and the activity of date
D - 2 - k (distance, wear percent), zero (-32768 for a deviation) where the date has no record.

Baseline. `DailyScorer()` starts from the cold-start baseline of an empty
recovery state. `DailyScorer(means, devs)` starts from caller-given values, for example a baseline
stored from an earlier session. There is no separate bootstrap step: `baseline_calc.baseline_calculate` moves each
item by 1/2 of the gap to the day's value on days 0 to 3, 1/8 up to day 14 and 1/32 afterwards (see
`baseline_calc.baseline_calculate`), so running the scorer over a user's first nights from the default
baseline adapts it gradually. The Rust mirror is
crates/oura-analysis/src/ported/daily.rs.
"""
import math
import struct
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

sys.path.insert(0, str(Path(__file__).resolve().parent))
import baseline_calc as BC
import readiness_inputs as RI
import readiness_score as RS
import sri as SRI_STATE

SRI = 0x100 | 32
# Cold-start baseline of an empty recovery state. Items: sleep score, sleep time, resting HR, resting HR time,
# distance, vigorous minutes, sedentary minutes, temperature, HRV (8x scaled; HRV is 100 log2 RMSSD).
# The sleep-time mean is 0; `step` sets an empty one from the age (`cold_start_means`).
DEFAULT_MEANS = (720, 0, 480, 2880, 8000, 160, 3840, 29360, 4400)
DEFAULT_DEVS = (80, 360, 160, 480, 8000, 64, 1600, 400, 2000)


def sleep_time_initial_mean_x8(age, feature_27=False):
    """Initial sleep-time mean (minutes times 8) of a user of `age` years."""
    minutes = math.fma(float(age), -0.87, 468.0) if feature_27 else math.fma(float(age), -1.77, 486.0) + 20.0
    return RS.round_half_away_i32(minutes) << 3


def cold_start_means(age):
    """The day-0 means of a user of `age` years: DEFAULT_MEANS with the sleep-time mean from the age."""
    return DEFAULT_MEANS[:1] + (sleep_time_initial_mean_x8(age),) + DEFAULT_MEANS[2:]
# Temperature item written when the ring day restarts: 36.3 and 0.5 degrees, times 800 (the
# sex-corrected Gen3 default for a male user; the other defaults are 36.7 and 36.5).
TEMP_BASELINE = (29040, 400)
NO_DEVIATION = -0x8000
KEEP_DAYS = 92

CONTRIBUTORS = ("activity_balance", "last_day_activity", "last_night_sleep", "resting_hr",
                "resting_hr_time", "sleep_balance", "temperature", "hrv_balance", "sleep_regularity")


@dataclass
class DailyResult:
    sleep: RI.DailySleep                      # the sleep output for the day's periods (the printed score)
    outputs: Optional[RI.DailyOutputs]        # the daily outputs, None when the input is rejected
    readiness_score: Optional[int]
    contributors: Optional[tuple]             # the nine readiness contributors, in CONTRIBUTORS order
    temperature_deviation: Optional[int] = None        # centidegrees
    temperature_trend_deviation: Optional[int] = None  # centidegrees


class DailyScorer:
    @classmethod
    def with_baseline(cls, means, devs, **kw):
        """Start from the given nine means and deviations (8x scaled, in the item order above)."""
        return cls(means, devs, **kw)

    def __init__(self, means=DEFAULT_MEANS, devs=DEFAULT_DEVS, temp_reset=TEMP_BASELINE, track_sri=False,
                 ring_setup=None):
        """`ring_setup`: the ring's set-up time (Unix s), None when it precedes every night.
        While the previous scored day is dated on or before the set-up date (UTC) the ring day restarts
        at 0 and the temperature item is set to `temp_reset`; nights that start before the set-up time
        are left out of the temperature histories."""
        self.sri_state = SRI_STATE.SriState() if track_sri else None   # None: use the `sri` argument of step
        self.means, self.devs = list(means), list(devs)
        self.temp_reset = temp_reset
        self.ring_setup = ring_setup
        self.nights = {}    # date -> (total sleep s, rmssd, highest temp, temperature deviation)
        self.activity = {}  # date -> (distance m, wear %)
        self.last = None    # arguments of the baseline update that the previous day's data feeds
        self.day = 0
        self.ring_day = 0
        self.last_day_utc = None

    def record_activity(self, day_utc, prev_day):
        """Store an activity day's distance and wear (`step` stores the day before each scored day)."""
        wear = BC.wear_percent(prev_day[3], prev_day[5], prev_day[6], prev_day[4], prev_day[7])
        self.activity[day_utc] = (prev_day[1], wear)

    def history_for(self, day_utc):
        """The 14-entry (sleep s, distance, RMSSD, wear %) history of the day dated `day_utc`, newest first."""
        out = []
        for k in range(14):
            n = self.nights.get(day_utc - 86400 * (k + 1))
            a = self.activity.get(day_utc - 86400 * (k + 2))
            out.append((n[0] if n else 0, a[0] if a else 0, n[1] if n else 0, a[1] if a else 0))
        return out

    def step(self, day_utc, age, periods, prev_day, chrono=(0, 0), sri=SRI, history=None):
        """One day. `periods` are the day's SleepPeriod list (is_main set, total_sleep > 0),
        `prev_day` the 8 previous-day words (unused, distance, non-wear, sedentary, vigorous,
        light, moderate, resting), `day_utc` the sleep day's UTC midnight. `history` replaces the
        internal 14-day history by calendar days (indexed by date: entry k is the night
        of day D - 1 - k and the activity of day D - 2 - k, zero where there is no record); it is
        a list of 14 (sleep s, distance, RMSSD, wear %) tuples, newest first."""
        period = max(periods, key=lambda p: p.total_sleep)
        if self.sri_state is not None:
            self.sri_state.update_history((day_utc - 86400, 0), (period.start, period.tz),
                                          (period.start + period.time_in_bed, period.tz))
            sri = RS.sri_calculate(self.sri_state.rows(), True)
        ds = RI.get_daily_sleep(age, 0, 0, periods)
        if self.means[1] == 0:
            self.means[1] = sleep_time_initial_mean_x8(age)
        if self.last is not None:
            setup_day = None if self.ring_setup is None else self.ring_setup // 86400 * 86400
            reset = setup_day is not None and self.last_day_utc is not None and self.last_day_utc <= setup_day
            ring_day = 0 if reset else self.ring_day + 1
            self.means, self.devs = BC.baseline_calculate(self.means, self.devs, self.day, ring_day, age, *self.last)
            if reset:
                self.means[7], self.devs[7] = self.temp_reset
            self.ring_day = ring_day
        h = (list(history) if history is not None else self.history_for(day_utc)) + [None] * 14
        pad = lambda k, z: [x[k] if x else z for x in h[:14]]
        night = lambda k: self.nights.get(day_utc - 86400 * (k + 1))
        dev3 = [night(k)[3] if night(k) else NO_DEVIATION for k in range(3)]
        hot90 = [night(k)[2] if night(k) else 0 for k in range(90)]
        history = RI.History(dev3, hot90, pad(0, 0), pad(1, 0), pad(2, 0), pad(3, 0))
        bl = bytearray(0x38)
        for k in range(9):
            struct.pack_into("<HH", bl, 0x10 + 4 * k, self.means[k], self.devs[k])
        out = RI.daily_outputs_stateless(day_utc, 0, self.day, periods, prev_day, (0, age), history,
                                         bytes(bl), chrono, (0, 0, 0, day_utc), 0, None, sri)
        sleep_score = out.sleep.score if out else ds.score  # the day's final sleep score
        wear = BC.wear_percent(prev_day[3], prev_day[5], prev_day[6], prev_day[4], prev_day[7])
        self.last = (sleep_score, period.time_in_bed, period.total_sleep, period.lowest_hr, period.lowest_hr_time,
                     prev_day[1], prev_day[4], prev_day[3], period.highest_temp, period.rmssd,
                     prev_day[5], prev_day[6], prev_day[7])
        self.activity[day_utc - 86400] = (prev_day[1], wear)
        dev = out.readiness.temperature_deviation if out else NO_DEVIATION
        trend = out.readiness.temperature_trend_deviation if out else NO_DEVIATION
        before = self.ring_setup is not None and period.start < self.ring_setup
        self.nights[day_utc] = (period.total_sleep, period.rmssd, 0 if before else period.highest_temp,
                                NO_DEVIATION if before else dev)
        oldest = day_utc - KEEP_DAYS * 86400
        self.nights = {d: v for d, v in self.nights.items() if d >= oldest}
        self.activity = {d: v for d, v in self.activity.items() if d >= oldest}
        self.last_day_utc = day_utc
        self.day += 1
        if out is None:
            return DailyResult(ds, None, None, None)
        ro = out.readiness
        return DailyResult(ds, out, ro.score, tuple(getattr(ro, n) for n in CONTRIBUTORS),
                           None if dev == NO_DEVIATION else dev, None if trend == NO_DEVIATION else trend)

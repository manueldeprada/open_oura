# Cardiovascular age from raw PPG (`cva_ppg` → `cva_raw_ppg_data` → CVA model)

> **Models are not included in this repo.** The decrypted `cva_2_1_0.pt` (and every
> other `.pt`) is Oura's proprietary IP; it is **not committed** (gitignored under
> `notes/models/`). Run this against your own locally-decrypted copy.

When the **`cva_ppg`** feature (`CAP_CVA_PPG_SAMPLER`, id `0x0d`) is enabled, the
ring records short raw-PPG bursts overnight and emits them as **`cva_raw_ppg_data`**
events (BLE tag **`0x81`**). This is the raw photoplethysmography waveform the
cardiovascular-age (CVA) model needs — the one signal the PPG-gated models used to
be blocked on. With it captured, we can run Oura's own CVA model offline.

**Status.** `cva_1_3_0` takes raw PPG and is the supported model. `cva_2_1_5` cannot run on the ring's PPG: it takes
128-value embeddings produced by a separate model that runs only on the manufacturer's servers and is in no local file. `cva_2_1_0`
(described below) is not available. A local replacement for the embedder is an open item (below).

## Decoding tag `0x81`

The bodies of one measurement form a single delta stream. Byte `0x80` marks the next three bytes
as a signed 24-bit **absolute** ADC sample; every other byte is a signed int8 delta
from the previous sample. The Rust decoder (`oura-protocol`,
`decode_cva_raw_ppg`) now understands these absolute markers and emits
`{"ppg_samples": [...], "n": N, "absolute_markers": M}` per event.

A full measurement spans a *burst* of consecutive events **<2 s apart**: 1500
samples, 50 Hz, 30 s. A marker can be split between two events, so decode the
joined bodies of the burst and not each event alone; the generic event-body decoder
is intentionally stateless and restarts from zero for each event.

Validation that the decode is correct: the reconstructed waveform is pulsatile and
its **pulse rate matches the independent IBI-derived heart rate** (e.g. 38 bpm from
PPG peaks vs 41 bpm from IBI in the same window).

`oura_analysis::model_inputs::cva` builds the network's input from these rows (read with
`oura_store::rows::bodies`): each measurement is decoded as one stream and cut into whole
1500-sample segments from its start, the remainder is dropped, and the latest 4000 segments in
time order are kept. Both clients pass the row-major `[segments x 1500]` array to the network
unchanged.

## The models

`cva_1_3_0` takes `(ppg_segments [n, 1500], sampling_rates [n], timestamps [n], demographics [1, 4])`, with the
sampling rates all 50 (error 113 otherwise), and returns `(daily_cva, quality, variance, daily_pwv,
ppg_segment_metrics[n, 11])`. The timestamps do not change the output. `demographics` is `[sex, height_m, age,
ring_size]`.

`cva_2_1_5` (stored as `2.1.5-cva-from-emb`) takes `(embeddings [n, 128], demographics [1, 5])`. Its first stage
returns the input unchanged and the validator rejects anything but `[n, 128]` (code 112), so it cannot be fed PPG.

`cva_2_1_0`, the model the rest of this section describes, took raw PPG; it is not available, and the numbers
below are from the earlier runs with it.

### `cva_2_1_0`

```
forward(ppg_segments [n, 1500] f32, demographics [1, 5] f32)
  -> (daily_cva, quality, raw_quality, daily_pwv, ppg_segment_metrics[n, 11])
```

- **`ppg_segments`**: groups of **exactly 1500** raw samples (the app drops any
  group that isn't 1500). No filtering/normalization in the app — preprocessing is
  inside the `.pt`. Feed raw reconstructed samples.
- **`demographics` = `[sex, height_m, age_years, ring_size, weight_kg]`**, where
  **sex = −1 female / +1 male / 0 other**. These come from the user profile, not
  the ring (the ring's `user_information` event has no anthropometrics).

### Outputs
- **`daily_cva`** = **vascular age (years)**. It is *anchored to the input age* and
  adjusted by PPG morphology (age 25 → 16.0, 40 → 24.6, 60 → 38.4 on our data — i.e.
  consistently ~10–15 y younger than chronological = healthy arteries). **Pass real
  demographics for a meaningful absolute number.**
- **`daily_pwv`** = **pulse-wave velocity (m/s)**, PPG-only (~4.5 m/s on our data;
  lower = less arterial stiffness).
- `quality` / `raw_quality` = signal-quality scores; `ppg_segment_metrics` = 11
  per-segment features.

## Running it

```
python tools/run_cva_model.py [DB] --sex M --age 30 --height 1.78 --weight 75 --ring 10
```

This script feeds `[n, 1500]` segments to the model file you supply. A `cva_2_1_5` file stops at the embedding
check.

On one night (10 valid 1500-sample segments from 18 measurements) with placeholder
demographics: vascular age ≈ 18.8 y, PWV ≈ 4.5 m/s, quality 2 / raw 0.70.

## Caveats
- Absolute `daily_cva` is only meaningful with the user's real demographics.
- We segment by a 2 s event-gap heuristic; the app groups by the protobuf
  `measurementStartTimestamp` (decoded by the native lib we don't run), so a borderline
  burst could be split differently. The model still produces a stable value.
- The ring samples the PPG at 50 Hz, the rate `cva_1_3_0` requires.

## Open item: local embedder

`cva_2_1_5` needs a local replacement for the server-side embedder (PPG segment in, 128 values out) that matches its
output on ring recordings from several people, or the model file. Until then only `cva_1_3_0` is supported.

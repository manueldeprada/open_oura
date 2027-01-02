//! Input of the cardiovascular age network: raw PPG cut into segments of
//! [`CVA_PPG_SEGMENT_LEN`] samples, row-major `[segments x 1500]`.
//!
//! The rows are the `cva_raw_ppg_data` bodies (tag `0x81`). Events at most 2 s apart form one
//! measurement, decoded as one delta stream (see `oura_protocol::events::cva_ppg_measurements`).
//! Each measurement is cut into whole segments from its start and the remainder is dropped.
//! The network gets the latest [`MAX_SEGMENTS`] segments in time order.

use oura_protocol::events::{cva_ppg_measurements, CVA_PPG_SEGMENT_LEN};

/// Tag of `cva_raw_ppg_data`.
pub const TAG_PPG: u8 = 0x81;
/// Most segments passed to the network.
pub const MAX_SEGMENTS: usize = 4000;

/// Segments for the network.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inputs {
    /// Row-major `[segments x 1500]`.
    pub ppg: Vec<f32>,
    pub segments: usize,
}

/// Builds the segments from `rows` `(ring timestamp in deciseconds, body)` sorted by timestamp.
/// Empty bodies carry no samples and are skipped.
pub fn build(rows: &[(i64, Vec<u8>)]) -> Inputs {
    let events: Vec<(u32, &[u8])> =
        rows.iter().filter(|r| !r.1.is_empty()).map(|r| (r.0.clamp(0, u32::MAX as i64) as u32, r.1.as_slice())).collect();
    let mut chunks: Vec<&[i32]> = Vec::new();
    let measurements = cva_ppg_measurements(&events);
    for m in &measurements {
        chunks.extend(m.chunks_exact(CVA_PPG_SEGMENT_LEN));
    }
    let kept = &chunks[chunks.len().saturating_sub(MAX_SEGMENTS)..];
    Inputs { ppg: kept.iter().flat_map(|c| c.iter().map(|&s| s as f32)).collect(), segments: kept.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body of `n` samples: an absolute marker with `start`, then deltas of +1.
    fn body(start: i32, n: usize) -> Vec<u8> {
        let mut b = vec![0x80, start as u8, (start >> 8) as u8, (start >> 16) as u8];
        b.extend(std::iter::repeat(1u8).take(n - 1));
        b
    }

    #[test]
    fn cuts_whole_segments_and_drops_remainders() {
        // One measurement of 3100 samples in two events 1 s apart, then one 800 samples long.
        let rows = vec![(100, body(10, 1600)), (110, vec![1u8; 1500]), (500, body(-5, 800))];
        let got = build(&rows);
        assert_eq!(got.segments, 2);
        assert_eq!(got.ppg.len(), 2 * 1500);
        assert_eq!(got.ppg[0], 10.0);
        assert_eq!(got.ppg[1499], 1509.0);
        assert_eq!(got.ppg[1500], 1510.0);
    }

    #[test]
    fn a_marker_split_between_events_is_joined() {
        // The marker's last two bytes start the second event; the stream restarts at 300.
        let mut first = vec![1u8; 1000];
        first.extend([0x80, 0x2c]);
        let mut second = vec![0x01, 0x00];
        second.extend(vec![1u8; 499]);
        let got = build(&[(0, first), (10, second)]);
        assert_eq!(got.segments, 1);
        assert_eq!(got.ppg[1000], 300.0);
        assert_eq!(got.ppg[1001], 301.0);
    }

    #[test]
    fn a_gap_above_two_seconds_restarts_the_stream() {
        let rows = vec![(0, vec![1u8; 1000]), (21, body(7, 1500))];
        let got = build(&rows);
        assert_eq!(got.segments, 1);
        assert_eq!(got.ppg[0], 7.0);
    }

    #[test]
    fn keeps_the_latest_segments_in_time_order() {
        let rows: Vec<(i64, Vec<u8>)> = (0..MAX_SEGMENTS as i64 + 2).map(|i| (i * 100, body(i as i32, 1500))).collect();
        let got = build(&rows);
        assert_eq!(got.segments, MAX_SEGMENTS);
        assert_eq!(got.ppg[0], 2.0);
        assert_eq!(*got.ppg.last().unwrap(), (MAX_SEGMENTS + 1 + 1499) as f32);
    }

    #[test]
    fn no_rows_gives_no_segments() {
        assert_eq!(build(&[]), Inputs::default());
        assert_eq!(build(&[(0, Vec::new())]).segments, 0);
    }
}

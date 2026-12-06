//! Clock arithmetic, rescaling, playout mapping, and video-only fallback.

use crate::consts;

// ── Integer rescaling (av_rescale_rnd / av_rescale_q) ──

/// `a * b / c`, rounding halves away from zero (`i64::MIN` on invalid `b`/`c`).
pub(crate) fn rescale_near(a: i64, b: i64, c: i64) -> i64 {
    if c <= 0 || b < 0 {
        return i64::MIN;
    }
    let sign = if a < 0 { -1i128 } else { 1i128 };
    let v = sign * ((i128::from(a).abs() * i128::from(b) + i128::from(c) / 2) / i128::from(c));
    v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// `a * b / c` rounded away from zero for positive `a` (towards zero for negative).
pub(crate) fn rescale_up(a: i64, b: i64, c: i64) -> i64 {
    if c <= 0 || b < 0 {
        return i64::MIN;
    }
    let v = if a < 0 {
        -(((-i128::from(a)) * i128::from(b)) / i128::from(c))
    } else {
        (i128::from(a) * i128::from(b) + i128::from(c) - 1) / i128::from(c)
    };
    v.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Rescale from time base `bn/bd` to `cn/cd`, rounding halves away from zero.
pub(crate) fn rescale_q_near(a: i64, bn: i64, bd: i64, cn: i64, cd: i64) -> i64 {
    rescale_near(a, bn.saturating_mul(cd), cn.saturating_mul(bd))
}

/// Rescale from time base `bn/bd` to `cn/cd`, rounding up.
pub(crate) fn rescale_q_up(a: i64, bn: i64, bd: i64, cn: i64, cd: i64) -> i64 {
    rescale_up(a, bn.saturating_mul(cd), cn.saturating_mul(bd))
}

// ── Audio output clock ──

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClockLine {
    anchor_ns: u64,
    samples: u64,
}

impl ClockLine {
    fn next_ts(self, rate: u32) -> u64 {
        if rate == 0 {
            return self.anchor_ns;
        }
        let offset = rescale_near(self.samples as i64, 1_000_000_000, i64::from(rate));
        self.anchor_ns.wrapping_add(offset as u64)
    }
}

/// Pure sample-counter OBS audio clock (`None` until primed).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OutputClock(Option<ClockLine>);

impl OutputClock {
    /// Whether a clock line is running.
    pub fn is_primed(&self) -> bool {
        self.0.is_some()
    }

    /// Samples claimed since the clock line started.
    pub fn samples(&self) -> u64 {
        self.0.map_or(0, |line| line.samples)
    }

    /// Start a new clock line whose first sample plays at `at_ns`.
    pub fn restart(&mut self, at_ns: u64) {
        self.0 = Some(ClockLine {
            anchor_ns: at_ns,
            samples: 0,
        });
    }

    /// Stop the clock line until the next [`Self::restart`].
    pub fn stand_down(&mut self) {
        self.0 = None;
    }

    /// Timestamp the next claimed sample will carry, or `None` when unprimed.
    pub fn next_ts(&self, rate: u32) -> Option<u64> {
        self.0.map(|line| line.next_ts(rate))
    }

    /// Reserve `frames` and return the timestamp of the first of them.
    pub fn claim(&mut self, frames: u32, rate: u32) -> Option<u64> {
        let line = self.0.as_mut()?;
        let ts = line.next_ts(rate);
        line.samples += u64::from(frames);
        Some(ts)
    }
}

// ── Audio→video playout mapping ──

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Baseline {
    offset_ns: i64,
    hold_ms: i32,
    trim_moved_ns: i64,
}

/// Stream-PTS to OBS-clock playout mapping published by the audio pump.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PlayoutMapping(MappingState);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum MappingState {
    #[default]
    Empty,
    OutputOnly {
        obs_end_ns: u64,
    },
    Published {
        obs_end_ns: u64,
        pts_end_ns: i64,
        baseline: Option<Baseline>,
    },
}

impl PlayoutMapping {
    /// Record the latest chunk handed to OBS.
    pub fn publish(&mut self, obs_end_ns: u64, pts_end_ns: i64) {
        let baseline = match self.0 {
            MappingState::Published { baseline, .. } => baseline,
            MappingState::Empty | MappingState::OutputOnly { .. } => None,
        };
        self.0 = if obs_end_ns == 0 {
            MappingState::Empty
        } else if pts_end_ns > 0 {
            MappingState::Published {
                obs_end_ns,
                pts_end_ns,
                baseline,
            }
        } else {
            MappingState::OutputOnly { obs_end_ns }
        };
    }

    /// Whether any chunk has been handed to OBS since the last clear.
    pub fn has_output(&self) -> bool {
        !matches!(self.0, MappingState::Empty)
    }

    /// Whether there is a usable stream-PTS mapping.
    pub fn is_published(&self) -> bool {
        matches!(self.0, MappingState::Published { .. })
    }

    /// Latest stream end PTS (0 when absent).
    pub fn pts_end_ns(&self) -> i64 {
        match self.0 {
            MappingState::Published { pts_end_ns, .. } => pts_end_ns,
            MappingState::Empty | MappingState::OutputOnly { .. } => 0,
        }
    }

    /// Stream-PTS to OBS-clock offset (`obs_end - pts_end`).
    pub fn offset_ns(&self) -> Option<i64> {
        match self.0 {
            MappingState::Published {
                obs_end_ns,
                pts_end_ns,
                ..
            } => Some(obs_end_ns as i64 - pts_end_ns),
            MappingState::Empty | MappingState::OutputOnly { .. } => None,
        }
    }

    /// OBS time at which `pts_ns` plays (clamped to `>= 0`).
    pub fn map(&self, pts_ns: i64) -> Option<u64> {
        Some((pts_ns + self.offset_ns()?).max(0) as u64)
    }

    /// Latch the baseline for `av_drift` once a mapping is published.
    pub fn take_baseline(&mut self, hold_ms: i32) -> bool {
        let MappingState::Published {
            obs_end_ns,
            pts_end_ns,
            baseline,
        } = &mut self.0
        else {
            return false;
        };
        if baseline.is_some() {
            return false;
        }
        *baseline = Some(Baseline {
            offset_ns: *obs_end_ns as i64 - *pts_end_ns,
            hold_ms,
            trim_moved_ns: 0,
        });
        true
    }

    /// Account for the speed trim's intentional movement of the playout offset.
    pub fn note_trimmed_chunk(&mut self, stream_ns: u64, trim: f32) {
        if let MappingState::Published {
            baseline: Some(b), ..
        } = &mut self.0
        {
            let s = stream_ns as f64;
            b.trim_moved_ns += (s / (1.0 + f64::from(trim)) - s).round() as i64;
        }
    }

    /// Offset drift since baseline, net of audio hold and speed trim.
    pub fn drift_ns(&self, hold_ms: i32) -> Option<i64> {
        let MappingState::Published {
            obs_end_ns,
            pts_end_ns,
            baseline: Some(b),
        } = self.0
        else {
            return None;
        };
        let hold_moved_ns = i64::from(hold_ms - b.hold_ms) * 1_000_000;
        Some((obs_end_ns as i64 - pts_end_ns) - b.offset_ns - hold_moved_ns - b.trim_moved_ns)
    }

    /// Reset to empty.
    pub fn clear(&mut self) {
        self.0 = MappingState::Empty;
    }
}

// ── Audio & video timing helpers ──

/// Lead kept ahead of wall clock: `max(AUDIO_OUT_LEAD_MS, 3 chunks)` or 1 chunk in low-latency.
pub fn output_lead_ns(chunk_samples: i32, rate: u32, low_latency: bool) -> u64 {
    if rate == 0 || chunk_samples <= 0 {
        return if low_latency {
            0
        } else {
            consts::AUDIO_OUT_LEAD_MS as u64 * 1_000_000
        };
    }
    let chunk_ns = frames_to_ns(chunk_samples as u64, rate);
    if low_latency {
        chunk_ns
    } else {
        (consts::AUDIO_OUT_LEAD_MS as u64 * 1_000_000).max(chunk_ns * 3)
    }
}

/// Samples a packet of `duration` (stream time base) should contain at `rate`.
pub fn expected_samples(duration: i64, tb_num: i32, tb_den: i32, rate: u32, fallback: i32) -> i32 {
    if duration <= 0 || rate == 0 || tb_den <= 0 {
        return fallback;
    }
    let expected = rescale_q_near(
        duration,
        i64::from(tb_num),
        i64::from(tb_den),
        1,
        i64::from(rate),
    );
    if (1..=i64::from(i32::MAX)).contains(&expected) {
        expected as i32
    } else {
        fallback
    }
}

/// `expected - actual` clamped to `±AUDIO_SOFT_COMPENSATION_MAX_SAMPLES`, or 0 outside.
pub fn soft_compensation_samples(expected: i32, actual: i32) -> i32 {
    let delta = expected - actual;
    if delta.abs() <= consts::AUDIO_SOFT_COMPENSATION_MAX_SAMPLES {
        delta
    } else {
        0
    }
}

/// Fill required before buffered playback primes: `target + lead` (ms).
pub fn prime_threshold_ms(target_ms: i32, lead_ns: u64) -> i32 {
    target_ms + (lead_ns / 1_000_000) as i32
}

/// One-chunk cushion low-latency mode keeps under the audio hold (ms).
pub fn low_latency_cushion_ms(chunk_samples: i32, rate: u32) -> i32 {
    if rate == 0 || chunk_samples <= 0 {
        return 0;
    }
    (frames_to_ns(chunk_samples as u64, rate) / 1_000_000) as i32
}

/// Single post-prime read size that centres the chunk-quantised dither on `target_frames`.
pub fn aligning_read_frames(fill_frames: i64, target_frames: i64, base_frames: i32) -> i32 {
    if base_frames <= 0 || fill_frames <= 0 {
        return base_frames;
    }
    let base = i64::from(base_frames);
    let delta = (fill_frames - target_frames - base / 2).rem_euclid(base);
    if delta == 0 {
        return base_frames;
    }
    if delta * 2 >= base {
        delta as i32
    } else {
        (delta + base) as i32
    }
}

/// Nanoseconds for `frames` at `rate` (truncating integer division).
pub fn frames_to_ns(frames: u64, rate: u32) -> u64 {
    if rate == 0 {
        return 0;
    }
    (u128::from(frames) * 1_000_000_000 / u128::from(rate)) as u64
}

/// Rate limit: returns `true` and updates `last` unless less than `interval` elapsed.
pub fn throttle(last: &mut u64, now: u64, interval: u64) -> bool {
    if *last != 0 && now.wrapping_sub(*last) < interval {
        return false;
    }
    *last = now;
    true
}

/// Video-only fallback anchor: clamps drift past `±500 ms`.
pub fn fallback_anchor(pts_ns: i64, pts_base_ns: i64, sys_base_ns: u64, now_ns: u64) -> u64 {
    let computed = sys_base_ns.wrapping_add((pts_ns - pts_base_ns) as u64);
    let drift = computed as i64 - now_ns as i64;
    if drift < -consts::VIDEO_TS_CLAMP_NS {
        now_ns
    } else if drift > consts::VIDEO_TS_CLAMP_NS {
        now_ns + consts::VIDEO_TS_CAP_NS
    } else {
        computed
    }
}

/// 1/8 EMA of decoded video PTS deltas within `[4 ms, 100 ms]`.
pub fn interval_ema(prev_ns: i64, delta_ns: i64) -> i64 {
    if !(consts::VIDEO_INTERVAL_MIN_NS..=consts::VIDEO_INTERVAL_MAX_NS).contains(&delta_ns) {
        return prev_ns;
    }
    if prev_ns == 0 {
        delta_ns
    } else {
        prev_ns + (delta_ns - prev_ns) / 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_clock_is_strictly_contiguous() {
        let mut clock = OutputClock::default();
        assert!(!clock.is_primed());
        assert_eq!(clock.next_ts(48_000), None);
        clock.restart(1_000_000_000);
        assert_eq!(clock.claim(960, 48_000), Some(1_000_000_000));
        assert_eq!(clock.claim(960, 48_000), Some(1_020_000_000));
        clock.stand_down();
        assert!(!clock.is_primed());
    }

    #[test]
    fn playout_mapping_tracks_drift_net_of_hold_and_trim() {
        let mut m = PlayoutMapping::default();
        m.publish(3_000_000_000, 10_000_000_000);
        assert_eq!(m.map(10_016_000_000), Some(3_016_000_000));
        assert!(m.take_baseline(100));
        m.publish(3_200_000_000, 10_000_000_000);
        assert_eq!(m.drift_ns(300), Some(0));
        m.clear();
        assert_eq!(m, PlayoutMapping::default());
    }

    #[test]
    fn aligning_read_centres_dither_across_targets() {
        for base in [960, 1024] {
            for target_ms in [20, 120, 500, 8000] {
                let target = target_ms * 48;
                for extra in 0..i64::from(base) {
                    let fill = target + 4 * i64::from(base) + extra;
                    let read = aligning_read_frames(fill, target, base);
                    assert!((base / 2..=base * 3 / 2).contains(&read));
                    assert_eq!(
                        (fill - i64::from(read) - target).rem_euclid(i64::from(base)),
                        i64::from(base) / 2
                    );
                }
            }
        }
    }

    #[test]
    fn fallback_and_interval_ema_clamp_outliers() {
        let now = 10_000_000_000u64;
        assert_eq!(fallback_anchor(0, 600_000_000, now, now), now);
        assert_eq!(
            fallback_anchor(600_000_000, 0, now, now),
            now + consts::VIDEO_TS_CAP_NS
        );
        assert_eq!(interval_ema(16_666_666, 2_000_000_000), 16_666_666);
        assert_eq!(interval_ema(0, 16_666_666), 16_666_666);
    }
}

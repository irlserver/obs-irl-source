//! Typed clock domains (`ObsNs`, `AvUs`, `PtsNs`), integer rescaling,
//! audio output clock, playout mapping, and video fallback timing.

use crate::consts;

// ── Clock domain newtypes (zero-cost, impossible to mix) ──

/// OBS monotonic clock timestamp (`os_gettime_ns`, nanoseconds).
#[must_use]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct ObsNs(pub u64);

impl ObsNs {
    /// Raw nanosecond value.
    pub const fn as_ns(self) -> u64 {
        self.0
    }

    /// Milliseconds (truncating).
    pub const fn as_ms(self) -> u64 {
        self.0 / 1_000_000
    }

    /// Saturated elapsed nanoseconds since `earlier`.
    pub const fn saturating_sub(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }

    /// Signed difference `self - other` (ns).
    pub const fn delta_ns(self, other: Self) -> i64 {
        self.0 as i64 - other.0 as i64
    }

    /// Advance by `ns` nanoseconds.
    pub const fn add_ns(self, ns: u64) -> Self {
        Self(self.0.wrapping_add(ns))
    }

    /// Rewind by `ns` nanoseconds (saturating at 0).
    pub const fn sub_ns(self, ns: u64) -> Self {
        Self(self.0.saturating_sub(ns))
    }

    /// Offset `self - pts` as a stream-to-OBS mapping offset (ns).
    pub const fn offset_from_pts(self, pts: PtsNs) -> i64 {
        self.0 as i64 - pts.0
    }
}

/// FFmpeg monotonic clock timestamp (`av_gettime`, microseconds).
#[must_use]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct AvUs(pub u64);

impl AvUs {
    /// Raw microsecond value.
    pub const fn as_us(self) -> u64 {
        self.0
    }

    /// Checked elapsed microseconds since `earlier`.
    pub const fn checked_sub(self, earlier: Self) -> Option<u64> {
        self.0.checked_sub(earlier.0)
    }

    /// Saturated elapsed microseconds since `earlier`.
    pub const fn saturating_sub(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }

    /// Advance by `us` microseconds.
    pub const fn add_us(self, us: u64) -> Self {
        Self(self.0.saturating_add(us))
    }
}

/// Stream media presentation or decode timestamp (nanoseconds).
#[must_use]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct PtsNs(pub i64);

impl PtsNs {
    /// Raw nanosecond value.
    pub const fn as_ns(self) -> i64 {
        self.0
    }

    /// Signed difference `self - other` (ns).
    pub const fn delta_ns(self, other: Self) -> i64 {
        self.0 - other.0
    }

    /// Shift by signed `ns` nanoseconds.
    pub const fn add_ns(self, ns: i64) -> Self {
        Self(self.0 + ns)
    }

    /// Map into OBS time by adding a playout `offset_ns` (clamped to `>= 0`).
    pub fn with_offset(self, offset_ns: i64) -> ObsNs {
        ObsNs((self.0 + offset_ns).max(0) as u64)
    }
}

// ── Integer rescaling (av_rescale_rnd / av_rescale_q) ──

/// `a * b / c`, rounding halves away from zero (`i64::MIN` on invalid `b`/`c`).
pub(crate) fn rescale_near(a: i64, b: i64, c: i64) -> i64 {
    if c <= 0 || b < 0 {
        return i64::MIN;
    }
    if a >= 0
        && let Some(prod) = a.checked_mul(b)
        && let Some(num) = prod.checked_add(c / 2)
    {
        return num / c;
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
    anchor: ObsNs,
    samples: u64,
}

impl ClockLine {
    fn next_ts(self, rate: u32) -> ObsNs {
        if rate == 0 {
            return self.anchor;
        }
        let offset = rescale_near(self.samples as i64, 1_000_000_000, i64::from(rate));
        self.anchor.add_ns(offset as u64)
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

    /// Start a new clock line whose first sample plays at `at`.
    pub fn restart(&mut self, at: ObsNs) {
        self.0 = Some(ClockLine {
            anchor: at,
            samples: 0,
        });
    }

    /// Stop the clock line until the next [`Self::restart`].
    pub fn stand_down(&mut self) {
        self.0 = None;
    }

    /// Timestamp the next claimed sample will carry, or `None` when unprimed.
    pub fn next_ts(&self, rate: u32) -> Option<ObsNs> {
        self.0.map(|line| line.next_ts(rate))
    }

    /// Reserve `frames` and return the timestamp of the first of them.
    pub fn claim(&mut self, frames: u32, rate: u32) -> Option<ObsNs> {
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
        obs_end: ObsNs,
    },
    Published {
        obs_end: ObsNs,
        pts_end: PtsNs,
        baseline: Option<Baseline>,
    },
}

impl PlayoutMapping {
    /// Record the latest chunk handed to OBS.
    pub fn publish(&mut self, obs_end: ObsNs, pts_end: PtsNs) {
        let baseline = match self.0 {
            MappingState::Published { baseline, .. } => baseline,
            MappingState::Empty | MappingState::OutputOnly { .. } => None,
        };
        self.0 = if obs_end.0 == 0 {
            MappingState::Empty
        } else if pts_end.0 > 0 {
            MappingState::Published {
                obs_end,
                pts_end,
                baseline,
            }
        } else {
            MappingState::OutputOnly { obs_end }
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

    /// Latest stream end PTS (`PtsNs(0)` when absent).
    pub fn pts_end(&self) -> PtsNs {
        match self.0 {
            MappingState::Published { pts_end, .. } => pts_end,
            MappingState::Empty | MappingState::OutputOnly { .. } => PtsNs(0),
        }
    }

    /// Stream-PTS to OBS-clock offset (`obs_end - pts_end`).
    pub fn offset_ns(&self) -> Option<i64> {
        match self.0 {
            MappingState::Published {
                obs_end, pts_end, ..
            } => Some(obs_end.offset_from_pts(pts_end)),
            MappingState::Empty | MappingState::OutputOnly { .. } => None,
        }
    }

    /// OBS time at which `pts` plays (clamped to `>= 0`).
    pub fn map(&self, pts: PtsNs) -> Option<ObsNs> {
        Some(pts.with_offset(self.offset_ns()?))
    }

    /// Latch the baseline for `av_drift` once a mapping is published.
    pub fn take_baseline(&mut self, hold_ms: i32) -> bool {
        let MappingState::Published {
            obs_end,
            pts_end,
            baseline,
        } = &mut self.0
        else {
            return false;
        };
        if baseline.is_some() {
            return false;
        }
        *baseline = Some(Baseline {
            offset_ns: obs_end.offset_from_pts(*pts_end),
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
            obs_end,
            pts_end,
            baseline: Some(b),
        } = self.0
        else {
            return None;
        };
        let hold_moved_ns = i64::from(hold_ms - b.hold_ms) * 1_000_000;
        Some(obs_end.offset_from_pts(pts_end) - b.offset_ns - hold_moved_ns - b.trim_moved_ns)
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
    if let Some(num) = frames.checked_mul(1_000_000_000) {
        return num / u64::from(rate);
    }
    (u128::from(frames) * 1_000_000_000 / u128::from(rate)) as u64
}

/// FFmpeg-domain rate limit: returns `true` and updates `last` unless less than `interval_us` elapsed.
pub fn throttle(last: &mut Option<AvUs>, now: AvUs, interval_us: u64) -> bool {
    if let Some(prev) = *last
        && now.saturating_sub(prev) < interval_us
    {
        return false;
    }
    *last = Some(now);
    true
}

/// Video-only fallback anchor: clamps drift past `±500 ms`.
pub fn fallback_anchor(pts: PtsNs, pts_base: PtsNs, sys_base: ObsNs, now: ObsNs) -> ObsNs {
    let computed = sys_base.add_ns(pts.delta_ns(pts_base) as u64);
    let drift = computed.delta_ns(now);
    if drift < -consts::VIDEO_TS_CLAMP_NS {
        now
    } else if drift > consts::VIDEO_TS_CLAMP_NS {
        now.add_ns(consts::VIDEO_TS_CAP_NS)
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
        clock.restart(ObsNs(1_000_000_000));
        assert_eq!(clock.claim(960, 48_000), Some(ObsNs(1_000_000_000)));
        assert_eq!(clock.claim(960, 48_000), Some(ObsNs(1_020_000_000)));
        clock.stand_down();
        assert!(!clock.is_primed());
    }

    #[test]
    fn playout_mapping_tracks_drift_net_of_hold_and_trim() {
        let mut m = PlayoutMapping::default();
        m.publish(ObsNs(3_000_000_000), PtsNs(10_000_000_000));
        assert_eq!(m.map(PtsNs(10_016_000_000)), Some(ObsNs(3_016_000_000)));
        assert!(m.take_baseline(100));
        m.publish(ObsNs(3_200_000_000), PtsNs(10_000_000_000));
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
        let now = ObsNs(10_000_000_000);
        assert_eq!(fallback_anchor(PtsNs(0), PtsNs(600_000_000), now, now), now);
        assert_eq!(
            fallback_anchor(PtsNs(600_000_000), PtsNs(0), now, now),
            now.add_ns(consts::VIDEO_TS_CAP_NS)
        );
        assert_eq!(interval_ema(0, 16_666_667), 16_666_667);
        assert_eq!(interval_ema(16_666_667, 500_000_000), 16_666_667);
    }
}

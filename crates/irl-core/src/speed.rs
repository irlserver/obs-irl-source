//! Playback-speed PI controller, fractional sample carry, and stuck-drain watch.

use crate::config::Watermarks;
use crate::consts;

/// Margin from the speed ceiling/floor treated as saturated for anti-windup
/// and stuck-drain detection.
const SPEED_SATURATION_EPS: f32 = 0.0005;
use crate::timing::AvUs;

/// Drain ceiling for a Catch-Up Speed setting, clamped to the slider's range.
pub fn catchup_speed_max(catchup_percent: i32) -> f32 {
    let pct = catchup_percent.clamp(consts::CATCHUP_PERCENT_MIN, consts::CATCHUP_PERCENT_MAX);
    1.0 + pct as f32 / 100.0
}

/// Active regulation mode for one speed-controller cycle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpeedMode {
    /// Adaptive Latency Control off: speed stays pinned at 1.0 and trim resets.
    Disabled,
    /// Low Latency Audio: ramp is clamped to the deadband slope so only the
    /// integral trim follows the sender's clock.
    LowLatency {
        /// Target fill (cushion + audio hold, ms).
        target_ms: i32,
    },
    /// Buffered mode: full asymmetric PI loop over `wm`.
    Buffered {
        /// Live watermarks.
        wm: Watermarks,
        /// Drain ceiling from [`catchup_speed_max`].
        max_speed: f32,
    },
}

/// Non-level inputs to one speed-controller cycle.
#[derive(Debug, Clone, Copy)]
pub struct SpeedInputs {
    /// Regulation mode.
    pub mode: SpeedMode,
    /// FFmpeg `av_gettime` microseconds, for the trim's dt.
    pub now_us: AvUs,
    /// Concealment or post-reset recovery is active (do not integrate into trim).
    pub recovery_active: bool,
}

/// Integral term that removes standing level error from sender clock drift.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpeedTrim {
    value: f32,
    last_us: Option<AvUs>,
}

impl SpeedTrim {
    /// A trim that has learned nothing.
    pub const fn new() -> Self {
        Self {
            value: 0.0,
            last_us: None,
        }
    }

    /// Learned offset from 1.0 (e.g. `0.003` is `+0.3%`).
    pub fn value(&self) -> f32 {
        self.value
    }

    /// Forget the sender.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    fn update(&mut self, err_ms: i32, ramp: f32, max_speed: f32, inp: &SpeedInputs) {
        let prev_us = self.last_us.replace(inp.now_us);
        let Some(elapsed_us) = prev_us.and_then(|prev| inp.now_us.checked_sub(prev)) else {
            return;
        };
        if elapsed_us == 0
            || elapsed_us > consts::AUDIO_SPEED_TRIM_MAX_DT_US
            || inp.recovery_active
            || err_ms.abs() > consts::AUDIO_SPEED_TRIM_ERR_WINDOW_MS
        {
            return;
        }

        let step = consts::AUDIO_SPEED_TRIM_GAIN
            * (err_ms as f64 / 1000.0)
            * (elapsed_us as f64 / 1_000_000.0);

        // Anti-windup on the issued command (`ramp + trim`).
        let command = ramp + self.value;
        let saturated = (command >= max_speed - SPEED_SATURATION_EPS && step > 0.0)
            || (command <= consts::AUDIO_SPEED_MIN + SPEED_SATURATION_EPS && step < 0.0);
        if saturated {
            return;
        }

        let max = consts::AUDIO_SPEED_TRIM_MAX as f64;
        self.value = (self.value as f64 + step).clamp(-max, max) as f32;
    }
}

/// Asymmetric PI playback-speed controller.
#[derive(Debug, Clone)]
pub struct SpeedController {
    current: f32,
    level: Option<f32>,
}

impl SpeedController {
    /// Starts at 1.0 with an unseeded level EMA.
    pub fn new() -> Self {
        Self {
            current: 1.0,
            level: None,
        }
    }

    /// Advance one pump cycle and return the smoothed speed.
    pub fn update(&mut self, fill_ms: i32, trim: &mut SpeedTrim, inp: SpeedInputs) -> f32 {
        if matches!(inp.mode, SpeedMode::Disabled) {
            self.current = 1.0;
            trim.reset();
            return 1.0;
        }
        let smooth = self.smooth_level(fill_ms);
        let (target_ms, ramp, max_speed) = match inp.mode {
            SpeedMode::Disabled => unreachable!(),
            SpeedMode::LowLatency { target_ms } => {
                let slope = consts::AUDIO_SPEED_DEADBAND_SLOPE;
                let ramp = Self::deadband_slope(smooth, target_ms).clamp(1.0 - slope, 1.0 + slope);
                (target_ms, ramp, 1.0 + slope + consts::AUDIO_SPEED_TRIM_MAX)
            }
            SpeedMode::Buffered { wm, max_speed } => {
                (wm.target_ms, Self::ramp(smooth, wm, max_speed), max_speed)
            }
        };

        trim.update(smooth - target_ms, ramp, max_speed, &inp);

        let target_speed = ramp + trim.value();
        self.current += (target_speed - self.current) * consts::AUDIO_SPEED_SMOOTHING;
        self.current = self.current.clamp(consts::AUDIO_SPEED_MIN, max_speed);
        self.current
    }

    fn smooth_level(&mut self, fill_ms: i32) -> i32 {
        let level = self.level.get_or_insert(fill_ms as f32);
        *level += (fill_ms as f32 - *level) * consts::AUDIO_SPEED_LEVEL_SMOOTHING;
        level.round() as i32
    }

    fn deadband_slope(fill_ms: i32, target_ms: i32) -> f32 {
        1.0 + consts::AUDIO_SPEED_DEADBAND_SLOPE * (fill_ms - target_ms) as f32
            / consts::AUDIO_SPEED_DEADBAND_MS as f32
    }

    fn ramp(fill_ms: i32, wm: Watermarks, max_speed: f32) -> f32 {
        let low_edge = wm.target_ms - consts::AUDIO_SPEED_DEADBAND_MS;
        let high_edge = wm.target_ms + consts::AUDIO_SPEED_DEADBAND_MS;
        if fill_ms < low_edge {
            let t = ramp_fraction(low_edge - fill_ms, low_edge - wm.min_ms);
            let edge = 1.0 - consts::AUDIO_SPEED_DEADBAND_SLOPE;
            edge - (edge - consts::AUDIO_SPEED_MIN) * t
        } else if fill_ms > high_edge {
            let t = ramp_fraction(fill_ms - high_edge, wm.max_ms - high_edge);
            let edge = 1.0 + consts::AUDIO_SPEED_DEADBAND_SLOPE;
            edge + (max_speed - edge) * t
        } else {
            Self::deadband_slope(fill_ms, wm.target_ms)
        }
    }

    /// Current smoothed speed.
    pub fn current(&self) -> f32 {
        self.current
    }

    /// Reset to 1.0 (reconnect). Does not touch `SpeedTrim`.
    pub fn reset(&mut self) {
        self.current = 1.0;
        self.level = None;
    }
}

impl Default for SpeedController {
    fn default() -> Self {
        Self::new()
    }
}

fn ramp_fraction(excess: i32, span: i32) -> f32 {
    if span > 0 {
        (excess as f32 / span as f32).min(1.0)
    } else {
        1.0
    }
}

/// Fractional output-sample debt carried between chunks so sub-0.1% speed
/// requests are exact in the long run.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpeedCarry {
    frac: f64,
}

impl SpeedCarry {
    /// Zero debt.
    pub const fn new() -> Self {
        Self { frac: 0.0 }
    }

    /// Forget accumulated debt.
    pub fn reset(&mut self) {
        self.frac = 0.0;
    }

    /// Output frames to ask swresample for, given `in_frames` and `speed`.
    pub fn output_frames(&mut self, in_frames: i32, speed: f32) -> i32 {
        let want = f64::from(in_frames) / f64::from(speed) + self.frac;
        let desired = ((want + 0.5) as i32).max(1);
        self.frac = (want - f64::from(desired)).clamp(-1.0, 1.0);
        desired
    }
}

/// A drain stuck at full authority without progress for 20 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StuckReport {
    /// Fill when the watch started (ms).
    pub start_fill_ms: i32,
    /// Fill now (ms).
    pub fill_ms: i32,
    /// Seconds stuck.
    pub stuck_s: u64,
}

#[derive(Debug, Clone, Copy)]
struct StuckState {
    since_us: AvUs,
    fill_ms: i32,
    last_warn_us: Option<AvUs>,
}

/// Inputs for one [`DrainWatch::observe`] cycle.
#[derive(Debug, Clone, Copy)]
pub struct DrainSample {
    /// Current buffer fill (ms).
    pub fill_ms: i32,
    /// Target buffer fill (ms).
    pub target_ms: i32,
    /// Active playback speed.
    pub speed: f32,
    /// Drain ceiling (`catchup_speed_max`).
    pub max_speed: f32,
    /// FFmpeg `av_gettime` timestamp (µs).
    pub now_us: AvUs,
}

/// Detects an unwinnable drain (sender faster than Catch-Up Speed).
#[derive(Debug, Clone, Default)]
pub struct DrainWatch(Option<StuckState>);

impl DrainWatch {
    /// Observe one cycle; returns a report at most once per 20 s while stuck.
    pub fn observe(&mut self, s: DrainSample) -> Option<StuckReport> {
        let at_max = s.speed >= s.max_speed - SPEED_SATURATION_EPS
            && s.fill_ms > s.target_ms + consts::AUDIO_SPEED_DEADBAND_MS;
        if !at_max {
            self.0 = None;
            return None;
        }
        let state = self.0.get_or_insert(StuckState {
            since_us: s.now_us,
            fill_ms: s.fill_ms,
            last_warn_us: None,
        });
        if s.fill_ms <= state.fill_ms - consts::AUDIO_DRAIN_STUCK_PROGRESS_MS {
            state.since_us = s.now_us;
            state.fill_ms = s.fill_ms;
            return None;
        }
        let elapsed_us = s.now_us.saturating_sub(state.since_us);
        if elapsed_us < consts::AUDIO_DRAIN_STUCK_US {
            return None;
        }
        if state
            .last_warn_us
            .is_some_and(|w| s.now_us.saturating_sub(w) < consts::AUDIO_DRAIN_STUCK_US)
        {
            return None;
        }
        state.last_warn_us = Some(s.now_us);
        Some(StuckReport {
            start_fill_ms: state.fill_ms,
            fill_ms: s.fill_ms,
            stuck_s: elapsed_us / 1_000_000,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT_US: u64 = 21_333;
    const T0: u64 = 1_700_000 * 1_000_000;

    fn buffered(target_ms: i32, now_us: u64, recovery_active: bool) -> SpeedInputs {
        SpeedInputs {
            mode: SpeedMode::Buffered {
                wm: Watermarks::derive(target_ms),
                max_speed: catchup_speed_max(consts::DEFAULT_CATCHUP_PERCENT as i32),
            },
            now_us: AvUs(now_us),
            recovery_active,
        }
    }

    #[test]
    fn the_loop_settles_rather_than_limit_cycling() {
        let mut ctrl = SpeedController::new();
        let mut trim = SpeedTrim::new();
        let mut fill = 120.0f64;
        let dt = DT_US as f64 / 1e6;
        let mut min_tail = f64::MAX;
        let mut max_tail = f64::MIN;
        for step in 0..18_000u64 {
            let speed = ctrl.update(
                fill as i32,
                &mut trim,
                buffered(120, T0 + step * DT_US, false),
            );
            fill = (fill + (1.003 - f64::from(speed)) * dt * 1000.0).max(0.0);
            if step > 14_000 {
                min_tail = min_tail.min(fill);
                max_tail = max_tail.max(fill);
            }
        }
        assert!(
            max_tail - min_tail < 2.0,
            "limit-cycled: {min_tail}..{max_tail}"
        );
        assert!(
            (trim.value() - 0.003).abs() < 0.0005,
            "trim={}",
            trim.value()
        );
    }

    #[test]
    fn naive_rounding_would_fail_that_test() {
        let mut carry = SpeedCarry::new();
        let mut out_total = 0i64;
        let chunks = 2000;
        for _ in 0..chunks {
            out_total += i64::from(carry.output_frames(1024, 1.0002));
        }
        let applied = (chunks * 1024) as f64 / out_total as f64;
        assert!((applied - 1.0002).abs() < 1e-5, "applied={applied}");
    }

    #[test]
    fn disabled_mode_pins_and_resets_trim() {
        let mut ctrl = SpeedController::new();
        let mut trim = SpeedTrim::new();
        for step in 0..500u64 {
            ctrl.update(150, &mut trim, buffered(120, T0 + step * DT_US, false));
        }
        assert!(trim.value() > 0.0);
        let speed = ctrl.update(
            150,
            &mut trim,
            SpeedInputs {
                mode: SpeedMode::Disabled,
                now_us: AvUs(T0 + 500 * DT_US),
                recovery_active: false,
            },
        );
        assert!((speed - 1.0).abs() < 1e-6);
        assert!(trim.value().abs() < 1e-6);
    }

    #[test]
    fn drain_watch_reports_only_when_stuck() {
        let mut watch = DrainWatch::default();
        let sample = |now_us| DrainSample {
            fill_ms: 500,
            target_ms: 120,
            speed: 1.05,
            max_speed: 1.05,
            now_us: AvUs(now_us),
        };
        assert_eq!(watch.observe(sample(T0)), None);
        assert_eq!(watch.observe(sample(T0 + 19_000_000)), None);
        let report = watch.observe(sample(T0 + 20_000_000)).unwrap();
        assert_eq!(report.stuck_s, 20);
        assert_eq!(watch.observe(sample(T0 + 25_000_000)), None);
    }
}

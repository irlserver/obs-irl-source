//! Every tuning constant of the plugin, in one place.

/// The source id registered with OBS; also what the websocket vendor matches.
pub const SOURCE_ID: &str = "irl_source";
/// obs-websocket vendor name.
pub const VENDOR_NAME: &str = "obs-irl-source";
/// Version of the vendor request API this plugin serves.
pub const VENDOR_API_VERSION: i64 = 1;

// ── Settings defaults & bounds ──

/// Seconds between reconnect attempts (default / min / max).
pub const DEFAULT_RECONNECT_DELAY_S: i64 = 2;
/// Reconnect delay lower bound (s).
pub const RECONNECT_DELAY_MIN_S: i32 = 1;
/// Reconnect delay upper bound (s).
pub const RECONNECT_DELAY_MAX_S: i32 = 60;
/// Transport receive buffer handed to FFmpeg (`buffer_size` / `recv_buffer_size`).
pub const NETWORK_BUFFER_MB: i64 = 2;
/// Target jitter buffer fill default (ms).
pub const DEFAULT_BUFFER_TARGET_MS: i64 = 120;
/// Target buffer floor (ms).
pub const BUFFER_TARGET_MIN_MS: i32 = 20;
/// Target buffer ceiling (ms).
pub const BUFFER_TARGET_MAX_MS: i32 = 8000;
/// Target buffer UI step (ms).
pub const BUFFER_TARGET_STEP_MS: i32 = 10;
/// Adaptive latency control default.
pub const DEFAULT_ADAPTIVE_SPEED: bool = true;
/// Catch-up (drain) speed authority default (%).
pub const DEFAULT_CATCHUP_PERCENT: i64 = 5;
/// Catch-up speed floor (%).
pub const CATCHUP_PERCENT_MIN: i32 = 2;
/// Catch-up speed ceiling (%).
pub const CATCHUP_PERCENT_MAX: i32 = 15;
/// Wait for the first keyframe before showing video.
pub const DEFAULT_WAIT_FOR_KEYFRAME: bool = true;
/// Low-latency (unbuffered) audio mode default.
pub const DEFAULT_LOW_LATENCY_AUDIO: bool = false;
/// Close the stream when the source is hidden/inactive.
pub const DEFAULT_CLOSE_WHEN_INACTIVE: bool = false;
/// Show nothing when the stream ends.
pub const DEFAULT_CLEAR_ON_DISCONNECT: bool = true;

// ── Buffer watermark derivation ──

/// `min = max(target / MIN_DIVISOR, MIN_FLOOR)`.
pub const BUFFER_MIN_DIVISOR: i64 = 2;
/// Floor for the derived minimum watermark (ms).
pub const BUFFER_MIN_FLOOR_MS: i64 = 20;
/// `max = target + MAX_EXTRA` (ms).
pub const BUFFER_MAX_EXTRA_MS: i64 = 200;
/// Ring capacity is this many times `buffer_max_ms`.
pub const BUFFER_CAPACITY_MULTIPLIER: i64 = 4;

// ── PTS repair ──

/// Below this gap the PTS is interpolated (decoder wobble, ms).
pub const SMALL_GAP_MS: i32 = 70;
/// At or above this gap the timeline is reset (ms).
pub const LARGE_GAP_MS: i32 = 2000;
/// Consecutive identical small repairs before entering relock.
pub const PTS_SMALL_GAP_RELOCK_COUNT: i32 = 8;
/// Tolerance for treating two small gaps as identical (ms).
pub const PTS_SMALL_GAP_TOLERANCE_MS: i32 = 2;
/// Slew per frame while relocking (ms).
pub const PTS_RELOCK_STEP_MS: i32 = 2;

// ── Audio output & speed controller ──

/// Fade on disconnect/reconnect (ms).
pub const FADE_DURATION_MS: i32 = 50;
/// Decoded audio discarded at startup to skip decoder warm-up artifacts (ms).
pub const STARTUP_AUDIO_WARMUP_MS: i32 = 150;
/// Above this fill the receiver pauses reading so the transport buffers (ms).
pub const BLEED_PACE_FILL_MS: i32 = 1000;
/// Recovery hold after an underrun (µs).
pub const AUDIO_RECOVERY_HOLD_US: u64 = 1_500_000;
/// Recovery hold after an audio decoder flush or timeline reset (µs).
pub const AUDIO_RESET_RECOVERY_HOLD_US: u64 = 2_500_000;
/// Packet-level keyframe gate timeout (µs).
pub const VIDEO_PKT_GATE_TIMEOUT_US: u64 = 5_000_000;
/// Hidden pre-prime backlog trim trigger above target (ms).
pub const AUDIO_TRIM_TRIGGER_MS: i32 = 90;
/// Concealment / splice fade duration (ms).
pub const AUDIO_CONCEAL_FADE_MS: i32 = 8;
/// Minimum lead of queued audio ahead of wall clock (ms).
pub const AUDIO_OUT_LEAD_MS: i32 = 80;
/// Output clock lag past which the clock line is restarted (ms).
pub const AUDIO_OUT_MAX_LAG_MS: i64 = 150;
/// Slowest playback speed (buffer building).
pub const AUDIO_SPEED_MIN: f32 = 0.98;
/// Fill deadband around target where the ramp is gently sloped (ms).
pub const AUDIO_SPEED_DEADBAND_MS: i32 = 20;
/// EMA factor applied to the speed command per pump cycle.
pub const AUDIO_SPEED_SMOOTHING: f32 = 0.05;
/// EMA factor applied to the buffer level (~2.5 s at 20 ms chunks).
pub const AUDIO_SPEED_LEVEL_SMOOTHING: f32 = 0.008;
/// Speed at the edge of the deadband (damps the integral trim).
pub const AUDIO_SPEED_DEADBAND_SLOPE: f32 = 0.002;
/// Integral gain of the speed trim (1/s²).
pub const AUDIO_SPEED_TRIM_GAIN: f64 = 0.0025;
/// Maximum integral trim authority (±1%).
pub const AUDIO_SPEED_TRIM_MAX: f32 = 0.01;
/// Error window within which the trim integrates (ms).
pub const AUDIO_SPEED_TRIM_ERR_WINDOW_MS: i32 = 3 * AUDIO_SPEED_DEADBAND_MS;
/// Cycle dt ceiling above which trim integration is skipped (µs).
pub const AUDIO_SPEED_TRIM_MAX_DT_US: u64 = 1_000_000;
/// Low-latency mode backlog cut ceiling (ms).
pub const AUDIO_LL_MAX_FILL_MS: i32 = 100;
/// Unwinnable-drain warning threshold (µs).
pub const AUDIO_DRAIN_STUCK_US: u64 = 20_000_000;
/// Progress that resets the stuck-drain watch (ms).
pub const AUDIO_DRAIN_STUCK_PROGRESS_MS: i32 = 100;
/// Bounded per-frame soft compensation window (samples).
pub const AUDIO_SOFT_COMPENSATION_MAX_SAMPLES: i32 = 8;
/// Default chunk size before the decoder reports one (Opus 20 ms).
pub const AUDIO_DEFAULT_FRAME_SAMPLES: i32 = 960;
/// Pump iterations per audio-thread wakeup.
pub const AUDIO_PUMP_BURST: u32 = 16;
/// Minimum audio-thread idle sleep (ms).
pub const AUDIO_PUMP_SLEEP_MS: u32 = 1;
/// Maximum audio-thread idle sleep (ms).
pub const AUDIO_PUMP_MAX_SLEEP_MS: u32 = 20;
/// Maximum channels remembered for silence shaping.
pub const AUDIO_MAX_CHANNELS: usize = 8;

// ── Decode ──

/// Cooldown between audio decoder flushes on corruption bursts (µs).
pub const DECODER_FLUSH_COOLDOWN_US: u64 = 350_000;
/// Throttle for decoder warning log lines (µs).
pub const DECODER_WARNING_INTERVAL_US: u64 = 1_000_000;
/// Consecutive decode errors before flushing/warning.
pub const DECODER_ERROR_BURST: i32 = 3;
/// Video decoder software thread cap.
pub const VIDEO_DECODER_THREADS: i32 = 4;
/// Extra hardware surfaces for in-flight transfer headroom.
pub const VIDEO_EXTRA_HW_FRAMES: i32 = 6;
/// Decoded video lead kept ahead of display (ms).
pub const VIDEO_DECODE_LEAD_MS: i64 = 250;
/// Compressed video packet queue duration ceiling (ms).
pub const VIDEO_PACKET_QUEUE_MAX_MS: i64 = BUFFER_TARGET_MAX_MS as i64 + 4000;
/// Compressed video packet queue byte ceiling (64 MiB).
pub const VIDEO_PACKET_QUEUE_MAX_BYTES: usize = 64 * 1024 * 1024;

// ── Video pacing, delay & audio hold ──

/// Minimum accepted frame interval for EMA (250 fps, ns).
pub const VIDEO_INTERVAL_MIN_NS: i64 = 4_000_000;
/// Maximum accepted frame interval for EMA (10 fps, ns).
pub const VIDEO_INTERVAL_MAX_NS: i64 = 100_000_000;
/// Pacing queue frame ceiling.
pub const VIDEO_PACING_MAX_FRAMES: usize = 1024;
/// Pacing queue byte ceiling (1 GiB).
pub const VIDEO_PACING_MAX_BYTES: usize = 1024 * 1024 * 1024;
/// Emit rather than sleep again when this close to due (ns).
pub const VIDEO_PACING_SLACK_NS: i64 = 1_000_000;
/// Canvas ticks ahead of due time a frame is handed to libobs.
pub const VIDEO_PACING_LEAD_TICKS: u64 = 2;
/// Maximum frames handed to libobs between two render ticks.
pub const VIDEO_FRAMES_PER_RENDER_TICK_MAX: u32 = 4;
/// Delivery lead ceiling (ns).
pub const VIDEO_PACING_MAX_LEAD_NS: u64 = 50_000_000;
/// Assumed canvas tick when libobs has not reported one (60 fps, ns).
pub const VIDEO_CANVAS_TICK_DEFAULT_NS: u64 = 16_666_667;
/// Maximum single pacing sleep (ms).
pub const VIDEO_PACING_MAX_WAIT_MS: u64 = 50;
/// Margin past expected audio prime before anchoring on fallback (ms).
pub const VIDEO_ANCHOR_WAIT_MARGIN_MS: i64 = 1000;
/// Ceiling on video delay (ms).
pub const VIDEO_DELAY_MAX_MS: u64 = 5000;
/// Post-anchor recurring lateness window (ms).
pub const VIDEO_DELAY_WINDOW_MS: u64 = 1000;
/// Minimum late frames across the raise window.
pub const VIDEO_DELAY_MIN_FRAMES: u32 = 3;
/// Late frames that reached the plugin this many times faster than real time
/// are a stall's backlog draining, not a sender running late.
pub const VIDEO_DELAY_BACKLOG_PACE: i64 = 2;
/// Arrival-floor liveness lookback (ms).
pub const VIDEO_LIVE_LOOKBACK_MS: u64 = 250;
/// Arrival-floor settled tolerance (ms).
pub const VIDEO_LIVE_TOLERANCE_MS: u64 = 16;
/// Arrival-floor maximum wait (ms).
pub const VIDEO_LIVE_MAX_WAIT_MS: u64 = 2000;
/// Window of surplus floor before slewing down (ms).
pub const VIDEO_DELAY_RELAX_WINDOW_MS: u64 = 10_000;
/// Minimum surplus required to start a relax slew (ms).
pub const VIDEO_DELAY_RELAX_MIN_MS: u64 = 50;
/// Unneeded on-screen video delay from which the picture jumps back to its
/// audio instead of slewing at the Catch-Up Speed (ms).
pub const VIDEO_DELAY_JUMP_MIN_MS: u64 = 3000;
/// Margin added to audio hold (ms).
pub const AUDIO_HOLD_MARGIN_MS: i32 = 100;
/// Ceiling on audio hold (ms).
pub const AUDIO_HOLD_MAX_MS: i32 = 5000;
/// Sustained skew window before raising audio hold (ms).
pub const AUDIO_HOLD_RAISE_WINDOW_MS: u64 = 2000;
/// Minimum raise step once audio plays (ms).
pub const AUDIO_HOLD_RAISE_MIN_MS: i32 = 20;
/// Window before releasing audio hold (ms).
pub const AUDIO_HOLD_RELAX_WINDOW_MS: u64 = 10_000;
/// Minimum surplus before releasing audio hold (ms).
pub const AUDIO_HOLD_RELAX_MIN_MS: i32 = 50;
/// Maximum wait for first skew reading before priming audio (ms).
pub const AUDIO_HOLD_PRIME_WAIT_MS: u64 = 2000;
/// Audio arrival burst span window (ms).
pub const AUDIO_BURST_WINDOW_MS: u64 = 1000;
/// Reuse window for a vanished audio playout offset (ns).
pub const VIDEO_OFFSET_HOLD_NS: u64 = 500_000_000;
/// Video-only fallback drift clamp (ns).
pub const VIDEO_TS_CLAMP_NS: i64 = 500_000_000;
/// Video-only fallback forward cap (ns).
pub const VIDEO_TS_CAP_NS: u64 = 200_000_000;

// ── Stream / network / provider watch ──

/// Blocking FFmpeg I/O stall abort timeout (µs).
pub const IO_STALL_TIMEOUT_US: u64 = 10_000_000;
/// Fast reconnect probe size / analyze duration.
pub const PROBE_FAST: i64 = 1_000_000;
/// Full probe size / analyze duration.
pub const PROBE_FULL: i64 = 5_000_000;
/// SRT latency window handed to libsrt (µs).
pub const SRT_LATENCY_US: i64 = 200_000;
/// RTMP client buffer hint (ms).
pub const RTMP_BUFFER_MS: i64 = 1000;
/// Periodic receiver stats log interval (ns).
pub const STATS_LOG_INTERVAL_NS: u64 = 30_000_000_000;
/// Provider URL watch poll interval (ms).
pub const PROVIDER_WATCH_POLL_MS: u64 = 5000;
/// First provider recheck delay on outage (ms).
pub const PROVIDER_RECHECK_FIRST_MS: u64 = 30_000;
/// Steady provider recheck interval (ms).
pub const PROVIDER_RECHECK_MS: u64 = 120_000;
/// Maximum backed-off provider recheck interval (ms).
pub const PROVIDER_RECHECK_MAX_MS: u64 = 1_800_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consts_are_pinned() {
        assert_eq!(
            (SOURCE_ID, VENDOR_NAME, VENDOR_API_VERSION),
            ("irl_source", "obs-irl-source", 1)
        );
        assert_eq!(
            (
                DEFAULT_RECONNECT_DELAY_S,
                RECONNECT_DELAY_MIN_S,
                RECONNECT_DELAY_MAX_S,
                NETWORK_BUFFER_MB,
                DEFAULT_BUFFER_TARGET_MS,
                BUFFER_TARGET_MIN_MS,
                BUFFER_TARGET_MAX_MS,
                BUFFER_TARGET_STEP_MS,
                DEFAULT_CATCHUP_PERCENT,
                CATCHUP_PERCENT_MIN,
                CATCHUP_PERCENT_MAX,
            ),
            (2, 1, 60, 2, 120, 20, 8000, 10, 5, 2, 15)
        );
        const {
            assert!(DEFAULT_ADAPTIVE_SPEED);
            assert!(DEFAULT_WAIT_FOR_KEYFRAME);
            assert!(!DEFAULT_LOW_LATENCY_AUDIO);
            assert!(!DEFAULT_CLOSE_WHEN_INACTIVE);
            assert!(DEFAULT_CLEAR_ON_DISCONNECT);
        }
        assert_eq!(
            (
                SMALL_GAP_MS,
                LARGE_GAP_MS,
                AUDIO_OUT_LEAD_MS,
                AUDIO_OUT_MAX_LAG_MS,
                AUDIO_LL_MAX_FILL_MS,
                AUDIO_SPEED_DEADBAND_MS,
                AUDIO_SPEED_TRIM_ERR_WINDOW_MS,
            ),
            (70, 2000, 80, 150, 100, 20, 60)
        );
        assert_eq!(
            (
                AUDIO_HOLD_MARGIN_MS,
                AUDIO_HOLD_MAX_MS,
                VIDEO_DELAY_MAX_MS,
                VIDEO_DECODE_LEAD_MS,
                SRT_LATENCY_US,
                RTMP_BUFFER_MS,
            ),
            (100, 5000, 5000, 250, 200_000, 1000)
        );
        assert_eq!(
            (
                AUDIO_SPEED_MIN,
                AUDIO_SPEED_SMOOTHING,
                AUDIO_SPEED_LEVEL_SMOOTHING,
                AUDIO_SPEED_DEADBAND_SLOPE,
                AUDIO_SPEED_TRIM_MAX,
                AUDIO_SPEED_TRIM_GAIN,
            ),
            (0.98, 0.05, 0.008, 0.002, 0.01, 0.0025)
        );
    }
}

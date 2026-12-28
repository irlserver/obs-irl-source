//! Audio output side: audio thread, sink trait, and timing reset helpers.

pub mod hold;
pub mod pump;

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use irl_core::{AvUs, consts};

use crate::shared::{AudioState, PumpReset, Shared};

pub use pump::AudioPump;

/// Audio thread body: up to `AUDIO_PUMP_BURST` pump iterations per wakeup.
pub fn audio_thread(shared: Arc<Shared>) {
    let mut pump = AudioPump::new(shared);

    while pump.shared().flags.thread_active.load(Relaxed) {
        if pump.shared().flags.reconnecting.load(Relaxed) {
            obs::time::sleep_ms(1);
            continue;
        }

        let mut exhausted = false;
        for _ in 0..consts::AUDIO_PUMP_BURST {
            if !pump.shared().flags.thread_active.load(Relaxed) {
                exhausted = false;
                break;
            }
            if !pump.pump_once() {
                exhausted = true;
                break;
            }
        }

        if exhausted {
            obs::time::sleep_ms(pump.idle_sleep_ms());
        }
    }
}

/// Destination for emitted audio (production: `obs::SourceHandle`; tests: recording sink).
pub trait AudioSink: Send {
    fn output_audio(&self, audio: &obs::AudioFrame<'_>);
}

impl AudioSink for obs::SourceHandle {
    fn output_audio(&self, audio: &obs::AudioFrame<'_>) {
        obs::SourceHandle::output_audio(self, audio);
    }
}

/// Reset audio output clock, playout mapping, and concealment (caller holds `audio_state`).
pub fn reset_audio_timing_state(state: &mut AudioState) {
    state.clock.stand_down();
    state.mapping.clear();
    state.recovery_until = None;
    state.latest_audio_stream_pts = None;
    state.decoded_frame_samples = 0;
    state.request_pump_reset(PumpReset::Timing);
}

/// Full stream-timeline reset (caller holds `audio_state`).
pub fn reset_stream_timing_state(shared: &Shared, state: &mut AudioState) {
    reset_audio_timing_state(state);
    state.speed_trim.reset();
    hold::audio_restarted(state);
    shared.conn.request_fallback_reanchor();
    shared.conn.video_frame_interval_ns.store(0, Relaxed);
    shared.conn.set_current_speed(1.0);
}

/// Whether a flush resets only audio timing or the whole stream timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetScope {
    AudioOnly,
    Stream,
}

/// Flush the jitter buffer, reset timing state, arm recovery hold, and
/// optionally escalate the pump reset in strict `audio_state` → `audio_buf` order.
pub fn flush_and_recover(
    shared: &Shared,
    scope: ResetScope,
    now_us: AvUs,
    hold_us: u64,
    pump_reset: Option<PumpReset>,
) {
    let mut state = shared.audio_state();
    if let Some(buf) = shared.audio_buf().as_mut() {
        buf.flush();
    }
    match scope {
        ResetScope::AudioOnly => reset_audio_timing_state(&mut state),
        ResetScope::Stream => reset_stream_timing_state(shared, &mut state),
    }
    mark_audio_recovery(&mut state, now_us, hold_us);
    if let Some(reset) = pump_reset {
        state.request_pump_reset(reset);
    }
}

/// Extend underrun/reset recovery hold to at least `now_us + duration_us`.
pub fn mark_audio_recovery(state: &mut AudioState, now_us: AvUs, duration_us: u64) {
    let until = now_us.add_us(duration_us);
    state.recovery_until = Some(state.recovery_until.map_or(until, |prev| prev.max(until)));
}

#[must_use]
pub fn audio_recovery_active(state: &AudioState, now_us: AvUs) -> bool {
    state.recovery_until.is_some_and(|until| now_us < until)
}

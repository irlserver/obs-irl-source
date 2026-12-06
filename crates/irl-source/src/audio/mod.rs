//! Audio output side: audio thread, sink trait, and timing reset helpers.

pub mod hold;
pub mod pump;

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use irl_core::{DrainWatch, LastSample, consts};

use crate::shared::{AudioFade, AudioState, Shared};

pub use pump::AudioPump;

/// Audio thread body: up to `AUDIO_PUMP_BURST` pump iterations per wakeup.
pub fn audio_thread(shared: Arc<Shared>) {
    let mut pump = AudioPump::new(shared);

    while pump.shared().flags.thread_active.load(Relaxed) {
        if pump.shared().flags.reconnecting.load(Relaxed) {
            obs::time::sleep_ms(1);
            continue;
        }

        let mut pumped = false;
        for _ in 0..consts::AUDIO_PUMP_BURST {
            if !pump.shared().flags.thread_active.load(Relaxed) || !pump.pump_once() {
                break;
            }
            pumped = true;
        }

        if !pumped {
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
    if matches!(state.fade, AudioFade::ShortIn | AudioFade::LowLatencyCutOut) {
        state.fade = AudioFade::None;
    }
    state.out_last = LastSample::default();
    state.mapping.clear();
    state.recovery_until_us = None;
    state.speed_carry.reset();
    state.align_read_pending = false;
    state.latest_audio_stream_pts_ns = None;
    state.decoded_frame_samples = 0;
    state.startup_warmup_remaining_ms = 0;
    state.drain = DrainWatch::default();
}

/// Full stream-timeline reset (caller holds `audio_state`).
pub fn reset_stream_timing_state(shared: &Shared, state: &mut AudioState) {
    reset_audio_timing_state(state);
    state.speed_trim.reset();
    hold::forget_readings(state);
    shared.conn.video_ts_init.store(false, Relaxed);
    shared.conn.video_frame_interval_ns.store(0, Relaxed);
    shared.conn.set_current_speed(1.0);
}

/// Extend underrun/reset recovery hold to at least `now_us + duration_us`.
pub fn mark_audio_recovery(state: &mut AudioState, now_us: u64, duration_us: u64) {
    let until = now_us + duration_us;
    state.recovery_until_us = Some(
        state
            .recovery_until_us
            .map_or(until, |prev| prev.max(until)),
    );
}

#[must_use]
pub fn audio_recovery_active(state: &AudioState, now_us: u64) -> bool {
    state.recovery_until_us.is_some_and(|until| now_us < until)
}

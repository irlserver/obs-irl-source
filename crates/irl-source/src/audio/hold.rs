//! Audio hold wiring: skew readings (video behind audio) and burst readings
//! (bunched audio arrivals), with the larger hold kept in force.

use std::sync::atomic::Ordering::Relaxed;

use irl_core::{
    HoldChange, ObsNs, PtsNs, SkewSample, WaitGate, WaitStatus, Watermarks, consts, timing,
};

use crate::config::{publish_buffered_target, publish_watermarks};
use crate::shared::{AudioState, Shared};

#[derive(Debug, Clone, Copy)]
enum Need {
    Skew,
    Bursts,
}

/// Video packet arrival: measure sender skew against latest decoded audio PTS.
pub fn observe_video_packet(shared: &Shared, received: ObsNs, dts: PtsNs) {
    let mut state = shared.audio_state();
    let audio_pts = state.latest_audio_stream_pts;
    let sample = state.skew_pairing.sample(dts, audio_pts);
    if sample == SkewSample::NewVideoTimeline {
        state.hold.reset();
        state.hold_live.reset();
    }
    state.hold_live.note(received, dts);
    let SkewSample::Reading(reading_ns) = sample else {
        return;
    };
    if !state.hold_live.live(received) {
        return;
    }
    state.hold.observe(received, reading_ns);

    let change = evaluate_hold(
        shared,
        &state,
        || covered_ms(shared, &state),
        |cov| state.hold.before_prime(state.hold_skew_ms, cov),
        |cov| state.hold.regulate(received, state.hold_skew_ms, cov),
    );
    if let Some(change) = change {
        apply(shared, &mut state, Need::Skew, change);
    }
}

/// Audio frame arrival (caller holds `audio_state`, not `audio_buf`).
pub fn observe_audio_frame(shared: &Shared, state: &mut AudioState, received: ObsNs, pts: PtsNs) {
    if shared.cfg.low_latency_audio {
        return;
    }
    state.bursts.observe(received, pts);
    let change = evaluate_hold(
        shared,
        state,
        || shared.hot.user_target_ms(),
        |cov| state.bursts.before_prime(state.hold_bursts_ms, cov),
        |cov| state.bursts.regulate(received, state.hold_bursts_ms, cov),
    );
    if let Some(change) = change {
        apply(shared, state, Need::Bursts, change);
    }
}

fn evaluate_hold(
    shared: &Shared,
    state: &AudioState,
    covered: impl FnOnce() -> i32,
    before_prime: impl FnOnce(i32) -> Option<HoldChange>,
    regulate: impl FnOnce(i32) -> Option<HoldChange>,
) -> Option<HoldChange> {
    if !state.clock.is_primed() {
        before_prime(covered())
    } else if regulates(shared) {
        regulate(covered())
    } else {
        None
    }
}

/// Reset burst readings when read-loop backpressure paced arrivals.
pub fn read_was_paced(shared: &Shared) {
    shared.audio_state().bursts.reset();
}

/// Whether ready-to-prime audio should wait briefly for a first video skew reading.
pub fn prime_may_wait(
    shared: &Shared,
    state: &AudioState,
    hold_wait: &mut WaitGate,
    now: ObsNs,
) -> bool {
    if !shared.flags.video_present.load(Relaxed) {
        return false;
    }
    match hold_wait.poll(
        now,
        consts::AUDIO_HOLD_PRIME_WAIT_MS * 1_000_000,
        state.hold.measured(),
    ) {
        WaitStatus::Wait => true,
        WaitStatus::TimedOut => {
            irl_info!(
                "No live video within {}ms of audio being ready; starting audio without a lip-sync reading",
                consts::AUDIO_HOLD_PRIME_WAIT_MS
            );
            false
        }
        WaitStatus::Ready => false,
    }
}

/// Audio started a new timeline: forget readings while keeping the active hold.
pub fn audio_restarted(state: &mut AudioState) {
    forget_readings(state);
    state.skew_pairing.audio_restarted();
}

fn forget_readings(state: &mut AudioState) {
    state.hold.reset();
    state.hold_live.reset();
    state.bursts.reset();
}

/// Reset hold for a new connection and restore the user's Target Buffer.
pub fn reset_connection(shared: &Shared, state: &mut AudioState) {
    forget_readings(state);
    state.skew_pairing.reset();
    state.hold_skew_ms = 0;
    state.hold_bursts_ms = 0;
    if state.hold_ms == 0 {
        return;
    }
    if !shared.cfg.low_latency_audio {
        let user_ms = shared.hot.user_target_ms();
        publish_watermarks(shared, state, user_ms, Watermarks::derive(user_ms));
    }
    state.hold_ms = 0;
    shared.conn.audio_hold_ms.store(0, Relaxed);
}

/// The `max_ms` the jitter buffer is sized for. Buffered mode folds the hold
/// into the published watermarks. Low-latency mode publishes none, yet primes
/// only once the hold plus its cushion is queued, so its buffer is sized for
/// the hold here.
pub fn buffer_max_ms(shared: &Shared, state: &AudioState) -> i32 {
    if shared.cfg.low_latency_audio {
        Watermarks::derive(shared.hot.user_target_ms() + state.hold_ms).max_ms
    } else {
        shared.hot.watermarks().max_ms
    }
}

fn regulates(shared: &Shared) -> bool {
    !shared.cfg.low_latency_audio && shared.hot.adaptive_speed.load(Relaxed)
}

fn covered_ms(shared: &Shared, state: &AudioState) -> i32 {
    let low_latency = shared.cfg.low_latency_audio;
    let rate = if state.sample_rate > 0 {
        state.sample_rate
    } else {
        shared.audio_buf().as_ref().map_or(0, |b| b.format().rate())
    };
    let lead_ms =
        (timing::output_lead_ns(state.decoded_frame_samples, rate, low_latency) / 1_000_000) as i32;
    if low_latency {
        timing::low_latency_cushion_ms(state.decoded_frame_samples, rate) + lead_ms
    } else {
        shared.hot.user_target_ms() + lead_ms
    }
}

fn apply(shared: &Shared, state: &mut AudioState, need: Need, change: HoldChange) {
    let asked_before = state.hold_skew_ms.max(state.hold_bursts_ms);
    let (skew_ms, bursts_ms) = match need {
        Need::Skew => (change.to_ms, state.hold_bursts_ms),
        Need::Bursts => (state.hold_skew_ms, change.to_ms),
    };
    (state.hold_skew_ms, state.hold_bursts_ms) = (skew_ms, bursts_ms);

    let asked_ms = skew_ms.max(bursts_ms);
    if asked_ms == asked_before {
        return;
    }

    let from_ms = state.hold_ms;
    let user_ms = shared.hot.user_target_ms();
    let to_ms = if shared.cfg.low_latency_audio {
        asked_ms
    } else {
        let clamped = publish_buffered_target(shared, state, user_ms, asked_ms);
        if clamped == from_ms {
            return;
        }
        clamped
    };

    state.hold_ms = to_ms;
    shared.conn.audio_hold_ms.store(to_ms, Relaxed);
    if shared.cfg.low_latency_audio {
        let max_ms = buffer_max_ms(shared, state);
        if let Some(buf) = shared.audio_buf().as_mut() {
            buf.reserve(max_ms);
        }
    }

    let in_effect = if shared.cfg.low_latency_audio {
        String::new()
    } else {
        format!(
            " (Target Buffer {user_ms}ms, {}ms in effect)",
            user_ms + to_ms
        )
    };
    log_hold_change(
        need,
        change,
        (from_ms, to_ms, state.clock.is_primed()),
        &in_effect,
    );
}

fn log_hold_change(
    need: Need,
    change: HoldChange,
    (from_ms, to_ms, primed): (i32, i32, bool),
    in_effect: &str,
) {
    let r = change.reading_ms;
    let relax_s = consts::AUDIO_HOLD_RELAX_WINDOW_MS / 1000;
    let raise_s = consts::AUDIO_HOLD_RAISE_WINDOW_MS / 1000;
    match (need, to_ms < from_ms, primed) {
        (Need::Skew, true, _) => irl_info!(
            "Video has arrived at most {r}ms behind its audio for {relax_s}s; releasing the audio hold from {from_ms}ms to {to_ms}ms{in_effect}"
        ),
        (Need::Skew, false, true) => irl_info!(
            "Video has arrived {r}ms behind its audio for {raise_s}s; holding audio back {to_ms}ms instead of {from_ms}ms to keep lip sync, built up by playing up to 2% slow{in_effect}"
        ),
        (Need::Skew, false, false) => irl_info!(
            "Video arrives {r}ms behind its audio; holding audio back {to_ms}ms to keep lip sync{in_effect}"
        ),
        (Need::Bursts, true, _) => irl_info!(
            "Audio has arrived in bursts of at most {r}ms for {relax_s}s; releasing the audio hold from {from_ms}ms to {to_ms}ms{in_effect}"
        ),
        (Need::Bursts, false, true) => irl_info!(
            "Audio has arrived in bursts of {r}ms for {raise_s}s; holding audio back {to_ms}ms instead of {from_ms}ms so the buffer does not run dry between them, built up by playing up to 2% slow{in_effect}"
        ),
        (Need::Bursts, false, false) => irl_info!(
            "Audio arrives in bursts of {r}ms; holding audio back {to_ms}ms so the buffer does not run dry between them{in_effect}"
        ),
    }
    if matches!(need, Need::Skew) && change.capped {
        irl_warn!(
            "Video arrives {r}ms behind its audio, more than the {}ms audio hold covers; the rest is covered by delaying video, and the sound runs ahead of the picture by that much",
            consts::AUDIO_HOLD_MAX_MS
        );
    }
}

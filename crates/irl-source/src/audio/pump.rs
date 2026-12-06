//! Audio pump: drains the `f32` jitter buffer into OBS with contiguous
//! timestamps, fixed sample rate, and internal swresample speed control.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::SpeedResampler;
use irl_core::{
    AudioFormat, BufferState, DrainSample, SpeedCarry, SpeedController, SpeedInputs, SpeedMode,
    consts, dsp, timing,
};

use crate::audio::AudioSink;
use crate::shared::{AudioFade, AudioState, Shared};

/// Audio-thread-owned state: speed resampler, `f32` scratch buffers, and PI controller.
pub struct AudioPump {
    shared: Arc<Shared>,
    sink: Box<dyn AudioSink>,
    speed_swr: Option<SpeedResampler>,
    speed_scratch: Vec<f32>,
    pump_scratch: Vec<f32>,
    speed: SpeedController,
    now_ns: Box<dyn Fn() -> u64 + Send>,
    now_us: Box<dyn Fn() -> u64 + Send>,
    idle_sleep_ms: u32,
}

/// Geometry derived once per pump cycle.
#[derive(Clone, Copy)]
struct CycleCtx {
    fmt: AudioFormat,
    buf_target_ms: i32,
    base_samples: i32,
    chunk_ns: u64,
    lead_ns: u64,
    low_latency: bool,
    ll_target_ms: i32,
    now_ns: u64,
}

struct BufferSnapshot {
    fmt: AudioFormat,
    target_ms: i32,
    peek: Option<BufferState>,
}

impl AudioPump {
    #[must_use]
    pub fn new(shared: Arc<Shared>) -> Self {
        let sink = Box::new(shared.source);
        Self::with_sink(shared, sink)
    }

    pub(crate) fn shared(&self) -> &Shared {
        &self.shared
    }

    #[must_use]
    pub fn with_sink(shared: Arc<Shared>, sink: Box<dyn AudioSink>) -> Self {
        Self {
            shared,
            sink,
            speed_swr: None,
            speed_scratch: Vec::new(),
            pump_scratch: Vec::new(),
            speed: SpeedController::new(),
            now_ns: Box::new(obs::time::gettime_ns),
            now_us: Box::new(|| ffmpeg::gettime_us() as u64),
            idle_sleep_ms: consts::AUDIO_PUMP_SLEEP_MS,
        }
    }

    #[must_use]
    pub fn with_clock(mut self, now_ns: Box<dyn Fn() -> u64 + Send>) -> Self {
        self.now_ns = now_ns;
        self
    }

    #[must_use]
    pub fn with_us_clock(mut self, now_us: Box<dyn Fn() -> u64 + Send>) -> Self {
        self.now_us = now_us;
        self
    }

    #[must_use]
    pub fn idle_sleep_ms(&self) -> u32 {
        self.idle_sleep_ms
    }

    /// One pump iteration under `audio_state`. Returns whether audio/concealment was emitted.
    pub fn pump_once(&mut self) -> bool {
        let shared = Arc::clone(&self.shared);
        let mut state = shared.audio_state();
        if shared.flags.reconnecting.load(Relaxed) {
            return false;
        }
        self.pump_locked(&shared, &mut state)
    }

    fn pump_locked(&mut self, shared: &Shared, state: &mut AudioState) -> bool {
        self.idle_sleep_ms = consts::AUDIO_PUMP_SLEEP_MS;
        let Some(BufferSnapshot {
            fmt,
            target_ms: buf_target_ms,
            peek,
        }) = snapshot_buffer(shared)
        else {
            return false;
        };

        let rate = fmt.rate();
        let base_samples = if state.decoded_frame_samples > 0 {
            state.decoded_frame_samples
        } else {
            consts::AUDIO_DEFAULT_FRAME_SAMPLES
        };
        let low_latency = shared.cfg.low_latency_audio;
        let ctx = CycleCtx {
            fmt,
            buf_target_ms,
            base_samples,
            chunk_ns: timing::frames_to_ns(base_samples as u64, rate),
            lead_ns: timing::output_lead_ns(base_samples, rate, low_latency),
            low_latency,
            ll_target_ms: timing::low_latency_cushion_ms(base_samples, rate) + state.hold_ms,
            now_ns: (self.now_ns)(),
        };

        let mut fill_ms = peek.map_or(0, |s| s.fill_ms);
        shared
            .lifetime
            .audio_fill_peak_ms
            .fetch_max(fill_ms, Relaxed);

        if !state.clock.is_primed() {
            self.speed.reset();
            shared.conn.set_current_speed(1.0);
        }
        if let Some(s) = peek
            && maybe_trim_hidden_backlog(shared, state, s, ctx)
        {
            return true;
        }
        if !self.check_clock_and_prime(shared, state, peek, ctx) {
            return false;
        }
        let Some(peek) = peek else {
            return self.handle_empty_buffer(shared, state, ctx);
        };

        fill_ms = apply_low_latency_cut(shared, state, fill_ms, ctx);
        self.emit_real_audio(shared, state, (fill_ms, peek.fill_frames), ctx)
    }

    /// Check lead / stall if primed, else attempt to prime. Returns `true` to proceed with emit.
    fn check_clock_and_prime(
        &mut self,
        shared: &Shared,
        state: &mut AudioState,
        peek: Option<BufferState>,
        ctx: CycleCtx,
    ) -> bool {
        if let Some(next_ts) = state.clock.next_ts(ctx.fmt.rate()) {
            state.mapping.take_baseline(state.hold_ms);
            if next_ts >= ctx.now_ns + ctx.lead_ns {
                let until_ns = next_ts - (ctx.now_ns + ctx.lead_ns);
                self.idle_sleep_ms = (until_ns / 1_000_000).clamp(
                    u64::from(consts::AUDIO_PUMP_SLEEP_MS),
                    u64::from(consts::AUDIO_PUMP_MAX_SLEEP_MS),
                ) as u32;
                return false;
            }
            let max_lag_ns = consts::AUDIO_OUT_MAX_LAG_MS as u64 * 1_000_000;
            if ctx.now_ns.saturating_sub(next_ts) > max_lag_ns {
                if ctx.low_latency && peek.is_none() {
                    suspend_low_latency_clock(shared, state, ctx.now_ns - next_ts, (self.now_us)());
                    return false;
                }
                shared.conn.audio_output_restarts.fetch_add(1, Relaxed);
                irl_warn!(
                    "Audio output stalled {}ms; restarting output clock",
                    (ctx.now_ns - next_ts) / 1_000_000
                );
                state.clock.restart(ctx.now_ns + ctx.chunk_ns);
                set_short_fade_in(state);
            }
            return true;
        }

        let prime_ms = if ctx.low_latency {
            ctx.ll_target_ms
        } else {
            timing::prime_threshold_ms(ctx.buf_target_ms, ctx.lead_ns)
        };
        let Some(peek) = peek.filter(|s| s.fill_ms >= prime_ms) else {
            return false;
        };
        if super::hold::prime_may_wait(shared, state, ctx.now_ns) {
            return false;
        }
        state.clock.restart(ctx.now_ns + ctx.chunk_ns);
        state.align_read_pending = true;
        irl_info!(
            "Audio output primed (fill={}ms lead={}ms rate={})",
            peek.fill_ms,
            ctx.lead_ns / 1_000_000,
            ctx.fmt.rate()
        );
        true
    }

    fn handle_empty_buffer(
        &mut self,
        shared: &Shared,
        state: &mut AudioState,
        ctx: CycleCtx,
    ) -> bool {
        if ctx.low_latency {
            return false;
        }
        let now_us = (self.now_us)();
        if !super::audio_recovery_active(state, now_us) {
            irl_info!("Audio underrun: concealing with silence");
        }
        shared.conn.audio_underruns.fetch_add(1, Relaxed);
        super::mark_audio_recovery(state, now_us, consts::AUDIO_RECOVERY_HOLD_US);
        set_short_fade_in(state);
        self.emit_concealment_silence(shared, state, ctx)
    }

    fn emit_real_audio(
        &mut self,
        shared: &Shared,
        state: &mut AudioState,
        (fill_ms, buffered_frames): (i32, i64),
        ctx: CycleCtx,
    ) -> bool {
        let channels = ctx.fmt.channels();
        let rate = ctx.fmt.rate();
        let read_frames = choose_read_frames(state, buffered_frames, ctx);
        let read_samples = read_frames as usize * channels;
        ensure_scratch(&mut self.pump_scratch, read_samples);

        let (got, chunk_pts_ns) = shared.audio_buf().as_mut().map_or((0, 0), |buf| {
            buf.read_pts(&mut self.pump_scratch[..read_samples])
        });
        if got == 0 {
            return false;
        }

        let in_frames = (got / channels) as i32;
        let stream_duration_ns = timing::frames_to_ns(in_frames as u64, rate);
        let speed = self.update_speed(shared, state, fill_ms, ctx);

        let speed_frames = if shared.hot.adaptive_speed.load(Relaxed) {
            apply_output_speed(
                &mut self.speed_swr,
                &mut self.speed_scratch,
                &mut state.speed_carry,
                &self.pump_scratch[..got],
                (in_frames, ctx.fmt, speed),
            )
        } else {
            None
        };

        let (frames_out, used_speed) = match speed_frames {
            Some(n) => (n as u32, true),
            None => (in_frames as u32, false),
        };
        let emit_samples = frames_out as usize * channels;
        let emit_buf = if used_speed {
            &mut self.speed_scratch[..emit_samples]
        } else {
            &mut self.pump_scratch[..emit_samples]
        };

        apply_fade(state, emit_buf, channels, rate);

        let Some(timestamp) = state.clock.claim(frames_out, rate) else {
            return false;
        };
        self.sink.output_audio(&obs::AudioFrame::interleaved_f32(
            emit_buf,
            frames_out,
            obs::SpeakerLayout::from_channels(channels as u32),
            rate,
            timestamp,
        ));
        state.out_last.remember(emit_buf, channels);

        let first_mapping = !state.mapping.has_output();
        finalize_audio_output(
            shared,
            state,
            timestamp,
            frames_out,
            (rate, chunk_pts_ns + stream_duration_ns as i64),
        );
        if used_speed {
            state
                .mapping
                .note_trimmed_chunk(stream_duration_ns, state.speed_trim.value());
        }
        if first_mapping {
            shared.video.wake_all();
        }
        true
    }

    fn update_speed(
        &mut self,
        shared: &Shared,
        state: &mut AudioState,
        fill_ms: i32,
        ctx: CycleCtx,
    ) -> f32 {
        let adaptive = shared.hot.adaptive_speed.load(Relaxed);
        let max_speed = shared.hot.max_speed();
        let (mode, target_ms) = if !adaptive {
            (SpeedMode::Disabled, ctx.buf_target_ms)
        } else if ctx.low_latency {
            (
                SpeedMode::LowLatency {
                    target_ms: ctx.ll_target_ms,
                },
                ctx.ll_target_ms,
            )
        } else {
            let wm = shared.hot.watermarks();
            (SpeedMode::Buffered { wm, max_speed }, wm.target_ms)
        };

        let now_us = (self.now_us)();
        let recovery_active = super::audio_recovery_active(state, now_us);
        let speed = self.speed.update(
            fill_ms,
            &mut state.speed_trim,
            SpeedInputs {
                mode,
                now_us,
                recovery_active,
            },
        );
        shared.conn.set_current_speed(speed);

        if let Some(report) = state.drain.observe(DrainSample {
            fill_ms,
            target_ms,
            speed,
            max_speed,
            now_us,
        }) {
            irl_warn!(
                "Audio buffer stuck at {}ms (target {}ms) with playback at +{:.0}% for {}s: \
the sender is delivering faster than real time, so the buffer cannot drain and latency stays here. \
Video stays in sync with it; check the sender's frame rate and clock",
                report.fill_ms,
                target_ms,
                (speed - 1.0) * 100.0,
                report.stuck_s
            );
        }
        speed
    }

    fn emit_concealment_silence(
        &mut self,
        shared: &Shared,
        state: &mut AudioState,
        ctx: CycleCtx,
    ) -> bool {
        let frames = ctx.base_samples as u32;
        let channels = ctx.fmt.channels();
        let rate = ctx.fmt.rate();
        let samples = frames as usize * channels;
        ensure_scratch(&mut self.pump_scratch, samples);

        let last = state.out_last;
        dsp::shape_silence_from_last(&mut self.pump_scratch[..samples], channels, rate, &last);
        state.out_last.forget();

        let Some(timestamp) = state.clock.claim(frames, rate) else {
            return false;
        };
        self.sink.output_audio(&obs::AudioFrame::interleaved_f32(
            &self.pump_scratch[..samples],
            frames,
            obs::SpeakerLayout::from_channels(channels as u32),
            rate,
            timestamp,
        ));
        let pts_end_ns = state.mapping.pts_end_ns();
        finalize_audio_output(shared, state, timestamp, frames, (rate, pts_end_ns));
        true
    }
}

fn snapshot_buffer(shared: &Shared) -> Option<BufferSnapshot> {
    let guard = shared.audio_buf();
    let buf = guard.as_ref()?;
    Some(BufferSnapshot {
        fmt: buf.format(),
        target_ms: buf.target_ms(),
        peek: buf.peek_state(),
    })
}

fn set_short_fade_in(state: &mut AudioState) {
    if !matches!(
        state.fade,
        AudioFade::StartRampIn | AudioFade::RampIn { .. }
    ) {
        state.fade = AudioFade::ShortIn;
    }
}

fn apply_low_latency_cut(
    shared: &Shared,
    state: &mut AudioState,
    mut fill_ms: i32,
    ctx: CycleCtx,
) -> i32 {
    if state.fade == AudioFade::LowLatencyCutOut {
        let chunk_ms = (ctx.chunk_ns / 1_000_000) as i32;
        let keep_ms = ctx.ll_target_ms + chunk_ms;
        let (trimmed, post) = shared
            .audio_buf()
            .as_mut()
            .map_or((0, None), |buf| buf.trim_to_keep_ms(keep_ms, 1));
        if trimmed > 0 {
            shared
                .conn
                .audible_skipped_chunks
                .fetch_add(trimmed as u64, Relaxed);
            let post_ms = post.map_or(0, |s| s.fill_ms);
            irl_warn!(
                "Low-latency audio: skipped {}ms of backlog to keep latency down (fill {}ms, now {}ms)",
                fill_ms - post_ms,
                fill_ms,
                post_ms
            );
            fill_ms = post_ms;
        }
        state.fade = AudioFade::ShortIn;
    } else if ctx.low_latency && fill_ms > consts::AUDIO_LL_MAX_FILL_MS + state.hold_ms {
        state.fade = AudioFade::LowLatencyCutOut;
    }
    fill_ms
}

fn choose_read_frames(state: &mut AudioState, buffered_frames: i64, ctx: CycleCtx) -> i32 {
    if !state.align_read_pending || ctx.low_latency {
        return ctx.base_samples;
    }
    state.align_read_pending = false;
    let target_frames = i64::from(ctx.buf_target_ms) * i64::from(ctx.fmt.rate()) / 1000;
    let aligned = timing::aligning_read_frames(buffered_frames, target_frames, ctx.base_samples);
    if aligned != ctx.base_samples {
        irl_debug!(
            "Aligning audio read to the target: {aligned} frames instead of {}",
            ctx.base_samples
        );
    }
    aligned
}

fn apply_fade(state: &mut AudioState, pcm: &mut [f32], channels: usize, rate: u32) {
    let total = rate * consts::FADE_DURATION_MS as u32 / 1000;
    match state.fade {
        AudioFade::None => {}
        AudioFade::LowLatencyCutOut => dsp::apply_fade_out(pcm, channels, rate),
        AudioFade::StartRampIn => {
            let rem = dsp::apply_fade_in_ramp(pcm, channels, total, total);
            state.fade = if rem > 0 {
                AudioFade::RampIn { remaining: rem }
            } else {
                AudioFade::None
            };
        }
        AudioFade::RampIn { remaining } => {
            let rem = dsp::apply_fade_in_ramp(pcm, channels, remaining, total);
            state.fade = if rem > 0 {
                AudioFade::RampIn { remaining: rem }
            } else {
                AudioFade::None
            };
        }
        AudioFade::ShortIn => {
            dsp::apply_fade_in(pcm, channels, rate);
            state.fade = AudioFade::None;
        }
    }
}

fn apply_output_speed(
    swr: &mut Option<SpeedResampler>,
    scratch: &mut Vec<f32>,
    carry: &mut SpeedCarry,
    input: &[f32],
    (in_frames, fmt, speed): (i32, AudioFormat, f32),
) -> Option<i32> {
    let rate = fmt.rate() as i32;
    let channels = fmt.channels() as i32;
    if swr.as_ref().is_none_or(|s| !s.matches(rate, channels)) {
        *swr = SpeedResampler::new(rate, channels).ok();
    }
    let swr = swr.as_mut()?;

    let desired = carry.output_frames(in_frames, speed);
    if desired != in_frames && swr.set_compensation(desired - in_frames, desired).is_err() {
        return None;
    }
    let max_out = swr.out_samples(in_frames).max(desired) + 32;
    let need = max_out as usize * fmt.channels();
    ensure_scratch(scratch, need);

    let got = swr
        .convert(&mut scratch[..need], max_out, input, in_frames)
        .ok()?;
    (got > 0).then_some(got)
}

fn suspend_low_latency_clock(shared: &Shared, state: &mut AudioState, lag_ns: u64, now_us: u64) {
    state.clock.stand_down();
    state.mapping.clear();
    set_short_fade_in(state);
    shared.conn.audio_underruns.fetch_add(1, Relaxed);
    super::mark_audio_recovery(state, now_us, consts::AUDIO_RECOVERY_HOLD_US);
    irl_warn!(
        "Low-latency audio input empty for {}ms; suspending output clock until audio resumes",
        lag_ns / 1_000_000
    );
}

fn maybe_trim_hidden_backlog(
    shared: &Shared,
    state: &AudioState,
    peek: BufferState,
    ctx: CycleCtx,
) -> bool {
    if !shared.hot.adaptive_speed.load(Relaxed)
        || ctx.low_latency
        || state.clock.is_primed()
        || peek.chunk_count <= 1
    {
        return false;
    }
    let target_ms = shared.hot.watermarks().target_ms;
    let keep_ms = target_ms + (ctx.chunk_ns / 1_000_000) as i32 + (ctx.lead_ns / 1_000_000) as i32;
    if peek.fill_ms <= keep_ms + consts::AUDIO_TRIM_TRIGGER_MS {
        return false;
    }
    let Some((trimmed, post)) = shared
        .audio_buf()
        .as_mut()
        .map(|buf| buf.trim_to_keep_ms(keep_ms, 1))
    else {
        return false;
    };
    if trimmed == 0 {
        return false;
    }
    irl_info!(
        "Audio trim: dropped {} hidden buffered chunk{} before playback (fill={}ms target={}ms)",
        trimmed,
        if trimmed == 1 { "" } else { "s" },
        post.map_or(0, |s| s.fill_ms),
        target_ms
    );
    true
}

fn finalize_audio_output(
    shared: &Shared,
    state: &mut AudioState,
    timestamp: u64,
    frames: u32,
    (rate, pts_end_ns): (u32, i64),
) {
    let obs_end_ns = timestamp + timing::frames_to_ns(u64::from(frames), rate);
    state.mapping.publish(obs_end_ns, pts_end_ns);
    shared.conn.total_audio_frames.fetch_add(1, Relaxed);
}

fn ensure_scratch(buf: &mut Vec<f32>, need: usize) {
    if buf.len() < need {
        buf.resize(need, 0.0);
    }
}

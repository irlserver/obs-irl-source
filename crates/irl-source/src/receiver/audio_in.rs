//! Decoded audio intake on the receiver thread (`f32` end-to-end).

use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::{AVSampleFormat, AudioResampler, Rational};
use irl_core::{
    AudioBuffer, AudioFormat, AvUs, LastSample, ObsNs, PtsAction, PtsNs, PtsRepair, consts, dsp,
    timing,
};

use crate::receiver::ReceiverFlags;
use crate::shared::{PumpReset, Shared};

/// Timestamp metadata travelling with one decoded audio frame.
#[derive(Debug, Clone, Copy)]
pub struct AudioFrameMeta {
    pub tb: Rational,
    pub received: ObsNs,
}

/// Receiver-thread audio intake: resampler, `f32` scratch, PTS repair, and last sample.
pub struct AudioIntake {
    swr: Option<AudioResampler>,
    scratch: Vec<f32>,
    pts: Option<PtsRepair>,
    last_sample: LastSample,
    last_buf_format: Option<AudioFormat>,
    last_fill_ms: i32,
    warmup_active: bool,
}

impl Default for AudioIntake {
    fn default() -> Self {
        Self {
            swr: None,
            scratch: Vec::new(),
            pts: None,
            last_sample: LastSample::default(),
            last_buf_format: None,
            last_fill_ms: 0,
            warmup_active: true,
        }
    }
}

impl AudioIntake {
    pub fn reset(&mut self) {
        self.swr = None;
        if let Some(pts) = self.pts.as_mut() {
            pts.reset();
        }
        self.last_sample = LastSample::default();
        self.last_buf_format = None;
        self.last_fill_ms = 0;
        self.warmup_active = true;
    }

    #[must_use]
    pub fn last_fill_ms(&self) -> i32 {
        self.last_fill_ms
    }

    pub fn set_last_fill_ms(&mut self, fill_ms: i32) {
        self.last_fill_ms = fill_ms;
    }

    pub fn init_pts_repair(&mut self, tb: Rational) {
        self.pts = Some(PtsRepair::new(
            consts::SMALL_GAP_MS,
            consts::LARGE_GAP_MS,
            tb.num,
            tb.den,
        ));
    }

    /// Process one decoded audio frame into the jitter buffer.
    pub fn handle_frame(
        &mut self,
        shared: &Shared,
        flags: &mut ReceiverFlags,
        frame: &ffmpeg::Frame,
        meta: AudioFrameMeta,
    ) {
        let Some(fmt) = AudioFormat::new(frame.sample_rate(), frame.channels()) else {
            return;
        };
        let Some((verdict, pts_tb, duration)) = self.evaluate_pts(frame, fmt, meta.tb) else {
            return;
        };
        if !count_verdict(shared, verdict) {
            return;
        }
        // A new timeline holds even when the warm-up below discards the frame
        // that starts it. A new sender often changes the format too, which
        // re-arms the warm-up, and video and the lip-sync hold would keep
        // measuring against the old sender's timeline.
        if verdict.action == PtsAction::Reset {
            reset_timeline(shared, flags);
            self.last_fill_ms = 0;
        }
        self.ensure_buffer_format(shared, fmt);
        if self.consume_startup_warmup(shared, frame.nb_samples(), fmt.rate() as i32) {
            return;
        }

        let inserted_silence = match verdict.action {
            PtsAction::Silence { duration_ms } if duration_ms > 0 => {
                self.insert_silence(shared, fmt, duration_ms, (verdict.corrected_pts, pts_tb))
            }
            PtsAction::Pass
            | PtsAction::Interpolate
            | PtsAction::Silence { .. }
            | PtsAction::Reset
            | PtsAction::Repeat => false,
        };

        let Some((out_samples, in_scratch)) =
            self.prepare_f32_pcm(frame, fmt, (duration, pts_tb), inserted_silence)
        else {
            return;
        };
        if shared.hot.wait_for_keyframe.load(Relaxed)
            && flags.has_video_stream
            && !shared.video_flags.first_keyframe.load(Relaxed)
        {
            return;
        }

        let sample_count = out_samples as usize * fmt.channels();
        let pcm: &[f32] = if in_scratch {
            &self.scratch[..sample_count]
        } else {
            let Some(slice) = frame.interleaved_f32() else {
                return;
            };
            &slice[..sample_count.min(slice.len())]
        };

        let frame_pts = PtsNs(ffmpeg::rescale_q(
            verdict.corrected_pts,
            pts_tb,
            ffmpeg::NS_TIME_BASE,
        ));
        if let Some(buf) = shared.audio_buf().as_mut() {
            buf.write_pts(pcm, frame_pts);
            self.last_fill_ms = buf.fill_ms();
        }
        self.last_sample.remember(pcm, fmt.channels());

        let mut state = shared.audio_state();
        state.latest_audio_stream_pts = Some(frame_pts);
        state.decoded_frame_samples = out_samples;
        crate::audio::hold::observe_audio_frame(shared, &mut state, meta.received, frame_pts);
    }

    fn prepare_f32_pcm(
        &mut self,
        frame: &ffmpeg::Frame,
        fmt: AudioFormat,
        (duration, pts_tb): (i64, Rational),
        inserted_silence: bool,
    ) -> Option<(i32, bool)> {
        let (out_samples, in_scratch) =
            if frame.sample_format() != AVSampleFormat::AV_SAMPLE_FMT_FLT {
                (self.resample(frame, fmt, duration, pts_tb)?, true)
            } else if inserted_silence {
                let slice = frame.interleaved_f32()?;
                self.scratch.clear();
                self.scratch.extend_from_slice(slice);
                (frame.nb_samples(), true)
            } else {
                (frame.nb_samples(), false)
            };

        let sample_count = out_samples as usize * fmt.channels();
        if sample_count == 0 {
            return None;
        }
        if inserted_silence {
            dsp::apply_fade_in(
                &mut self.scratch[..sample_count],
                fmt.channels(),
                fmt.rate(),
            );
        }
        Some((out_samples, in_scratch))
    }

    fn evaluate_pts(
        &mut self,
        frame: &ffmpeg::Frame,
        fmt: AudioFormat,
        tb: Rational,
    ) -> Option<(irl_core::Verdict, Rational, i64)> {
        let pts = self.pts.as_mut()?;
        let input_pts = if let Some(value) = frame.best_effort_pts() {
            value
        } else if let Some((last_pts, last_duration)) = pts.last() {
            last_pts + last_duration
        } else {
            irl_warn!("Dropping audio frame without valid PTS");
            return None;
        };

        let mut duration = frame.duration();
        if duration <= 0 && frame.nb_samples() > 0 {
            duration = ffmpeg::rescale_q(
                i64::from(frame.nb_samples()),
                Rational::new(1, fmt.rate() as i32),
                tb,
            );
        }
        duration = duration.max(1);

        let verdict = pts.evaluate(input_pts, duration);
        let (tb_num, tb_den) = pts.time_base();
        Some((verdict, Rational::new(tb_num, tb_den), duration))
    }

    fn insert_silence(
        &mut self,
        shared: &Shared,
        fmt: AudioFormat,
        silence_ms: i32,
        (corrected_pts, pts_tb): (i64, Rational),
    ) -> bool {
        let silence_samples = fmt.ms_to_samples(silence_ms);
        if silence_samples == 0 {
            return false;
        }
        if self.scratch.len() < silence_samples {
            self.scratch.resize(silence_samples, 0.0);
        }
        let last = self.last_sample;
        dsp::shape_silence_from_last(
            &mut self.scratch[..silence_samples],
            fmt.channels(),
            fmt.rate(),
            &last,
        );

        let silence_pts = PtsNs(
            (ffmpeg::rescale_q(corrected_pts, pts_tb, ffmpeg::NS_TIME_BASE)
                - i64::from(silence_ms) * 1_000_000)
                .max(0),
        );
        shared.audio_buf().as_mut().is_some_and(|buf| {
            buf.write_pts(&self.scratch[..silence_samples], silence_pts);
            self.last_fill_ms = buf.fill_ms();
            true
        })
    }

    fn resample(
        &mut self,
        frame: &ffmpeg::Frame,
        fmt: AudioFormat,
        duration: i64,
        pts_tb: Rational,
    ) -> Option<i32> {
        let rate = fmt.rate() as i32;
        let channels = fmt.channels() as i32;
        if self.swr.as_ref().is_none_or(|swr| !swr.matches(frame)) {
            self.swr = AudioResampler::to_interleaved_f32(frame, channels, rate).ok();
        }
        let swr = self.swr.as_mut()?;

        let expected = timing::expected_samples(
            duration,
            pts_tb.num,
            pts_tb.den,
            fmt.rate(),
            frame.nb_samples(),
        );
        let soft_comp = timing::soft_compensation_samples(expected, frame.nb_samples());
        if soft_comp != 0 {
            let _ = swr.set_compensation(soft_comp, frame.nb_samples());
        }

        let max_out = swr.out_samples(frame.nb_samples()) + soft_comp.abs() + 32;
        let need = max_out as usize * fmt.channels();
        if self.scratch.len() < need {
            self.scratch.resize(need, 0.0);
        }
        let out_samples = swr
            .convert_from_frame(&mut self.scratch[..need], max_out, frame)
            .ok()?;
        (out_samples > 0).then_some(out_samples)
    }
    fn ensure_buffer_format(&mut self, shared: &Shared, fmt: AudioFormat) {
        if self.last_buf_format == Some(fmt) {
            return;
        }
        if shared
            .audio_buf()
            .as_ref()
            .is_some_and(|b| b.format() == fmt)
        {
            self.last_buf_format = Some(fmt);
            shared.audio_state().sample_rate = fmt.rate();
            return;
        }
        let mut state = shared.audio_state();
        let max_ms = crate::audio::hold::buffer_max_ms(shared, &state);
        let mut guard = shared.audio_buf();
        match guard.as_mut() {
            Some(buf) => buf.reconfigure(fmt, max_ms),
            None => {
                *guard = Some(AudioBuffer::new(
                    fmt,
                    shared.hot.watermarks().target_ms,
                    max_ms,
                ));
            }
        }
        drop(guard);

        state.clock.stand_down();
        state.request_pump_reset(PumpReset::ForgetLastSample);
        state.mapping.clear();
        state.latest_audio_stream_pts = None;
        state.sample_rate = fmt.rate();
        state.startup_warmup_remaining_ms = consts::STARTUP_AUDIO_WARMUP_MS;
        self.last_buf_format = Some(fmt);
        self.last_fill_ms = 0;
        self.warmup_active = true;
    }

    fn consume_startup_warmup(&mut self, shared: &Shared, samples: i32, sample_rate: i32) -> bool {
        if !self.warmup_active {
            return false;
        }
        let frame_ms = if samples <= 0 || sample_rate <= 0 {
            0
        } else {
            (i64::from(samples) * 1000 / i64::from(sample_rate)).max(1) as i32
        };
        let mut state = shared.audio_state();
        if state.startup_warmup_remaining_ms > 0 {
            state.startup_warmup_remaining_ms =
                (state.startup_warmup_remaining_ms - frame_ms).max(0);
            if state.startup_warmup_remaining_ms == 0 {
                self.warmup_active = false;
            }
            return true;
        }
        self.warmup_active = false;
        false
    }
}

/// Record `verdict` in the connection's stats. Returns `false` for a frame
/// that repeats audio already taken, which goes no further.
fn count_verdict(shared: &Shared, verdict: irl_core::Verdict) -> bool {
    let conn = &shared.conn;
    match verdict.action {
        PtsAction::Repeat => {
            conn.audio_repeats.fetch_add(1, Relaxed);
            return false;
        }
        PtsAction::Pass => {}
        PtsAction::Interpolate | PtsAction::Silence { .. } | PtsAction::Reset => {
            conn.pts_max_gap_ms.fetch_max(verdict.gap_ms, Relaxed);
        }
    }
    true
}

/// Start a new stream timeline: the old one's audio, playout mapping and
/// lip-sync measurements go, and video forgets its delay.
fn reset_timeline(shared: &Shared, flags: &mut ReceiverFlags) {
    let mut state = shared.audio_state();
    if let Some(buf) = shared.audio_buf().as_mut() {
        buf.flush();
    }
    crate::audio::reset_stream_timing_state(shared, &mut state);
    crate::audio::mark_audio_recovery(
        &mut state,
        AvUs(ffmpeg::gettime_us() as u64),
        consts::AUDIO_RECOVERY_HOLD_US,
    );
    drop(state);
    shared.video_flags.timeline_reset.store(true, Relaxed);
    flags.clear_audio_errors();
}

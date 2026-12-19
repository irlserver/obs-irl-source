//! Stream open/close, decoder setup, reconnection, and periodic stats logging.

use std::ffi::CString;
use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::{
    AVPixelFormat, Codec, CodecContext, CodecOptions, FormatContext, HwDeviceContext, MediaType,
    StreamRef,
};
use irl_core::{AvUs, HwDecode, ObsNs, consts};

use crate::audio;
use crate::receiver::{ActiveSession, AudioStream, PrevStreams, Receiver, VideoStream, probe};
use crate::shared::{AudioState, ConnectionEnd, PumpReset, Shared, VideoDecoder};

fn nvdec_get_format(codec: Codec, offered: &[AVPixelFormat]) -> AVPixelFormat {
    let picked = probe::pick_cuda_format(codec, offered);
    if picked == AVPixelFormat::AV_PIX_FMT_NONE {
        irl_error!("NVDEC requested, but the decoder offered no CUDA hardware format");
    }
    picked
}

fn open_audio_decoder(stream: StreamRef<'_>) -> Option<CodecContext> {
    let codec = Codec::find_decoder(stream.codec_id())?;
    let opts = CodecOptions {
        pkt_timebase: Some(stream.time_base()),
        threads: Some((1, 0)),
        ..CodecOptions::default()
    };
    match CodecContext::open(codec, &stream, &opts) {
        Ok(ctx) => Some(ctx),
        Err(err) => {
            irl_warn!("Decoder failed to open: {err}");
            None
        }
    }
}

fn open_audio_stream(stream: StreamRef<'_>) -> Option<AudioStream> {
    let index = stream.index() as i32;
    let codec_id = stream.codec_id();
    let Some(dec) = open_audio_decoder(stream) else {
        irl_warn!("Failed to open audio decoder for stream {index}");
        return None;
    };
    let (rate, ch) = stream.audio_params();
    irl_info!(
        "Audio stream {index}: {} {rate}Hz {ch}ch",
        ffmpeg::codec_name(codec_id)
    );
    Some(AudioStream {
        index,
        codec_id,
        tb: stream.time_base(),
        dec,
    })
}

fn open_video_decoder(
    stream: StreamRef<'_>,
    hw_decode: HwDecode,
    hw_device: &mut Option<HwDeviceContext>,
) -> Option<CodecContext> {
    let codec = Codec::find_decoder(stream.codec_id())?;
    let force_nvdec = hw_decode == HwDecode::Nvdec;

    if hw_decode != HwDecode::Off && hw_device.is_none() {
        let types = if force_nvdec {
            probe::NVDEC_DEVICE_TYPES
        } else {
            probe::HW_DEVICE_TYPES
        };
        *hw_device = HwDeviceContext::probe(types, &mut |kind, err| {
            irl_info!(
                "Hardware device {} unavailable: {err}",
                ffmpeg::hwdevice_type_name(kind)
            );
        });
        if let Some(dev) = hw_device.as_ref() {
            irl_info!(
                "Using hardware device: {}",
                ffmpeg::hwdevice_type_name(dev.kind())
            );
        }
    }
    if force_nvdec && hw_device.is_none() {
        irl_error!("NVDEC was selected, but no CUDA device is available");
        return None;
    }

    let opts = CodecOptions {
        pkt_timebase: Some(stream.time_base()),
        threads: Some((
            consts::VIDEO_DECODER_THREADS,
            ffmpeg::sys::FF_THREAD_FRAME | ffmpeg::sys::FF_THREAD_SLICE,
        )),
        flags: ffmpeg::sys::AV_CODEC_FLAG_LOW_DELAY as i32,
        flags2: ffmpeg::sys::AV_CODEC_FLAG2_FAST,
        error_concealment: ffmpeg::sys::FF_EC_FAVOR_INTER,
        extra_hw_frames: Some(consts::VIDEO_EXTRA_HW_FRAMES),
        hw_device: hw_device.as_ref(),
        get_format: force_nvdec.then_some(nvdec_get_format as ffmpeg::GetFormatFn),
    };

    match CodecContext::open(codec, &stream, &opts) {
        Ok(ctx) => Some(ctx),
        Err(err) => {
            let had_hw = hw_device.is_some();
            *hw_device = None;
            if had_hw && !force_nvdec {
                irl_info!("Hardware decode failed, falling back to software");
                return open_video_decoder(stream, HwDecode::Off, hw_device);
            }
            if force_nvdec {
                irl_error!("NVDEC decoder failed ({err}); software fallback is disabled");
            } else {
                irl_warn!("Decoder failed to open: {err}");
            }
            None
        }
    }
}

/// Fade buffered audio out over `FADE_DURATION_MS` and submit on disconnect.
pub fn fade_out_buffered_audio(
    shared: &Shared,
    state: &mut AudioState,
    sink: &dyn audio::AudioSink,
    now_ns: impl FnOnce() -> ObsNs,
) {
    let mut guard = shared.audio_buf();
    let Some(buf) = guard.as_mut() else { return };

    let buffered_ms = buf.fill_ms();
    if buffered_ms <= 0 || !state.clock.is_primed() {
        return;
    }
    let fmt = buf.format();
    let fade_samples = fmt.ms_to_samples(consts::FADE_DURATION_MS.min(buffered_ms));
    if fade_samples == 0 {
        return;
    }

    let mut fade_buf = vec![0.0f32; fade_samples];
    let got = buf.read_with_fade_out(&mut fade_buf);
    drop(guard);
    if got == 0 {
        return;
    }

    let rate = fmt.rate();
    let channels = fmt.channels();
    let frames = (got / channels) as u32;
    let Some(next_ts) = state.clock.next_ts(rate) else {
        return;
    };
    if next_ts < now_ns() {
        return;
    }
    let Some(timestamp) = state.clock.claim(frames, rate) else {
        return;
    };
    sink.output_audio(&obs::AudioFrame::interleaved_f32(
        &fade_buf[..got],
        frames,
        obs::SpeakerLayout::from_channels(channels as u32),
        rate,
        timestamp.as_ns(),
    ));
}

impl Receiver {
    fn open_stream_attempt(&mut self, fast_probe: bool) -> bool {
        let url = self.shared.cfg.url.clone();
        let url_str = url.to_string_lossy().into_owned();
        let extra = self.shared.cfg.ffmpeg_options.as_deref();

        let mut opts = ffmpeg::Dictionary::new();
        for (key, value) in irl_core::url::demuxer_options(&url_str, extra, fast_probe) {
            if let (Ok(k), Ok(v)) = (CString::new(key), CString::new(value)) {
                let _ = opts.set(&k, &v);
            }
        }

        let awaits_caller = irl_core::awaits_caller(&url_str, extra);
        self.shared.interrupt.set_awaits_caller(awaits_caller);
        crate::log::log_input_url("Connecting to", &url);
        if awaits_caller {
            irl_info!("Listening for the sender to call in; no I/O deadline until it does");
        }

        let mut fmt = match FormatContext::open(&url, opts, self.shared.interrupt.clone()) {
            Ok((fmt, _)) => fmt,
            Err(err) => {
                irl_warn!("Failed to open input: {err}");
                return false;
            }
        };
        irl_info!("Input opened, probing streams...");
        if fmt.find_stream_info().is_err() {
            irl_warn!("Failed to find stream info");
            return false;
        }

        let Some(session) = self.build_session(fmt) else {
            irl_warn!("No usable audio or video streams found");
            self.close_ffmpeg();
            return false;
        };
        irl_info!(
            "Stream opened (video={}, audio={})",
            session.video.as_ref().map_or(-1, |v| v.index),
            session.audio.as_ref().map_or(-1, |a| a.index),
        );
        if let Some(audio) = &session.audio {
            self.audio_in.init_pts_repair(audio.tb);
        }
        self.session = Some(session);
        true
    }

    fn build_session(&mut self, fmt: FormatContext) -> Option<ActiveSession> {
        let mut hw_device = None;
        let mut video = None;
        let mut audio = None;

        for stream in fmt.streams() {
            match stream.media_type() {
                MediaType::Video if video.is_none() => {
                    video = self.open_video_stream(stream, &mut hw_device);
                }
                MediaType::Audio if audio.is_none() => {
                    audio = open_audio_stream(stream);
                }
                MediaType::Video | MediaType::Audio | MediaType::Other => {}
            }
        }
        if video.is_none() && audio.is_none() {
            return None;
        }
        self.flags.has_video_stream = video.is_some();
        self.shared
            .flags
            .video_present
            .store(video.is_some(), Relaxed);
        self.shared
            .flags
            .audio_present
            .store(audio.is_some(), Relaxed);

        Some(ActiveSession {
            fmt,
            audio,
            video,
            _hw_device: hw_device,
            eagain_since: None,
            last_stats: ObsNs(0),
        })
    }

    fn open_video_stream(
        &self,
        stream: StreamRef<'_>,
        hw_device: &mut Option<HwDeviceContext>,
    ) -> Option<VideoStream> {
        let index = stream.index() as i32;
        let codec_id = stream.codec_id();
        let Some(dec) = open_video_decoder(stream, self.shared.cfg.hw_decode, hw_device) else {
            irl_warn!(
                "Failed to open video decoder for stream {index} ({})",
                ffmpeg::codec_name(codec_id)
            );
            return None;
        };
        let hw = dec.has_hw_device();
        let path = hw_device
            .as_ref()
            .filter(|_| hw)
            .map_or("SW", |d| ffmpeg::hwdevice_type_name(d.kind()));
        let (w, h) = stream.dimensions();
        irl_info!(
            "Video stream {index}: {} {w}x{h} ({path} requested, using_hw={})",
            ffmpeg::codec_name(codec_id),
            i32::from(hw),
        );
        self.shared.video.install_decoder(VideoDecoder {
            ctx: dec,
            time_base: stream.time_base(),
            codec_id,
        });
        Some(VideoStream {
            index,
            codec_id,
            tb: stream.time_base(),
        })
    }

    pub(super) fn open_stream(&mut self) -> bool {
        if self.prev_streams != PrevStreams::Unknown && self.open_stream_attempt(true) {
            let next = self
                .session
                .as_ref()
                .map_or(PrevStreams::Unknown, PrevStreams::from_session);
            let missing = (self.prev_streams.expects_video() && !next.expects_video())
                || (self.prev_streams.expects_audio() && !next.expects_audio());
            if !missing {
                self.prev_streams = next;
                return true;
            }
            irl_info!(
                "Fast probe missed a stream the previous session had (video={}, audio={}), re-probing in full",
                self.session
                    .as_ref()
                    .and_then(|s| s.video.as_ref())
                    .map_or(-1, |v| v.index),
                self.session
                    .as_ref()
                    .and_then(|s| s.audio.as_ref())
                    .map_or(-1, |a| a.index),
            );
            self.close_ffmpeg();
        }
        if !self.open_stream_attempt(false) {
            return false;
        }
        self.prev_streams = self
            .session
            .as_ref()
            .map_or(PrevStreams::Unknown, PrevStreams::from_session);
        true
    }

    pub(super) fn close_ffmpeg(&mut self) {
        self.session = None;
        self.shared.flags.audio_present.store(false, Relaxed);
        self.shared.flags.video_present.store(false, Relaxed);
        self.audio_in.reset();
        self.flags.reset();
    }

    pub(super) fn prepare_new_connection(&mut self) {
        self.shared.flags.reconnecting.store(false, Relaxed);
        self.shared.video_flags.first_keyframe.store(false, Relaxed);
        self.shared.conn.request_fallback_reanchor();
        self.shared.conn.video_playing.store(false, Relaxed);
        self.shared.conn.video_arrival_pts_ns.store(0, Relaxed);

        let mut state = self.shared.audio_state();
        state.request_pump_reset(PumpReset::Connection);
        state.startup_warmup_remaining_ms = consts::STARTUP_AUDIO_WARMUP_MS;
        audio::hold::reset_connection(&self.shared, &mut state);
    }

    pub(super) fn wait_for_reconnect(&mut self) -> bool {
        self.shared.flags.reconnecting.store(true, Relaxed);
        let delay_s = self.shared.hot.reconnect_delay_s.load(Relaxed);
        irl_info!("Reconnecting in {delay_s}s...");
        probe::reconnect_sleep(delay_s, &self.shared.flags.thread_active);
        self.shared.is_active()
    }

    pub(super) fn handle_stream_read_error(&mut self, err: ffmpeg::Error) {
        irl_warn!(
            "Stream read error: {err} (video_frames={}, audio_frames={})",
            self.shared.conn.total_video_frames.load(Relaxed),
            self.shared.conn.total_audio_frames.load(Relaxed)
        );
        self.end_connection();
    }

    pub(super) fn ended_by_codec_change(&mut self, index: i32) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let Some(opened) = session.codec_for_stream(index) else {
            return false;
        };
        let Some(now) = session.fmt.stream(index as usize).map(|s| s.codec_id()) else {
            return false;
        };
        if now == opened {
            return false;
        }
        irl_warn!(
            "Stream {index} changed codec from {} to {} mid-connection, likely a new sender on the same stream; reconnecting to decode it",
            ffmpeg::codec_name(opened),
            ffmpeg::codec_name(now)
        );
        self.end_connection();
        true
    }

    fn end_connection(&mut self) {
        let shared = self.shared.clone();
        shared.flags.reconnecting.store(true, Relaxed);
        {
            let mut state = shared.audio_state();
            fade_out_buffered_audio(&shared, &mut state, &shared.source, || {
                ObsNs(obs::time::gettime_ns())
            });
        }
        self.close_ffmpeg();
        shared.video.end_connection(ConnectionEnd {
            clear: shared.hot.clear_on_disconnect.load(Relaxed),
        });

        {
            let mut state = shared.audio_state();
            if let Some(buf) = shared.audio_buf().as_mut() {
                buf.flush();
            }
            audio::reset_stream_timing_state(&shared, &mut state);
            audio::mark_audio_recovery(
                &mut state,
                AvUs(ffmpeg::gettime_us() as u64),
                consts::AUDIO_RESET_RECOVERY_HOLD_US,
            );
            state.request_pump_reset(PumpReset::Connection);
            shared.conn.video_corrupt_held.store(0, Relaxed);
        }

        let conn = &shared.conn;
        conn.set_current_speed(1.0);
        conn.audio_output_restarts.store(0, Relaxed);
        conn.audio_underruns.store(0, Relaxed);
        conn.audible_skipped_chunks.store(0, Relaxed);
        conn.pts_max_gap_ms.store(0, Relaxed);
        conn.audio_repeats.store(0, Relaxed);
        conn.total_audio_frames.store(0, Relaxed);
    }

    pub(super) fn log_receiver_stats(&mut self) {
        let now = ObsNs(obs::time::gettime_ns());
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if now.saturating_sub(session.last_stats) <= consts::STATS_LOG_INTERVAL_NS {
            return;
        }
        session.last_stats = now;
        log_stats_line(&self.shared, self.audio_fill_ms());
    }
}

fn log_stats_line(shared: &Shared, buf_ms: i32) {
    let (conn, lifetime, vq) = (&shared.conn, &shared.lifetime, shared.video.stats());
    let (av_drift_ms, av_skew_ms) = {
        let state = shared.audio_state();
        (
            crate::source::av_drift_ms(&state),
            crate::source::av_skew_ms(shared, &state),
        )
    };
    let v_interval = conn.video_frame_interval_ns.load(Relaxed);
    let ll = if shared.cfg.low_latency_audio {
        "on"
    } else {
        "off"
    };
    let ctrl = if shared.hot.adaptive_speed.load(Relaxed) {
        ""
    } else {
        " ctrl=off"
    };
    let vfps = if v_interval > 0 {
        1e9 / v_interval as f64
    } else {
        0.0
    };

    irl_info!(
        "Stats: video={} audio={} buf={buf_ms}ms peak={}ms target={}ms speed={:.3} ll={ll}{ctrl} \
         max_gap={}ms repeats={} underruns={} restarts={} av_drift={av_drift_ms}ms av_skew={av_skew_ms}ms \
         hold={}ms vdelay={}ms vfps={vfps:.1} vq_drops={} \
         pktq={}/{}({}KB,{}ms) paced={}/{}({}MB) eagain={}/{} pktdrop={}/{} res={}x{}",
        conn.total_video_frames.load(Relaxed),
        conn.total_audio_frames.load(Relaxed),
        lifetime.audio_fill_peak_ms.load(Relaxed),
        shared.hot.watermarks().target_ms,
        f64::from(conn.current_speed()),
        conn.pts_max_gap_ms.load(Relaxed),
        conn.audio_repeats.load(Relaxed),
        conn.audio_underruns.load(Relaxed),
        conn.audio_output_restarts.load(Relaxed),
        conn.audio_hold_ms.load(Relaxed),
        conn.video_delay_ns.load(Relaxed) / 1_000_000,
        lifetime.video_queue_drops.load(Relaxed),
        vq.packets,
        lifetime.video_queue_peak.load(Relaxed),
        vq.bytes / 1024,
        vq.span_ns / 1_000_000,
        lifetime.pacing_now.load(Relaxed),
        lifetime.pacing_peak.load(Relaxed),
        lifetime.pacing_bytes.load(Relaxed) / (1024 * 1024),
        lifetime.video_pkt_eagain.load(Relaxed),
        lifetime.audio_pkt_eagain.load(Relaxed),
        lifetime.video_pkt_dropped.load(Relaxed),
        lifetime.audio_pkt_dropped.load(Relaxed),
        conn.last_video_width.load(Relaxed),
        conn.last_video_height.load(Relaxed)
    );
}

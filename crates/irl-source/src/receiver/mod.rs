//! Receiver thread: demux, audio decode, and video packet forwarding.

pub mod audio_in;
pub mod decode;
pub mod probe;
pub mod stream;

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::{AVCodecID, CodecContext, FormatContext, Frame, HwDeviceContext, Packet, Rational};
use irl_core::{AvUs, ObsNs, consts};

use crate::decode_util::DecodeBurst;
use crate::receiver::audio_in::AudioIntake;
use crate::shared::Shared;

/// Receiver-thread state shared between `decode.rs` and `audio_in.rs`.
#[derive(Debug, Default)]
pub struct ReceiverFlags {
    pub has_video_stream: bool,
    pub(crate) audio_burst: DecodeBurst,
}

impl ReceiverFlags {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn clear_audio_errors(&mut self) {
        self.audio_burst.reset();
    }
}

/// Which streams the previous session carried, so reconnects can fast-probe.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum PrevStreams {
    #[default]
    Unknown,
    VideoOnly,
    AudioOnly,
    AudioVideo,
}

impl PrevStreams {
    fn from_session(session: &ActiveSession) -> Self {
        match (session.video.is_some(), session.audio.is_some()) {
            (true, true) => Self::AudioVideo,
            (true, false) => Self::VideoOnly,
            (false, true) => Self::AudioOnly,
            (false, false) => Self::Unknown,
        }
    }

    fn expects_video(self) -> bool {
        matches!(self, Self::VideoOnly | Self::AudioVideo)
    }

    fn expects_audio(self) -> bool {
        matches!(self, Self::AudioOnly | Self::AudioVideo)
    }
}

pub(super) struct AudioStream {
    pub index: i32,
    pub codec_id: AVCodecID,
    pub tb: Rational,
    pub dec: CodecContext,
}

pub(super) struct VideoStream {
    pub index: i32,
    pub codec_id: AVCodecID,
    pub tb: Rational,
}

/// Live demuxer + decoders for one open connection; dropping closes everything.
pub(super) struct ActiveSession {
    pub fmt: FormatContext,
    pub audio: Option<AudioStream>,
    pub video: Option<VideoStream>,
    pub _hw_device: Option<HwDeviceContext>,
    pub eagain_since: Option<AvUs>,
    pub last_stats: ObsNs,
}

impl ActiveSession {
    fn retry_eagain(&mut self, now: AvUs) -> bool {
        let since = *self.eagain_since.get_or_insert(now);
        now.saturating_sub(since) < consts::IO_STALL_TIMEOUT_US
    }

    fn codec_for_stream(&self, index: i32) -> Option<AVCodecID> {
        if let Some(v) = &self.video
            && v.index == index
        {
            return Some(v.codec_id);
        }
        if let Some(a) = &self.audio
            && a.index == index
        {
            return Some(a.codec_id);
        }
        None
    }
}

/// Everything the receiver thread owns for one run.
pub struct Receiver {
    shared: Arc<Shared>,
    session: Option<ActiveSession>,
    prev_streams: PrevStreams,
    flags: ReceiverFlags,
    audio_in: AudioIntake,
    pkt: Packet,
    frame: Frame,
}

impl Receiver {
    fn new(shared: Arc<Shared>) -> Result<Self, Arc<Shared>> {
        let (Ok(pkt), Ok(frame)) = (Packet::new(), Frame::new()) else {
            return Err(shared);
        };
        Ok(Self {
            shared,
            session: None,
            prev_streams: PrevStreams::Unknown,
            flags: ReceiverFlags::default(),
            audio_in: AudioIntake::default(),
            pkt,
            frame,
        })
    }

    fn audio_fill_ms(&self) -> i32 {
        self.shared
            .audio_buf()
            .as_ref()
            .map_or(0, irl_core::AudioBuffer::fill_ms)
    }

    fn run(&mut self) {
        crate::log::log_input_url("Receiver thread started for", &self.shared.cfg.url);
        self.prev_streams = PrevStreams::Unknown;

        while self.shared.is_active() {
            if self.session.is_none() {
                if !self.open_stream() {
                    if !self.wait_for_reconnect() {
                        break;
                    }
                    continue;
                }
                self.prepare_new_connection();
            }

            if !self.apply_read_backpressure() {
                break;
            }
            if !self.read_and_dispatch() {
                continue;
            }
            self.log_receiver_stats();
        }

        self.close_ffmpeg();
        self.shared.video.drain();
    }

    /// Read one packet from the active session and dispatch it.
    fn read_and_dispatch(&mut self) -> bool {
        let read = {
            let Some(session) = self.session.as_mut() else {
                return false;
            };
            session.fmt.read_frame(&mut self.pkt)
        };
        match read {
            Err(err) if err.is_eagain() => {
                let retry = self
                    .session
                    .as_mut()
                    .is_some_and(|s| s.retry_eagain(AvUs(ffmpeg::gettime_us() as u64)));
                if retry {
                    self.pkt.unref();
                    ffmpeg::usleep(1000);
                    return false;
                }
                self.handle_stream_read_error(err);
                return false;
            }
            Err(err) => {
                if let Some(s) = self.session.as_mut() {
                    s.eagain_since = None;
                }
                self.handle_stream_read_error(err);
                return false;
            }
            Ok(()) => {
                if let Some(s) = self.session.as_mut() {
                    s.eagain_since = None;
                }
            }
        }

        let index = self.pkt.stream_index();
        if self.ended_by_codec_change(index) {
            self.pkt.unref();
            return false;
        }
        let is_audio = self
            .session
            .as_ref()
            .and_then(|s| s.audio.as_ref())
            .is_some_and(|a| a.index == index);
        let is_video = self
            .session
            .as_ref()
            .and_then(|s| s.video.as_ref())
            .is_some_and(|v| v.index == index);

        if is_audio {
            self.handle_audio_packet();
        } else if is_video {
            self.push_video_packet();
        }
        self.pkt.unref();
        true
    }

    fn apply_read_backpressure(&mut self) -> bool {
        if self.session.as_ref().is_none_or(|s| s.audio.is_none())
            || self.shared.cfg.low_latency_audio
        {
            return true;
        }
        let buffer_max_ms = self.shared.hot.watermarks().max_ms;
        let pace_ms = buffer_max_ms
            .saturating_mul(3)
            .min(consts::BLEED_PACE_FILL_MS)
            .max(buffer_max_ms + 100);

        if self.audio_in.last_fill_ms() <= pace_ms {
            return true;
        }

        let mut paced = false;
        while self.shared.is_active() {
            let fill = self.audio_fill_ms();
            self.audio_in.set_last_fill_ms(fill);
            if fill <= pace_ms {
                break;
            }
            paced = true;
            obs::time::sleep_ms(5);
        }
        if paced {
            crate::audio::hold::read_was_paced(&self.shared);
        }
        self.shared.is_active()
    }
}

/// Receiver thread entry point.
pub fn receiver_thread(shared: Arc<Shared>) {
    match Receiver::new(shared) {
        Ok(mut receiver) => receiver.run(),
        Err(shared) => {
            irl_error!("Failed to allocate packet/frame, receiver exiting");
            shared.flags.thread_active.store(false, Relaxed);
        }
    }
}

//! Per-run shared state between the OBS thread and the three worker threads.
//!
//! Lock order: `obs_state` → `audio_state` → `audio_buf`.
//! `video.q` is never held together with any of them.

use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed,
};
use std::time::Duration;

use parking_lot::{Condvar, Mutex, MutexGuard};

use irl_core::{
    ArrivalFloor, AudioBuffer, AudioBursts, AudioHold, AvUs, HwDecode, ObsNs, OutputClock,
    PlayoutMapping, PtsNs, SkewPairing, SpeedTrim, Watermarks, consts,
};

/// Settings latched at stream open; changing any forces a restart.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub url: CString,
    pub ffmpeg_options: Option<String>,
    pub hw_decode: HwDecode,
    pub low_latency_audio: bool,
}

macro_rules! bool_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $off:ident, $on:ident $(,)? }, $pred:ident $(,)?) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        $vis enum $name {
            $off,
            $on,
        }

        impl From<bool> for $name {
            fn from(value: bool) -> Self {
                if value { Self::$on } else { Self::$off }
            }
        }

        impl $name {
            #[must_use]
            pub const fn $pred(self) -> bool {
                matches!(self, Self::$on)
            }
        }
    };
}

bool_enum!(
    pub enum AdaptiveSpeed {
        Off,
        On,
    },
    is_on
);
bool_enum!(
    pub enum KeyframeGate {
        Off,
        Wait,
    },
    is_wait
);
bool_enum!(
    pub enum DisconnectAction {
        Keep,
        Clear,
    },
    clears
);

/// Plain snapshot of live-swappable settings.
#[derive(Debug, Clone, Copy)]
pub struct HotValues {
    pub reconnect_delay_s: i32,
    pub adaptive_speed: AdaptiveSpeed,
    pub catchup_percent: i32,
    pub wait_for_keyframe: KeyframeGate,
    pub clear_on_disconnect: DisconnectAction,
    pub watermarks: Watermarks,
}

const fn pack_target(user_ms: i32, effective_target_ms: i32) -> u64 {
    ((user_ms as u32 as u64) << 32) | (effective_target_ms as u32 as u64)
}

const fn unpack_target(packed: u64) -> (i32, i32) {
    ((packed >> 32) as u32 as i32, packed as u32 as i32)
}

/// Live-swappable settings (`Config::apply_hot`).
pub struct HotConfig {
    pub reconnect_delay_s: AtomicI32,
    pub adaptive_speed: AtomicBool,
    pub catchup_percent: AtomicI32,
    pub wait_for_keyframe: AtomicBool,
    pub clear_on_disconnect: AtomicBool,
    /// Packed `(user_ms: i32, effective_target_ms: i32)`, written under `audio_state`.
    target: AtomicU64,
}

impl HotConfig {
    pub fn store(&self, hot: &HotValues) {
        self.reconnect_delay_s.store(hot.reconnect_delay_s, Relaxed);
        self.adaptive_speed
            .store(hot.adaptive_speed.is_on(), Relaxed);
        self.catchup_percent.store(hot.catchup_percent, Relaxed);
        self.wait_for_keyframe
            .store(hot.wait_for_keyframe.is_wait(), Relaxed);
        self.clear_on_disconnect
            .store(hot.clear_on_disconnect.clears(), Relaxed);
    }

    pub fn set_target(&self, user_ms: i32, effective: Watermarks) {
        self.target
            .store(pack_target(user_ms, effective.target_ms), Relaxed);
    }

    #[must_use]
    pub fn watermarks(&self) -> Watermarks {
        Watermarks::derive(unpack_target(self.target.load(Relaxed)).1)
    }

    #[must_use]
    pub fn user_target_ms(&self) -> i32 {
        unpack_target(self.target.load(Relaxed)).0
    }

    #[must_use]
    pub fn max_speed(&self) -> f32 {
        irl_core::catchup_speed_max(self.catchup_percent.load(Relaxed))
    }
}

/// Cross-thread video decode flags.
#[derive(Default)]
pub struct VideoFlags {
    pub first_keyframe: AtomicBool,
    pub timeline_reset: AtomicBool,
}

/// Run-level flags.
pub struct RunFlags {
    pub thread_active: Arc<AtomicBool>,
    pub reconnecting: AtomicBool,
    pub audio_present: AtomicBool,
    pub video_present: AtomicBool,
}

/// Deferred reset requested by the receiver thread for `AudioPump`-owned state.
///
/// Ordered by severity so multiple resets before the next pump iteration never
/// drop a stronger request (`Connection` > `Timing` > `ForgetLastSample`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PumpReset {
    /// Format changed: forget the concealment tail sample.
    ForgetLastSample,
    /// Audio/stream timing reset: reset pump timing state and fade the next audio
    /// in, keeping any connection ramp-in.
    Timing,
    /// New connection or disconnect: reset all pump state including `hold_wait` and fade in.
    Connection,
}

/// Cross-thread audio timing state under `Shared::audio_state`.
///
/// Pump-private fields (last sample, fade state machine, stuck-drain watch,
/// speed carry, aligning-read flag, prime wait gate) live on `AudioPump` and
/// are reset via `pending_pump_reset`.
#[derive(Debug, Default)]
pub struct AudioState {
    pub clock: OutputClock,
    pub mapping: PlayoutMapping,
    pub startup_warmup_remaining_ms: i32,
    pub decoded_frame_samples: i32,
    pub sample_rate: u32,
    pub latest_audio_stream_pts: Option<PtsNs>,
    pub recovery_until: Option<AvUs>,
    pub speed_trim: SpeedTrim,
    pub hold: AudioHold,
    pub hold_live: ArrivalFloor,
    pub skew_pairing: SkewPairing,
    pub bursts: AudioBursts,
    pub hold_skew_ms: i32,
    pub hold_bursts_ms: i32,
    pub hold_ms: i32,
    pub pending_pump_reset: Option<PumpReset>,
}

impl AudioState {
    #[must_use]
    pub fn playout_mapping(&self) -> PlayoutMapping {
        self.mapping
    }

    /// Record a deferred pump-state reset, preserving any stronger pending request.
    pub fn request_pump_reset(&mut self, reset: PumpReset) {
        self.pending_pump_reset = Some(
            self.pending_pump_reset
                .map_or(reset, |prev| prev.max(reset)),
        );
    }
}

/// Per-connection counters (zeroed with every new `Shared`).
#[derive(Default)]
pub struct ConnStats {
    pub total_audio_frames: AtomicU64,
    pub total_video_frames: AtomicU64,
    pub pts_max_gap_ms: AtomicI32,
    /// Audio frames dropped as repeats of audio already taken.
    pub audio_repeats: AtomicU64,
    pub audio_underruns: AtomicU64,
    pub audio_output_restarts: AtomicU64,
    pub audible_skipped_chunks: AtomicU64,
    pub video_corrupt_held: AtomicU64,
    pub current_speed_bits: AtomicU32,
    pub video_delay_ns: AtomicU64,
    pub audio_hold_ms: AtomicI32,
    pub video_arrival_pts_ns: AtomicI64,
    pub video_frame_interval_ns: AtomicI64,
    /// Incremented whenever the video-only fallback clock must re-anchor.
    pub fallback_reset_gen: AtomicU64,
    /// Set once the video play head anchors onto a live frame; cleared on disconnect.
    pub video_playing: AtomicBool,
    pub last_video_width: AtomicI32,
    pub last_video_height: AtomicI32,
}

impl ConnStats {
    #[must_use]
    pub fn current_speed(&self) -> f32 {
        let bits = self.current_speed_bits.load(Relaxed);
        if bits == 0 { 1.0 } else { f32::from_bits(bits) }
    }

    pub fn set_current_speed(&self, speed: f32) {
        self.current_speed_bits.store(speed.to_bits(), Relaxed);
    }

    /// Force the video-only fallback clock to re-anchor on its next frame.
    pub fn request_fallback_reanchor(&self) {
        self.fallback_reset_gen.fetch_add(1, Relaxed);
    }

    /// Clear receiver-side per-connection counters on disconnect.
    pub fn reset_audio_connection(&self) {
        self.video_corrupt_held.store(0, Relaxed);
        self.set_current_speed(1.0);
        self.audio_output_restarts.store(0, Relaxed);
        self.audio_underruns.store(0, Relaxed);
        self.audible_skipped_chunks.store(0, Relaxed);
        self.pts_max_gap_ms.store(0, Relaxed);
        self.audio_repeats.store(0, Relaxed);
        self.total_audio_frames.store(0, Relaxed);
    }

    /// Clear video-thread per-connection counters on disconnect.
    pub fn reset_video_connection(&self) {
        self.total_video_frames.store(0, Relaxed);
        self.request_fallback_reanchor();
        self.video_playing.store(false, Relaxed);
    }
}

/// Cumulative counters carried across runs.
#[derive(Default)]
pub struct LifetimeStats {
    pub video_queue_drops: AtomicU64,
    pub video_queue_peak: AtomicI32,
    pub pacing_now: AtomicI32,
    pub pacing_peak: AtomicI32,
    pub pacing_bytes: AtomicUsize,
    pub audio_fill_peak_ms: AtomicI32,
    pub video_pkt_eagain: AtomicU64,
    pub audio_pkt_eagain: AtomicU64,
    pub video_pkt_dropped: AtomicU64,
    pub audio_pkt_dropped: AtomicU64,
}

/// Compressed packet queued for the video thread.
pub struct TimedPacket {
    pub packet: ffmpeg::Packet,
    pub pts: PtsNs,
    pub bytes: usize,
    pub received: ObsNs,
}

/// Ordered messages from receiver → video thread.
pub enum VideoMsg {
    Decoder(Box<VideoDecoder>),
    Packet(TimedPacket),
}

/// Next unit of work popped from [`VideoChannel::take_work`].
pub enum VideoWork {
    End(ConnectionEnd),
    Msg(VideoMsg),
}

pub struct VideoDecoder {
    pub ctx: ffmpeg::CodecContext,
    pub time_base: ffmpeg::Rational,
    pub codec_id: ffmpeg::AVCodecID,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionEnd {
    pub clear: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VideoQueueStats {
    pub packets: usize,
    pub bytes: usize,
    pub span_ns: i64,
}

#[derive(Default)]
struct VideoQueue {
    msgs: VecDeque<VideoMsg>,
    packets: usize,
    bytes: usize,
    end_pending: Option<ConnectionEnd>,
}

impl VideoQueue {
    fn clear(&mut self) {
        self.msgs.clear();
        self.packets = 0;
        self.bytes = 0;
    }

    fn has_work(&self, has_room: bool) -> bool {
        self.end_pending.is_some()
            || matches!(self.msgs.front(), Some(VideoMsg::Decoder(_)))
            || (has_room && !self.msgs.is_empty())
    }

    /// O(1) in steady state (scans from each end past any rare decoder msg).
    fn span_ns(&self) -> i64 {
        let pts_of = |msg: &VideoMsg| match msg {
            VideoMsg::Packet(p) => Some(p.pts),
            VideoMsg::Decoder(_) => None,
        };
        match (
            self.msgs.iter().find_map(pts_of),
            self.msgs.iter().rev().find_map(pts_of),
        ) {
            (Some(a), Some(b)) => b.delta_ns(a).max(0),
            _ => 0,
        }
    }
}

/// Compressed video packet channel between receiver and video threads.
#[derive(Default)]
pub struct VideoChannel {
    q: Mutex<VideoQueue>,
    cv: Condvar,
}

impl VideoChannel {
    pub fn install_decoder(&self, decoder: VideoDecoder) {
        self.q
            .lock()
            .msgs
            .push_back(VideoMsg::Decoder(Box::new(decoder)));
        self.cv.notify_one();
    }

    pub fn push_packet(&self, packet: TimedPacket, lifetime: &LifetimeStats) {
        let mut q = self.q.lock();
        q.bytes += packet.bytes;
        q.packets += 1;
        q.msgs.push_back(VideoMsg::Packet(packet));

        while q.bytes > consts::VIDEO_PACKET_QUEUE_MAX_BYTES
            || q.span_ns() > consts::VIDEO_PACKET_QUEUE_MAX_MS * 1_000_000
        {
            let Some(dropped) = q.msgs.pop_front() else {
                break;
            };
            if let VideoMsg::Packet(p) = dropped {
                q.bytes -= p.bytes;
                q.packets -= 1;
                lifetime.video_queue_drops.fetch_add(1, Relaxed);
            }
        }
        lifetime
            .video_queue_peak
            .fetch_max(q.packets as i32, Relaxed);
        drop(q);
        self.cv.notify_one();
    }

    pub fn end_connection(&self, end: ConnectionEnd) {
        let mut q = self.q.lock();
        q.clear();
        q.end_pending = Some(end);
        drop(q);
        self.cv.notify_one();
    }

    #[must_use]
    pub fn take_end(&self) -> Option<ConnectionEnd> {
        self.q.lock().end_pending.take()
    }

    /// Take a pending connection end, or pop the next decode message under one lock.
    #[must_use]
    pub fn take_work(&self, has_room: bool) -> Option<VideoWork> {
        let mut q = self.q.lock();
        if let Some(end) = q.end_pending.take() {
            return Some(VideoWork::End(end));
        }
        let take = match q.msgs.front()? {
            VideoMsg::Decoder(_) => true,
            VideoMsg::Packet(_) => has_room,
        };
        if !take {
            return None;
        }
        let msg = q.msgs.pop_front()?;
        if let VideoMsg::Packet(p) = &msg {
            q.bytes -= p.bytes;
            q.packets -= 1;
        }
        Some(VideoWork::Msg(msg))
    }

    /// Pop a decoder handover unconditionally, or a packet when `has_room`.
    #[must_use]
    pub fn pop_for_decode(&self, has_room: bool) -> Option<VideoMsg> {
        let mut q = self.q.lock();
        let take = match q.msgs.front()? {
            VideoMsg::Decoder(_) => true,
            VideoMsg::Packet(_) => has_room,
        };
        if !take {
            return None;
        }
        let msg = q.msgs.pop_front()?;
        if let VideoMsg::Packet(p) = &msg {
            q.bytes -= p.bytes;
            q.packets -= 1;
        }
        Some(msg)
    }

    #[must_use]
    pub fn pop(&self) -> Option<VideoMsg> {
        self.pop_for_decode(true)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.q.lock().packets == 0
    }

    #[must_use]
    pub fn stats(&self) -> VideoQueueStats {
        let q = self.q.lock();
        VideoQueueStats {
            packets: q.packets,
            bytes: q.bytes,
            span_ns: q.span_ns(),
        }
    }

    #[must_use]
    pub fn has_work(&self, has_room: bool) -> bool {
        self.q.lock().has_work(has_room)
    }

    pub fn wait(&self, timeout: Duration, has_room: bool, active: &AtomicBool) {
        let mut q = self.q.lock();
        if !q.has_work(has_room) && active.load(Relaxed) {
            self.cv.wait_for(&mut q, timeout);
        }
    }

    pub fn wake_all(&self) {
        self.cv.notify_all();
    }

    pub fn drain(&self) {
        self.q.lock().clear();
    }
}

/// Shared state for one receiver run.
pub struct Shared {
    pub source: obs::SourceHandle,
    pub cfg: StreamConfig,
    pub hot: HotConfig,
    pub flags: RunFlags,
    pub audio_state: Mutex<AudioState>,
    pub audio_buf: Mutex<Option<AudioBuffer>>,
    pub video: VideoChannel,
    pub video_flags: VideoFlags,
    pub conn: ConnStats,
    pub lifetime: Arc<LifetimeStats>,
    pub interrupt: Arc<ffmpeg::InterruptWatch>,
}

impl Shared {
    #[must_use]
    pub fn new(
        source: obs::SourceHandle,
        cfg: StreamConfig,
        hot: HotValues,
        lifetime: Arc<LifetimeStats>,
    ) -> Arc<Self> {
        let thread_active = Arc::new(AtomicBool::new(false));
        let interrupt =
            ffmpeg::InterruptWatch::new(thread_active.clone(), consts::IO_STALL_TIMEOUT_US);
        Arc::new(Self {
            source,
            audio_state: Mutex::new(AudioState {
                startup_warmup_remaining_ms: consts::STARTUP_AUDIO_WARMUP_MS,
                ..AudioState::default()
            }),
            audio_buf: Mutex::new(None),
            video: VideoChannel::default(),
            video_flags: VideoFlags::default(),
            conn: ConnStats::default(),
            lifetime,
            interrupt,
            hot: HotConfig {
                reconnect_delay_s: AtomicI32::new(hot.reconnect_delay_s),
                adaptive_speed: AtomicBool::new(hot.adaptive_speed.is_on()),
                catchup_percent: AtomicI32::new(hot.catchup_percent),
                wait_for_keyframe: AtomicBool::new(hot.wait_for_keyframe.is_wait()),
                clear_on_disconnect: AtomicBool::new(hot.clear_on_disconnect.clears()),
                target: AtomicU64::new(pack_target(
                    hot.watermarks.target_ms,
                    hot.watermarks.target_ms,
                )),
            },
            flags: RunFlags {
                thread_active,
                reconnecting: AtomicBool::new(false),
                audio_present: AtomicBool::new(false),
                video_present: AtomicBool::new(false),
            },
            cfg,
        })
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.flags.thread_active.load(Relaxed)
    }

    pub fn audio_state(&self) -> MutexGuard<'_, AudioState> {
        self.audio_state.lock()
    }

    pub fn audio_buf(&self) -> MutexGuard<'_, Option<AudioBuffer>> {
        self.audio_buf.lock()
    }
}

/// Spawn a panic-contained worker thread.
pub fn spawn_worker(
    name: &'static str,
    shared: Arc<Shared>,
    body: impl FnOnce(Arc<Shared>) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let worker_shared = shared.clone();
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || body(worker_shared)));
            if let Err(payload) = result {
                let msg = obs::panic::payload_message(payload.as_ref());
                irl_error!("{name} thread panicked: {msg}; stopping the stream");
                shared.flags.thread_active.store(false, Relaxed);
                shared.video.wake_all();
            }
        })
}

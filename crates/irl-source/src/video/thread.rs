//! Video thread loop, pacing queue, play-head anchoring, and repeat keepalive.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use ffmpeg::{AVPixelFormat, Frame, FramePool, Scaler};
use irl_core::pacing::{DueVerdict, PacingQueue};
use irl_core::{
    DelayRaise, DelayRelax, FrameArrival, ObsNs, PtsNs, RelaxPace, VideoDelay, WaitGate,
    WaitStatus, consts,
};

use crate::shared::{ConnectionEnd, Shared, TimedPacket, VideoDecoder, VideoMsg, VideoWork};
use crate::video::VideoSink;
use crate::video::decode;
use crate::video::intake::{self, DecodeState};

/// A decoded frame waiting for its due time.
pub struct Paced {
    frame: Frame,
    pts: PtsNs,
    received: ObsNs,
    base: ObsNs,
}

impl Paced {
    #[must_use]
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    pub fn received(&self) -> ObsNs {
        self.received
    }

    fn offset_ns(&self) -> i64 {
        self.base.offset_from_pts(self.pts)
    }
}

/// Test stub turning queued packets into decoded frames.
pub type DecodeStub = Box<dyn FnMut(&TimedPacket) -> Option<Frame> + Send>;

#[derive(Debug, Clone, Copy)]
pub(crate) struct CachedOffset {
    pub offset_ns: i64,
    pub at: ObsNs,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FallbackAnchor {
    pub sys_base: ObsNs,
    pub pts_base: PtsNs,
}

pub(crate) enum TransferPool {
    Active(Option<FramePool>),
    Disabled,
}

/// Discriminated state of libobs's async video play head.
enum PlayHead {
    Unanchored {
        wait: WaitGate,
    },
    Anchored {
        last_frame: Paced,
        handed_until: ObsNs,
        queued_through: ObsNs,
    },
}

impl PlayHead {
    fn unanchored() -> Self {
        Self::Unanchored {
            wait: WaitGate::default(),
        }
    }

    fn is_anchored(&self) -> bool {
        matches!(self, Self::Anchored { .. })
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct HandedSinceTick {
    tick: ObsNs,
    frames: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DelayBanner {
    #[default]
    Hidden,
    Shown,
}

pub(crate) type ColorCacheKey = (obs::VideoFormat, obs::ColorSpace, obs::ColorRange);

/// Video-thread-owned state (never shared or locked).
pub struct VideoThread {
    pub(crate) shared: Arc<Shared>,
    decoder: Option<VideoDecoder>,
    decode_stub: Option<DecodeStub>,
    scratch: Option<Frame>,
    decoded: Vec<Frame>,
    state: DecodeState,
    pacing: PacingQueue<Paced>,
    pub(crate) playout_offset: Option<CachedOffset>,
    pub(crate) xfer_pool: TransferPool,
    pub(crate) scaler: Option<Scaler>,
    pub(crate) sws_src: Option<(i32, i32, AVPixelFormat)>,
    pub(crate) nv12_scratch: Vec<u8>,
    pub(crate) nv12_cached_pts: Option<i64>,
    pub(crate) color_cache: Option<(ColorCacheKey, obs::ColorParams)>,
    pub(crate) fallback_anchor: Option<(u64, FallbackAnchor)>,
    play_head: PlayHead,
    handed_since_tick: HandedSinceTick,
    pub(crate) delay: VideoDelay,
    offset_ns: Option<i64>,
    floor_moved: bool,
    delay_banner: DelayBanner,
    now_ns: Box<dyn Fn() -> ObsNs + Send>,
    canvas_tick_ns: Box<dyn Fn() -> Option<u64> + Send>,
    render_tick_ns: Box<dyn Fn() -> Option<ObsNs> + Send>,
    pub(crate) sink: Box<dyn VideoSink>,
}

impl VideoThread {
    #[must_use]
    pub fn new(shared: Arc<Shared>) -> Self {
        let sink = Box::new(shared.source);
        Self::with_sink(shared, sink)
    }

    #[must_use]
    pub fn with_sink(shared: Arc<Shared>, sink: Box<dyn VideoSink>) -> Self {
        Self {
            shared,
            decoder: None,
            decode_stub: None,
            scratch: None,
            decoded: Vec::new(),
            state: DecodeState::default(),
            pacing: PacingQueue::new(
                consts::VIDEO_DECODE_LEAD_MS * 1_000_000,
                consts::VIDEO_PACING_MAX_FRAMES,
                consts::VIDEO_PACING_MAX_BYTES,
            ),
            playout_offset: None,
            xfer_pool: TransferPool::Active(None),
            scaler: None,
            sws_src: None,
            nv12_scratch: Vec::new(),
            nv12_cached_pts: None,
            color_cache: None,
            fallback_anchor: None,
            play_head: PlayHead::unanchored(),
            handed_since_tick: HandedSinceTick::default(),
            delay: VideoDelay::default(),
            offset_ns: None,
            floor_moved: false,
            delay_banner: DelayBanner::Hidden,
            now_ns: Box::new(|| ObsNs(obs::time::gettime_ns())),
            canvas_tick_ns: Box::new(obs::time::canvas_frame_interval_ns),
            render_tick_ns: Box::new(|| obs::time::video_frame_time_ns().map(ObsNs)),
            sink,
        }
    }

    pub fn run(&mut self) {
        while self.shared.is_active() {
            let wait = self.run_once();
            if !wait.is_zero() {
                self.shared.video.wait(
                    wait,
                    self.pacing.has_room(),
                    &self.shared.flags.thread_active,
                );
            }
        }
        self.finish();
    }

    pub fn run_once(&mut self) -> Duration {
        let now_ns = self.now_ns();
        let first_msg = match self.shared.video.take_work(self.pacing.has_room()) {
            Some(VideoWork::End(end)) => {
                self.end_connection(end);
                return Duration::ZERO;
            }
            Some(VideoWork::Msg(msg)) => Some(msg),
            None => None,
        };

        let slack_ns = self.emit_slack_ns();
        self.decode_intake(first_msg);
        let mapping = self.shared.audio_state().playout_mapping();
        self.pacing_reschedule_with(mapping);
        if self.play_head.is_anchored() {
            self.tend_floor(now_ns);
        } else if self.awaiting_audio_mapping_with(now_ns, mapping) {
            self.publish_counters();
            self.publish_delay();
            return Duration::from_millis(consts::VIDEO_PACING_MAX_WAIT_MS);
        }

        let held_emit = self.pacing_emit_due(now_ns, slack_ns);
        let held_repeat = self.keep_play_head_running(slack_ns);
        self.publish_counters();
        self.publish_delay();
        self.sleep_hint(self.now_ns(), slack_ns, held_emit || held_repeat)
    }

    fn finish(&mut self) {
        self.pacing.clear();
        self.decoded.clear();
        if let TransferPool::Active(slot) = &mut self.xfer_pool {
            *slot = None;
        }
        self.shared.video.drain();
        self.decoder = None;
    }

    fn decode_intake(&mut self, mut next: Option<VideoMsg>) {
        if self.shared.video_flags.timeline_reset.swap(false, Relaxed) {
            self.state.reset_timeline();
            self.reset_delay();
        }
        while let Some(msg) = next {
            match msg {
                VideoMsg::Decoder(decoder) => self.adopt_decoder(*decoder),
                VideoMsg::Packet(packet) => self.decode_one_packet(&packet),
            }
            // Once anchored, libobs's queue holds about a tick of frames, and
            // its play head stops for good on a tick that finds it empty. A
            // backlog decoded in one pass would starve it for as long as the
            // decoding takes, so frames go out between packets.
            if self.play_head.is_anchored() {
                break;
            }
            next = self.shared.video.pop_for_decode(self.pacing.has_room());
        }
    }

    fn decode_one_packet(&mut self, packet: &TimedPacket) {
        let mut produced = std::mem::take(&mut self.decoded);
        if let Some(decoder) = self.decoder.as_mut() {
            let scratch = if let Some(f) = self.scratch.as_mut() {
                f
            } else if let Ok(f) = Frame::new() {
                self.scratch.insert(f)
            } else {
                self.decoded = produced;
                return;
            };
            decode::decode_packet(
                (decoder, scratch),
                &self.shared,
                &mut self.state,
                &packet.packet,
                &mut produced,
            );
        } else if let Some(frame) = self.decode_stub.as_mut().and_then(|stub| stub(packet)) {
            produced.extend(intake::handle_frame(
                &self.shared,
                &mut self.state,
                &frame,
                ffmpeg::NS_TIME_BASE,
                ffmpeg::AVCodecID::AV_CODEC_ID_H264,
            ));
        }
        for frame in produced.drain(..) {
            self.pace_decoded(frame, packet.received);
        }
        self.decoded = produced;
    }

    fn end_connection(&mut self, end: ConnectionEnd) {
        self.decoder = None;
        self.state.reset();
        self.pacing.clear();
        self.nv12_cached_pts = None;
        self.fallback_anchor = None;
        self.shared.conn.total_video_frames.store(0, Relaxed);
        self.shared.conn.request_fallback_reanchor();
        self.shared.conn.video_playing.store(false, Relaxed);
        if !end.clear {
            return;
        }
        if let TransferPool::Active(slot) = &mut self.xfer_pool {
            *slot = None;
        }
        self.playout_offset = None;
        self.play_head = PlayHead::unanchored();
        self.reset_delay();
        self.publish_delay();
        self.sink.output_video_none();
    }

    fn adopt_decoder(&mut self, decoder: VideoDecoder) {
        self.decoder = Some(decoder);
        self.state.reset();
        self.reset_delay();
    }

    /// Transfer a decoded frame to system memory and enqueue it for pacing.
    pub fn pace_decoded(&mut self, frame: Frame, received: ObsNs) {
        let sysmem = if frame.is_hw() {
            let out = self.to_sysmem(&frame);
            drop(frame);
            out
        } else {
            Some(frame)
        };
        let Some(f) = sysmem else { return };
        let base = self.base_due(&f);

        let pts = PtsNs(f.pts());
        self.drop_older_timeline(pts);
        self.delay.note_packet(received, pts);
        self.offset_ns = Some(base.offset_from_pts(pts));
        let due = self.delay.due_ns(pts, base);
        let bytes = f.image_buffer_size().unwrap_or(0);
        self.pacing.push(
            Paced {
                frame: f,
                pts,
                received,
                base,
            },
            pts,
            bytes,
            due,
        );
    }

    fn drop_older_timeline(&mut self, pts: PtsNs) {
        let dropped = self.pacing.drop_older_timeline(pts);
        if dropped > 0 {
            irl_info!(
                "Video timestamps jumped back to a new timeline; dropped {dropped} queued frame(s) of the old one"
            );
            self.reset_delay();
        }
    }

    fn pacing_reschedule(&mut self) {
        let mapping = self.shared.audio_state().playout_mapping();
        self.pacing_reschedule_with(mapping);
    }

    fn pacing_reschedule_with(&mut self, mapping: irl_core::PlayoutMapping) {
        let offset_ns = self.playout_offset_from(mapping);
        if offset_ns.is_some() {
            self.offset_ns = offset_ns;
        }
        let delay = &self.delay;
        self.pacing.reschedule(|pts, paced| {
            if let Some(offset_ns) = offset_ns {
                paced.base = pts.with_offset(offset_ns);
            }
            delay.due_ns(pts, paced.base)
        });
    }

    fn tend_floor(&mut self, now: ObsNs) {
        let Some(offset_ns) = self.offset_ns else {
            return;
        };
        let mut moved = false;
        if let Some(step) = self.delay.ramp(now, self.delay_ramp_rate(), offset_ns) {
            moved = true;
            if step.done {
                irl_info!("Video delay settled at {}ms", step.delay_ns / 1_000_000);
            }
        }
        if let Some(raise) = self.delay.expire(now, offset_ns, self.canvas_tick_ns()) {
            moved = true;
            self.announce_delay_raise(raise, false);
        }
        if moved {
            self.floor_moved = true;
            self.pacing_reschedule();
        }
    }

    /// Emit due frames. Returns `true` if held back for libobs's render loop.
    fn pacing_emit_due(&mut self, now: ObsNs, slack_ns: i64) -> bool {
        let tick_ns = self.canvas_tick_ns();
        if !self.play_head.is_anchored() {
            if self.render_stalled(now) {
                return true;
            }
            self.settle_anchor_candidate(now, tick_ns);
        }

        loop {
            let anchored = self.play_head.is_anchored();
            let Some(verdict) = self.pacing.due_now(now, slack_ns, anchored) else {
                return false;
            };
            if matches!(verdict, DueVerdict::Wait(_)) {
                return false;
            }
            if !self.libobs_has_room() {
                return true;
            }
            let due = self.pacing.next_due().unwrap_or(ObsNs(0));
            let Some(paced) = self.pacing.pop() else {
                return false;
            };
            if anchored && self.delay.stale(paced.pts) {
                continue;
            }
            if anchored {
                self.observe_anchored_frame(&paced, now, tick_ns);
                if self.pacing.next_due().is_some_and(|next| next <= now) {
                    continue;
                }
            }
            self.submit_paced_frame(paced, due, tick_ns, verdict);
        }
    }

    fn observe_anchored_frame(&mut self, paced: &Paced, now: ObsNs, tick_ns: u64) {
        let arrival = FrameArrival {
            now,
            received: paced.received,
            pts: paced.pts,
            offset_ns: paced.offset_ns(),
            tick_ns,
        };
        if let Some(raise) = self.delay.note(arrival) {
            self.floor_moved = true;
            self.pacing_reschedule();
            self.announce_delay_raise(raise, false);
        }
        if let Some(relax) = self.delay.note_arrival(arrival) {
            self.announce_delay_relax(relax);
        }
    }

    fn submit_paced_frame(&mut self, paced: Paced, due: ObsNs, tick_ns: u64, verdict: DueVerdict) {
        let raw_ts = if self.play_head.is_anchored() {
            due
        } else {
            self.anchor_timestamp(due)
        };
        let floor_ts = match &self.play_head {
            PlayHead::Anchored { handed_until, .. } => *handed_until,
            PlayHead::Unanchored { .. } => ObsNs(0),
        };
        let timestamp = raw_ts.max(floor_ts);
        let submitted = self.output_frame(paced.frame(), timestamp);
        if submitted {
            self.handed_since_tick.frames += 1;
        }
        match &mut self.play_head {
            PlayHead::Unanchored { .. } => {
                if submitted && verdict == DueVerdict::Emit {
                    self.play_head = PlayHead::Anchored {
                        last_frame: paced,
                        handed_until: timestamp,
                        queued_through: timestamp,
                    };
                    self.shared.conn.video_playing.store(true, Relaxed);
                }
            }
            PlayHead::Anchored {
                last_frame,
                handed_until,
                queued_through,
            } => {
                if submitted {
                    *handed_until = timestamp;
                    *queued_through = timestamp.add_ns(tick_ns);
                }
                *last_frame = paced;
            }
        }
    }

    /// Repeat the last frame when libobs's async queue would be empty at the next tick.
    fn keep_play_head_running(&mut self, slack_ns: i64) -> bool {
        let Some(next_tick) = self.next_render_tick() else {
            return false;
        };
        if let PlayHead::Anchored { queued_through, .. } = &self.play_head
            && *queued_through >= next_tick
        {
            return false;
        }
        if self
            .pacing
            .next_due()
            .is_some_and(|due| due.delta_ns(next_tick) <= slack_ns)
        {
            return false;
        }
        if !self.libobs_has_room() {
            return true;
        }
        let PlayHead::Anchored {
            last_frame,
            handed_until,
            queued_through,
        } = std::mem::replace(&mut self.play_head, PlayHead::unanchored())
        else {
            return false;
        };
        let submitted = self.output_frame(last_frame.frame(), next_tick);
        let (new_handed, new_queued) = if submitted {
            self.handed_since_tick.frames += 1;
            (next_tick, next_tick.add_ns(self.canvas_tick_ns()))
        } else {
            (handed_until, queued_through)
        };
        self.play_head = PlayHead::Anchored {
            last_frame,
            handed_until: new_handed,
            queued_through: new_queued,
        };
        false
    }

    fn render_stalled(&self, now: ObsNs) -> bool {
        (self.render_tick_ns)().is_some_and(|last| now >= last.add_ns(2 * self.canvas_tick_ns()))
    }

    fn libobs_has_room(&mut self) -> bool {
        let Some(tick) = (self.render_tick_ns)() else {
            return true;
        };
        if tick != self.handed_since_tick.tick {
            self.handed_since_tick = HandedSinceTick { tick, frames: 0 };
        }
        self.handed_since_tick.frames < consts::VIDEO_FRAMES_PER_RENDER_TICK_MAX
    }

    fn next_render_tick(&self) -> Option<ObsNs> {
        if !self.play_head.is_anchored() || self.shared.cfg.low_latency_audio {
            return None;
        }
        Some((self.render_tick_ns)()?.add_ns(self.canvas_tick_ns()))
    }

    fn awaiting_audio_mapping_with(
        &mut self,
        now: ObsNs,
        mapping: irl_core::PlayoutMapping,
    ) -> bool {
        if !self.shared.flags.audio_present.load(Relaxed) {
            return false;
        }
        let published = mapping.is_published();
        let low_latency_hold_ms = if self.shared.cfg.low_latency_audio {
            self.shared.conn.audio_hold_ms.load(Relaxed)
        } else {
            0
        };
        let expected_ms = i64::from(consts::STARTUP_AUDIO_WARMUP_MS)
            + i64::from(self.shared.hot.watermarks().target_ms)
            + i64::from(low_latency_hold_ms)
            + i64::from(consts::AUDIO_OUT_LEAD_MS)
            + consts::AUDIO_HOLD_PRIME_WAIT_MS as i64
            + consts::VIDEO_ANCHOR_WAIT_MARGIN_MS;

        let PlayHead::Unanchored { wait } = &mut self.play_head else {
            return false;
        };
        if published {
            wait.reset();
            return false;
        }
        match wait.poll(now, expected_ms.max(0) as u64 * 1_000_000, false) {
            WaitStatus::Wait => true,
            WaitStatus::TimedOut => {
                irl_warn!(
                    "Audio did not prime within {expected_ms}ms; anchoring video on its own clock"
                );
                false
            }
            WaitStatus::Ready => false,
        }
    }

    fn settle_anchor_candidate(&mut self, now: ObsNs, tick_ns: u64) {
        let audio_present = self.shared.flags.audio_present.load(Relaxed);
        let mut dropped = 0u32;
        let mut raised: Option<DelayRaise> = None;

        while let (Some(due), Some(head)) = (self.pacing.next_due(), self.pacing.head()) {
            let (received, pts, offset_ns) = (head.received, head.pts, head.offset_ns());
            let newest = self.pacing.len() == 1 && self.shared.video.is_empty();
            let measurable = newest && (!audio_present || self.delay.live(now));
            if measurable
                && let Some(raise) = self.delay.before_anchor(received, pts, offset_ns, tick_ns)
            {
                self.floor_moved = true;
                self.pacing_reschedule();
                raised = Some(raised.map_or(raise, |first| DelayRaise {
                    from_ns: first.from_ns,
                    ..raise
                }));
                continue;
            }
            let on_time = now.delta_ns(due) <= tick_ns as i64;
            if !audio_present || on_time || (newest && self.delay.at_ceiling(offset_ns)) {
                break;
            }
            self.pacing.pop();
            dropped += 1;
        }

        if let Some(raise) = raised {
            self.announce_delay_raise(raise, true);
        }
        if dropped > 0 {
            irl_info!(
                "Dropped {dropped} stale video frame(s) before anchoring to the audio playout"
            );
        }
    }

    fn announce_delay_raise(&self, raise: DelayRaise, at_anchor: bool) {
        let to_ms = raise.to_ns / 1_000_000;
        let by_ms = (raise.to_ns - raise.from_ns) / 1_000_000;
        let audio_present = self.shared.flags.audio_present.load(Relaxed);
        let hold_follows =
            !self.shared.cfg.low_latency_audio && self.shared.hot.adaptive_speed.load(Relaxed);
        let remedy = if hold_follows {
            format!(
                "Audio is held back to match if the sender keeps its video this far behind; if the video delay stays, raise Target Buffer by at least {to_ms}ms"
            )
        } else {
            format!(
                "If the sound runs ahead of the picture, set Sync Offset to +{to_ms}ms in Advanced Audio Properties, or raise Target Buffer by at least {to_ms}ms"
            )
        };
        match (at_anchor, audio_present) {
            (true, true) => irl_warn!(
                "Video reaches the plugin too late to be shown in time with its audio; delaying video by {to_ms}ms. {remedy}"
            ),
            (true, false) => {
                irl_info!("Video reaches the plugin as it falls due; delaying video by {to_ms}ms");
            }
            (false, true) => irl_warn!(
                "Video ran late on {} frames in the last {}ms; delaying video by {by_ms}ms more, {to_ms}ms in all. {remedy}",
                raise.frames,
                consts::VIDEO_DELAY_WINDOW_MS
            ),
            (false, false) => irl_info!(
                "Video ran late on {} frames in the last {}ms; delaying video by {by_ms}ms more, {to_ms}ms in all",
                raise.frames,
                consts::VIDEO_DELAY_WINDOW_MS
            ),
        }
        if raise.capped {
            irl_warn!(
                "Video is late by more than the {}ms delay ceiling; frames past it go out on arrival, unpaced",
                consts::VIDEO_DELAY_MAX_MS
            );
        }
    }

    fn announce_delay_relax(&mut self, relax: DelayRelax) {
        if relax.to_ns >= relax.from_ns {
            return;
        }
        self.floor_moved = true;
        if relax.pace == RelaxPace::Jump {
            self.pacing_reschedule();
            irl_info!(
                "No frame in the last {}s needed more than {}ms of the {}ms video delay; dropping the frames it holds to bring video back in step with its audio",
                consts::VIDEO_DELAY_RELAX_WINDOW_MS / 1000,
                relax.to_ns / 1_000_000,
                relax.from_ns / 1_000_000
            );
            return;
        }
        irl_info!(
            "No frame in the last {}s needed more than {}ms of the {}ms video delay; playing video {:.0}% fast until it is back in step with its audio",
            consts::VIDEO_DELAY_RELAX_WINDOW_MS / 1000,
            relax.to_ns / 1_000_000,
            relax.from_ns / 1_000_000,
            self.delay_ramp_rate() * 100.0
        );
    }

    fn delay_ramp_rate(&self) -> f64 {
        f64::from(self.shared.hot.max_speed() - 1.0).max(0.0)
    }

    fn publish_delay(&mut self) {
        let delay_ns = self
            .offset_ns
            .map_or(0, |offset_ns| self.delay.delay_ns(offset_ns));
        self.shared.conn.video_delay_ns.store(delay_ns, Relaxed);
        let floor_moved = std::mem::take(&mut self.floor_moved);
        let next = if delay_ns >= 1_000_000 {
            DelayBanner::Shown
        } else {
            DelayBanner::Hidden
        };
        if next == self.delay_banner {
            return;
        }
        self.delay_banner = next;
        if floor_moved {
            return;
        }
        match next {
            DelayBanner::Shown => irl_info!(
                "The audio playout moved earlier than video can be shown; video now runs {}ms behind its audio",
                delay_ns / 1_000_000
            ),
            DelayBanner::Hidden => irl_info!(
                "The audio playout now waits long enough for video; video back in step with its audio"
            ),
        }
    }

    fn reset_delay(&mut self) {
        self.delay.reset();
        self.offset_ns = None;
        self.floor_moved = true;
    }

    pub(crate) fn now_ns(&self) -> ObsNs {
        (self.now_ns)()
    }

    fn canvas_tick_ns(&self) -> u64 {
        (self.canvas_tick_ns)().unwrap_or(consts::VIDEO_CANVAS_TICK_DEFAULT_NS)
    }

    fn emit_slack_ns(&self) -> i64 {
        if !self.play_head.is_anchored() {
            return consts::VIDEO_PACING_SLACK_NS;
        }
        let lead = (self.canvas_tick_ns() * consts::VIDEO_PACING_LEAD_TICKS)
            .min(consts::VIDEO_PACING_MAX_LEAD_NS);
        lead as i64 + consts::VIDEO_PACING_SLACK_NS
    }

    fn anchor_timestamp(&self, due: ObsNs) -> ObsNs {
        (self.render_tick_ns)().map_or(due, |last| last.add_ns(self.canvas_tick_ns()))
    }

    fn publish_counters(&self) {
        let lifetime = &self.shared.lifetime;
        lifetime.pacing_now.store(self.pacing.len() as i32, Relaxed);
        lifetime
            .pacing_peak
            .store(self.pacing.peak() as i32, Relaxed);
        lifetime.pacing_bytes.store(self.pacing.bytes(), Relaxed);
    }

    fn sleep_hint(&self, now: ObsNs, slack_ns: i64, held_for_render: bool) -> Duration {
        if held_for_render {
            return Duration::from_millis(1);
        }
        let mut wait_ms = consts::VIDEO_PACING_MAX_WAIT_MS;
        if let Some(next_tick) = self.next_render_tick() {
            let until_ns = next_tick.delta_ns(now) + consts::VIDEO_PACING_SLACK_NS;
            wait_ms = wait_ms.min((until_ns.max(0) / 1_000_000) as u64);
        }
        if let Some(due) = self.pacing.next_due() {
            let until_ns = due.delta_ns(now);
            if until_ns <= slack_ns {
                return Duration::ZERO;
            }
            let ms = ((until_ns - slack_ns) / 1_000_000) as u64;
            wait_ms = wait_ms.min(ms);
        }
        Duration::from_millis(wait_ms.max(1))
    }

    // ── Test seams ────────────────────────────────────────────

    #[must_use]
    pub fn with_clock(mut self, now_ns: Box<dyn Fn() -> ObsNs + Send>) -> Self {
        self.now_ns = now_ns;
        self
    }

    #[must_use]
    pub fn with_canvas_tick(mut self, tick: Box<dyn Fn() -> Option<u64> + Send>) -> Self {
        self.canvas_tick_ns = tick;
        self
    }

    #[must_use]
    pub fn with_render_tick(mut self, tick: Box<dyn Fn() -> Option<ObsNs> + Send>) -> Self {
        self.render_tick_ns = tick;
        self
    }

    #[must_use]
    pub fn with_decode_stub(mut self, stub: DecodeStub) -> Self {
        self.decode_stub = Some(stub);
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn pacing(&self) -> &PacingQueue<Paced> {
        &self.pacing
    }
}

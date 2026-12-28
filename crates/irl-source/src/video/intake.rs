//! Decoded video intake on the video thread.

use std::sync::atomic::Ordering::Relaxed;

use irl_core::{AvUs, PtsNs, timing};

use crate::decode_util::DecodeBurst;
use crate::shared::Shared;

/// Packet-level keyframe gate before feeding the decoder.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PktGate {
    #[default]
    Open,
    Waiting(Option<AvUs>),
}

/// Damage / corrupt-frame logging state (fixes the old `skip_logged` overload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StreamHealth {
    #[default]
    Clean,
    DecoderDamaged,
    CorruptPassthrough,
    HevcHeld,
}

/// Video-thread-owned decode and intake state.
#[derive(Debug)]
pub struct DecodeState {
    pub pkt_gate: PktGate,
    pub(crate) burst: DecodeBurst,
    health: StreamHealth,
    missing_pts_logged: bool,
    prev_pts: Option<PtsNs>,
    last_dims: Option<(i32, i32)>,
}

impl Default for DecodeState {
    fn default() -> Self {
        Self {
            pkt_gate: PktGate::Waiting(None),
            burst: DecodeBurst::default(),
            health: StreamHealth::Clean,
            missing_pts_logged: false,
            prev_pts: None,
            last_dims: None,
        }
    }
}

impl DecodeState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn reset_timeline(&mut self) {
        self.prev_pts = None;
        self.burst.reset();
        self.health = StreamHealth::Clean;
        self.missing_pts_logged = false;
    }

    pub(crate) fn mark_decoder_corrupted(&mut self) {
        if self.health == StreamHealth::Clean {
            self.health = StreamHealth::DecoderDamaged;
        }
    }

    #[must_use]
    pub fn last_dims(&self) -> Option<(i32, i32)> {
        self.last_dims
    }

    #[must_use]
    pub fn is_hevc_held(&self) -> bool {
        self.health == StreamHealth::HevcHeld
    }
}

/// Validate PTS, gate keyframes, handle HEVC corrupt hold and resolution changes,
/// rescale PTS to ns, update the frame-interval EMA, and return a ref to pace.
pub fn handle_frame(
    shared: &Shared,
    state: &mut DecodeState,
    frame: &ffmpeg::Frame,
    tb: ffmpeg::Rational,
    codec_id: ffmpeg::AVCodecID,
) -> Option<ffmpeg::Frame> {
    let pts = accept_frame(shared, state, frame, tb, codec_id)?;
    let mut queued = frame.new_ref().ok()?;
    queued.set_pts(pts.as_ns());
    Some(queued)
}

/// Same as [`handle_frame`], moving buffers out of `frame` (`av_frame_move_ref`)
/// instead of refcounting and copying side data.
pub fn handle_frame_take(
    shared: &Shared,
    state: &mut DecodeState,
    frame: &mut ffmpeg::Frame,
    tb: ffmpeg::Rational,
    codec_id: ffmpeg::AVCodecID,
) -> Option<ffmpeg::Frame> {
    let pts = accept_frame(shared, state, frame, tb, codec_id)?;
    let mut queued = frame.take().ok()?;
    queued.set_pts(pts.as_ns());
    Some(queued)
}

fn accept_frame(
    shared: &Shared,
    state: &mut DecodeState,
    frame: &ffmpeg::Frame,
    tb: ffmpeg::Rational,
    codec_id: ffmpeg::AVCodecID,
) -> Option<PtsNs> {
    let Some(pts) = frame.best_effort_pts() else {
        if !state.missing_pts_logged {
            irl_warn!("Dropping video frame without valid PTS");
            state.missing_pts_logged = true;
        }
        return None;
    };

    if !check_keyframe_gate(shared, state, frame) {
        return None;
    }
    if !update_health(shared, state, frame, codec_id) {
        return None;
    }

    let dims = (frame.width(), frame.height());
    if let Some((prev_w, prev_h)) = state.last_dims
        && dims != (prev_w, prev_h)
    {
        irl_info!(
            "Resolution changed: {prev_w}x{prev_h} -> {}x{}",
            dims.0,
            dims.1
        );
        shared.conn.request_fallback_reanchor();
    }
    state.last_dims = Some(dims);
    shared.conn.last_video_width.store(dims.0, Relaxed);
    shared.conn.last_video_height.store(dims.1, Relaxed);

    let pts = PtsNs(ffmpeg::rescale_q(pts, tb, ffmpeg::NS_TIME_BASE));
    if let Some(prev_pts) = state.prev_pts.replace(pts) {
        let prev = shared.conn.video_frame_interval_ns.load(Relaxed);
        shared
            .conn
            .video_frame_interval_ns
            .store(timing::interval_ema(prev, pts.delta_ns(prev_pts)), Relaxed);
    }

    if shared.conn.total_video_frames.fetch_add(1, Relaxed) == 0 {
        irl_info!("First video frame decoded");
    }

    Some(pts)
}

fn check_keyframe_gate(shared: &Shared, state: &mut DecodeState, frame: &ffmpeg::Frame) -> bool {
    let is_key = frame.is_key();
    let first_seen = shared.video_flags.first_keyframe.load(Relaxed);
    if !first_seen && !is_key && shared.hot.wait_for_keyframe.load(Relaxed) {
        if shared.conn.total_video_frames.load(Relaxed) == 0 {
            irl_debug!("Waiting for keyframe (dropped non-keyframe)");
        }
        return false;
    }
    if is_key {
        if !first_seen {
            shared.video_flags.first_keyframe.store(true, Relaxed);
            irl_info!(
                "First keyframe received ({}x{} fmt={} {} decode)",
                frame.width(),
                frame.height(),
                frame.pix_fmt() as i32,
                if frame.is_hw() {
                    "hardware"
                } else {
                    "software"
                }
            );
        }
        if state.health == StreamHealth::DecoderDamaged {
            state.health = StreamHealth::Clean;
        }
    }
    true
}

/// Update HEVC-hold / corrupt-passthrough health; returns `false` to hold the frame back.
fn update_health(
    shared: &Shared,
    state: &mut DecodeState,
    frame: &ffmpeg::Frame,
    codec_id: ffmpeg::AVCodecID,
) -> bool {
    let corrupt = frame.is_corrupt();
    let damaged = corrupt || frame.decode_error_flags() != 0;

    if corrupt && codec_id == ffmpeg::AVCodecID::AV_CODEC_ID_HEVC {
        shared.conn.video_corrupt_held.fetch_add(1, Relaxed);
        if state.health != StreamHealth::HevcHeld {
            irl_warn!(
                "HEVC frame predicted from a missing reference; holding the last good frame until the next keyframe"
            );
            state.health = StreamHealth::HevcHeld;
        }
        return false;
    }
    if state.health == StreamHealth::HevcHeld {
        irl_info!(
            "Keyframe received, HEVC video resumed ({} frames held this connection)",
            shared.conn.video_corrupt_held.load(Relaxed)
        );
        state.health = StreamHealth::Clean;
    }

    let has_damage = damaged || state.health == StreamHealth::DecoderDamaged;
    match (state.health, has_damage) {
        (StreamHealth::Clean | StreamHealth::DecoderDamaged, true) => {
            irl_warn!("Passing through corrupt video frames to preserve cadence");
            state.health = StreamHealth::CorruptPassthrough;
        }
        (StreamHealth::CorruptPassthrough, false) => {
            irl_info!("Clean video frame received, normal video cadence restored");
            state.health = StreamHealth::Clean;
        }
        (StreamHealth::Clean | StreamHealth::CorruptPassthrough | StreamHealth::HevcHeld, _)
        | (StreamHealth::DecoderDamaged, false) => {}
    }
    true
}

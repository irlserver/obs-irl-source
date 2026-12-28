//! Video packet decode on the video thread.

use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::Frame;
use irl_core::{AvUs, consts};

use crate::decode_util::{BurstAction, DecodeCounters, DecodeEvent, send_and_drain};
use crate::shared::{Shared, VideoDecoder};
use crate::video::intake::{self, DecodeState, PktGate};

fn note_decode_error(state: &mut DecodeState, stage: &str) {
    state.mark_decoder_corrupted();
    let now_us = AvUs(ffmpeg::gettime_us() as u64);
    if let BurstAction::Triggered {
        errors, warn: true, ..
    } = state.burst.record_error(now_us, false)
    {
        irl_warn!(
            "Video decoder {stage}: corruption burst ({errors} consecutive errors), waiting for the next keyframe"
        );
    }
}

fn gate_open(shared: &Shared, state: &mut DecodeState, is_key: bool) -> bool {
    if !shared.hot.wait_for_keyframe.load(Relaxed)
        || shared.video_flags.first_keyframe.load(Relaxed)
        || state.pkt_gate == PktGate::Open
    {
        return true;
    }
    if is_key {
        state.pkt_gate = PktGate::Open;
        return true;
    }
    let now = AvUs(ffmpeg::gettime_us() as u64);
    let since = match state.pkt_gate {
        PktGate::Waiting(Some(t)) => t,
        PktGate::Waiting(None) => {
            state.pkt_gate = PktGate::Waiting(Some(now));
            now
        }
        PktGate::Open => return true,
    };
    if now.saturating_sub(since) < consts::VIDEO_PKT_GATE_TIMEOUT_US {
        return false;
    }
    state.pkt_gate = PktGate::Open;
    true
}

/// Decode one packet, appending any frames that pass intake to `out`.
pub fn decode_packet(
    (decoder, scratch): (&mut VideoDecoder, &mut Frame),
    shared: &Shared,
    state: &mut DecodeState,
    packet: &ffmpeg::Packet,
    out: &mut Vec<Frame>,
) {
    if !gate_open(shared, state, packet.is_key()) {
        return;
    }
    let (tb, codec_id) = (decoder.time_base, decoder.codec_id);
    send_and_drain(
        &mut decoder.ctx,
        scratch,
        packet,
        DecodeCounters {
            eagain: &shared.lifetime.video_pkt_eagain,
            dropped: &shared.lifetime.video_pkt_dropped,
        },
        |event| match event {
            DecodeEvent::SendOk => state.burst.on_ok(),
            DecodeEvent::SendError(_) => note_decode_error(state, "send"),
            DecodeEvent::RecvError(_) => note_decode_error(state, "receive"),
            DecodeEvent::Frame(frame) => {
                state.burst.on_ok();
                if let Some(accepted) =
                    intake::handle_frame_take(shared, state, frame, tb, codec_id)
                {
                    out.push(accepted);
                } else {
                    frame.unref();
                }
            }
        },
    );
}

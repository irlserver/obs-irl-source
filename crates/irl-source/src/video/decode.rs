//! Video packet decode on the video thread.

use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::{AVCodecID, CodecContext, Frame, Rational};
use irl_core::{AvUs, consts};

use crate::decode_util::{BurstAction, send_packet_with_eagain};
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

fn drain(
    (dec, scratch): (&mut CodecContext, &mut Frame),
    (tb, codec_id): (Rational, AVCodecID),
    shared: &Shared,
    state: &mut DecodeState,
    out: &mut Vec<Frame>,
) {
    loop {
        match dec.receive_frame(scratch) {
            Err(err) if err.is_eagain() || err.is_eof() => return,
            Err(_) => {
                note_decode_error(state, "receive");
                return;
            }
            Ok(()) => {
                state.burst.on_ok();
                if let Some(frame) = intake::handle_frame_take(shared, state, scratch, tb, codec_id)
                {
                    out.push(frame);
                } else {
                    scratch.unref();
                }
            }
        }
    }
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
    let meta = (decoder.time_base, decoder.codec_id);
    let result = send_packet_with_eagain(
        &mut decoder.ctx,
        packet,
        &shared.lifetime.video_pkt_eagain,
        &shared.lifetime.video_pkt_dropped,
        |dec| drain((dec, scratch), meta, shared, state, out),
    );

    match result {
        Err(err) if !err.is_eagain() && !err.is_eof() => note_decode_error(state, "send"),
        Ok(()) | Err(_) => state.burst.on_ok(),
    }
    drain((&mut decoder.ctx, scratch), meta, shared, state, out);
}

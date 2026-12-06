//! Video packet decode on the video thread.

use std::sync::atomic::Ordering::Relaxed;

use irl_core::{consts, timing};

use crate::shared::{Shared, VideoDecoder};
use crate::video::intake::{self, DecodeState, PktGate};

fn note_decode_error(state: &mut DecodeState, stage: &str) {
    state.decode_errors += 1;
    state.mark_decoder_corrupted();
    if state.decode_errors < consts::DECODER_ERROR_BURST {
        return;
    }
    let now_us = ffmpeg::gettime_us() as u64;
    if timing::throttle(
        &mut state.last_warning_us,
        now_us,
        consts::DECODER_WARNING_INTERVAL_US,
    ) {
        irl_warn!(
            "Video decoder {stage}: corruption burst ({} consecutive errors), waiting for the next keyframe",
            state.decode_errors
        );
    }
    state.decode_errors = 0;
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
    let now_us = ffmpeg::gettime_us() as u64;
    let since = match state.pkt_gate {
        PktGate::Waiting(Some(t)) => t,
        PktGate::Waiting(None) => {
            state.pkt_gate = PktGate::Waiting(Some(now_us));
            now_us
        }
        PktGate::Open => return true,
    };
    if now_us.saturating_sub(since) < consts::VIDEO_PKT_GATE_TIMEOUT_US {
        return false;
    }
    state.pkt_gate = PktGate::Open;
    true
}

fn drain(
    (decoder, scratch): (&mut VideoDecoder, &mut ffmpeg::Frame),
    shared: &Shared,
    state: &mut DecodeState,
    out: &mut Vec<ffmpeg::Frame>,
) {
    loop {
        match decoder.ctx.receive_frame(scratch) {
            Err(err) if err.is_eagain() || err.is_eof() => return,
            Err(_) => {
                note_decode_error(state, "receive");
                return;
            }
            Ok(()) => {
                state.decode_errors = 0;
                if let Some(frame) = intake::handle_frame(
                    shared,
                    state,
                    scratch,
                    decoder.time_base,
                    decoder.codec_id,
                ) {
                    out.push(frame);
                }
                scratch.unref();
            }
        }
    }
}

/// Decode one packet, appending any frames that pass intake to `out`.
pub fn decode_packet(
    (decoder, scratch): (&mut VideoDecoder, &mut ffmpeg::Frame),
    shared: &Shared,
    state: &mut DecodeState,
    packet: &ffmpeg::Packet,
    out: &mut Vec<ffmpeg::Frame>,
) {
    if !gate_open(shared, state, packet.is_key()) {
        return;
    }

    let mut result = decoder.ctx.send_packet(packet);
    if result.as_ref().is_err_and(|e| e.is_eagain()) {
        shared.lifetime.video_pkt_eagain.fetch_add(1, Relaxed);
        drain((decoder, scratch), shared, state, out);
        result = decoder.ctx.send_packet(packet);
        if result.as_ref().is_err_and(|e| e.is_eagain()) {
            shared.lifetime.video_pkt_dropped.fetch_add(1, Relaxed);
        }
    }

    match result {
        Err(err) if !err.is_eagain() && !err.is_eof() => note_decode_error(state, "send"),
        Ok(()) | Err(_) => state.decode_errors = 0,
    }
    drain((decoder, scratch), shared, state, out);
}

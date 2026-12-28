//! Shared FFmpeg packet send/EAGAIN retry and corruption-burst tracking
//! used by both the audio decoder (receiver thread) and video decoder (video thread).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use irl_core::{AvUs, consts, timing};

/// Outcome of recording one consecutive decode error in [`DecodeBurst`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BurstAction {
    /// Below `DECODER_ERROR_BURST`; no warning or flush yet.
    BelowThreshold,
    /// Reached `DECODER_ERROR_BURST`.
    Triggered {
        errors: i32,
        warn: bool,
        flush: bool,
        now_us: AvUs,
    },
}

/// Consecutive decode-error burst counter with throttled warning and optional flush cooldown.
#[derive(Debug, Default)]
pub(crate) struct DecodeBurst {
    errors: i32,
    last_warning_us: Option<AvUs>,
    last_flush_us: Option<AvUs>,
}

impl DecodeBurst {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn on_ok(&mut self) {
        self.errors = 0;
    }

    pub fn record_error(&mut self, now_us: AvUs, with_flush_cooldown: bool) -> BurstAction {
        self.errors += 1;
        if self.errors < consts::DECODER_ERROR_BURST {
            return BurstAction::BelowThreshold;
        }
        let errors = self.errors;
        self.errors = 0;
        let flush = with_flush_cooldown
            && timing::throttle(
                &mut self.last_flush_us,
                now_us,
                consts::DECODER_FLUSH_COOLDOWN_US,
            );
        let warn = timing::throttle(
            &mut self.last_warning_us,
            now_us,
            consts::DECODER_WARNING_INTERVAL_US,
        );
        BurstAction::Triggered {
            errors,
            warn,
            flush,
            now_us,
        }
    }
}

/// Counters updated during [`send_and_drain`].
#[derive(Clone, Copy)]
pub(crate) struct DecodeCounters<'a> {
    pub eagain: &'a AtomicU64,
    pub dropped: &'a AtomicU64,
}

/// Send `pkt` into `dec` (draining once on `EAGAIN`), then drain all available
/// frames into `scratch`. Dispatches send/receive errors and per-frame handling
/// through `on_event`.
pub(crate) fn send_and_drain(
    dec: &mut ffmpeg::CodecContext,
    scratch: &mut ffmpeg::Frame,
    pkt: &ffmpeg::Packet,
    counters: DecodeCounters<'_>,
    mut on_event: impl FnMut(DecodeEvent<'_>),
) {
    let mut result = dec.send_packet(pkt);
    if result.as_ref().is_err_and(|e| e.is_eagain()) {
        counters.eagain.fetch_add(1, Relaxed);
        drain_frames(dec, scratch, &mut on_event);
        result = dec.send_packet(pkt);
        if result.as_ref().is_err_and(|e| e.is_eagain()) {
            counters.dropped.fetch_add(1, Relaxed);
        }
    }

    match result {
        Err(err) if !err.is_eagain() && !err.is_eof() => on_event(DecodeEvent::SendError(dec)),
        Ok(()) | Err(_) => on_event(DecodeEvent::SendOk),
    }
    drain_frames(dec, scratch, &mut on_event);
}

fn drain_frames(
    dec: &mut ffmpeg::CodecContext,
    scratch: &mut ffmpeg::Frame,
    on_event: &mut impl FnMut(DecodeEvent<'_>),
) {
    loop {
        match dec.receive_frame(scratch) {
            Err(err) if err.is_eagain() || err.is_eof() => return,
            Err(_) => {
                on_event(DecodeEvent::RecvError(dec));
                return;
            }
            Ok(()) => on_event(DecodeEvent::Frame(scratch)),
        }
    }
}

/// Event yielded by [`send_and_drain`].
pub(crate) enum DecodeEvent<'a> {
    SendOk,
    SendError(&'a mut ffmpeg::CodecContext),
    RecvError(&'a mut ffmpeg::CodecContext),
    Frame(&'a mut ffmpeg::Frame),
}

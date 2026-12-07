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

/// Send `pkt` into `dec`. On `EAGAIN`, invoke `drain` and retry once, updating
/// the `eagain_counter` and `drop_counter` atomics.
pub(crate) fn send_packet_with_eagain(
    dec: &mut ffmpeg::CodecContext,
    pkt: &ffmpeg::Packet,
    eagain_counter: &AtomicU64,
    drop_counter: &AtomicU64,
    mut drain: impl FnMut(&mut ffmpeg::CodecContext),
) -> ffmpeg::Result<()> {
    let mut result = dec.send_packet(pkt);
    if result.as_ref().is_err_and(|e| e.is_eagain()) {
        eagain_counter.fetch_add(1, Relaxed);
        drain(dec);
        result = dec.send_packet(pkt);
        if result.as_ref().is_err_and(|e| e.is_eagain()) {
            drop_counter.fetch_add(1, Relaxed);
        }
    }
    result
}

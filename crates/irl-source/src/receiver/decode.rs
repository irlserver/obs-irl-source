//! Packet routing: audio packets into the audio decoder, video packets onto `VideoChannel`.

use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::{CodecContext, Frame, Rational};
use irl_core::{consts, timing};

use crate::audio;
use crate::receiver::audio_in::{AudioFrameMeta, AudioIntake};
use crate::receiver::{Receiver, ReceiverFlags};
use crate::shared::{Shared, TimedPacket};

fn audio_error_burst(
    dec: &mut CodecContext,
    flags: &mut ReceiverFlags,
    (stage, flushing, cooling): (&str, &str, &str),
) -> Option<u64> {
    flags.audio_decode_errors += 1;
    if flags.audio_decode_errors < consts::DECODER_ERROR_BURST {
        return None;
    }
    let now_us = ffmpeg::gettime_us() as u64;
    let do_flush = timing::throttle(
        &mut flags.audio_last_decoder_flush_time_us,
        now_us,
        consts::DECODER_FLUSH_COOLDOWN_US,
    );
    if timing::throttle(
        &mut flags.audio_last_decoder_warning_time_us,
        now_us,
        consts::DECODER_WARNING_INTERVAL_US,
    ) {
        irl_warn!(
            "Audio decoder{stage}: corruption burst ({} consecutive errors){}",
            flags.audio_decode_errors,
            if do_flush { flushing } else { cooling }
        );
    }
    flags.audio_decode_errors = 0;
    if !do_flush {
        return None;
    }
    dec.flush();
    Some(now_us)
}

fn drain_audio_frames(
    dec: &mut CodecContext,
    frame: &mut Frame,
    shared: &Shared,
    flags: &mut ReceiverFlags,
    (audio_in, audio_tb): (&mut AudioIntake, Rational),
) {
    loop {
        match dec.receive_frame(frame) {
            Err(err) if err.is_eagain() || err.is_eof() => return,
            Err(_) => {
                if let Some(now_us) = audio_error_burst(
                    dec,
                    flags,
                    (
                        " receive",
                        ", resetting audio state",
                        ", reset cooldown active",
                    ),
                ) {
                    {
                        let mut state = shared.audio_state();
                        if let Some(buf) = shared.audio_buf().as_mut() {
                            buf.flush();
                        }
                        audio::reset_audio_timing_state(&mut state);
                        audio::mark_audio_recovery(
                            &mut state,
                            now_us,
                            consts::AUDIO_RESET_RECOVERY_HOLD_US,
                        );
                    }
                    audio_in.init_pts_repair(audio_tb);
                }
                return;
            }
            Ok(()) => {
                flags.audio_decode_errors = 0;
                let meta = AudioFrameMeta {
                    tb: audio_tb,
                    received_ns: obs::time::gettime_ns(),
                };
                audio_in.handle_frame(shared, flags, frame, meta);
                frame.unref();
            }
        }
    }
}

impl Receiver {
    pub(super) fn handle_audio_packet(&mut self) {
        let Self {
            shared,
            session,
            frame,
            flags,
            audio_in,
            pkt,
            ..
        } = self;
        let Some(audio) = session.as_mut().and_then(|s| s.audio.as_mut()) else {
            return;
        };
        let dec = &mut audio.dec;
        let audio_tb = audio.tb;

        let mut result = dec.send_packet(pkt);
        if result.as_ref().is_err_and(|e| e.is_eagain()) {
            shared.lifetime.audio_pkt_eagain.fetch_add(1, Relaxed);
            drain_audio_frames(dec, frame, shared, flags, (audio_in, audio_tb));
            result = dec.send_packet(pkt);
            if result.as_ref().is_err_and(|e| e.is_eagain()) {
                shared.lifetime.audio_pkt_dropped.fetch_add(1, Relaxed);
            }
        }

        match result {
            Err(err) if !err.is_eagain() && !err.is_eof() => {
                audio_error_burst(
                    dec,
                    flags,
                    ("", ", flushing", ", suppressing repeated flush"),
                );
            }
            Ok(()) | Err(_) => flags.audio_decode_errors = 0,
        }

        drain_audio_frames(dec, frame, shared, flags, (audio_in, audio_tb));
    }

    pub(super) fn push_video_packet(&mut self) {
        let Some(video_tb) = self
            .session
            .as_ref()
            .and_then(|s| s.video.as_ref())
            .map(|v| v.tb)
        else {
            return;
        };
        let pts_ns = self.pkt.pts_or_dts().map_or(0, |pts| {
            ffmpeg::rescale_q(pts, video_tb, ffmpeg::NS_TIME_BASE)
        });
        let bytes = self.pkt.size().max(0) as usize;
        let received_ns = obs::time::gettime_ns();
        let dts_ns = self
            .pkt
            .dts_or_pts()
            .map(|dts| ffmpeg::rescale_q(dts, video_tb, ffmpeg::NS_TIME_BASE));
        note_video_arrival(&self.shared, received_ns, pts_ns, dts_ns);

        match self.pkt.new_ref() {
            Ok(packet) => self.shared.video.push_packet(
                TimedPacket {
                    packet,
                    pts_ns,
                    bytes,
                    received_ns,
                },
                &self.shared.lifetime,
            ),
            Err(err) => {
                self.shared.lifetime.video_pkt_dropped.fetch_add(1, Relaxed);
                irl_warn!("Could not reference a video packet ({err}); frame dropped");
            }
        }
    }
}

/// Record arriving video packet PTS for stats and DTS for the audio hold.
pub fn note_video_arrival(shared: &Shared, received_ns: u64, pts_ns: i64, dts_ns: Option<i64>) {
    shared.conn.video_arrival_pts_ns.store(pts_ns, Relaxed);
    if let Some(dts_ns) = dts_ns {
        audio::hold::observe_video_packet(shared, received_ns, dts_ns);
    }
}

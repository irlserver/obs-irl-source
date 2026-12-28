//! Packet routing: audio packets into the audio decoder, video packets onto `VideoChannel`.

use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::CodecContext;
use irl_core::{AvUs, ObsNs, PtsNs, consts};

use crate::audio::{self, ResetScope};
use crate::decode_util::{BurstAction, DecodeCounters, DecodeEvent, send_and_drain};
use crate::receiver::audio_in::AudioFrameMeta;
use crate::receiver::{Receiver, ReceiverFlags};
use crate::shared::{Shared, TimedPacket};

fn audio_error_burst(
    dec: &mut CodecContext,
    flags: &mut ReceiverFlags,
    (stage, flushing, cooling): (&str, &str, &str),
) -> Option<AvUs> {
    let now_us = AvUs(ffmpeg::gettime_us() as u64);
    let BurstAction::Triggered {
        errors,
        warn,
        flush,
        now_us,
    } = flags.audio_burst.record_error(now_us, true)
    else {
        return None;
    };
    if warn {
        irl_warn!(
            "Audio decoder{stage}: corruption burst ({errors} consecutive errors){}",
            if flush { flushing } else { cooling }
        );
    }
    if !flush {
        return None;
    }
    dec.flush();
    Some(now_us)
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
        let audio_tb = audio.tb;

        send_and_drain(
            &mut audio.dec,
            frame,
            pkt,
            DecodeCounters {
                eagain: &shared.lifetime.audio_pkt_eagain,
                dropped: &shared.lifetime.audio_pkt_dropped,
            },
            |event| match event {
                DecodeEvent::SendOk => flags.audio_burst.on_ok(),
                DecodeEvent::SendError(dec) => {
                    audio_error_burst(
                        dec,
                        flags,
                        ("", ", flushing", ", suppressing repeated flush"),
                    );
                }
                DecodeEvent::RecvError(dec) => {
                    if let Some(now_us) = audio_error_burst(
                        dec,
                        flags,
                        (
                            " receive",
                            ", resetting audio state",
                            ", reset cooldown active",
                        ),
                    ) {
                        audio::flush_and_recover(
                            shared,
                            ResetScope::AudioOnly,
                            now_us,
                            consts::AUDIO_RESET_RECOVERY_HOLD_US,
                            None,
                        );
                        audio_in.init_pts_repair(audio_tb);
                    }
                }
                DecodeEvent::Frame(frame) => {
                    flags.audio_burst.on_ok();
                    let meta = AudioFrameMeta {
                        tb: audio_tb,
                        received: ObsNs(obs::time::gettime_ns()),
                    };
                    audio_in.handle_frame(shared, flags, frame, meta);
                    frame.unref();
                }
            },
        );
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
        let pts = PtsNs(
            self.pkt
                .pts_or_dts()
                .map_or(0, |p| ffmpeg::rescale_q(p, video_tb, ffmpeg::NS_TIME_BASE)),
        );
        let bytes = self.pkt.size().max(0) as usize;
        let received = ObsNs(obs::time::gettime_ns());
        let dts = self
            .pkt
            .dts_or_pts()
            .map(|d| PtsNs(ffmpeg::rescale_q(d, video_tb, ffmpeg::NS_TIME_BASE)));
        note_video_arrival(&self.shared, received, pts, dts);

        match self.pkt.take() {
            Ok(packet) => self.shared.video.push_packet(
                TimedPacket {
                    packet,
                    pts,
                    bytes,
                    received,
                },
                &self.shared.lifetime,
            ),
            Err(err) => {
                self.shared.lifetime.video_pkt_dropped.fetch_add(1, Relaxed);
                irl_warn!("Could not move a video packet ({err}); frame dropped");
            }
        }
    }
}

/// Record arriving video packet PTS for stats and DTS for the audio hold.
pub fn note_video_arrival(shared: &Shared, received: ObsNs, pts: PtsNs, dts: Option<PtsNs>) {
    shared.conn.video_arrival_pts_ns.store(pts.as_ns(), Relaxed);
    if let Some(dts) = dts {
        audio::hold::observe_video_packet(shared, received, dts);
    }
}

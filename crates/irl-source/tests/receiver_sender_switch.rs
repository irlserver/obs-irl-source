//! A relay that keeps the player connected while one sender replaces another
//! on the same stream ID (`src/receiver/`), run over loopback UDP, which
//! splices the two senders into one stream the same way. The fixtures in
//! `tests/fixtures/` are a second of HEVC and a second of H.264 video, each
//! muxed by FFmpeg onto the same PIDs, as two phones running the same app
//! send them.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test harness"
)]

mod common;

use std::ffi::CString;
use std::net::UdpSocket;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use ffmpeg::AVCodecID;
use irl_core::consts;
use obs_irl_source::receiver::receiver_thread;
use obs_irl_source::shared::{StreamConfig, VideoMsg};

/// One UDP datagram of MPEG-TS, seven 188-byte packets, as senders use.
const DATAGRAM: usize = 7 * 188;

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// A loopback port nothing listens on yet. The receiver binds it a moment
/// later, so another process could take it in between; the test would then
/// time out rather than pass.
fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// H.264 fed to the HEVC decoder opened for the first sender froze the
/// picture for as long as the second sender streamed (#46). The receiver has
/// to notice the codec change and open a decoder for the new one.
#[test]
fn a_new_sender_with_another_codec_gets_a_decoder_for_it() {
    let port = free_port();
    let mut hot = common::hot_values(consts::DEFAULT_BUFFER_TARGET_MS as i32);
    hot.reconnect_delay_s = consts::RECONNECT_DELAY_MIN_S;
    let stream = StreamConfig {
        url: CString::new(format!("udp://127.0.0.1:{port}")).unwrap(),
        hw_decode: irl_core::HwDecode::Off,
        ..common::stream_config(false)
    };
    let shared = common::shared(stream, hot);
    shared.flags.thread_active.store(true, Relaxed);
    let receiver = {
        let shared = shared.clone();
        std::thread::spawn(move || receiver_thread(shared))
    };

    // The first sender streams until the receiver has opened its decoder,
    // the second from then on. Each loops its second of video: a UDP input
    // probes only what arrives after it opens.
    let switched = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let sender = {
        let switched = switched.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let (first, second) = (fixture("sender-hevc.ts"), fixture("sender-h264.ts"));
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            while !stop.load(Relaxed) {
                let ts = if switched.load(Relaxed) {
                    &second
                } else {
                    &first
                };
                for datagram in ts.chunks(DATAGRAM) {
                    // Nobody listening between connections is not an error.
                    let _ = socket.send_to(datagram, ("127.0.0.1", port));
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        })
    };

    let mut decoders = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while decoders.last() != Some(&AVCodecID::AV_CODEC_ID_H264) && Instant::now() < deadline {
        match shared.video.pop() {
            Some(VideoMsg::Decoder(decoder)) => {
                decoders.push(decoder.codec_id);
                switched.store(true, Relaxed);
            }
            Some(VideoMsg::Packet(_)) => {}
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }

    stop.store(true, Relaxed);
    shared.flags.thread_active.store(false, Relaxed);
    sender.join().unwrap();
    receiver.join().unwrap();

    assert_eq!(
        decoders,
        [AVCodecID::AV_CODEC_ID_HEVC, AVCodecID::AV_CODEC_ID_H264]
    );
}

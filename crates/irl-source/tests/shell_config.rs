//! Settings diffing and hardware-decode degradation.
//!
//! No libobs runs under `cargo test`, so nothing here calls into it: the
//! configuration is built directly rather than loaded from an `obs_data_t`.

mod common;

use std::ffi::CString;

use irl_core::{HwDecode, HwDecodeParse, Watermarks, consts};
use obs_irl_source::config::Config;
use obs_irl_source::shared::{AdaptiveSpeed, DisconnectAction, KeyframeGate};

fn config() -> Config {
    common::default_config("srt://example.invalid:9000")
}

#[test]
fn an_unchanged_config_does_not_restart() {
    assert!(!config().requires_restart(&config()));
}

#[test]
fn the_four_latched_settings_force_a_restart() {
    let base = config();

    let mut url = config();
    url.stream.url = CString::new("srt://elsewhere.invalid:9000").unwrap();
    assert!(base.requires_restart(&url));

    let mut options = config();
    options.stream.ffmpeg_options = Some("latency=500000".into());
    assert!(base.requires_restart(&options));

    let mut hw = config();
    hw.stream.hw_decode = HwDecode::Off;
    assert!(base.requires_restart(&hw));

    let mut low_latency = config();
    low_latency.stream.low_latency_audio = true;
    assert!(base.requires_restart(&low_latency));
}

#[test]
fn every_other_setting_is_applied_in_place() {
    let base = config();

    let mut delay = config();
    delay.hot.reconnect_delay_s = 30;
    assert!(!base.requires_restart(&delay));

    let mut buffer = config();
    buffer.hot.watermarks = Watermarks::derive(2000);
    assert!(!base.requires_restart(&buffer));

    let mut adaptive = config();
    adaptive.hot.adaptive_speed = AdaptiveSpeed::from(!base.hot.adaptive_speed.is_on());
    assert!(!base.requires_restart(&adaptive));

    let mut catchup = config();
    catchup.hot.catchup_percent = consts::CATCHUP_PERCENT_MAX;
    assert!(!base.requires_restart(&catchup));

    let mut keyframe = config();
    keyframe.hot.wait_for_keyframe = KeyframeGate::from(!base.hot.wait_for_keyframe.is_wait());
    assert!(!base.requires_restart(&keyframe));

    let mut clear = config();
    clear.hot.clear_on_disconnect = DisconnectAction::from(!base.hot.clear_on_disconnect.clears());
    assert!(!base.requires_restart(&clear));

    let mut inactive = config();
    inactive.close_when_inactive = !base.close_when_inactive;
    assert!(!base.requires_restart(&inactive));
}

#[test]
fn an_empty_url_reads_as_no_url() {
    let mut cfg = config();
    assert!(cfg.url().is_some());
    cfg.stream.url = CString::default();
    assert!(cfg.url().is_none());
}

/// The setting is only offered where the bundled FFmpeg has CUDA, but a scene
/// collection saved on Windows or Linux can carry it to a Mac.
#[test]
fn nvdec_survives_only_where_it_exists() {
    let parsed = HwDecode::from_i64(
        HwDecode::Nvdec.as_i64(),
        obs_irl_source::config::NVDEC_AVAILABLE,
    );
    if cfg!(any(windows, target_os = "linux")) {
        assert_eq!(parsed, HwDecodeParse::Exact(HwDecode::Nvdec));
    } else {
        assert_eq!(parsed, HwDecodeParse::NvdecUnavailable);
    }
}

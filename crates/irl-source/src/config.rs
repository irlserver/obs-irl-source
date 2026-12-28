//! Settings loading, restart diffing, and hot apply.

use std::ffi::{CStr, CString};
use std::sync::atomic::Ordering::Relaxed;

use irl_core::{HwDecode, HwDecodeParse, Watermarks, consts};
use obs::Data;

use crate::shared::{
    AdaptiveSpeed, AudioState, DisconnectAction, HotValues, KeyframeGate, Shared, StreamConfig,
};

/// Frozen OBS settings keys shared across defaults, properties UI, and loading.
pub(crate) mod keys {
    use std::ffi::CStr;

    pub const URL: &CStr = c"url";
    pub const RECONNECT_DELAY: &CStr = c"reconnect_delay";
    pub const BUFFER_TARGET_MS: &CStr = c"buffer_target_ms";
    pub const ADAPTIVE_SPEED: &CStr = c"adaptive_speed";
    pub const CATCHUP_PERCENT: &CStr = c"catchup_percent";
    pub const FFMPEG_OPTIONS: &CStr = c"ffmpeg_options";
    pub const HW_DECODE: &CStr = c"hw_decode";
    pub const WAIT_FOR_KEYFRAME: &CStr = c"wait_for_keyframe";
    pub const LOW_LATENCY_AUDIO: &CStr = c"low_latency_audio";
    pub const CLOSE_WHEN_INACTIVE: &CStr = c"close_when_inactive";
    pub const CLEAR_ON_DISCONNECT: &CStr = c"clear_on_disconnect";
}

/// NVDEC is offered and compiled in on Windows and Linux only.
pub const NVDEC_AVAILABLE: bool = cfg!(any(windows, target_os = "linux"));

/// Authoritative configuration held by the OBS thread.
#[derive(Debug, Clone)]
pub struct Config {
    pub stream: StreamConfig,
    pub hot: HotValues,
    pub close_when_inactive: bool,
}

impl Config {
    #[must_use]
    pub fn load(settings: &Data<'_>) -> Self {
        let url = settings
            .get_str(keys::URL)
            .and_then(|s| CString::new(s).ok())
            .unwrap_or_default();

        let hw_decode = match HwDecode::from_i64(settings.get_i64(keys::HW_DECODE), NVDEC_AVAILABLE)
        {
            HwDecodeParse::Exact(mode) => mode,
            HwDecodeParse::NvdecUnavailable => {
                irl_warn!("NVDEC is not available on this platform; using Auto");
                HwDecode::Auto
            }
            HwDecodeParse::Unknown(raw) => {
                irl_warn!("Unknown hardware decode mode {raw}; using Auto");
                HwDecode::Auto
            }
        };

        Self {
            stream: StreamConfig {
                url,
                ffmpeg_options: settings.get_str(keys::FFMPEG_OPTIONS),
                hw_decode,
                low_latency_audio: settings.get_bool(keys::LOW_LATENCY_AUDIO),
            },
            hot: HotValues {
                reconnect_delay_s: settings.get_i64(keys::RECONNECT_DELAY) as i32,
                adaptive_speed: AdaptiveSpeed::from(settings.get_bool(keys::ADAPTIVE_SPEED)),
                catchup_percent: (settings.get_i64(keys::CATCHUP_PERCENT) as i32)
                    .clamp(consts::CATCHUP_PERCENT_MIN, consts::CATCHUP_PERCENT_MAX),
                wait_for_keyframe: KeyframeGate::from(settings.get_bool(keys::WAIT_FOR_KEYFRAME)),
                clear_on_disconnect: DisconnectAction::from(
                    settings.get_bool(keys::CLEAR_ON_DISCONNECT),
                ),
                watermarks: Watermarks::derive(settings.get_i64(keys::BUFFER_TARGET_MS) as i32),
            },
            close_when_inactive: settings.get_bool(keys::CLOSE_WHEN_INACTIVE),
        }
    }

    #[must_use]
    pub fn url(&self) -> Option<&CStr> {
        (!self.stream.url.is_empty()).then_some(self.stream.url.as_c_str())
    }

    #[must_use]
    pub fn requires_restart(&self, other: &Self) -> bool {
        self.stream.url != other.stream.url
            || self.stream.ffmpeg_options != other.stream.ffmpeg_options
            || self.stream.hw_decode != other.stream.hw_decode
            || self.stream.low_latency_audio != other.stream.low_latency_audio
    }

    /// Swap live settings into a running receiver in lock order
    /// (`audio_state` → `audio_buf` → `hot.target`).
    pub fn apply_hot(&self, shared: &Shared) -> Watermarks {
        let mut state = shared.audio_state();
        let user_next = self.hot.watermarks;
        let folded_ms = if shared.cfg.low_latency_audio {
            0
        } else {
            state.hold_ms
        };
        if shared.hot.user_target_ms() != user_next.target_ms {
            let hold_ms = publish_buffered_target(shared, &state, user_next.target_ms, folded_ms);
            if hold_ms < folded_ms {
                state.hold_ms = hold_ms;
                shared.conn.audio_hold_ms.store(hold_ms, Relaxed);
            }
        }
        drop(state);

        shared.hot.store(&self.hot);
        user_next
    }
}

/// Derive effective watermarks for `user_ms + desired_hold_ms`, publish them,
/// and return the clamped hold `effective.target_ms - user_ms`.
pub(crate) fn publish_buffered_target(
    shared: &Shared,
    audio_state: &AudioState,
    user_ms: i32,
    desired_hold_ms: i32,
) -> i32 {
    let effective = Watermarks::derive(user_ms + desired_hold_ms);
    publish_watermarks(shared, audio_state, user_ms, effective);
    effective.target_ms - user_ms
}

/// Resize the jitter buffer and publish `(user_ms, effective)` in lock order
/// (`audio_state` held by caller → `audio_buf`).
pub(crate) fn publish_watermarks(
    shared: &Shared,
    _audio_state: &AudioState,
    user_ms: i32,
    effective: Watermarks,
) {
    if let Some(buf) = shared.audio_buf().as_mut() {
        buf.resize(effective.target_ms, effective.max_ms);
    }
    shared.hot.set_target(user_ms, effective);
}

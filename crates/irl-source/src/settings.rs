//! Properties UI and defaults.

use std::ffi::CString;

use irl_core::{HwDecode, consts};
use obs::{Data, IntRange, Properties, TextType};

use crate::module_text;
use crate::source::IrlSource;

pub fn defaults(settings: Data<'_>) {
    settings.set_default_str(c"url", c"");
    crate::providers::defaults(settings);
    settings.set_default_i64(c"reconnect_delay", consts::DEFAULT_RECONNECT_DELAY_S);
    settings.set_default_i64(c"buffer_target_ms", consts::DEFAULT_BUFFER_TARGET_MS);
    settings.set_default_bool(c"adaptive_speed", consts::DEFAULT_ADAPTIVE_SPEED);
    settings.set_default_i64(c"catchup_percent", consts::DEFAULT_CATCHUP_PERCENT);
    settings.set_default_str(c"ffmpeg_options", c"");
    settings.set_default_i64(c"hw_decode", HwDecode::default().as_i64());
    settings.set_default_bool(c"wait_for_keyframe", consts::DEFAULT_WAIT_FOR_KEYFRAME);
    settings.set_default_bool(c"low_latency_audio", consts::DEFAULT_LOW_LATENCY_AUDIO);
    settings.set_default_bool(c"close_when_inactive", consts::DEFAULT_CLOSE_WHEN_INACTIVE);
    settings.set_default_bool(c"clear_on_disconnect", consts::DEFAULT_CLEAR_ON_DISCONNECT);
}

pub fn properties(instance: Option<&IrlSource>) -> Properties {
    let props = Properties::new();
    props.set_flags(obs::sys::OBS_PROPERTIES_DEFER_UPDATE);

    // General
    crate::providers::add_properties(&props, instance);
    props.add_text(c"url", module_text(c"URL"), TextType::Default);
    props.add_int(
        c"reconnect_delay",
        module_text(c"ReconnectDelay"),
        IntRange::new(
            consts::RECONNECT_DELAY_MIN_S,
            consts::RECONNECT_DELAY_MAX_S,
            1,
        ),
    );

    // Audio Buffer
    props.add_int(
        c"buffer_target_ms",
        module_text(c"TargetBuffer"),
        IntRange::new(
            consts::BUFFER_TARGET_MIN_MS,
            consts::BUFFER_TARGET_MAX_MS,
            consts::BUFFER_TARGET_STEP_MS,
        ),
    );
    props.add_bool(c"adaptive_speed", module_text(c"AdaptiveLatency"));
    props
        .add_int_slider(
            c"catchup_percent",
            module_text(c"CatchUpSpeed"),
            IntRange::new(consts::CATCHUP_PERCENT_MIN, consts::CATCHUP_PERCENT_MAX, 1),
        )
        .set_suffix(c"%");
    props.add_text(
        c"audio_buffer_help",
        module_text(c"AudioBufferHelp"),
        TextType::Info,
    );

    // Advanced
    props.add_text(
        c"ffmpeg_options",
        module_text(c"FFmpegOptions"),
        TextType::Default,
    );
    let hw = props.add_int_list(c"hw_decode", module_text(c"HardwareDecode"));
    hw.add_int_item(module_text(c"HardwareDecode.Auto"), HwDecode::Auto.as_i64());
    hw.add_int_item(module_text(c"HardwareDecode.Off"), HwDecode::Off.as_i64());
    #[cfg(any(windows, target_os = "linux"))]
    hw.add_int_item(
        module_text(c"HardwareDecode.NVDEC"),
        HwDecode::Nvdec.as_i64(),
    );
    props.add_bool(c"wait_for_keyframe", module_text(c"WaitForKeyframe"));
    props.add_bool(c"low_latency_audio", module_text(c"LowLatencyAudio"));
    props.add_bool(c"clear_on_disconnect", module_text(c"ClearOnDisconnect"));
    props.add_bool(c"close_when_inactive", module_text(c"CloseWhenInactive"));
    props.add_text(
        c"advanced_help",
        module_text(c"AdvancedHelp"),
        TextType::Info,
    );

    // About
    let about = module_text(c"About")
        .to_string_lossy()
        .replace("%1", crate::PLUGIN_VERSION);
    if let Ok(about) = CString::new(about) {
        props.add_text(c"about_info", &about, TextType::Info);
    }
    props
}

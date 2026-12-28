//! Properties UI and defaults.

use std::ffi::CString;

use irl_core::{HwDecode, consts};
use obs::{Data, IntRange, Properties, TextType};

use crate::config::keys;
use crate::module_text;
use crate::source::IrlSource;

pub fn defaults(settings: Data<'_>) {
    settings.set_default_str(keys::URL, c"");
    crate::providers::defaults(settings);
    settings.set_default_i64(keys::RECONNECT_DELAY, consts::DEFAULT_RECONNECT_DELAY_S);
    settings.set_default_i64(keys::BUFFER_TARGET_MS, consts::DEFAULT_BUFFER_TARGET_MS);
    settings.set_default_bool(keys::ADAPTIVE_SPEED, consts::DEFAULT_ADAPTIVE_SPEED);
    settings.set_default_i64(keys::CATCHUP_PERCENT, consts::DEFAULT_CATCHUP_PERCENT);
    settings.set_default_str(keys::FFMPEG_OPTIONS, c"");
    settings.set_default_i64(keys::HW_DECODE, HwDecode::default().as_i64());
    settings.set_default_bool(keys::WAIT_FOR_KEYFRAME, consts::DEFAULT_WAIT_FOR_KEYFRAME);
    settings.set_default_bool(keys::LOW_LATENCY_AUDIO, consts::DEFAULT_LOW_LATENCY_AUDIO);
    settings.set_default_bool(
        keys::CLOSE_WHEN_INACTIVE,
        consts::DEFAULT_CLOSE_WHEN_INACTIVE,
    );
    settings.set_default_bool(
        keys::CLEAR_ON_DISCONNECT,
        consts::DEFAULT_CLEAR_ON_DISCONNECT,
    );
}

pub fn properties(instance: Option<&IrlSource>) -> Properties {
    let props = Properties::new();
    props.set_flags(obs::sys::OBS_PROPERTIES_DEFER_UPDATE);

    // General
    crate::providers::add_properties(&props, instance);
    props.add_text(keys::URL, module_text(c"URL"), TextType::Default);
    props.add_int(
        keys::RECONNECT_DELAY,
        module_text(c"ReconnectDelay"),
        IntRange::new(
            consts::RECONNECT_DELAY_MIN_S,
            consts::RECONNECT_DELAY_MAX_S,
            1,
        ),
    );

    // Audio Buffer
    props.add_int(
        keys::BUFFER_TARGET_MS,
        module_text(c"TargetBuffer"),
        IntRange::new(
            consts::BUFFER_TARGET_MIN_MS,
            consts::BUFFER_TARGET_MAX_MS,
            consts::BUFFER_TARGET_STEP_MS,
        ),
    );
    props.add_bool(keys::ADAPTIVE_SPEED, module_text(c"AdaptiveLatency"));
    props
        .add_int_slider(
            keys::CATCHUP_PERCENT,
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
        keys::FFMPEG_OPTIONS,
        module_text(c"FFmpegOptions"),
        TextType::Default,
    );
    let hw = props.add_int_list(keys::HW_DECODE, module_text(c"HardwareDecode"));
    hw.add_int_item(module_text(c"HardwareDecode.Auto"), HwDecode::Auto.as_i64());
    hw.add_int_item(module_text(c"HardwareDecode.Off"), HwDecode::Off.as_i64());
    #[cfg(any(windows, target_os = "linux"))]
    hw.add_int_item(
        module_text(c"HardwareDecode.NVDEC"),
        HwDecode::Nvdec.as_i64(),
    );
    props.add_bool(keys::WAIT_FOR_KEYFRAME, module_text(c"WaitForKeyframe"));
    props.add_bool(keys::LOW_LATENCY_AUDIO, module_text(c"LowLatencyAudio"));
    props.add_bool(keys::CLEAR_ON_DISCONNECT, module_text(c"ClearOnDisconnect"));
    props.add_bool(keys::CLOSE_WHEN_INACTIVE, module_text(c"CloseWhenInactive"));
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

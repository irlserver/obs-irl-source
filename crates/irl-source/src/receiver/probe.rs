//! Hardware-decode probe tables and pure receiver helpers.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use ffmpeg::{AVHWDeviceType, AVPixelFormat, Codec};

#[cfg(windows)]
pub const HW_DEVICE_TYPES: &[AVHWDeviceType] = &[
    AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
    AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
];

#[cfg(target_os = "macos")]
pub const HW_DEVICE_TYPES: &[AVHWDeviceType] = &[AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX];

#[cfg(not(any(windows, target_os = "macos")))]
pub const HW_DEVICE_TYPES: &[AVHWDeviceType] = &[
    AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
    AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
];

pub const NVDEC_DEVICE_TYPES: &[AVHWDeviceType] = &[AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA];

/// Pick the first offered format matching a `CUDA` + `HW_DEVICE_CTX` hw config.
#[must_use]
pub fn pick_cuda_format(codec: Codec, offered: &[AVPixelFormat]) -> AVPixelFormat {
    let configs = codec.hw_configs();
    let method = ffmpeg::sys::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32;
    for &fmt in offered {
        if configs.iter().any(|c| {
            c.device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA
                && (c.methods & method) != 0
                && c.pix_fmt == fmt
        }) {
            return fmt;
        }
    }
    AVPixelFormat::AV_PIX_FMT_NONE
}

/// Sleep `delay_s` seconds in 100 ms steps, aborting as soon as `active` clears.
pub fn reconnect_sleep(delay_s: i32, active: &AtomicBool) {
    for _ in 0..delay_s.saturating_mul(10) {
        if !active.load(Relaxed) {
            break;
        }
        ffmpeg::usleep(100_000);
    }
}

//! Decoders.

use core::ffi::c_void;

use crate::format::StreamRef;
use crate::frame::Frame;
use crate::hw::HwDeviceContext;
use crate::packet::Packet;
use crate::{AVCodecID, AVHWDeviceType, AVPixelFormat, Error, Rational, Result};

/// A borrowed `const AVCodec*` (process-static inside libavcodec).
#[derive(Debug, Clone, Copy)]
pub struct Codec(*const ffmpeg_sys_next::AVCodec);

// SAFETY: an AVCodec is an immutable process-static descriptor.
unsafe impl Send for Codec {}
// SAFETY: as above.
unsafe impl Sync for Codec {}

/// One `AVCodecHWConfig` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwConfig {
    pub device_type: AVHWDeviceType,
    pub methods: i32,
    pub pix_fmt: AVPixelFormat,
}

impl Codec {
    /// `avcodec_find_decoder`.
    #[must_use]
    pub fn find_decoder(id: AVCodecID) -> Option<Self> {
        // SAFETY: accepts any AVCodecID; returns a static descriptor or null.
        let ptr = unsafe { ffmpeg_sys_next::avcodec_find_decoder(id) };
        (!ptr.is_null()).then_some(Self(ptr))
    }

    /// `avcodec_get_hw_config` loop.
    #[must_use]
    pub fn hw_configs(&self) -> Vec<HwConfig> {
        let mut out = Vec::new();
        for index in 0.. {
            // SAFETY: `self.0` is a live static descriptor; returns null past end.
            let cfg = unsafe { ffmpeg_sys_next::avcodec_get_hw_config(self.0, index) };
            if cfg.is_null() {
                break;
            }
            // SAFETY: non-null entry points to a static AVCodecHWConfig.
            unsafe {
                out.push(HwConfig {
                    device_type: (*cfg).device_type,
                    methods: (*cfg).methods,
                    pix_fmt: (*cfg).pix_fmt,
                });
            }
        }
        out
    }
}

/// `get_format` callback for forced hardware negotiation.
pub type GetFormatFn = fn(Codec, &[AVPixelFormat]) -> AVPixelFormat;

unsafe extern "C" fn get_format_shim(
    ctx: *mut ffmpeg_sys_next::AVCodecContext,
    fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    if ctx.is_null() || fmts.is_null() {
        return AVPixelFormat::AV_PIX_FMT_NONE;
    }
    // SAFETY: `opaque` holds the `Box<CtxOpaque>` owned by `CodecContext`, which
    // outlives the AVCodecContext (dropped after `avcodec_free_context`).
    let opaque = unsafe { (*ctx).opaque.cast::<CtxOpaque>() };
    if opaque.is_null() {
        return AVPixelFormat::AV_PIX_FMT_NONE;
    }
    // SAFETY: as above.
    let opaque = unsafe { &*opaque };

    // SAFETY: FFmpeg terminates `fmts` with `AV_PIX_FMT_NONE`.
    let mut len = 0usize;
    while unsafe { *fmts.add(len) } != AVPixelFormat::AV_PIX_FMT_NONE {
        len += 1;
    }
    // SAFETY: `len` entries were just walked inside `fmts`.
    let offered = unsafe { core::slice::from_raw_parts(fmts, len) };

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (opaque.get_format)(opaque.codec, offered)
    }))
    .unwrap_or(AVPixelFormat::AV_PIX_FMT_NONE)
}

/// Configuration passed to [`CodecContext::open`].
#[derive(Default)]
pub struct CodecOptions<'a> {
    pub pkt_timebase: Option<Rational>,
    pub threads: Option<(i32, i32)>,
    pub flags: i32,
    pub flags2: i32,
    pub error_concealment: i32,
    pub extra_hw_frames: Option<i32>,
    pub hw_device: Option<&'a HwDeviceContext>,
    pub get_format: Option<GetFormatFn>,
}

/// An open decoder.
pub struct CodecContext {
    ptr: *mut ffmpeg_sys_next::AVCodecContext,
    opaque: Option<Box<CtxOpaque>>,
}

// SAFETY: AVCodecContext has no thread affinity; each decoder belongs to one thread.
unsafe impl Send for CodecContext {}

struct CtxOpaque {
    get_format: GetFormatFn,
    codec: Codec,
}

impl CodecContext {
    /// Allocate, copy stream parameters, apply `opts`, and `avcodec_open2`.
    pub fn open(codec: Codec, stream: &StreamRef<'_>, opts: &CodecOptions<'_>) -> Result<Self> {
        // SAFETY: `codec.0` is a live static descriptor.
        let ptr = unsafe { ffmpeg_sys_next::avcodec_alloc_context3(codec.0) };
        if ptr.is_null() {
            return Err(Error::nomem());
        }
        let opaque = opts.get_format.map(|f| {
            Box::new(CtxOpaque {
                get_format: f,
                codec,
            })
        });
        // Wrap immediately so every `?` below frees `ptr` (and drops `opaque` afterwards).
        let ctx = Self { ptr, opaque };

        // SAFETY: `ptr` is freshly allocated and `stream`'s `codecpar` is live.
        Error::check(unsafe {
            ffmpeg_sys_next::avcodec_parameters_to_context(ctx.ptr, (*stream.as_ptr()).codecpar)
        })?;
        ctx.apply_options(opts);

        // SAFETY: `ctx.ptr` is configured for `codec`; null dict means no extra options.
        Error::check(unsafe {
            ffmpeg_sys_next::avcodec_open2(ctx.ptr, codec.0, core::ptr::null_mut())
        })?;
        Ok(ctx)
    }

    fn apply_options(&self, opts: &CodecOptions<'_>) {
        // SAFETY: `self.ptr` is an unopened context we exclusively own.
        unsafe {
            if let Some(tb) = opts.pkt_timebase {
                (*self.ptr).pkt_timebase = tb.into();
            }
            if let Some((count, kind)) = opts.threads {
                (*self.ptr).thread_count = count;
                (*self.ptr).thread_type = kind;
            }
            (*self.ptr).flags |= opts.flags;
            (*self.ptr).flags2 |= opts.flags2;
            (*self.ptr).error_concealment |= opts.error_concealment;
            if let Some(extra) = opts.extra_hw_frames {
                (*self.ptr).extra_hw_frames = extra;
            }
            if let Some(dev) = opts.hw_device {
                (*self.ptr).hw_device_ctx = ffmpeg_sys_next::av_buffer_ref(dev.as_ptr());
            }
            if let Some(boxed) = self.opaque.as_ref() {
                (*self.ptr).opaque = core::ptr::from_ref::<CtxOpaque>(&**boxed)
                    .cast_mut()
                    .cast::<c_void>();
                (*self.ptr).get_format = Some(get_format_shim);
            }
        }
    }

    /// `hw_device_ctx != NULL` after open.
    #[must_use]
    pub fn has_hw_device(&self) -> bool {
        // SAFETY: `self.ptr` is a live open decoder.
        !unsafe { (*self.ptr).hw_device_ctx }.is_null()
    }

    /// `avcodec_send_packet`.
    pub fn send_packet(&mut self, pkt: &Packet) -> Result<()> {
        // SAFETY: `self.ptr` is an open decoder and `pkt` is a live packet.
        Error::check(unsafe { ffmpeg_sys_next::avcodec_send_packet(self.ptr, pkt.as_ptr()) })
    }

    /// `avcodec_receive_frame` into `frame` (libavcodec unconditionally unrefs `frame` first).
    pub fn receive_frame(&mut self, frame: &mut Frame) -> Result<()> {
        // SAFETY: `self.ptr` is an open decoder and `frame` is a live frame;
        // `avcodec_receive_frame` calls `av_frame_unref(frame)` as its first step.
        Error::check(unsafe {
            ffmpeg_sys_next::avcodec_receive_frame(self.ptr, frame.as_mut_ptr())
        })
    }

    /// `avcodec_flush_buffers`.
    pub fn flush(&mut self) {
        // SAFETY: `self.ptr` is an open decoder.
        unsafe { ffmpeg_sys_next::avcodec_flush_buffers(self.ptr) };
    }
}

impl Drop for CodecContext {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.ptr` is our sole owning pointer. Rust runs this
        // body before dropping `self._opaque`, so `get_format` opaque stays live.
        unsafe { ffmpeg_sys_next::avcodec_free_context(&raw mut self.ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_built_in_decoder() {
        let codec = Codec::find_decoder(AVCodecID::AV_CODEC_ID_H264).expect("h264 decoder");
        assert!(codec.hw_configs().len() < 64);
        assert!(Codec::find_decoder(AVCodecID::AV_CODEC_ID_NONE).is_none());
    }
}

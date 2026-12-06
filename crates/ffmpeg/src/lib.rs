//! RAII wrappers over `ffmpeg-sys-next` for live ingest: demux with an
//! interrupt callback, decode (SW or HW), pooled HW→CPU frame transfer,
//! swresample (`f32`), and swscale.
//!
//! Every `unsafe` FFmpeg call in the plugin lives in this crate. Time domain:
//! [`gettime_us`] is `av_gettime()` (microseconds, FFmpeg-side timers only).

pub mod codec;
pub mod format;
pub mod frame;
pub mod hw;
pub mod log;
pub mod packet;
pub mod srt;
pub mod swr;
pub mod sws;

pub use codec::{Codec, CodecContext, CodecOptions, GetFormatFn, HwConfig};
pub use format::{Dictionary, FormatContext, InterruptWatch, MediaType, StreamRef};
pub use frame::{Colorimetry, Frame};
pub use hw::{FramePool, HwDeviceContext, hwframe_transfer_into, hwframe_transfer_new};
pub use packet::Packet;
pub use swr::{AudioResampler, SpeedResampler};
pub use sws::Scaler;

/// Raw bindings for enum/constant names (`AVPixelFormat`, `AVCodecID`, ...).
pub use ffmpeg_sys_next as sys;
pub use ffmpeg_sys_next::{AVCodecID, AVHWDeviceType, AVPixelFormat, AVSampleFormat};

use core::ffi::{CStr, c_char, c_int};
use core::fmt;

/// An FFmpeg error code (negative `AVERROR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub c_int);

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    #[must_use]
    pub fn is_eagain(self) -> bool {
        self.0 == sys::AVERROR(sys::EAGAIN)
    }

    #[must_use]
    pub fn is_eof(self) -> bool {
        self.0 == sys::AVERROR_EOF
    }

    pub(crate) const fn nomem() -> Self {
        Self(-(sys::ENOMEM as c_int))
    }

    pub(crate) const fn inval() -> Self {
        Self(-(sys::EINVAL as c_int))
    }

    pub(crate) fn check(ret: c_int) -> Result<()> {
        if ret < 0 { Err(Self(ret)) } else { Ok(()) }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0 as c_char; sys::AV_ERROR_MAX_STRING_SIZE];
        // SAFETY: `buf` is writable for `buf.len()`; av_strerror NUL-terminates inside it.
        let ok = unsafe { sys::av_strerror(self.0, buf.as_mut_ptr(), buf.len()) } == 0;
        if ok {
            // SAFETY: av_strerror succeeded, so `buf` holds a NUL-terminated string.
            let msg = unsafe { CStr::from_ptr(buf.as_ptr()) };
            f.write_str(&msg.to_string_lossy())
        } else {
            write!(f, "error {}", self.0)
        }
    }
}

impl std::error::Error for Error {}

/// `AVRational`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rational {
    pub num: i32,
    pub den: i32,
}

impl Rational {
    #[must_use]
    pub const fn new(num: i32, den: i32) -> Self {
        Self { num, den }
    }
}

/// Nanosecond time base every stream timestamp is rescaled into.
pub const NS_TIME_BASE: Rational = Rational::new(1, 1_000_000_000);

impl From<Rational> for sys::AVRational {
    fn from(r: Rational) -> Self {
        Self {
            num: r.num,
            den: r.den,
        }
    }
}

impl From<sys::AVRational> for Rational {
    fn from(r: sys::AVRational) -> Self {
        Self {
            num: r.num,
            den: r.den,
        }
    }
}

/// `av_rescale_q`.
#[must_use]
pub fn rescale_q(value: i64, from: Rational, to: Rational) -> i64 {
    // SAFETY: pure arithmetic over by-value plain-old-data.
    unsafe { sys::av_rescale_q(value, from.into(), to.into()) }
}

/// Endpoint identity of a URL, split by `av_url_split` (credentials stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlParts {
    pub protocol: String,
    pub hostname: String,
    pub port: i32,
}

/// `av_url_split`, keeping only protocol, hostname and port.
#[must_use]
pub fn url_split(url: &CStr) -> UrlParts {
    let mut proto = [0u8; 32];
    let mut host = [0u8; 256];
    let mut port: c_int = -1;
    // SAFETY: buffers outlive the call with matching lengths; unused outputs are
    // requested with `(NULL, 0)` per av_url_split contract; `url` is NUL-terminated.
    unsafe {
        sys::av_url_split(
            proto.as_mut_ptr().cast(),
            proto.len() as c_int,
            core::ptr::null_mut(),
            0,
            host.as_mut_ptr().cast(),
            host.len() as c_int,
            &raw mut port,
            core::ptr::null_mut(),
            0,
            url.as_ptr(),
        );
    }
    let str_of = |buf: &[u8]| {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    };
    UrlParts {
        protocol: str_of(&proto),
        hostname: str_of(&host),
        port,
    }
}

/// `av_gettime()` in microseconds. FFmpeg-side timers only.
#[must_use]
pub fn gettime_us() -> i64 {
    // SAFETY: no arguments, no shared state.
    unsafe { sys::av_gettime() }
}

/// `av_usleep`.
pub fn usleep(us: u32) {
    // SAFETY: scalar duration only.
    unsafe { sys::av_usleep(us) };
}

fn static_str(ptr: *const c_char, fallback: &'static str) -> &'static str {
    if ptr.is_null() {
        return fallback;
    }
    // SAFETY: caller supplies a process-lifetime NUL-terminated libav* string.
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or(fallback)
}

/// `avcodec_get_name`.
#[must_use]
pub fn codec_name(id: AVCodecID) -> &'static str {
    // SAFETY: accepts any AVCodecID; returns a static string.
    static_str(unsafe { sys::avcodec_get_name(id) }, "unknown")
}

/// `av_hwdevice_get_type_name`.
#[must_use]
pub fn hwdevice_type_name(kind: AVHWDeviceType) -> &'static str {
    // SAFETY: accepts any AVHWDeviceType; returns a static string or NULL.
    static_str(unsafe { sys::av_hwdevice_get_type_name(kind) }, "none")
}

/// `av_image_get_buffer_size(fmt, w, h, align)`.
pub(crate) fn image_buffer_size(
    fmt: AVPixelFormat,
    width: i32,
    height: i32,
    align: i32,
) -> Result<usize> {
    // SAFETY: pure computation over scalars and the static pixel format table.
    let size = unsafe { sys::av_image_get_buffer_size(fmt, width, height, align) };
    if size < 0 {
        return Err(Error(size));
    }
    if size == 0 {
        return Err(Error::inval());
    }
    Ok(size as usize)
}

/// `FFALIGN(x, a)` for power-of-two `a`.
pub(crate) const fn ffalign(x: i32, a: i32) -> i32 {
    (x + a - 1) & !(a - 1)
}

/// Convert raw `AVFrame::format` into [`AVPixelFormat`]; out-of-range and the
/// sentinel `AV_PIX_FMT_NB` map to `AV_PIX_FMT_NONE`.
pub(crate) fn pix_fmt_from_raw(raw: c_int) -> AVPixelFormat {
    if raw < AVPixelFormat::AV_PIX_FMT_NONE as c_int || raw >= AVPixelFormat::AV_PIX_FMT_NB as c_int
    {
        return AVPixelFormat::AV_PIX_FMT_NONE;
    }
    // SAFETY: `raw` is within the contiguous discriminant range `[NONE, NB)`.
    unsafe { core::mem::transmute::<c_int, AVPixelFormat>(raw) }
}

/// Same for audio `AVFrame::format`.
pub(crate) fn sample_fmt_from_raw(raw: c_int) -> AVSampleFormat {
    if raw < AVSampleFormat::AV_SAMPLE_FMT_NONE as c_int
        || raw >= AVSampleFormat::AV_SAMPLE_FMT_NB as c_int
    {
        return AVSampleFormat::AV_SAMPLE_FMT_NONE;
    }
    // SAFETY: `raw` is within the contiguous discriminant range `[NONE, NB)`.
    unsafe { core::mem::transmute::<c_int, AVSampleFormat>(raw) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_and_helpers_work() {
        let eagain = Error(sys::AVERROR(sys::EAGAIN));
        assert!(eagain.is_eagain() && !eagain.is_eof());
        let text = eagain.to_string();
        assert!(!text.is_empty() && !text.contains("error -"));

        let eof = Error(sys::AVERROR_EOF);
        assert!(eof.is_eof() && !eof.is_eagain());

        assert_eq!(
            rescale_q(1, Rational::new(1, 1000), NS_TIME_BASE),
            1_000_000
        );
        assert_eq!(codec_name(AVCodecID::AV_CODEC_ID_H264), "h264");
        assert_eq!(
            hwdevice_type_name(AVHWDeviceType::AV_HWDEVICE_TYPE_NONE),
            "none"
        );
        assert_eq!(ffalign(1080, 16), 1088);
        assert_eq!(ffalign(1920, 16), 1920);
        assert_eq!(
            image_buffer_size(AVPixelFormat::AV_PIX_FMT_YUV420P, 64, 64, 1).unwrap(),
            64 * 64 * 3 / 2
        );
        assert!(image_buffer_size(AVPixelFormat::AV_PIX_FMT_YUV420P, 0, 0, 1).is_err());
    }

    #[test]
    fn raw_format_conversion_rejects_sentinel_and_oob() {
        assert_eq!(pix_fmt_from_raw(0), AVPixelFormat::AV_PIX_FMT_YUV420P);
        assert_eq!(pix_fmt_from_raw(-7), AVPixelFormat::AV_PIX_FMT_NONE);
        assert_eq!(
            pix_fmt_from_raw(AVPixelFormat::AV_PIX_FMT_NB as c_int),
            AVPixelFormat::AV_PIX_FMT_NONE
        );
        assert_eq!(sample_fmt_from_raw(3), AVSampleFormat::AV_SAMPLE_FMT_FLT);
        assert_eq!(
            sample_fmt_from_raw(AVSampleFormat::AV_SAMPLE_FMT_NB as c_int),
            AVSampleFormat::AV_SAMPLE_FMT_NONE
        );
    }

    #[test]
    fn url_split_drops_credentials() {
        let p = url_split(c"srt://host.example:9000?passphrase=secret");
        assert_eq!(
            (p.protocol.as_str(), p.hostname.as_str(), p.port),
            ("srt", "host.example", 9000)
        );
        let p = url_split(c"rtmp://user:pw@live.example/app/streamkey");
        assert_eq!(
            (p.protocol.as_str(), p.hostname.as_str(), p.port),
            ("rtmp", "live.example", -1)
        );
        let p = url_split(c"srt://[2001:db8::1]:9000");
        assert_eq!((p.hostname.as_str(), p.port), ("2001:db8::1", 9000));
        assert_eq!(url_split(c"not a url").protocol, "");
    }
}

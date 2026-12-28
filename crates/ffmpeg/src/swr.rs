//! swresample: typed `f32` intake format conversion ([`AudioResampler`]) and
//! compensation-based playback speed control ([`SpeedResampler`]).

use core::ffi::c_void;
use core::mem::MaybeUninit;

use crate::frame::Frame;
use crate::{AVSampleFormat, Error, Result};

/// Stack-allocated `AVChannelLayout`, freed on drop.
struct DefaultLayout(ffmpeg_sys_next::AVChannelLayout);

impl DefaultLayout {
    fn new(channels: i32) -> Self {
        let mut layout = MaybeUninit::<ffmpeg_sys_next::AVChannelLayout>::zeroed();
        // SAFETY: av_channel_layout_default fully initialises `layout`.
        unsafe { ffmpeg_sys_next::av_channel_layout_default(layout.as_mut_ptr(), channels) };
        // SAFETY: initialised immediately above.
        Self(unsafe { layout.assume_init() })
    }

    fn as_ptr(&self) -> *const ffmpeg_sys_next::AVChannelLayout {
        &raw const self.0
    }
}

impl Drop for DefaultLayout {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an initialised layout.
        unsafe { ffmpeg_sys_next::av_channel_layout_uninit(&raw mut self.0) };
    }
}

/// Owned `SwrContext` whose output format is always interleaved `f32` (`AV_SAMPLE_FMT_FLT`).
struct SwrHandle {
    ptr: *mut ffmpeg_sys_next::SwrContext,
    out_channels: i32,
}

// SAFETY: a SwrContext is owned state with no thread affinity; each handle
// lives on a single thread.
unsafe impl Send for SwrHandle {}

impl SwrHandle {
    /// # Safety
    /// `in_layout` must point to a valid, live `AVChannelLayout` for the call.
    unsafe fn alloc(
        out_channels: i32,
        out_rate: i32,
        in_layout: *const ffmpeg_sys_next::AVChannelLayout,
        in_format: AVSampleFormat,
        in_rate: i32,
    ) -> Result<Self> {
        let out_layout = DefaultLayout::new(out_channels);
        let mut ptr = core::ptr::null_mut();
        // SAFETY: `&raw mut ptr` is a valid out-parameter, `out_layout` is live,
        // and caller guarantees `in_layout` is live.
        let ret = unsafe {
            ffmpeg_sys_next::swr_alloc_set_opts2(
                &raw mut ptr,
                out_layout.as_ptr(),
                AVSampleFormat::AV_SAMPLE_FMT_FLT,
                out_rate,
                in_layout,
                in_format,
                in_rate,
                0,
                core::ptr::null_mut(),
            )
        };
        if ptr.is_null() {
            return Err(if ret < 0 { Error(ret) } else { Error::nomem() });
        }
        let this = Self { ptr, out_channels };
        Error::check(ret)?;
        Ok(this)
    }

    fn init(self) -> Result<Self> {
        // SAFETY: `self.ptr` is an allocated context with its options set.
        Error::check(unsafe { ffmpeg_sys_next::swr_init(self.ptr) })?;
        Ok(self)
    }

    fn out_samples(&self, in_samples: i32) -> i32 {
        // SAFETY: `self.ptr` is an initialised context.
        unsafe { ffmpeg_sys_next::swr_get_out_samples(self.ptr, in_samples) }
    }

    fn set_compensation(&mut self, sample_delta: i32, compensation_distance: i32) -> Result<()> {
        // SAFETY: `self.ptr` is an initialised context.
        Error::check(unsafe {
            ffmpeg_sys_next::swr_set_compensation(self.ptr, sample_delta, compensation_distance)
        })
    }

    fn check_capacity(buf: &[f32], frames: i32, channels: i32) -> Result<()> {
        let frames = usize::try_from(frames).map_err(|_| Error::inval())?;
        let channels = usize::try_from(channels).map_err(|_| Error::inval())?;
        if buf.len() < frames.saturating_mul(channels) {
            Err(Error::inval())
        } else {
            Ok(())
        }
    }

    /// # Safety
    /// `in_planes` must point to valid input plane pointers matching the
    /// configured input format for `in_frames` samples.
    unsafe fn convert_raw(
        &mut self,
        out: &mut [f32],
        max_out_frames: i32,
        in_planes: *const *const u8,
        in_frames: i32,
    ) -> Result<i32> {
        Self::check_capacity(out, max_out_frames, self.out_channels)?;
        let out_ptr = out.as_mut_ptr().cast::<u8>();
        // SAFETY: `out` capacity was verified above and caller guarantees `in_planes` / `in_frames`.
        let got = unsafe {
            ffmpeg_sys_next::swr_convert(
                self.ptr,
                &raw const out_ptr,
                max_out_frames,
                in_planes,
                in_frames,
            )
        };
        if got < 0 { Err(Error(got)) } else { Ok(got) }
    }
}

impl Drop for SwrHandle {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.ptr` is our sole owning pointer.
        unsafe { ffmpeg_sys_next::swr_free(&raw mut self.ptr) };
    }
}

/// Intake resampler: converts decoded [`Frame`]s of any sample format/layout
/// into interleaved `f32` at the output rate and channel count.
pub struct AudioResampler {
    swr: SwrHandle,
    in_rate: i32,
    in_channels: i32,
    in_format: AVSampleFormat,
}

impl AudioResampler {
    pub fn to_interleaved_f32(input: &Frame, out_channels: i32, out_rate: i32) -> Result<Self> {
        let in_format = input.sample_format();
        let in_rate = input.sample_rate();
        let in_channels = input.channels();
        // SAFETY: `input` is a live AVFrame whose `ch_layout` outlives `alloc`.
        let swr = unsafe {
            SwrHandle::alloc(
                out_channels,
                out_rate,
                &raw const (*input.as_ptr()).ch_layout,
                in_format,
                in_rate,
            )?
        }
        .init()?;
        Ok(Self {
            swr,
            in_rate,
            in_channels,
            in_format,
        })
    }

    #[must_use]
    pub fn matches(&self, frame: &Frame) -> bool {
        self.in_rate == frame.sample_rate()
            && self.in_channels == frame.channels()
            && self.in_format == frame.sample_format()
    }

    #[must_use]
    pub fn out_samples(&self, in_samples: i32) -> i32 {
        self.swr.out_samples(in_samples)
    }

    /// `swr_set_compensation(delta, distance)`.
    pub fn set_compensation(
        &mut self,
        sample_delta: i32,
        compensation_distance: i32,
    ) -> Result<()> {
        self.swr
            .set_compensation(sample_delta, compensation_distance)
    }

    /// `swr_convert` from `input`'s planes into interleaved `f32` `out`.
    pub fn convert_from_frame(
        &mut self,
        out: &mut [f32],
        max_out_frames: i32,
        input: &Frame,
    ) -> Result<i32> {
        if !self.matches(input) {
            return Err(Error::inval());
        }
        // SAFETY: `input` matches the configured input format and owns `extended_data`.
        unsafe {
            self.swr.convert_raw(
                out,
                max_out_frames,
                (*input.as_ptr()).extended_data.cast::<*const u8>(),
                input.nb_samples(),
            )
        }
    }
}

/// Output speed resampler: identity interleaved `f32` → `f32` forced active
/// with `SWR_FLAG_RESAMPLE` so `set_compensation` never re-inits mid-stream.
pub struct SpeedResampler {
    swr: SwrHandle,
    rate: i32,
    channels: i32,
}

impl SpeedResampler {
    pub fn new(rate: i32, channels: i32) -> Result<Self> {
        let layout = DefaultLayout::new(channels);
        // SAFETY: `layout` is a live stack-allocated default layout.
        let swr = unsafe {
            SwrHandle::alloc(
                channels,
                rate,
                layout.as_ptr(),
                AVSampleFormat::AV_SAMPLE_FMT_FLT,
                rate,
            )?
        };
        // Force the resampler active before swr_init so the first compensation
        // call does not reinitialise the context mid-stream.
        // SAFETY: `swr.ptr` is allocated and uninitialised; "flags" is an AVOption.
        unsafe {
            ffmpeg_sys_next::av_opt_set_int(
                swr.ptr.cast::<c_void>(),
                c"flags".as_ptr(),
                i64::from(ffmpeg_sys_next::SWR_FLAG_RESAMPLE),
                0,
            );
        }
        Ok(Self {
            swr: swr.init()?,
            rate,
            channels,
        })
    }

    #[must_use]
    pub fn matches(&self, rate: i32, channels: i32) -> bool {
        self.rate == rate && self.channels == channels
    }

    /// `swr_set_compensation(delta, distance)`.
    pub fn set_compensation(
        &mut self,
        sample_delta: i32,
        compensation_distance: i32,
    ) -> Result<()> {
        self.swr
            .set_compensation(sample_delta, compensation_distance)
    }

    #[must_use]
    pub fn out_samples(&self, in_samples: i32) -> i32 {
        self.swr.out_samples(in_samples)
    }

    /// `swr_convert` between interleaved `f32` slices. Returns frames written.
    pub fn convert(
        &mut self,
        out: &mut [f32],
        max_out_frames: i32,
        input: &[f32],
        in_frames: i32,
    ) -> Result<i32> {
        SwrHandle::check_capacity(input, in_frames, self.channels)?;
        let in_ptr = input.as_ptr().cast::<u8>();
        // SAFETY: `input` is interleaved `f32` (`AV_SAMPLE_FMT_FLT`) and its length
        // was checked above for `in_frames * self.channels`.
        unsafe {
            self.swr
                .convert_raw(out, max_out_frames, &raw const in_ptr, in_frames)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AVPixelFormat;

    #[test]
    fn speed_resampler_passthrough_and_compensation() {
        let mut swr = SpeedResampler::new(48_000, 2).unwrap();
        assert!(swr.matches(48_000, 2) && !swr.matches(44_100, 2));

        let input = vec![0.0f32; 1024 * 2];
        let max_out = 2048;
        let mut out = vec![0.0f32; max_out as usize * 2];

        let first = swr.convert(&mut out, max_out, &input, 1024).unwrap();
        assert!(first > 0 && first <= 1024);

        let baseline = swr.convert(&mut out, max_out, &input, 1024).unwrap();
        assert_eq!(baseline, 1024);

        let desired = 1075;
        swr.set_compensation(desired - 1024, desired).unwrap();
        let stretched = swr.convert(&mut out, max_out, &input, 1024).unwrap();
        assert!(stretched > baseline);
    }

    #[test]
    fn undersized_buffers_are_rejected() {
        let mut swr = SpeedResampler::new(48_000, 2).unwrap();
        let input = vec![0.0f32; 64 * 2];
        let mut small = vec![0.0f32; 4];
        assert!(swr.convert(&mut small, 64, &input, 64).is_err());

        let mut big = vec![0.0f32; 64 * 2];
        assert!(swr.convert(&mut big, 64, &input[..2], 64).is_err());
    }

    #[test]
    fn planar_frame_converts_to_interleaved_f32() {
        let mut frame = Frame::new().unwrap();
        // SAFETY: blank test frame; setting audio params before av_frame_get_buffer.
        unsafe {
            let raw = frame.as_mut_ptr();
            (*raw).format = AVSampleFormat::AV_SAMPLE_FMT_FLTP as core::ffi::c_int;
            (*raw).nb_samples = 512;
            (*raw).sample_rate = 48_000;
            ffmpeg_sys_next::av_channel_layout_default(&raw mut (*raw).ch_layout, 2);
            assert_eq!(ffmpeg_sys_next::av_frame_get_buffer(raw, 0), 0);
        }
        assert_eq!(frame.channels(), 2);
        assert!(frame.interleaved_f32().is_none());

        let mut swr = AudioResampler::to_interleaved_f32(&frame, 2, 48_000).unwrap();
        assert!(swr.matches(&frame));

        let max_out = swr.out_samples(512) + 32;
        let mut out = vec![0.0f32; max_out as usize * 2];
        assert_eq!(
            swr.convert_from_frame(&mut out, max_out, &frame).unwrap(),
            512
        );

        let video = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_NV12, 16, 16).unwrap();
        assert!(!swr.matches(&video));
        assert!(swr.convert_from_frame(&mut out, max_out, &video).is_err());
    }
}

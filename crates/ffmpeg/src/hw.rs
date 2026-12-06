//! Hardware device contexts and pooled GPU→CPU frame transfer.

use crate::frame::Frame;
use crate::{AVHWDeviceType, AVPixelFormat, Error, Result, ffalign};

const XFER_PLANE_ALIGN: i32 = 64;
const XFER_DIM_ALIGN: i32 = 16;

/// Owned `AVBufferRef` holding an `AVHWDeviceContext`.
pub struct HwDeviceContext {
    ptr: *mut ffmpeg_sys_next::AVBufferRef,
    kind: AVHWDeviceType,
}

// SAFETY: AVBufferRef is atomically refcounted with no thread affinity.
unsafe impl Send for HwDeviceContext {}

impl HwDeviceContext {
    /// Probe each hardware device type in order; first success wins.
    pub fn probe(
        types: &[AVHWDeviceType],
        on_fail: &mut dyn FnMut(AVHWDeviceType, Error),
    ) -> Option<Self> {
        for &kind in types {
            let mut ptr = core::ptr::null_mut();
            // SAFETY: `&raw mut ptr` is a valid out-param; null device/opts = default, flags = 0.
            let ret = unsafe {
                ffmpeg_sys_next::av_hwdevice_ctx_create(
                    &raw mut ptr,
                    kind,
                    core::ptr::null(),
                    core::ptr::null_mut(),
                    0,
                )
            };
            if ret == 0 && !ptr.is_null() {
                return Some(Self { ptr, kind });
            }
            if !ptr.is_null() {
                // SAFETY: failed call left a reference behind.
                unsafe { ffmpeg_sys_next::av_buffer_unref(&raw mut ptr) };
            }
            on_fail(kind, if ret < 0 { Error(ret) } else { Error::nomem() });
        }
        None
    }

    #[must_use]
    pub fn kind(&self) -> AVHWDeviceType {
        self.kind
    }

    pub(crate) fn as_ptr(&self) -> *mut ffmpeg_sys_next::AVBufferRef {
        self.ptr
    }
}

impl Drop for HwDeviceContext {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.ptr` is our sole reference.
        unsafe { ffmpeg_sys_next::av_buffer_unref(&raw mut self.ptr) };
    }
}

/// Recycled 64-byte-aligned destination buffers for `av_hwframe_transfer_data`.
pub struct FramePool {
    pool: *mut ffmpeg_sys_next::AVBufferPool,
    fmt: AVPixelFormat,
    width: i32,
    height: i32,
}

// SAFETY: AVBufferPool is internally synchronised; owned by the video thread.
unsafe impl Send for FramePool {}

impl FramePool {
    pub fn new(fmt: AVPixelFormat, src_width: i32, src_height: i32) -> Result<(Self, usize)> {
        let width = ffalign(src_width, XFER_DIM_ALIGN);
        let height = ffalign(src_height, XFER_DIM_ALIGN);
        let size = crate::image_buffer_size(fmt, width, height, XFER_PLANE_ALIGN)?;
        // SAFETY: `size` is positive; null allocator uses default `av_buffer_alloc`.
        let pool = unsafe { ffmpeg_sys_next::av_buffer_pool_init(size, None) };
        if pool.is_null() {
            return Err(Error::nomem());
        }
        Ok((
            Self {
                pool,
                fmt,
                width,
                height,
            },
            size,
        ))
    }

    #[must_use]
    pub fn dimensions(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    #[must_use]
    pub fn matches(&self, fmt: AVPixelFormat, src_width: i32, src_height: i32) -> bool {
        self.fmt == fmt
            && self.width == ffalign(src_width, XFER_DIM_ALIGN)
            && self.height == ffalign(src_height, XFER_DIM_ALIGN)
    }

    /// Borrow a pooled frame laid out at the padded dimensions.
    pub fn acquire(&self) -> Result<Frame> {
        // SAFETY: `self.pool` is a live pool we own.
        let mut buf = unsafe { ffmpeg_sys_next::av_buffer_pool_get(self.pool) };
        if buf.is_null() {
            return Err(Error::nomem());
        }
        let Ok(mut frame) = Frame::new() else {
            // SAFETY: `buf` is the reference we just acquired.
            unsafe { ffmpeg_sys_next::av_buffer_unref(&raw mut buf) };
            return Err(Error::nomem());
        };
        // SAFETY: `frame` is blank and `buf->data` has the exact buffer size computed in `new`.
        let ret = unsafe {
            let raw = frame.as_mut_ptr();
            (*raw).format = self.fmt as core::ffi::c_int;
            (*raw).width = self.width;
            (*raw).height = self.height;
            ffmpeg_sys_next::av_image_fill_arrays(
                (*raw).data.as_mut_ptr(),
                (*raw).linesize.as_mut_ptr(),
                (*buf).data,
                self.fmt,
                self.width,
                self.height,
                XFER_PLANE_ALIGN,
            )
        };
        if ret < 0 {
            // SAFETY: `buf` was not attached to `frame` yet.
            unsafe { ffmpeg_sys_next::av_buffer_unref(&raw mut buf) };
            return Err(Error(ret));
        }
        // SAFETY: `frame` is blank, so `buf[0]` takes ownership of the pool buffer.
        unsafe { (*frame.as_mut_ptr()).buf[0] = buf };
        Ok(frame)
    }
}

impl Drop for FramePool {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.pool` is our owning pointer; pool lingers until buffers return.
        unsafe { ffmpeg_sys_next::av_buffer_pool_uninit(&raw mut self.pool) };
    }
}

/// `av_hwframe_transfer_data(dst, src, 0)`.
pub fn hwframe_transfer_into(dst: &mut Frame, src: &Frame) -> Result<()> {
    // SAFETY: both frames are live and owned by the caller.
    Error::check(unsafe {
        ffmpeg_sys_next::av_hwframe_transfer_data(dst.as_mut_ptr(), src.as_ptr(), 0)
    })
}

/// `av_hwframe_transfer_data` into a fresh FFmpeg-allocated frame.
pub fn hwframe_transfer_new(src: &Frame) -> Result<Frame> {
    let mut dst = Frame::new()?;
    hwframe_transfer_into(&mut dst, src)?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_pool_recycle() {
        let mut called = 0;
        assert!(HwDeviceContext::probe(&[], &mut |_, _| called += 1).is_none());
        assert_eq!(called, 0);

        let (pool, size) = FramePool::new(AVPixelFormat::AV_PIX_FMT_NV12, 1920, 1080).unwrap();
        assert_eq!(pool.dimensions(), (1920, 1088));
        assert!(pool.matches(AVPixelFormat::AV_PIX_FMT_NV12, 1920, 1081));
        assert!(!pool.matches(AVPixelFormat::AV_PIX_FMT_YUV420P, 1920, 1080));
        assert!(size >= 1920 * 1088 * 3 / 2);

        let mut first = pool.acquire().unwrap();
        let base = first.plane(0).unwrap().as_ptr();
        first.set_display_size(1920, 1080);
        assert_eq!((first.width(), first.height()), (1920, 1080));
        drop(first);

        let second = pool.acquire().unwrap();
        assert_eq!(second.plane(0).unwrap().as_ptr(), base);

        let sw = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_NV12, 16, 16).unwrap();
        assert!(hwframe_transfer_new(&sw).is_err());
    }
}

//! swscale (FFmpeg ≥ 7.1 dynamic `SwsContext`): same-size conversion of
//! unsupported pixel formats into caller-owned NV12 planes.

use core::ffi::c_int;

use crate::frame::Frame;
use crate::{AVPixelFormat, Error, Result};

pub struct Scaler {
    ptr: *mut ffmpeg_sys_next::SwsContext,
    dst: Frame,
}

// SAFETY: SwsContext is owned exclusively by the video thread.
unsafe impl Send for Scaler {}

impl Scaler {
    pub fn new() -> Result<Self> {
        // SAFETY: returns an allocated, uninitialised context for dynamic `sws_scale_frame`.
        let mut ptr = unsafe { ffmpeg_sys_next::sws_alloc_context() };
        if ptr.is_null() {
            return Err(Error::nomem());
        }
        let Ok(dst) = Frame::new() else {
            // SAFETY: `ptr` was just allocated and is still owned here.
            unsafe { ffmpeg_sys_next::sws_free_context(&raw mut ptr) };
            return Err(Error::nomem());
        };
        Ok(Self { ptr, dst })
    }

    /// Convert `src` into NV12 planes `y` and `uv` with stride `stride`.
    pub fn scale_into_nv12(
        &mut self,
        src: &Frame,
        y: &mut [u8],
        uv: &mut [u8],
        stride: i32,
    ) -> Result<()> {
        let (width, height) = (src.width(), src.height());
        if width <= 0 || height <= 0 || stride < width {
            return Err(Error::inval());
        }
        let chroma_rows = (height + 1) / 2;
        if y.len() < (stride as usize).saturating_mul(height as usize)
            || uv.len() < (stride as usize).saturating_mul(chroma_rows as usize)
        {
            return Err(Error::inval());
        }

        // Copy colour props so dynamic mode performs a pixel-format change only.
        self.dst.copy_video_props_from(src);

        // SAFETY: `self.dst` owns no buffers; `y`/`uv` are borrowed for this call only
        // and cleared immediately after `sws_scale_frame`.
        let ret = unsafe {
            let raw = self.dst.as_mut_ptr();
            (*raw).width = width;
            (*raw).height = height;
            (*raw).format = AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
            (*raw).data = [core::ptr::null_mut(); 8];
            (*raw).linesize = [0; 8];
            (*raw).data[0] = y.as_mut_ptr();
            (*raw).data[1] = uv.as_mut_ptr();
            (*raw).linesize[0] = stride;
            (*raw).linesize[1] = stride;
            let r = ffmpeg_sys_next::sws_scale_frame(self.ptr, raw, src.as_ptr());
            (*raw).data = [core::ptr::null_mut(); 8];
            (*raw).linesize = [0; 8];
            r
        };
        Error::check(ret)
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.ptr` is our sole owning pointer.
        unsafe { ffmpeg_sys_next::sws_free_context(&raw mut self.ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_yuv444p_and_rejects_undersized() {
        let mut scaler = Scaler::new().unwrap();
        let mut src = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_YUV444P, 64, 48).unwrap();
        // SAFETY: test-owned frame filled with mid-gray luma and constant chroma.
        unsafe {
            let raw = src.as_mut_ptr();
            for row in 0..48 {
                let line = (*raw).data[0].add(row * (*raw).linesize[0] as usize);
                core::ptr::write_bytes(line, 0x80, 64);
                for plane in 1..3 {
                    let c = (*raw).data[plane].add(row * (*raw).linesize[plane] as usize);
                    core::ptr::write_bytes(c, 0x40, 64);
                }
            }
        }

        let (mut y, mut uv) = (vec![0u8; 64 * 48], vec![0u8; 64 * 24]);
        scaler.scale_into_nv12(&src, &mut y, &mut uv, 64).unwrap();
        assert!(y.iter().all(|&b| b == 0x80));
        assert!(uv.iter().any(|&b| b != 0));
        scaler.scale_into_nv12(&src, &mut y, &mut uv, 64).unwrap();

        assert!(
            scaler
                .scale_into_nv12(&src, &mut y[..100], &mut uv, 64)
                .is_err()
        );
        assert!(
            scaler
                .scale_into_nv12(&src, &mut y, &mut uv[..10], 64)
                .is_err()
        );
        assert!(scaler.scale_into_nv12(&src, &mut y, &mut uv, 32).is_err());
    }
}

//! `AVFrame` with borrow-checked plane and `f32` audio access.

use core::ffi::c_int;

use crate::{AVPixelFormat, AVSampleFormat, Error, Result};

/// Colour metadata copied off a decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colorimetry {
    pub colorspace: ffmpeg_sys_next::AVColorSpace,
    pub color_range: ffmpeg_sys_next::AVColorRange,
    pub color_trc: ffmpeg_sys_next::AVColorTransferCharacteristic,
}

/// Borrowed video plane `(bytes, linesize_bytes)`.
pub type PlaneSlice<'a> = (&'a [u8], u32);

/// Owned `AVFrame*` with atomic refcounted buffers (`Send`).
pub struct Frame(*mut ffmpeg_sys_next::AVFrame);

// SAFETY: AVFrame buffers are refcounted atomically; `Frame` is uniquely owned.
unsafe impl Send for Frame {}

impl Frame {
    pub fn new() -> Result<Self> {
        // SAFETY: returns a zeroed frame or null.
        let ptr = unsafe { ffmpeg_sys_next::av_frame_alloc() };
        if ptr.is_null() {
            return Err(Error::nomem());
        }
        Ok(Self(ptr))
    }

    pub fn alloc_video(fmt: AVPixelFormat, width: i32, height: i32) -> Result<Self> {
        let frame = Self::new()?;
        // SAFETY: fresh frame with no buffers attached.
        unsafe {
            (*frame.0).format = fmt as c_int;
            (*frame.0).width = width;
            (*frame.0).height = height;
        }
        // SAFETY: documented allocation sequence; align 0 uses FFmpeg's default.
        Error::check(unsafe { ffmpeg_sys_next::av_frame_get_buffer(frame.0, 0) })?;
        Ok(frame)
    }

    pub fn new_ref(&self) -> Result<Self> {
        let dst = Self::new()?;
        // SAFETY: `dst.0` is blank and `self.0` is live.
        Error::check(unsafe { ffmpeg_sys_next::av_frame_ref(dst.0, self.0) })?;
        Ok(dst)
    }

    /// Move this frame's buffers and side data into a new frame (`av_frame_move_ref`),
    /// leaving `self` cleanly unreferenced with zero refcount traffic or side-data copies.
    pub fn take(&mut self) -> Result<Self> {
        let dst = Self::new()?;
        // SAFETY: `dst.0` is blank and `self.0` is live.
        unsafe { ffmpeg_sys_next::av_frame_move_ref(dst.0, self.0) };
        Ok(dst)
    }

    pub fn unref(&mut self) {
        // SAFETY: `self.0` is live.
        unsafe { ffmpeg_sys_next::av_frame_unref(self.0) };
    }

    // ── video ──

    #[must_use]
    pub fn width(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).width }
    }

    #[must_use]
    pub fn height(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).height }
    }

    #[must_use]
    pub fn pix_fmt(&self) -> AVPixelFormat {
        // SAFETY: `self.0` is live.
        crate::pix_fmt_from_raw(unsafe { (*self.0).format })
    }

    pub fn set_display_size(&mut self, width: i32, height: i32) {
        // SAFETY: narrows advertised dimensions after transfer into a padded pool frame.
        unsafe {
            (*self.0).width = width;
            (*self.0).height = height;
        }
    }

    #[must_use]
    pub fn is_key(&self) -> bool {
        // SAFETY: `self.0` is live.
        (unsafe { (*self.0).flags } & ffmpeg_sys_next::AV_FRAME_FLAG_KEY) != 0
    }

    #[must_use]
    pub fn is_corrupt(&self) -> bool {
        // SAFETY: `self.0` is live.
        (unsafe { (*self.0).flags } & ffmpeg_sys_next::AV_FRAME_FLAG_CORRUPT) != 0
    }

    #[must_use]
    pub fn decode_error_flags(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).decode_error_flags }
    }

    #[must_use]
    pub fn is_hw(&self) -> bool {
        // SAFETY: `self.0` is live.
        !unsafe { (*self.0).hw_frames_ctx }.is_null()
    }

    #[must_use]
    pub fn hw_sw_format(&self) -> Option<AVPixelFormat> {
        // SAFETY: `hw_frames_ctx` is null or an AVBufferRef whose data is AVHWFramesContext.
        unsafe {
            let ctx = (*self.0).hw_frames_ctx;
            if ctx.is_null() {
                return None;
            }
            #[expect(
                clippy::cast_ptr_alignment,
                reason = "libavutil allocates AVHWFramesContext with av_mallocz (aligned)"
            )]
            let hwfc = (*ctx).data.cast::<ffmpeg_sys_next::AVHWFramesContext>();
            (!hwfc.is_null()).then(|| (*hwfc).sw_format)
        }
    }

    pub fn image_buffer_size(&self) -> Result<usize> {
        crate::image_buffer_size(self.pix_fmt(), self.width(), self.height(), 1)
    }

    pub fn copy_video_props_from(&mut self, src: &Self) {
        // SAFETY: both pointers are live frames; all fields are plain scalars/enums.
        unsafe {
            (*self.0).pts = (*src.0).pts;
            (*self.0).colorspace = (*src.0).colorspace;
            (*self.0).color_range = (*src.0).color_range;
            (*self.0).color_primaries = (*src.0).color_primaries;
            (*self.0).color_trc = (*src.0).color_trc;
            (*self.0).chroma_location = (*src.0).chroma_location;
            (*self.0).flags = (*src.0).flags;
        }
    }

    /// Borrow plane `index` (`None` if null, non-positive linesize, or out of range).
    #[must_use]
    pub fn plane(&self, index: usize) -> Option<&[u8]> {
        if index >= ffmpeg_sys_next::AV_NUM_DATA_POINTERS as usize {
            return None;
        }
        // SAFETY: `self.0` is live and `index` is in bounds.
        let (data, linesize) = unsafe { ((*self.0).data[index], (*self.0).linesize[index]) };
        if data.is_null() || linesize <= 0 {
            return None;
        }
        let height = usize::try_from(self.plane_height(index)?).ok()?;
        let len = usize::try_from(linesize).ok()?.checked_mul(height)?;
        if len == 0 {
            return None;
        }
        // SAFETY: `data` has at least `linesize * plane_height` addressable bytes for `&self`.
        Some(unsafe { core::slice::from_raw_parts(data, len) })
    }

    /// Borrow all valid planes `(data, linesize)` in one descriptor lookup.
    /// Returns `(planes, count)` where `count` is the number of contiguous
    /// non-null planes; if any expected plane has invalid geometry, `count` is 0.
    #[must_use]
    pub fn planes(&self) -> ([Option<PlaneSlice<'_>>; 8], usize) {
        let mut out = [None; 8];
        let fmt = self.pix_fmt();
        // SAFETY: returns a static descriptor or null.
        let desc = unsafe { ffmpeg_sys_next::av_pix_fmt_desc_get(fmt) };
        if desc.is_null() {
            return (out, 0);
        }
        // SAFETY: `desc` is a live static descriptor; `comp` has 4 entries.
        let (nb_components, log2_chroma_h, comp) = unsafe {
            (
                (*desc).nb_components as usize,
                (*desc).log2_chroma_h,
                (*desc).comp,
            )
        };
        let mut max_plane: Option<usize> = None;
        let mut full_height = [false; 8];
        let mut present = [false; 8];
        for (c, component) in comp.iter().enumerate().take(nb_components.min(4)) {
            let p = component.plane as usize;
            if p < 8 {
                present[p] = true;
                full_height[p] |= c == 0 || c == 3;
                max_plane = Some(max_plane.map_or(p, |m| m.max(p)));
            }
        }
        let Some(last) = max_plane else {
            return (out, 0);
        };
        let expected = last + 1;
        let height = self.height();
        if height <= 0 {
            return (out, 0);
        }
        let chroma_h = if log2_chroma_h == 0 {
            height
        } else {
            -((-height) >> log2_chroma_h)
        };
        let mut count = 0;
        for i in 0..expected {
            // SAFETY: `self.0` is live and `i < 8 == AV_NUM_DATA_POINTERS`.
            let (data, linesize) = unsafe { ((*self.0).data[i], (*self.0).linesize[i]) };
            if data.is_null() {
                break;
            }
            if !present[i] || linesize <= 0 {
                return ([None; 8], 0);
            }
            let h = if i == 0 || full_height[i] {
                height
            } else {
                chroma_h
            };
            let Some(len) = usize::try_from(h)
                .ok()
                .and_then(|h| usize::try_from(linesize).ok()?.checked_mul(h))
            else {
                return ([None; 8], 0);
            };
            if len == 0 {
                return ([None; 8], 0);
            }
            // SAFETY: `data` has at least `linesize * h` addressable bytes for `&self`.
            let slice = unsafe { core::slice::from_raw_parts(data, len) };
            out[i] = Some((slice, linesize as u32));
            count += 1;
        }
        (out, count)
    }

    fn plane_height(&self, index: usize) -> Option<i32> {
        let fmt = self.pix_fmt();
        // SAFETY: returns a static descriptor or null.
        let desc = unsafe { ffmpeg_sys_next::av_pix_fmt_desc_get(fmt) };
        if desc.is_null() {
            return None;
        }
        // SAFETY: `desc` is a live static descriptor; `comp` has 4 entries.
        let (nb_components, log2_chroma_h, comp) = unsafe {
            (
                (*desc).nb_components as usize,
                (*desc).log2_chroma_h,
                (*desc).comp,
            )
        };
        let mut full_height = false;
        let mut found = false;
        for (c, component) in comp.iter().enumerate().take(nb_components.min(4)) {
            if component.plane as usize == index {
                found = true;
                full_height |= c == 0 || c == 3;
            }
        }
        if !found {
            return None;
        }
        let height = self.height();
        Some(if index == 0 || full_height || log2_chroma_h == 0 {
            height
        } else {
            -((-height) >> log2_chroma_h)
        })
    }

    #[must_use]
    pub fn plane_linesize(&self, index: usize) -> i32 {
        if index >= ffmpeg_sys_next::AV_NUM_DATA_POINTERS as usize {
            return 0;
        }
        // SAFETY: `self.0` is live and `index` is in bounds.
        unsafe { (*self.0).linesize[index] }
    }

    #[must_use]
    pub fn plane_count(&self) -> usize {
        // SAFETY: accepts any AVPixelFormat.
        let planes = unsafe { ffmpeg_sys_next::av_pix_fmt_count_planes(self.pix_fmt()) };
        if planes <= 0 {
            return 0;
        }
        let planes = (planes as usize).min(ffmpeg_sys_next::AV_NUM_DATA_POINTERS as usize);
        // SAFETY: `self.0` is live and indices are in bounds.
        (0..planes)
            .take_while(|&i| !unsafe { (*self.0).data[i] }.is_null())
            .count()
    }

    #[must_use]
    pub fn colorimetry(&self) -> Colorimetry {
        // SAFETY: `self.0` is live.
        unsafe {
            Colorimetry {
                colorspace: (*self.0).colorspace,
                color_range: (*self.0).color_range,
                color_trc: (*self.0).color_trc,
            }
        }
    }

    // ── audio ──

    #[must_use]
    pub fn nb_samples(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).nb_samples }
    }

    #[must_use]
    pub fn sample_rate(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).sample_rate }
    }

    #[must_use]
    pub fn channels(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).ch_layout.nb_channels }
    }

    #[must_use]
    pub fn sample_format(&self) -> AVSampleFormat {
        // SAFETY: `self.0` is live.
        crate::sample_fmt_from_raw(unsafe { (*self.0).format })
    }

    #[must_use]
    pub fn duration(&self) -> i64 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).duration }
    }

    #[must_use]
    pub fn best_effort_pts(&self) -> Option<i64> {
        // SAFETY: `self.0` is live.
        let (best, pts) = unsafe { ((*self.0).best_effort_timestamp, (*self.0).pts) };
        [best, pts]
            .into_iter()
            .find(|&v| v != ffmpeg_sys_next::AV_NOPTS_VALUE)
    }

    /// Borrow `data[0]` as interleaved `f32` samples when the format is
    /// `AV_SAMPLE_FMT_FLT` and the plane pointer is `f32`-aligned.
    #[must_use]
    pub fn interleaved_f32(&self) -> Option<&[f32]> {
        if self.sample_format() != AVSampleFormat::AV_SAMPLE_FMT_FLT {
            return None;
        }
        // SAFETY: `self.0` is live.
        let data = unsafe { (*self.0).data[0] };
        if data.is_null() || !(data as usize).is_multiple_of(align_of::<f32>()) {
            return None;
        }
        let samples = usize::try_from(self.nb_samples()).ok()?;
        let channels = usize::try_from(self.channels()).ok()?;
        let len = samples.checked_mul(channels)?;
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "alignment to align_of::<f32>() verified immediately above"
        )]
        // SAFETY: packed `AV_SAMPLE_FMT_FLT` stores `nb_samples * channels` f32s
        // in plane 0; alignment and non-null were checked above.
        Some(unsafe { core::slice::from_raw_parts(data.cast::<f32>(), len) })
    }

    // ── common ──

    #[must_use]
    pub fn pts(&self) -> i64 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).pts }
    }

    pub fn set_pts(&mut self, pts: i64) {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).pts = pts };
    }

    pub(crate) fn as_ptr(&self) -> *const ffmpeg_sys_next::AVFrame {
        self.0
    }

    #[doc(hidden)]
    pub fn as_mut_ptr(&mut self) -> *mut ffmpeg_sys_next::AVFrame {
        self.0
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.0` is our sole owning pointer.
        unsafe { ffmpeg_sys_next::av_frame_free(&raw mut self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plane_heights_match_subsampling() {
        let yuv420 = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_YUV420P, 64, 48).unwrap();
        assert_eq!(yuv420.plane_count(), 3);
        assert_eq!(
            yuv420.plane(0).unwrap().len(),
            yuv420.plane_linesize(0) as usize * 48
        );
        assert_eq!(
            yuv420.plane(1).unwrap().len(),
            yuv420.plane_linesize(1) as usize * 24
        );
        assert_eq!(
            yuv420.plane(2).unwrap().len(),
            yuv420.plane_linesize(2) as usize * 24
        );
        assert!(yuv420.plane(3).is_none() && yuv420.plane(9).is_none());

        let nv12 = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_NV12, 32, 32).unwrap();
        assert_eq!(nv12.plane_count(), 2);
        assert_eq!(
            nv12.plane(1).unwrap().len(),
            nv12.plane_linesize(1) as usize * 16
        );

        let odd = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_YUV420P, 16, 17).unwrap();
        assert_eq!(
            odd.plane(1).unwrap().len(),
            odd.plane_linesize(1) as usize * 9
        );

        let bgra = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_BGRA, 20, 10).unwrap();
        assert_eq!(bgra.plane_count(), 1);
        assert_eq!(
            bgra.plane(0).unwrap().len(),
            bgra.plane_linesize(0) as usize * 10
        );

        let yuv444 = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_YUV444P, 24, 18).unwrap();
        assert_eq!(
            yuv444.plane(1).unwrap().len(),
            yuv444.plane_linesize(1) as usize * 18
        );
    }

    #[test]
    fn blank_ref_unref_and_props() {
        let blank = Frame::new().unwrap();
        assert!(blank.plane(0).is_none() && blank.interleaved_f32().is_none());
        assert_eq!((blank.plane_count(), blank.plane_linesize(0)), (0, 0));
        assert!(
            !blank.is_hw() && blank.hw_sw_format().is_none() && blank.best_effort_pts().is_none()
        );

        let mut src = Frame::alloc_video(AVPixelFormat::AV_PIX_FMT_NV12, 16, 16).unwrap();
        src.set_pts(4242);
        // SAFETY: test-owned frame.
        unsafe {
            (*src.as_mut_ptr()).colorspace = ffmpeg_sys_next::AVColorSpace::AVCOL_SPC_BT709;
            (*src.as_mut_ptr()).color_range = ffmpeg_sys_next::AVColorRange::AVCOL_RANGE_JPEG;
        }
        let mut copy = src.new_ref().unwrap();
        assert_eq!(copy.pts(), 4242);
        assert_eq!(
            copy.plane(0).unwrap().as_ptr(),
            src.plane(0).unwrap().as_ptr()
        );

        let mut dst = Frame::new().unwrap();
        dst.copy_video_props_from(&src);
        assert_eq!((dst.pts(), dst.colorimetry()), (4242, src.colorimetry()));

        drop(src);
        assert!(copy.plane(0).is_some());
        copy.unref();
        assert!(copy.plane(0).is_none());
    }
}

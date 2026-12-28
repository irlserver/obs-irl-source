//! HW transfer, pixel/colour format mapping, timestamp mapping, and OBS output.

use std::sync::atomic::Ordering::Relaxed;

use ffmpeg::sys::{AVColorRange, AVColorSpace, AVColorTransferCharacteristic};
use ffmpeg::{AVPixelFormat, Frame, FramePool, Scaler};
use irl_core::{ObsNs, PtsNs, consts, timing};
use obs::{ColorParams, ColorRange, ColorSpace, VideoFormat, VideoFrame};

use crate::video::thread::{CachedOffset, FallbackAnchor, TransferPool, VideoThread};

#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "maps only the OBS-supported subset of FFmpeg's ~200 pixel formats"
)]
pub fn avpixfmt_to_obs(fmt: AVPixelFormat) -> VideoFormat {
    use AVPixelFormat as F;
    match fmt {
        F::AV_PIX_FMT_YUV420P | F::AV_PIX_FMT_YUVJ420P => VideoFormat::I420,
        F::AV_PIX_FMT_YUV420P10LE => VideoFormat::I010,
        F::AV_PIX_FMT_NV12 => VideoFormat::Nv12,
        F::AV_PIX_FMT_P010LE => VideoFormat::P010,
        F::AV_PIX_FMT_YUV422P | F::AV_PIX_FMT_YUVJ422P => VideoFormat::I422,
        F::AV_PIX_FMT_YUV444P | F::AV_PIX_FMT_YUVJ444P => VideoFormat::I444,
        F::AV_PIX_FMT_UYVY422 => VideoFormat::Uyvy,
        F::AV_PIX_FMT_YUYV422 => VideoFormat::Yuy2,
        F::AV_PIX_FMT_RGBA => VideoFormat::Rgba,
        F::AV_PIX_FMT_BGRA => VideoFormat::Bgra,
        _ => VideoFormat::None,
    }
}

#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "maps only the OBS-supported subset of FFmpeg's AVColorSpace variants"
)]
pub fn convert_color_space(cs: AVColorSpace, trc: AVColorTransferCharacteristic) -> ColorSpace {
    match cs {
        AVColorSpace::AVCOL_SPC_SMPTE170M | AVColorSpace::AVCOL_SPC_BT470BG => ColorSpace::Bt601,
        AVColorSpace::AVCOL_SPC_BT2020_NCL | AVColorSpace::AVCOL_SPC_BT2020_CL => {
            if trc == AVColorTransferCharacteristic::AVCOL_TRC_ARIB_STD_B67 {
                ColorSpace::Hlg2100
            } else {
                ColorSpace::Pq2100
            }
        }
        _ => ColorSpace::Bt709,
    }
}

#[must_use]
pub fn convert_color_range(range: AVColorRange) -> ColorRange {
    if range == AVColorRange::AVCOL_RANGE_JPEG {
        ColorRange::Full
    } else {
        ColorRange::Partial
    }
}

impl VideoThread {
    /// Reference a system-memory frame, or copy a hardware frame out via the pool.
    pub fn to_sysmem(&mut self, frame: &Frame) -> Option<Frame> {
        if !frame.is_hw() {
            return frame.new_ref().ok();
        }
        let mut out = self
            .pooled_transfer(frame)
            .or_else(|| ffmpeg::hwframe_transfer_new(frame).ok())?;
        out.copy_video_props_from(frame);
        Some(out)
    }

    fn pooled_transfer(&mut self, frame: &Frame) -> Option<Frame> {
        let TransferPool::Active(slot) = &mut self.xfer_pool else {
            return None;
        };
        let sw_fmt = frame.hw_sw_format()?;
        let (width, height) = (frame.width(), frame.height());

        if !slot
            .as_ref()
            .is_some_and(|pool| pool.matches(sw_fmt, width, height))
        {
            *slot = None;
            let (pool, size) = FramePool::new(sw_fmt, width, height).ok()?;
            let (padded_w, padded_h) = pool.dimensions();
            irl_info!(
                "Transfer buffer pool: {}x{} fmt={}, {:.1} MB/frame",
                padded_w,
                padded_h,
                sw_fmt as i32,
                size as f64 / (1024.0 * 1024.0)
            );
            *slot = Some(pool);
        }

        let mut dst = slot.as_ref()?.acquire().ok()?;
        if ffmpeg::hwframe_transfer_into(&mut dst, frame).is_err() {
            self.xfer_pool = TransferPool::Disabled;
            irl_warn!("Pooled hw frame transfer rejected; falling back to per-frame allocation");
            return None;
        }
        dst.set_display_size(width, height);
        Some(dst)
    }

    /// OBS timestamp a freshly transferred frame is scheduled for (base + delay floor).
    pub fn due_time(&mut self, frame: &Frame) -> ObsNs {
        let base = self.base_due(frame);
        self.delay.due_ns(PtsNs(frame.pts()), base)
    }

    /// Undelayed OBS due time: audio playout mapping when present, else video-only fallback.
    pub fn base_due(&mut self, frame: &Frame) -> ObsNs {
        let pts = PtsNs(frame.pts());
        let now = self.now_ns();
        let (mapping, startup_warmup_ms) = {
            let state = self.shared.audio_state();
            (state.playout_mapping(), state.startup_warmup_remaining_ms)
        };
        if let Some(mapped) = mapping.map(pts) {
            return mapped;
        }

        let reset_gen = self.shared.conn.fallback_reset_gen.load(Relaxed);
        let anchor = match self.fallback_anchor {
            Some((g, a)) if g == reset_gen => a,
            _ => {
                let a = FallbackAnchor {
                    sys_base: now,
                    pts_base: pts,
                };
                self.fallback_anchor = Some((reset_gen, a));
                a
            }
        };

        let computed = timing::fallback_anchor(pts, anchor.pts_base, anchor.sys_base, now);
        if !self.shared.flags.audio_present.load(Relaxed) {
            return computed;
        }
        let mut audio_lead_ms = i64::from(startup_warmup_ms);
        if !self.shared.cfg.low_latency_audio {
            audio_lead_ms += i64::from(self.shared.hot.watermarks().target_ms);
        }
        computed.add_ns(audio_lead_ms.max(0) as u64 * 1_000_000)
    }

    #[must_use]
    pub fn mapping_published(&self) -> bool {
        self.shared.audio_state().playout_mapping().is_published()
    }

    /// Current stream-PTS → OBS-clock offset (held briefly across transient clears).
    pub fn playout_offset(&mut self) -> Option<i64> {
        let mapping = self.shared.audio_state().playout_mapping();
        self.playout_offset_from(mapping)
    }

    pub(crate) fn playout_offset_from(&mut self, mapping: irl_core::PlayoutMapping) -> Option<i64> {
        let now = self.now_ns();
        if let Some(offset_ns) = mapping.offset_ns() {
            self.playout_offset = Some(CachedOffset { offset_ns, at: now });
            return Some(offset_ns);
        }
        self.playout_offset
            .filter(|c| now.saturating_sub(c.at) <= consts::VIDEO_OFFSET_HOLD_NS)
            .map(|c| c.offset_ns)
    }

    fn resolve_color_params(
        &mut self,
        format: VideoFormat,
        cs: ColorSpace,
        range: ColorRange,
    ) -> ColorParams {
        let key = (format, cs, range);
        if let Some((cached_key, params)) = self.color_cache
            && cached_key == key
        {
            return params;
        }
        let params = ColorParams::resolve(format, cs, range);
        self.color_cache = Some((key, params));
        params
    }

    /// Hand a system-memory frame to OBS (zero-copy when OBS supports the format, else swscale → NV12).
    pub fn output_frame(&mut self, frame: &Frame, timestamp: ObsNs) -> bool {
        let colors = frame.colorimetry();
        let cs = convert_color_space(colors.colorspace, colors.color_trc);
        let range = convert_color_range(colors.color_range);

        let obs_fmt = avpixfmt_to_obs(frame.pix_fmt());
        let (lent, planes) = if obs_fmt == VideoFormat::None {
            ([None; 8], 0)
        } else {
            frame.planes()
        };

        if planes > 0 {
            let color_params = self.resolve_color_params(obs_fmt, cs, range);
            let mut obs_frame =
                VideoFrame::new(frame.width() as u32, frame.height() as u32, obs_fmt)
                    .timestamp(timestamp.as_ns())
                    .color_params(&color_params);
            for (index, plane) in lent.iter().take(planes).enumerate() {
                if let Some((data, linesize)) = *plane {
                    obs_frame = obs_frame.plane(index, data, linesize);
                }
            }
            self.sink.output_video(&obs_frame);
            return true;
        }
        self.output_frame_via_nv12(frame, timestamp, cs, range)
    }

    fn output_frame_via_nv12(
        &mut self,
        frame: &Frame,
        timestamp: ObsNs,
        cs: ColorSpace,
        range: ColorRange,
    ) -> bool {
        let (width, height) = (frame.width(), frame.height());
        if width <= 0 || height <= 0 {
            return false;
        }
        let pix_fmt = frame.pix_fmt();
        if self.sws_src != Some((width, height, pix_fmt)) {
            irl_info!(
                "Converting pixel format {} to NV12 via swscale ({width}x{height})",
                pix_fmt as i32
            );
            self.sws_src = Some((width, height, pix_fmt));
            self.nv12_cached_pts = None;
        }

        let stride = width as usize;
        let y_size = stride * height as usize;
        let need = y_size + stride * (height as usize).div_ceil(2);
        if self.nv12_scratch.len() < need {
            self.nv12_scratch.resize(need, 0);
            self.nv12_cached_pts = None;
        }

        let frame_pts = frame.pts();
        if self.nv12_cached_pts != Some(frame_pts) {
            let scaler = match self.scaler.take().map_or_else(Scaler::new, Ok) {
                Ok(scaler) => self.scaler.insert(scaler),
                Err(err) => {
                    irl_warn!("swscale conversion failed: {err}");
                    return false;
                }
            };
            let (y, uv) = self.nv12_scratch.split_at_mut(y_size);
            if let Err(err) = scaler.scale_into_nv12(frame, y, uv, width) {
                irl_warn!("swscale conversion failed: {err}");
                return false;
            }
            self.nv12_cached_pts = Some(frame_pts);
        }

        let color_params = self.resolve_color_params(VideoFormat::Nv12, cs, range);
        let obs_frame = VideoFrame::new(width as u32, height as u32, VideoFormat::Nv12)
            .timestamp(timestamp.as_ns())
            .color_params(&color_params)
            .plane(0, &self.nv12_scratch[..y_size], width as u32)
            .plane(1, &self.nv12_scratch[y_size..need], width as u32);
        self.sink.output_video(&obs_frame);
        true
    }
}

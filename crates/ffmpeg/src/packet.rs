//! `AVPacket`.

use crate::{Error, Result};

pub struct Packet(*mut ffmpeg_sys_next::AVPacket);

// SAFETY: AVPacket buffers are atomically refcounted and uniquely owned per Packet.
unsafe impl Send for Packet {}

impl Packet {
    pub fn new() -> Result<Self> {
        // SAFETY: returns a fresh blank packet or null.
        let ptr = unsafe { ffmpeg_sys_next::av_packet_alloc() };
        if ptr.is_null() {
            return Err(Error::nomem());
        }
        Ok(Self(ptr))
    }

    #[must_use]
    pub fn stream_index(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).stream_index }
    }

    #[must_use]
    pub fn is_key(&self) -> bool {
        // SAFETY: `self.0` is live.
        (unsafe { (*self.0).flags } & ffmpeg_sys_next::AV_PKT_FLAG_KEY) != 0
    }

    fn ts_pair(&self) -> (i64, i64) {
        // SAFETY: `self.0` is live.
        unsafe { ((*self.0).pts, (*self.0).dts) }
    }

    /// Presentation timestamp, falling back to decode timestamp (`None` if both unset).
    #[must_use]
    pub fn pts_or_dts(&self) -> Option<i64> {
        let (pts, dts) = self.ts_pair();
        [pts, dts]
            .into_iter()
            .find(|&v| v != ffmpeg_sys_next::AV_NOPTS_VALUE)
    }

    /// Decode timestamp, falling back to presentation timestamp (`None` if both unset).
    #[must_use]
    pub fn dts_or_pts(&self) -> Option<i64> {
        let (pts, dts) = self.ts_pair();
        [dts, pts]
            .into_iter()
            .find(|&v| v != ffmpeg_sys_next::AV_NOPTS_VALUE)
    }

    /// New packet referencing this packet's buffer (`av_packet_ref`).
    pub fn new_ref(&self) -> Result<Self> {
        let dst = Self::new()?;
        // SAFETY: `dst.0` is blank and `self.0` is live.
        Error::check(unsafe { ffmpeg_sys_next::av_packet_ref(dst.0, self.0) })?;
        Ok(dst)
    }

    /// Move this packet's buffer and side data into a new packet (`av_packet_move_ref`),
    /// leaving `self` cleanly unreferenced with zero refcount traffic or side-data copies.
    pub fn take(&mut self) -> Result<Self> {
        let dst = Self::new()?;
        // SAFETY: `dst.0` is blank and `self.0` is live.
        unsafe { ffmpeg_sys_next::av_packet_move_ref(dst.0, self.0) };
        Ok(dst)
    }

    #[must_use]
    pub fn size(&self) -> i32 {
        // SAFETY: `self.0` is live.
        unsafe { (*self.0).size }
    }

    pub fn unref(&mut self) {
        // SAFETY: `self.0` is live.
        unsafe { ffmpeg_sys_next::av_packet_unref(self.0) };
    }

    pub(crate) fn as_ptr(&self) -> *const ffmpeg_sys_next::AVPacket {
        self.0
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut ffmpeg_sys_next::AVPacket {
        self.0
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.0` is our sole owning pointer.
        unsafe { ffmpeg_sys_next::av_packet_free(&raw mut self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_is_blank_and_unref_is_idempotent() {
        let mut pkt = Packet::new().unwrap();
        assert_eq!((pkt.size(), pkt.stream_index()), (0, 0));
        assert!(!pkt.is_key() && pkt.pts_or_dts().is_none() && pkt.dts_or_pts().is_none());
        pkt.unref();
        pkt.unref();
        assert_eq!(pkt.size(), 0);
    }
}

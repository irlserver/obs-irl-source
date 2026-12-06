//! Demuxing (`AVFormatContext`), demuxer options (`Dictionary`), and the
//! I/O interrupt callback (`InterruptWatch`).

use core::ffi::{CStr, c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU64, Ordering};
use std::sync::Arc;

use crate::packet::Packet;
use crate::{AVCodecID, Error, Rational, Result};

/// Owned `AVDictionary*` (null when empty).
pub struct Dictionary(*mut ffmpeg_sys_next::AVDictionary);

impl Dictionary {
    #[must_use]
    pub fn new() -> Self {
        Self(core::ptr::null_mut())
    }

    /// `av_dict_set(&dict, key, value, 0)`.
    pub fn set(&mut self, key: &CStr, value: &CStr) -> Result<()> {
        // SAFETY: `&raw mut self.0` is a valid `AVDictionary**`; both strings are NUL-terminated.
        Error::check(unsafe {
            ffmpeg_sys_next::av_dict_set(&raw mut self.0, key.as_ptr(), value.as_ptr(), 0)
        })
    }

    pub(crate) fn remaining_keys(&self) -> Vec<String> {
        let mut prev: *const ffmpeg_sys_next::AVDictionaryEntry = core::ptr::null();
        core::iter::from_fn(move || {
            // SAFETY: `self.0` is null or owned; `prev` is null or the prior entry.
            let entry = unsafe { ffmpeg_sys_next::av_dict_iterate(self.0, prev) };
            if entry.is_null() {
                return None;
            }
            prev = entry;
            // SAFETY: non-null entry carries a NUL-terminated `key`.
            Some(
                unsafe { CStr::from_ptr((*entry).key) }
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .collect()
    }
}

impl Default for Dictionary {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Dictionary {
    fn drop(&mut self) {
        // SAFETY: `&raw mut self.0` is our owned dictionary pointer.
        unsafe { ffmpeg_sys_next::av_dict_free(&raw mut self.0) };
    }
}

/// Aborts a blocking FFmpeg call on stop or when no bytes arrive for `timeout_us`.
pub struct InterruptWatch {
    active: Arc<AtomicBool>,
    io_start_us: AtomicU64,
    timeout_us: u64,
    awaits_caller: AtomicBool,
    fmt: AtomicPtr<ffmpeg_sys_next::AVFormatContext>,
    io_bytes_read: AtomicI64,
}

impl InterruptWatch {
    #[must_use]
    pub fn new(active: Arc<AtomicBool>, timeout_us: u64) -> Arc<Self> {
        Arc::new(Self {
            active,
            io_start_us: AtomicU64::new(0),
            timeout_us,
            awaits_caller: AtomicBool::new(false),
            fmt: AtomicPtr::new(core::ptr::null_mut()),
            io_bytes_read: AtomicI64::new(0),
        })
    }

    pub fn set_awaits_caller(&self, awaits: bool) {
        self.awaits_caller.store(awaits, Ordering::Relaxed);
    }

    fn track(&self, ptr: *mut ffmpeg_sys_next::AVFormatContext) {
        self.fmt.store(ptr, Ordering::Relaxed);
        // -1 matches no `bytes_read`, so the first callback after connect restarts the clock.
        self.io_bytes_read.store(-1, Ordering::Relaxed);
    }

    fn untrack(&self) {
        self.fmt.store(core::ptr::null_mut(), Ordering::Relaxed);
    }

    fn deadline_passed(&self, start: u64) -> bool {
        (crate::gettime_us() as u64).wrapping_sub(start) > self.timeout_us
    }

    pub(crate) fn arm(&self) {
        self.io_start_us
            .store(crate::gettime_us() as u64, Ordering::Relaxed);
    }

    /// Allocation-free, panic-free interrupt check invoked from FFmpeg's I/O callback.
    pub(crate) fn should_abort(&self) -> bool {
        if !self.active.load(Ordering::Relaxed) {
            return true;
        }
        let start = self.io_start_us.load(Ordering::Relaxed);
        if start == 0 {
            return false;
        }
        let fmt = self.fmt.load(Ordering::Relaxed);
        // SAFETY: `FormatContext::open` tracks `fmt` and untracks it before close/free;
        // FFmpeg only invokes this callback on the owning thread during a call on `fmt`.
        let pb = if fmt.is_null() {
            core::ptr::null()
        } else {
            unsafe { (*fmt).pb }
        };
        if pb.is_null() {
            return !self.awaits_caller.load(Ordering::Relaxed) && self.deadline_passed(start);
        }
        // SAFETY: `pb` is a live AVIOContext owned by `fmt`; `bytes_read` is a plain counter.
        let bytes = unsafe { (*pb).bytes_read };
        if bytes != self.io_bytes_read.load(Ordering::Relaxed) {
            self.io_bytes_read.store(bytes, Ordering::Relaxed);
            self.arm();
            return false;
        }
        self.deadline_passed(start)
    }
}

unsafe extern "C" fn interrupt_shim(opaque: *mut c_void) -> c_int {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: `opaque` is the `Arc<InterruptWatch>` payload owned by `FormatContext`.
    let watch = unsafe { &*opaque.cast::<InterruptWatch>() };
    c_int::from(watch.should_abort())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Video,
    Audio,
    Other,
}

/// Borrowed `AVStream`.
#[derive(Clone, Copy)]
pub struct StreamRef<'a> {
    ptr: *const ffmpeg_sys_next::AVStream,
    _fmt: core::marker::PhantomData<&'a FormatContext>,
}

impl StreamRef<'_> {
    unsafe fn new(ptr: *const ffmpeg_sys_next::AVStream) -> Self {
        Self {
            ptr,
            _fmt: core::marker::PhantomData,
        }
    }

    #[must_use]
    pub fn index(&self) -> usize {
        // SAFETY: `self.ptr` is a live stream owned by the borrowed context.
        unsafe { (*self.ptr).index.max(0) as usize }
    }

    #[must_use]
    pub fn media_type(&self) -> MediaType {
        // SAFETY: as above; `codecpar` is always set on a demuxed stream.
        match unsafe { (*(*self.ptr).codecpar).codec_type } {
            ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_VIDEO => MediaType::Video,
            ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_AUDIO => MediaType::Audio,
            ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_UNKNOWN
            | ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_DATA
            | ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_SUBTITLE
            | ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_ATTACHMENT
            | ffmpeg_sys_next::AVMediaType::AVMEDIA_TYPE_NB => MediaType::Other,
        }
    }

    #[must_use]
    pub fn codec_id(&self) -> AVCodecID {
        // SAFETY: as above.
        unsafe { (*(*self.ptr).codecpar).codec_id }
    }

    #[must_use]
    pub fn time_base(&self) -> Rational {
        // SAFETY: as above.
        unsafe { (*self.ptr).time_base }.into()
    }

    #[must_use]
    pub fn dimensions(&self) -> (i32, i32) {
        // SAFETY: as above.
        unsafe {
            (
                (*(*self.ptr).codecpar).width,
                (*(*self.ptr).codecpar).height,
            )
        }
    }

    #[must_use]
    pub fn audio_params(&self) -> (i32, i32) {
        // SAFETY: as above.
        unsafe {
            (
                (*(*self.ptr).codecpar).sample_rate,
                (*(*self.ptr).codecpar).ch_layout.nb_channels,
            )
        }
    }

    pub(crate) fn as_ptr(&self) -> *const ffmpeg_sys_next::AVStream {
        self.ptr
    }
}

/// Open `AVFormatContext`.
pub struct FormatContext {
    ptr: *mut ffmpeg_sys_next::AVFormatContext,
    watch: Arc<InterruptWatch>,
}

// SAFETY: owned exclusively by the receiver thread.
unsafe impl Send for FormatContext {}

impl FormatContext {
    /// Allocate, install `watch`, and call `avformat_open_input`.
    /// Returns the open context plus any unrecognised dictionary keys.
    pub fn open(
        url: &CStr,
        mut opts: Dictionary,
        watch: Arc<InterruptWatch>,
    ) -> Result<(Self, Vec<String>)> {
        // SAFETY: returns a fresh context or null.
        let mut ptr = unsafe { ffmpeg_sys_next::avformat_alloc_context() };
        if ptr.is_null() {
            return Err(Error::nomem());
        }
        // SAFETY: `ptr` is freshly allocated; `watch` stays alive in `FormatContext`.
        unsafe {
            (*ptr).interrupt_callback.callback = Some(interrupt_shim);
            (*ptr).interrupt_callback.opaque = Arc::as_ptr(&watch).cast_mut().cast::<c_void>();
        }

        watch.track(ptr);
        watch.arm();
        // SAFETY: `&raw mut ptr` holds our context, `url` is NUL-terminated, `opts.0` is owned.
        let ret = unsafe {
            ffmpeg_sys_next::avformat_open_input(
                &raw mut ptr,
                url.as_ptr(),
                core::ptr::null(),
                &raw mut opts.0,
            )
        };
        if ret < 0 {
            watch.untrack();
            if !ptr.is_null() {
                // SAFETY: context survived failure; close it.
                unsafe { ffmpeg_sys_next::avformat_close_input(&raw mut ptr) };
            }
            return Err(Error(ret));
        }
        watch.track(ptr);

        let unrecognised = opts.remaining_keys();
        Ok((Self { ptr, watch }, unrecognised))
    }

    pub fn find_stream_info(&mut self) -> Result<()> {
        self.watch.arm();
        // SAFETY: `self.ptr` is an open context.
        Error::check(unsafe {
            ffmpeg_sys_next::avformat_find_stream_info(self.ptr, core::ptr::null_mut())
        })
    }

    pub fn streams(&self) -> impl Iterator<Item = StreamRef<'_>> {
        // SAFETY: `self.ptr` is an open context.
        let count = unsafe { (*self.ptr).nb_streams } as usize;
        (0..count).filter_map(move |i| self.stream(i))
    }

    #[must_use]
    pub fn stream(&self, index: usize) -> Option<StreamRef<'_>> {
        // SAFETY: `self.ptr` is an open context with `nb_streams` entries in `streams`.
        unsafe {
            if index >= (*self.ptr).nb_streams as usize {
                return None;
            }
            let s = *(*self.ptr).streams.add(index);
            (!s.is_null()).then(|| StreamRef::new(s))
        }
    }

    pub fn read_frame(&mut self, pkt: &mut Packet) -> Result<()> {
        self.watch.arm();
        // SAFETY: `self.ptr` is an open context and `pkt` is a live packet.
        Error::check(unsafe { ffmpeg_sys_next::av_read_frame(self.ptr, pkt.as_mut_ptr()) })
    }
}

impl Drop for FormatContext {
    fn drop(&mut self) {
        self.watch.untrack();
        // SAFETY: `&raw mut self.ptr` is our sole owning pointer; runs before `watch` drops.
        unsafe { ffmpeg_sys_next::avformat_close_input(&raw mut self.ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_set_and_read_keys() {
        let mut dict = Dictionary::new();
        assert!(dict.remaining_keys().is_empty());
        dict.set(c"probesize", c"1000000").unwrap();
        dict.set(c"fflags", c"+genpts").unwrap();
        dict.set(c"probesize", c"5000000").unwrap();
        let mut keys = dict.remaining_keys();
        keys.sort();
        assert_eq!(keys, vec!["fflags", "probesize"]);
    }

    #[test]
    fn watch_aborts_on_inactive_and_stall() {
        let active = Arc::new(AtomicBool::new(true));
        let watch = InterruptWatch::new(active.clone(), 5_000_000);
        assert!(!watch.should_abort());
        active.store(false, Ordering::Relaxed);
        assert!(watch.should_abort());

        let stall = InterruptWatch::new(Arc::new(AtomicBool::new(true)), 0);
        assert!(!stall.should_abort());
        stall.arm();
        crate::usleep(2_000);
        assert!(stall.should_abort());
    }

    #[test]
    fn listener_stall_clock_starts_at_connect() {
        let watch = InterruptWatch::new(Arc::new(AtomicBool::new(true)), 1_000_000);
        watch.set_awaits_caller(true);
        let long_ago = || crate::gettime_us() as u64 - 5_000_000;

        // SAFETY: test-owned format + AVIO contexts freed before return.
        unsafe {
            let ctx = ffmpeg_sys_next::avformat_alloc_context();
            assert!(!ctx.is_null());
            watch.track(ctx);
            watch.io_start_us.store(long_ago(), Ordering::Relaxed);
            assert!(!watch.should_abort());

            let buf = ffmpeg_sys_next::av_malloc(4096).cast::<u8>();
            let mut pb = ffmpeg_sys_next::avio_alloc_context(
                buf,
                4096,
                0,
                core::ptr::null_mut(),
                None,
                None,
                None,
            );
            assert!(!pb.is_null());
            (*ctx).pb = pb;
            assert!(!watch.should_abort());

            watch.io_start_us.store(long_ago(), Ordering::Relaxed);
            assert!(watch.should_abort());

            watch.untrack();
            (*ctx).pb = core::ptr::null_mut();
            ffmpeg_sys_next::av_freep((&raw mut (*pb).buffer).cast());
            ffmpeg_sys_next::avio_context_free(&raw mut pb);
            ffmpeg_sys_next::avformat_free_context(ctx);
        }
    }

    #[test]
    fn open_fails_cleanly_on_bad_url() {
        let watch = InterruptWatch::new(Arc::new(AtomicBool::new(true)), 1_000_000);
        let mut opts = Dictionary::new();
        opts.set(c"probesize", c"1000000").unwrap();
        let err = FormatContext::open(c"irl-nonexistent://nowhere", opts, watch)
            .err()
            .expect("bad protocol fails");
        assert!(err.0 < 0);
    }
}

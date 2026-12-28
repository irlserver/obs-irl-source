//! `blog` bridge. Plugins bind their prefix once with `log!`-style macros of
//! their own (see `irl-source/src/log.rs`); this module owns the single
//! `blog(level, "%s", msg)` call and the level constants.

use core::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Level {
    Error = obs_sys::LOG_ERROR,
    Warning = obs_sys::LOG_WARNING,
    Info = obs_sys::LOG_INFO,
    Debug = obs_sys::LOG_DEBUG,
}

const STACK_LOG_CAP: usize = 1024;

/// Format buffer that stays on the stack up to `STACK_LOG_CAP - 1` bytes
/// (reserving room for the trailing NUL) and spills to a `Vec<u8>` only for
/// unusually long lines.
struct LogBuf {
    stack: [u8; STACK_LOG_CAP],
    len: usize,
    heap: Option<Vec<u8>>,
}

impl LogBuf {
    fn new() -> Self {
        Self {
            stack: [0; STACK_LOG_CAP],
            len: 0,
            heap: None,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if let Some(heap) = &mut self.heap {
            heap.extend_from_slice(bytes);
            return;
        }
        if self.len + bytes.len() < STACK_LOG_CAP {
            self.stack[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        } else {
            let mut heap = Vec::with_capacity(self.len + bytes.len() + 1);
            heap.extend_from_slice(&self.stack[..self.len]);
            heap.extend_from_slice(bytes);
            self.heap = Some(heap);
        }
    }

    /// Replace interior NULs with `?`, append a trailing NUL, and return a C pointer.
    fn finish_cstr(&mut self) -> *const core::ffi::c_char {
        if let Some(heap) = &mut self.heap {
            for b in heap.iter_mut() {
                if *b == 0 {
                    *b = b'?';
                }
            }
            heap.push(0);
            heap.as_ptr().cast()
        } else {
            for b in &mut self.stack[..self.len] {
                if *b == 0 {
                    *b = b'?';
                }
            }
            self.stack[self.len] = 0;
            self.stack.as_ptr().cast()
        }
    }
}

impl core::fmt::Write for LogBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.push_bytes(s.as_bytes());
        Ok(())
    }
}

/// Emit one formatted log line through libobs with `[<prefix>] ` prepended,
/// avoiding heap allocations for normal-length lines.
pub fn blog_prefixed_fmt(level: Level, prefix: &str, args: core::fmt::Arguments<'_>) {
    let mut buf = LogBuf::new();
    let _ = write!(buf, "[{prefix}] {args}");
    let ptr = buf.finish_cstr();
    // SAFETY: `blog` is variadic; the format string is a literal "%s" and `ptr`
    // points to a NUL-terminated buffer live for the duration of the call.
    unsafe { obs_sys::blog(level as core::ffi::c_int, c"%s".as_ptr(), ptr) };
}

/// `blog` with a prefix prepended: `[<prefix>] <msg>`.
pub fn blog_prefixed(level: Level, prefix: &str, msg: &str) {
    blog_prefixed_fmt(level, prefix, format_args!("{msg}"));
}

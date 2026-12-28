//! PTS-aware chunk-owned interleaved `f32` audio jitter buffer.
//!
//! Each queued chunk owns its `Vec<f32>` PCM and stream [`PtsNs`] together,
//! eliminating parallel metadata-queue synchronization while allowing
//! arbitrary target depths and live target resizing without dropping audio.

use std::collections::VecDeque;
use std::num::{NonZeroU16, NonZeroU32};

use crate::timing::PtsNs;
use crate::{consts, dsp};

/// Validated PCM stream format: strictly non-zero sample rate and channel count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    /// Sample rate in Hz.
    pub sample_rate: NonZeroU32,
    /// Interleaved channel count.
    pub channels: NonZeroU16,
}

impl AudioFormat {
    /// Construct from raw FFmpeg integers, rejecting non-positive values.
    pub fn new(sample_rate: i32, channels: i32) -> Option<Self> {
        let sample_rate = u32::try_from(sample_rate).ok().and_then(NonZeroU32::new)?;
        let channels = u16::try_from(channels).ok().and_then(NonZeroU16::new)?;
        Some(Self {
            sample_rate,
            channels,
        })
    }

    /// Sample rate as `u32`.
    pub fn rate(self) -> u32 {
        self.sample_rate.get()
    }

    /// Channel count as `usize`.
    pub fn channels(self) -> usize {
        usize::from(self.channels.get())
    }

    /// Interleaved `f32` samples for `ms` milliseconds.
    pub fn ms_to_samples(self, ms: i32) -> usize {
        if ms <= 0 {
            return 0;
        }
        let frames = (ms as u64 * u64::from(self.rate()) / 1000) as usize;
        frames * self.channels()
    }
}

/// Snapshot the pump peeks before deciding what to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferState {
    /// Format of the buffer.
    pub format: AudioFormat,
    /// Buffer's own target watermark (ms).
    pub target_ms: i32,
    /// Stream PTS of the oldest queued sample.
    pub oldest_pts: PtsNs,
    /// Fill in milliseconds.
    pub fill_ms: i32,
    /// Fill in whole frames.
    pub fill_frames: i64,
    /// Chunks queued.
    pub chunk_count: usize,
}

#[derive(Debug)]
struct AudioChunk {
    pts: PtsNs,
    pcm: Vec<f32>,
    read_offset: usize,
}

impl AudioChunk {
    fn remaining(&self) -> usize {
        self.pcm.len() - self.read_offset
    }

    fn tail(&self) -> &[f32] {
        &self.pcm[self.read_offset..]
    }
}

/// Cap on recycled chunk buffers held in [`AudioBuffer::free`].
const FREE_POOL_MAX: usize = 32;
/// Buffers larger than this (64 KiB of `f32`) are dropped instead of pooled.
const FREE_POOL_MAX_CAP: usize = 16_384;

/// Chunk-owned PTS-aware interleaved `f32` jitter buffer.
#[derive(Debug)]
pub struct AudioBuffer {
    chunks: VecDeque<AudioChunk>,
    free: Vec<Vec<f32>>,
    total_samples: usize,
    format: AudioFormat,
    max_samples: usize,
    target_ms: i32,
}

impl AudioBuffer {
    /// Allocate for `format` with capacity derived from `4 × max_ms`.
    pub fn new(format: AudioFormat, target_ms: i32, max_ms: i32) -> Self {
        Self {
            chunks: VecDeque::with_capacity(64),
            free: Vec::new(),
            total_samples: 0,
            format,
            max_samples: capacity_samples(format, max_ms),
            target_ms,
        }
    }

    /// Reinitialise for a new format, discarding queued samples.
    pub fn reconfigure(&mut self, format: AudioFormat, max_ms: i32) {
        self.format = format;
        self.max_samples = capacity_samples(format, max_ms);
        self.flush();
    }

    /// Update target and grow capacity if needed while preserving all queued audio.
    /// Never shrinks.
    pub fn resize(&mut self, target_ms: i32, max_ms: i32) {
        self.reserve(max_ms);
        self.target_ms = target_ms;
    }

    /// Grow capacity to what `max_ms` asks for, preserving all queued audio.
    /// Never shrinks.
    pub fn reserve(&mut self, max_ms: i32) {
        self.max_samples = self.max_samples.max(capacity_samples(self.format, max_ms));
    }

    /// Drop everything queued.
    pub fn flush(&mut self) {
        while let Some(chunk) = self.chunks.pop_front() {
            self.recycle(chunk.pcm);
        }
        self.total_samples = 0;
    }

    fn recycle(&mut self, mut pcm: Vec<f32>) {
        if self.free.len() < FREE_POOL_MAX && pcm.capacity() <= FREE_POOL_MAX_CAP {
            pcm.clear();
            self.free.push(pcm);
        }
    }

    /// Append interleaved `f32` `samples` stamped with `pts`. Drops oldest samples
    /// on capacity overflow. Returns samples written.
    pub fn write_pts(&mut self, mut samples: &[f32], mut pts: PtsNs) -> usize {
        let ch = self.format.channels();
        samples = &samples[..samples.len() - samples.len() % ch];
        if samples.is_empty() || self.max_samples < ch {
            return 0;
        }

        if samples.len() > self.max_samples {
            let keep = self.max_samples - self.max_samples % ch;
            let drop_n = samples.len() - keep;
            pts = pts.add_ns(samples_to_ns(drop_n, self.format));
            samples = &samples[drop_n..];
        }

        let overflow = (self.total_samples + samples.len()).saturating_sub(self.max_samples);
        if overflow > 0 {
            self.discard_front(overflow);
        }

        let mut pcm = self.free.pop().unwrap_or_default();
        pcm.extend_from_slice(samples);
        self.chunks.push_back(AudioChunk {
            pts,
            pcm,
            read_offset: 0,
        });
        self.total_samples += samples.len();
        samples.len()
    }

    /// Read up to `out.len()` samples; returns `(samples_read, oldest_pts)`.
    pub fn read_pts(&mut self, out: &mut [f32]) -> (usize, PtsNs) {
        let take = out.len().min(self.total_samples);
        if take == 0 {
            return (0, PtsNs(0));
        }
        let pts = self.oldest_pts();
        let mut written = 0;
        while written < take {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let n = (take - written).min(front.remaining());
            out[written..written + n].copy_from_slice(&front.tail()[..n]);
            written += n;
            front.read_offset += n;
            if front.remaining() == 0
                && let Some(chunk) = self.chunks.pop_front()
            {
                self.recycle(chunk.pcm);
            }
        }
        self.total_samples -= written;
        (written, pts)
    }

    /// Read into `out` and apply a linear 1→0 fade-out across the read slice.
    pub fn read_with_fade_out(&mut self, out: &mut [f32]) -> usize {
        let (got, _) = self.read_pts(out);
        if got > 0 {
            dsp::apply_full_fade_out(&mut out[..got], self.format.channels());
        }
        got
    }

    /// Peek current buffer state, or `None` when empty.
    pub fn peek_state(&self) -> Option<BufferState> {
        if self.total_samples == 0 {
            return None;
        }
        Some(BufferState {
            format: self.format,
            target_ms: self.target_ms,
            oldest_pts: self.oldest_pts(),
            fill_ms: self.fill_ms(),
            fill_frames: self.fill_frames(),
            chunk_count: self.chunks.len(),
        })
    }

    /// Discard oldest chunks until at most `keep_ms` remain, keeping at least
    /// `min_chunks`. Returns `(chunks_trimmed, resulting_state)`.
    pub fn trim_to_keep_ms(
        &mut self,
        keep_ms: i32,
        min_chunks: usize,
    ) -> (usize, Option<BufferState>) {
        let mut trimmed = 0;
        while self.chunks.len() > min_chunks && self.fill_ms() > keep_ms {
            let Some(chunk) = self.chunks.pop_front() else {
                break;
            };
            self.total_samples -= chunk.remaining();
            self.recycle(chunk.pcm);
            trimmed += 1;
        }
        (trimmed, self.peek_state())
    }

    /// Current format.
    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Configured target fill (ms).
    pub fn target_ms(&self) -> i32 {
        self.target_ms
    }

    /// Fill in whole frames.
    pub fn fill_frames(&self) -> i64 {
        (self.total_samples / self.format.channels()) as i64
    }

    /// Fill in milliseconds.
    pub fn fill_ms(&self) -> i32 {
        (self.fill_frames() * 1000 / i64::from(self.format.rate())) as i32
    }

    /// Maximum sample capacity currently allowed.
    pub fn capacity_samples(&self) -> usize {
        self.max_samples
    }

    fn oldest_pts(&self) -> PtsNs {
        let Some(chunk) = self.chunks.front() else {
            return PtsNs(0);
        };
        if chunk.read_offset == 0 {
            return chunk.pts;
        }
        chunk
            .pts
            .add_ns(samples_to_ns(chunk.read_offset, self.format))
    }

    fn discard_front(&mut self, mut count: usize) {
        while count > 0 {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let rem = front.remaining();
            if count >= rem {
                count -= rem;
                self.total_samples -= rem;
                if let Some(chunk) = self.chunks.pop_front() {
                    self.recycle(chunk.pcm);
                }
            } else {
                front.read_offset += count;
                self.total_samples -= count;
                break;
            }
        }
    }
}

fn capacity_samples(format: AudioFormat, max_ms: i32) -> usize {
    let cap_ms = (max_ms.max(1) as i64 * consts::BUFFER_CAPACITY_MULTIPLIER) as i32;
    format.ms_to_samples(cap_ms).max(format.channels())
}

fn samples_to_ns(samples: usize, format: AudioFormat) -> i64 {
    let frames = (samples / format.channels()) as u64;
    crate::timing::frames_to_ns(frames, format.rate()) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo_48k() -> AudioFormat {
        AudioFormat::new(48_000, 2).unwrap()
    }

    #[test]
    fn write_read_and_partial_pts_interpolation() {
        let mut buf = AudioBuffer::new(stereo_48k(), 120, 320);
        let chunk = vec![0.5f32; 960 * 2];
        assert_eq!(buf.write_pts(&chunk, PtsNs(1_000_000_000)), 1920);
        assert_eq!(buf.fill_ms(), 20);

        let mut half = vec![0.0f32; 480 * 2];
        let (n, pts) = buf.read_pts(&mut half);
        assert_eq!((n, pts), (960, PtsNs(1_000_000_000)));
        assert_eq!(buf.peek_state().unwrap().oldest_pts, PtsNs(1_010_000_000));

        let (n2, pts2) = buf.read_pts(&mut half);
        assert_eq!((n2, pts2), (960, PtsNs(1_010_000_000)));
        assert!(buf.peek_state().is_none());
    }

    #[test]
    fn resize_grows_without_dropping_and_never_shrinks() {
        let mut buf = AudioBuffer::new(stereo_48k(), 120, 320);
        let before_cap = buf.capacity_samples();
        let data = vec![0.25f32; 960 * 2];
        buf.write_pts(&data, PtsNs(50_000_000));

        buf.resize(2000, 2200);
        assert!(buf.capacity_samples() > before_cap);
        assert_eq!(buf.fill_ms(), 20);

        let grown_cap = buf.capacity_samples();
        buf.resize(120, 320);
        assert_eq!(buf.capacity_samples(), grown_cap);
    }

    #[test]
    fn supports_eight_second_target_beyond_256_chunks() {
        let mut buf = AudioBuffer::new(stereo_48k(), 8000, 8200);
        let chunk = vec![0.1f32; 960 * 2];
        for i in 0..400i64 {
            buf.write_pts(&chunk, PtsNs(i * 20_000_000));
        }
        assert_eq!(buf.fill_ms(), 8000);
        assert_eq!(buf.peek_state().unwrap().chunk_count, 400);
        assert_eq!(buf.peek_state().unwrap().oldest_pts, PtsNs(0));
    }

    #[test]
    fn trim_to_keep_ms_respects_min_chunks() {
        let mut buf = AudioBuffer::new(stereo_48k(), 120, 320);
        let chunk = vec![0.1f32; 960 * 2];
        for i in 0..10i64 {
            buf.write_pts(&chunk, PtsNs(i * 20_000_000));
        }
        let (trimmed, state) = buf.trim_to_keep_ms(60, 1);
        assert_eq!(trimmed, 7);
        assert_eq!(state.unwrap().fill_ms, 60);
    }
}

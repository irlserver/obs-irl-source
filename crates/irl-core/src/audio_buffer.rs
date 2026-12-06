//! PTS-aware interleaved `f32` audio jitter buffer.
//!
//! Stores decoded PCM in a `VecDeque<f32>` paired with a `VecDeque<PtsChunk>`
//! so every read reports the exact stream PTS of its oldest sample and live
//! Target Buffer growth never drops queued audio.

use std::collections::VecDeque;
use std::num::{NonZeroU16, NonZeroU32};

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
    /// Stream PTS (ns) of the oldest queued sample.
    pub oldest_pts_ns: i64,
    /// Fill in milliseconds.
    pub fill_ms: i32,
    /// Fill in whole frames.
    pub fill_frames: i64,
    /// Chunks queued.
    pub chunk_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PtsChunk {
    pts_ns: i64,
    /// Total interleaved `f32` samples originally written.
    total_samples: usize,
    /// Samples already read or trimmed from the front.
    consumed: usize,
}

impl PtsChunk {
    fn remaining(self) -> usize {
        self.total_samples - self.consumed
    }
}

/// PTS-aware interleaved `f32` ring buffer.
#[derive(Debug)]
pub struct AudioBuffer {
    samples: VecDeque<f32>,
    chunks: VecDeque<PtsChunk>,
    format: AudioFormat,
    max_samples: usize,
    target_ms: i32,
}

impl AudioBuffer {
    /// Allocate for `format` with capacity derived from `4 × max_ms`.
    pub fn new(format: AudioFormat, target_ms: i32, max_ms: i32) -> Self {
        let max_samples = capacity_samples(format, max_ms);
        Self {
            samples: VecDeque::with_capacity(max_samples),
            chunks: VecDeque::with_capacity(64),
            format,
            max_samples,
            target_ms,
        }
    }

    /// Reinitialise for a new format, discarding queued samples.
    pub fn reconfigure(&mut self, format: AudioFormat, max_ms: i32) {
        self.format = format;
        self.max_samples = capacity_samples(format, max_ms);
        self.flush();
        self.samples.reserve(self.max_samples);
    }

    /// Update target and grow capacity if needed while preserving all queued audio.
    /// Never shrinks.
    pub fn resize(&mut self, target_ms: i32, max_ms: i32) {
        let wanted = capacity_samples(self.format, max_ms);
        if wanted > self.max_samples {
            self.samples
                .reserve(wanted.saturating_sub(self.samples.len()));
            self.max_samples = wanted;
        }
        self.target_ms = target_ms;
    }

    /// Drop everything queued.
    pub fn flush(&mut self) {
        self.samples.clear();
        self.chunks.clear();
    }

    /// Append interleaved `f32` `samples` stamped with the PTS of its first
    /// sample. Drops oldest samples on capacity overflow. Returns samples written.
    pub fn write_pts(&mut self, mut samples: &[f32], mut pts_ns: i64) -> usize {
        let ch = self.format.channels();
        let aligned = samples.len() - samples.len() % ch;
        samples = &samples[..aligned];
        if samples.is_empty() || self.max_samples < ch {
            return 0;
        }

        // If a single write exceeds capacity, keep its newest tail and advance PTS.
        if samples.len() > self.max_samples {
            let max_aligned = self.max_samples - self.max_samples % ch;
            let drop_samples = samples.len() - max_aligned;
            pts_ns += samples_to_ns(drop_samples, self.format);
            samples = &samples[drop_samples..];
        }

        let overflow = (self.samples.len() + samples.len()).saturating_sub(self.max_samples);
        if overflow > 0 {
            self.discard_front(overflow);
        }

        self.samples.extend(samples.iter().copied());
        self.chunks.push_back(PtsChunk {
            pts_ns,
            total_samples: samples.len(),
            consumed: 0,
        });
        samples.len()
    }

    /// Read up to `out.len()` samples; returns `(samples_read, oldest_pts_ns)`.
    pub fn read_pts(&mut self, out: &mut [f32]) -> (usize, i64) {
        let take = out.len().min(self.samples.len());
        if take == 0 {
            return (0, 0);
        }
        let pts = self.oldest_pts();
        let (a, b) = self.samples.as_slices();
        let first = take.min(a.len());
        out[..first].copy_from_slice(&a[..first]);
        if take > first {
            out[first..take].copy_from_slice(&b[..take - first]);
        }
        self.discard_front(take);
        (take, pts)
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
        if self.samples.is_empty() {
            return None;
        }
        Some(BufferState {
            format: self.format,
            target_ms: self.target_ms,
            oldest_pts_ns: self.oldest_pts(),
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
            let drop_n = chunk.remaining().min(self.samples.len());
            self.samples.drain(..drop_n);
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
        (self.samples.len() / self.format.channels()) as i64
    }

    /// Fill in milliseconds.
    pub fn fill_ms(&self) -> i32 {
        (self.fill_frames() * 1000 / i64::from(self.format.rate())) as i32
    }

    /// Maximum sample capacity currently allocated.
    pub fn capacity_samples(&self) -> usize {
        self.max_samples
    }

    fn oldest_pts(&self) -> i64 {
        let Some(&chunk) = self.chunks.front() else {
            return 0;
        };
        chunk.pts_ns + samples_to_ns(chunk.consumed, self.format)
    }

    fn discard_front(&mut self, mut count: usize) {
        self.samples.drain(..count.min(self.samples.len()));
        while count > 0 {
            let Some(chunk) = self.chunks.front_mut() else {
                break;
            };
            let rem = chunk.remaining();
            if count >= rem {
                count -= rem;
                self.chunks.pop_front();
            } else {
                chunk.consumed += count;
                count = 0;
            }
        }
    }
}

fn capacity_samples(format: AudioFormat, max_ms: i32) -> usize {
    let cap_ms = (max_ms.max(1) as i64 * consts::BUFFER_CAPACITY_MULTIPLIER) as i32;
    format.ms_to_samples(cap_ms).max(format.channels())
}

fn samples_to_ns(samples: usize, format: AudioFormat) -> i64 {
    let frames = (samples / format.channels()) as i128;
    (frames * 1_000_000_000 / i128::from(format.rate())) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt() -> AudioFormat {
        AudioFormat::new(48_000, 2).unwrap()
    }

    #[test]
    fn write_read_and_partial_pts_interpolation() {
        let mut buf = AudioBuffer::new(fmt(), 120, 320);
        // 480 frames = 10 ms stereo = 960 samples.
        let chunk = vec![0.5f32; 960];
        assert_eq!(buf.write_pts(&chunk, 1_000_000_000), 960);
        assert_eq!(buf.fill_ms(), 10);

        let mut half = vec![0.0f32; 480];
        let (got, pts) = buf.read_pts(&mut half);
        assert_eq!((got, pts), (480, 1_000_000_000));

        let (got2, pts2) = buf.read_pts(&mut half);
        assert_eq!((got2, pts2), (480, 1_005_000_000));
        assert!(buf.peek_state().is_none());
    }

    #[test]
    fn resize_grows_without_dropping_and_never_shrinks() {
        let mut buf = AudioBuffer::new(fmt(), 120, 320);
        let initial_cap = buf.capacity_samples();
        let data: Vec<f32> = (0..1920).map(|i| i as f32).collect();
        buf.write_pts(&data, 500_000_000);

        buf.resize(500, 700);
        assert!(buf.capacity_samples() > initial_cap);
        let grown_cap = buf.capacity_samples();

        buf.resize(120, 320);
        assert_eq!(buf.capacity_samples(), grown_cap);

        let mut out = vec![0.0f32; 1920];
        let (got, pts) = buf.read_pts(&mut out);
        assert_eq!((got, pts), (1920, 500_000_000));
        assert_eq!(out, data);
    }

    #[test]
    fn supports_eight_second_target_beyond_256_chunks() {
        // 400 Opus 20 ms chunks = 8,000 ms; previously dropped past 256 chunks.
        let mut buf = AudioBuffer::new(fmt(), 8000, 8200);
        let chunk = vec![0.25f32; 960 * 2];
        for i in 0..400i64 {
            buf.write_pts(&chunk, i * 20_000_000);
        }
        let state = buf.peek_state().unwrap();
        assert_eq!(state.chunk_count, 400);
        assert_eq!(state.oldest_pts_ns, 0);
        assert_eq!(state.fill_ms, 8000);
    }

    #[test]
    fn trim_to_keep_ms_respects_min_chunks() {
        let mut buf = AudioBuffer::new(fmt(), 120, 320);
        let chunk = vec![0.1f32; 960 * 2]; // 20 ms each
        for i in 0..10i64 {
            buf.write_pts(&chunk, i * 20_000_000);
        }
        let (trimmed, post) = buf.trim_to_keep_ms(60, 1);
        assert_eq!(trimmed, 7);
        let post = post.unwrap();
        assert_eq!(post.chunk_count, 3);
        assert_eq!(post.fill_ms, 60);
        assert_eq!(post.oldest_pts_ns, 140_000_000);
    }
}

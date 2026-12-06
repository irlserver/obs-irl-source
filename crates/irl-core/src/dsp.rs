//! Interleaved `f32` PCM sample helpers: fades, silence shaping, and
//! last-sample memory.

use crate::consts::{self, AUDIO_MAX_CHANNELS};

/// Bytes occupied by one interleaved `f32` sample.
pub const SAMPLE_BYTES: usize = size_of::<f32>();

/// The last emitted audio frame per channel, for click-free concealment decay.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LastSample(Option<([f32; AUDIO_MAX_CHANNELS], usize)>);

impl LastSample {
    /// Remember the last frame of interleaved `f32` `samples` (`1..=8` channels).
    pub fn remember(&mut self, samples: &[f32], channels: usize) {
        let frames = samples.len().checked_div(channels).unwrap_or(0);
        if frames == 0 || !(1..=AUDIO_MAX_CHANNELS).contains(&channels) {
            self.0 = None;
            return;
        }
        let mut values = [0.0f32; AUDIO_MAX_CHANNELS];
        let last = (frames - 1) * channels;
        values[..channels].copy_from_slice(&samples[last..last + channels]);
        self.0 = Some((values, channels));
    }

    /// Forget the remembered frame; the next concealment chunk is pure silence.
    pub fn forget(&mut self) {
        self.0 = None;
    }

    /// Remembered per-channel values, if present and matching `channels`.
    pub fn for_channels(&self, channels: usize) -> Option<&[f32]> {
        let (values, stored) = self.0.as_ref()?;
        (*stored == channels).then_some(&values[..channels])
    }
}

fn conceal_fade_frames(rate: u32, max_frames: usize) -> usize {
    if rate == 0 || max_frames == 0 {
        return 0;
    }
    let frames = (u64::from(rate) * consts::AUDIO_CONCEAL_FADE_MS as u64 / 1000).max(1) as usize;
    frames.min(max_frames)
}

/// Apply a per-frame gain function over interleaved `samples` starting at frame `start`.
fn scale_frames(
    samples: &mut [f32],
    channels: usize,
    start: usize,
    count: usize,
    mut gain: impl FnMut(usize) -> f32,
) {
    for (idx, frame) in samples
        .chunks_exact_mut(channels)
        .skip(start)
        .take(count)
        .enumerate()
    {
        let g = gain(idx);
        for sample in frame {
            *sample *= g;
        }
    }
}

/// Fade in over `min(AUDIO_CONCEAL_FADE_MS, whole chunk)`.
pub fn apply_fade_in(samples: &mut [f32], channels: usize, rate: u32) {
    if channels == 0 {
        return;
    }
    let count = conceal_fade_frames(rate, samples.len() / channels);
    if count > 0 {
        scale_frames(samples, channels, 0, count, |f| {
            (f + 1) as f32 / count as f32
        });
    }
}

/// Fade out over the last `min(AUDIO_CONCEAL_FADE_MS, whole chunk)`.
pub fn apply_fade_out(samples: &mut [f32], channels: usize, rate: u32) {
    if channels == 0 {
        return;
    }
    let frames = samples.len() / channels;
    let count = conceal_fade_frames(rate, frames);
    if count > 0 {
        scale_frames(samples, channels, frames - count, count, |f| {
            (count - 1 - f) as f32 / count as f32
        });
    }
}

/// Linear 1→0 fade across the entire slice (used on disconnect fade-out).
pub fn apply_full_fade_out(samples: &mut [f32], channels: usize) {
    if channels == 0 {
        return;
    }
    let frames = samples.len() / channels;
    if frames > 0 {
        scale_frames(samples, channels, 0, frames, |f| {
            1.0 - f as f32 / frames as f32
        });
    }
}

/// Fill `samples` with silence that decays smoothly from `last` to zero.
pub fn shape_silence_from_last(samples: &mut [f32], channels: usize, rate: u32, last: &LastSample) {
    samples.fill(0.0);
    let Some(prev) = last.for_channels(channels) else {
        return;
    };
    let count = conceal_fade_frames(rate, samples.len() / channels);
    for (f, frame) in samples.chunks_exact_mut(channels).take(count).enumerate() {
        let gain = 1.0 - (f + 1) as f32 / count as f32;
        for (dst, &src) in frame.iter_mut().zip(prev) {
            *dst = src * gain;
        }
    }
}

/// Continue a fade-in ramp of `total` frames with `remaining` frames left;
/// returns the updated `remaining` count.
pub fn apply_fade_in_ramp(samples: &mut [f32], channels: usize, remaining: u32, total: u32) -> u32 {
    if channels == 0 || total == 0 || remaining == 0 {
        return remaining;
    }
    let count = (samples.len() / channels).min(remaining as usize);
    scale_frames(samples, channels, 0, count, |f| {
        (total - remaining + f as u32) as f32 / total as f32
    });
    remaining - count as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    #[test]
    fn last_sample_remembers_and_rejects_invalid_channels() {
        let mut last = LastSample::default();
        last.remember(&[0.1, 0.2, 0.5, 0.6], 2);
        assert_eq!(last.for_channels(2), Some(&[0.5, 0.6][..]));
        assert_eq!(last.for_channels(1), None);
        last.remember(&[1.0; 18], 9);
        assert_eq!(last.for_channels(9), None);
        last.forget();
        assert_eq!(last.for_channels(2), None);
    }

    #[test]
    fn fade_in_out_and_concealment_behave_monotonically() {
        let mut buf = vec![1.0f32; 960 * 2];
        apply_fade_in(&mut buf, 2, RATE);
        assert!(buf[0] > 0.0 && buf[0] < 0.01);
        assert!((buf[383 * 2] - 1.0).abs() < 1e-6);

        let mut out = vec![1.0f32; 960 * 2];
        apply_fade_out(&mut out, 2, RATE);
        assert!((out[0] - 1.0).abs() < 1e-6);
        assert!(out.last().unwrap().abs() < 1e-6);

        let mut last = LastSample::default();
        last.remember(&[0.8, -0.4], 2);
        let mut silence = vec![9.0f32; 960 * 2];
        shape_silence_from_last(&mut silence, 2, RATE, &last);
        assert!(silence[0] < 0.8 && silence[0] > 0.79);
        assert!(silence[383 * 2].abs() < 1e-6);
        assert!(silence[959 * 2].abs() < 1e-6);
    }

    #[test]
    fn multi_chunk_fade_in_ramp_spans_chunks() {
        let mut a = vec![1.0f32; 10];
        let rem = apply_fade_in_ramp(&mut a, 1, 15, 20);
        assert_eq!(rem, 5);
        assert!((a[0] - 0.25).abs() < 1e-6);
        let mut b = vec![1.0f32; 10];
        assert_eq!(apply_fade_in_ramp(&mut b, 1, rem, 20), 0);
        assert!((b[5] - 1.0).abs() < 1e-6);
    }
}

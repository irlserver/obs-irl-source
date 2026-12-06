//! Audio output (`obs_source_audio`).

use core::marker::PhantomData;

/// `enum speaker_layout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeakerLayout {
    Unknown,
    Mono,
    Stereo,
    Stereo2Point1,
    Quad4Point0,
    Quad4Point1,
    Surround5Point1,
    Surround7Point1,
}

impl SpeakerLayout {
    pub fn from_channels(channels: u32) -> Self {
        match channels {
            1 => Self::Mono,
            2 => Self::Stereo,
            3 => Self::Stereo2Point1,
            4 => Self::Quad4Point0,
            5 => Self::Quad4Point1,
            6 => Self::Surround5Point1,
            8 => Self::Surround7Point1,
            _ => Self::Unknown,
        }
    }

    pub fn to_sys(self) -> obs_sys::speaker_layout {
        use obs_sys::speaker_layout as S;
        match self {
            Self::Unknown => S::SPEAKERS_UNKNOWN,
            Self::Mono => S::SPEAKERS_MONO,
            Self::Stereo => S::SPEAKERS_STEREO,
            Self::Stereo2Point1 => S::SPEAKERS_2POINT1,
            Self::Quad4Point0 => S::SPEAKERS_4POINT0,
            Self::Quad4Point1 => S::SPEAKERS_4POINT1,
            Self::Surround5Point1 => S::SPEAKERS_5POINT1,
            Self::Surround7Point1 => S::SPEAKERS_7POINT1,
        }
    }
}

/// An `obs_source_audio` borrowing interleaved 32-bit float PCM.
pub struct AudioFrame<'a> {
    inner: obs_sys::obs_source_audio,
    _data: PhantomData<&'a [f32]>,
}

impl<'a> AudioFrame<'a> {
    /// Interleaved `f32` samples in `data` (`frames * channels` samples).
    pub fn interleaved_f32(
        data: &'a [f32],
        frames: u32,
        speakers: SpeakerLayout,
        samples_per_sec: u32,
        timestamp_ns: u64,
    ) -> Self {
        let mut planes = [core::ptr::null(); obs_sys::MAX_AV_PLANES];
        planes[0] = data.as_ptr().cast::<u8>();
        Self {
            inner: obs_sys::obs_source_audio {
                data: planes,
                frames,
                speakers: speakers.to_sys(),
                format: obs_sys::audio_format::AUDIO_FORMAT_FLOAT,
                samples_per_sec,
                timestamp: timestamp_ns,
            },
            _data: PhantomData,
        }
    }

    #[doc(hidden)]
    pub fn as_sys(&self) -> &obs_sys::obs_source_audio {
        &self.inner
    }
}

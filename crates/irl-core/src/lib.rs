//! Pure logic of `obs-irl-source`: jitter buffer, PTS repair, speed control,
//! timing, A/V sync, pacing, demuxer options, config, and stats.
//!
//! No `unsafe`, no FFmpeg, no libobs, no external dependencies.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod audio_buffer;
pub mod config;
pub mod consts;
pub mod dsp;
pub mod pacing;
pub mod pts_repair;
pub mod speed;
pub mod stats;
pub mod sync;
pub mod timing;
pub mod url;

pub use audio_buffer::{AudioBuffer, AudioFormat, BufferState};
pub use config::{HwDecode, HwDecodeParse, Watermarks};
pub use dsp::LastSample;
pub use pacing::{DueVerdict, PacingQueue};
pub use pts_repair::{PtsAction, PtsRepair, Verdict};
pub use speed::{
    DrainSample, DrainWatch, SpeedCarry, SpeedController, SpeedInputs, SpeedMode, SpeedTrim,
    StuckReport, catchup_speed_max,
};
pub use stats::{FIELDS, StatKind, StatValue, StatsSnapshot, proc_declaration};
pub use sync::{
    ArrivalFloor, AudioBursts, AudioHold, DelayRaise, DelayRelax, FrameArrival, HoldChange,
    RampStep, RelaxPace, SkewPairing, SkewSample, VideoDelay, WaitGate, WaitStatus, hold_ms,
};
pub use timing::{AvUs, ObsNs, OutputClock, PlayoutMapping, PtsNs};
pub use url::{UrlRecheck, awaits_caller, demuxer_options};

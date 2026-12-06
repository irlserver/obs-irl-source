//! Video path: video thread, decoder, intake, transfer/conversion, and pacing.

pub mod decode;
pub mod intake;
pub mod output;
pub mod thread;

use std::sync::Arc;

use crate::shared::Shared;

pub use intake::DecodeState;
pub use thread::VideoThread;

/// Destination for output video frames (production: `obs::SourceHandle`; tests: recording sink).
pub trait VideoSink: Send {
    fn output_video(&self, frame: &obs::VideoFrame<'_>);
    fn output_video_none(&self);
}

impl VideoSink for obs::SourceHandle {
    fn output_video(&self, frame: &obs::VideoFrame<'_>) {
        obs::SourceHandle::output_video(self, frame);
    }
    fn output_video_none(&self) {
        obs::SourceHandle::output_video_none(self);
    }
}

pub fn video_thread(shared: Arc<Shared>) {
    VideoThread::new(shared).run();
}

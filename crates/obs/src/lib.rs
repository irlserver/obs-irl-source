//! Safe wrapper over `obs-sys` for authoring OBS *sources* from Rust.

pub mod audio;
pub mod data;
pub mod log;
pub mod module;
pub mod panic;
pub mod proc;
pub mod properties;
pub mod scene;
pub mod source;
pub mod task;
pub mod time;
pub mod video;
pub mod websocket;

pub use audio::{AudioFrame, SpeakerLayout};
pub use data::{Data, DataArray, OwnedData};
pub use proc::{CallData, ProcCallback, ProcHandler};
pub use properties::{
    ClickAction, IntRange, ModifiedAction, Properties, PropertiesRef, Property, TextType,
};
pub use scene::{Scene, SceneItem, TransformInfo, VideoInfo};
pub use source::{MediaState, OwnedSource, Source, SourceHandle, register_source};
pub use video::{ColorParams, ColorRange, ColorSpace, VideoFormat, VideoFrame};

/// Re-exported for raw OBS bitmask constants (`OBS_SOURCE_*`, `OBS_ALIGN_*`, etc.).
pub use obs_sys as sys;

/// Convert a libobs pointer that is non-null by contract (`bmalloc` aborts on OOM).
#[expect(
    clippy::expect_used,
    reason = "libobs bmalloc aborts on OOM; documented non-null FFI return"
)]
pub(crate) fn non_null<T>(ptr: *mut T, what: &str) -> core::ptr::NonNull<T> {
    core::ptr::NonNull::new(ptr).expect(what)
}

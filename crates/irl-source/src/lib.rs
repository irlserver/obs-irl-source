//! IRL Source plugin for OBS Studio: module entry points and source registration.
//! Everything unsafe lives in `obs` and `ffmpeg`.

#![forbid(unsafe_code)]

#[macro_use]
pub mod log;

mod decode_util;
mod providers;
mod settings;
mod websocket;

pub mod audio;
pub mod config;
pub mod receiver;
pub mod shared;
pub mod source;
pub mod video;

obs::declare_module! {
    module_name: "obs-irl-source",
    default_locale: "en-US",
    api_version: (32, 1, 2),
    name: "IRL Source",
    description: "IRL Source by irlserver.com - live streaming source with jitter buffering, PTS repair, and adaptive latency control",
    author: "Thomas Lekanger",
    load: module_load,
    post_load: module_post_load,
    unload: module_unload,
}

/// Plugin version string (`CARGO_PKG_VERSION`).
pub const PLUGIN_VERSION: &str = env!("IRL_PLUGIN_VERSION");

fn module_load() -> bool {
    install_panic_hook();
    log::route_ffmpeg_log();
    if !ffmpeg::srt::hold() {
        irl_warn!("libsrt failed to start; SRT URLs will not open");
    }
    #[cfg(feature = "deadlocks")]
    spawn_deadlock_poller();
    obs::register_source::<source::IrlSource>();
    providers::init();
    irl_info!("IRL Source plugin loaded (version {})", PLUGIN_VERSION);
    true
}

fn module_post_load() {
    websocket::register();
}

fn module_unload() {
    providers::shutdown();
    ffmpeg::srt::release();
}

#[cfg(feature = "deadlocks")]
fn spawn_deadlock_poller() {
    let spawned = std::thread::Builder::new()
        .name("irl-deadlock-check".into())
        .spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                for (i, threads) in parking_lot::deadlock::check_deadlock().iter().enumerate() {
                    irl_error!("deadlock #{i} detected across {} threads", threads.len());
                    for t in threads {
                        irl_error!("  thread {:?}:\n{:?}", t.thread_id(), t.backtrace());
                    }
                }
            }
        });
    if let Err(err) = spawned {
        irl_error!("Failed to spawn deadlock poller: {err}");
    }
}

fn install_panic_hook() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location().map_or_else(
            || "<unknown>".to_owned(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        let backtrace = std::backtrace::Backtrace::force_capture();
        irl_error!("panic at {location}: {info}\nbacktrace:\n{backtrace}");
        previous(info);
    }));
}

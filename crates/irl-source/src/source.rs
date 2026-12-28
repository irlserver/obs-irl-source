//! Source lifecycle: create, destroy, update, tick, show/activate gating,
//! media controls, and the stats proc.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

use irl_core::consts::SOURCE_ID;
use irl_core::stats::{FIELDS, StatValue, StatsSnapshot, proc_declaration};
use obs::scene::{Scene, TransformInfo};
use obs::{
    CallData, Data, MediaState, OwnedSource, ProcCallback, Properties, Source, SourceHandle,
};
use parking_lot::Mutex;

use crate::shared::{AudioState, LifetimeStats, Shared, spawn_worker};
use crate::{audio, config::Config, receiver, video};

struct Running {
    shared: Arc<Shared>,
    receiver: JoinHandle<()>,
    audio: JoinHandle<()>,
    video: JoinHandle<()>,
}

/// Lifecycle state of the receiver workers (impossible to be both running and media-stopped).
enum SourceRun {
    Idle,
    MediaStopped,
    Running(Running),
}

impl SourceRun {
    fn running(&self) -> Option<&Running> {
        match self {
            Self::Running(r) => Some(r),
            Self::Idle | Self::MediaStopped => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum AfterStop {
    Keep,
    Clear,
    ClearOnDisconnect,
}

struct ObsState {
    config: Config,
    run: SourceRun,
    stopping: Option<JoinHandle<()>>,
    stop_done: Option<mpsc::Receiver<()>>,
}

/// The IRL source instance.
pub struct IrlSource {
    source: SourceHandle,
    lifetime: Arc<LifetimeStats>,
    proc_cb: Option<ProcCallback>,
    fit_pending: AtomicBool,
    obs_state: Arc<Mutex<ObsState>>,
}

impl IrlSource {
    pub(crate) fn handle(&self) -> SourceHandle {
        self.source
    }

    fn on_inactive_toggle(&self, show: bool) {
        let mut state = self.obs_state.lock();
        if !state.config.close_when_inactive {
            return;
        }
        if show {
            start_receiver(&mut state, self.source, &self.lifetime);
        } else {
            stop_receiver(&mut state, self.source, AfterStop::ClearOnDisconnect);
        }
    }
}

/// Enumerate live IRL sources as owned references (safe to act on outside `obs_enum_sources`).
pub(crate) fn enum_irl_sources() -> Vec<OwnedSource> {
    let mut sources = Vec::new();
    obs::source::enum_sources(&mut |source| {
        if source.unversioned_id() == SOURCE_ID
            && let Some(owned) = source.get_ref()
        {
            sources.push(owned);
        }
        true
    });
    sources
}

impl Source for IrlSource {
    const ID: &'static CStr = c"irl_source";
    const OUTPUT_FLAGS: u32 = obs::sys::OBS_SOURCE_ASYNC_VIDEO
        | obs::sys::OBS_SOURCE_AUDIO
        | obs::sys::OBS_SOURCE_DO_NOT_DUPLICATE
        | obs::sys::OBS_SOURCE_CONTROLLABLE_MEDIA;

    fn type_name() -> &'static CStr {
        crate::module_text(c"SourceName")
    }

    fn defaults(settings: &Data<'_>) {
        crate::settings::defaults(*settings);
    }

    fn properties(instance: Option<&Self>) -> Properties {
        crate::settings::properties(instance)
    }

    fn create(settings: &Data<'_>, source: SourceHandle) -> Option<Box<Self>> {
        let config = Config::load(settings);
        apply_async_audio_mode(source, &config);

        let lifetime = Arc::new(LifetimeStats::default());
        let fit_pending = AtomicBool::new(config.url().is_none());
        let obs_state = Arc::new(Mutex::new(ObsState {
            config,
            run: SourceRun::Idle,
            stopping: None,
            stop_done: None,
        }));

        let proc_cb = CString::new(proc_declaration()).ok().map_or_else(
            || {
                irl_error!("Could not build the get_stats declaration; stats are unavailable");
                None
            },
            |decl| {
                let state = Arc::clone(&obs_state);
                Some(source.proc_handler().add(&decl, move |cd| {
                    write_stats(cd, &snapshot(&state.lock()));
                }))
            },
        );

        {
            let mut state = obs_state.lock();
            if let Some(url) = state.config.url() {
                crate::log::log_input_url("Created with URL", url);
                start_receiver(&mut state, source, &lifetime);
            } else {
                irl_info!("Created with no URL configured");
            }
        }

        Some(Box::new(Self {
            source,
            lifetime,
            proc_cb,
            fit_pending,
            obs_state,
        }))
    }

    fn update(&self, settings: &Data<'_>) {
        let mut next = Config::load(settings);
        let mut state = self.obs_state.lock();

        if matches!(state.run, SourceRun::MediaStopped) {
            state.run = SourceRun::Idle;
        }
        if let Some(running) = state.run.running()
            && !state.config.requires_restart(&next)
        {
            next.hot.watermarks = next.apply_hot(&running.shared);
            state.config = next;
            if !should_run_receiver(&state, self.source) {
                stop_receiver(&mut state, self.source, AfterStop::ClearOnDisconnect);
            }
            return;
        }

        state.config = next;
        let after = if should_run_receiver(&state, self.source) {
            AfterStop::ClearOnDisconnect
        } else {
            AfterStop::Clear
        };
        stop_receiver(&mut state, self.source, after);
        apply_async_audio_mode(self.source, &state.config);
        start_receiver(&mut state, self.source, &self.lifetime);
    }

    fn video_tick(&self, _seconds: f32) {
        if !self.fit_pending.load(Relaxed) || self.source.width() == 0 || self.source.height() == 0
        {
            return;
        }
        if self.fit_pending.swap(false, Relaxed) {
            fit_to_canvas(self.source);
        }
    }

    fn activate(&self) {
        self.on_inactive_toggle(true);
    }

    fn deactivate(&self) {
        if !self.source.showing() {
            self.on_inactive_toggle(false);
        }
    }

    fn show(&self) {
        self.on_inactive_toggle(true);
    }

    fn hide(&self) {
        self.on_inactive_toggle(false);
    }

    fn media_play_pause(&self, pause: bool) {
        if pause {
            self.media_stop();
        } else {
            self.media_restart();
        }
    }

    fn media_restart(&self) {
        irl_info!("Media restart requested");
        let started = {
            let mut state = self.obs_state.lock();
            stop_receiver(&mut state, self.source, AfterStop::ClearOnDisconnect);
            state.run = SourceRun::Idle;
            start_receiver(&mut state, self.source, &self.lifetime);
            state.run.running().is_some()
        };
        // Signal outside lock to avoid recursive mutex deadlock from handlers.
        if started {
            self.source.media_started();
        }
    }

    fn media_stop(&self) {
        irl_info!("Media stop requested");
        let mut state = self.obs_state.lock();
        stop_receiver(&mut state, self.source, AfterStop::Clear);
        state.run = SourceRun::MediaStopped;
    }

    fn media_get_state(&self) -> MediaState {
        let state = self.obs_state.lock();
        if state.config.url().is_none() {
            return MediaState::None;
        }
        let Some(running) = state.run.running() else {
            return MediaState::Stopped;
        };
        if running.shared.flags.reconnecting.load(Relaxed) {
            return MediaState::Opening;
        }
        let playing = running.shared.conn.video_playing.load(Relaxed)
            || running.shared.audio_state().clock.is_primed();
        if playing {
            MediaState::Playing
        } else {
            MediaState::Buffering
        }
    }
}

impl Drop for IrlSource {
    fn drop(&mut self) {
        {
            let mut state = self.obs_state.lock();
            stop_receiver(&mut state, self.source, AfterStop::Keep);
            if let Some(reaper) = state.stopping.take() {
                let _ = reaper.join();
            }
        }
        self.proc_cb = None;
    }
}

fn apply_async_audio_mode(source: SourceHandle, config: &Config) {
    source.set_async_unbuffered(config.stream.low_latency_audio);
    source.set_async_decoupled(false);
}

fn should_run_receiver(state: &ObsState, source: SourceHandle) -> bool {
    state.config.url().is_some()
        && !matches!(state.run, SourceRun::MediaStopped)
        && (!state.config.close_when_inactive || source.showing())
}

fn start_receiver(state: &mut ObsState, source: SourceHandle, lifetime: &Arc<LifetimeStats>) {
    if state.run.running().is_some() || !should_run_receiver(state, source) {
        return;
    }
    let shared = Shared::new(
        source,
        state.config.stream.clone(),
        state.config.hot,
        Arc::clone(lifetime),
    );
    shared.flags.thread_active.store(true, Relaxed);

    let Ok(audio) = spawn_worker("irl-audio", Arc::clone(&shared), audio::audio_thread) else {
        irl_error!("Failed to create audio thread");
        shared.flags.thread_active.store(false, Relaxed);
        return;
    };
    let Ok(video) = spawn_worker("irl-video", Arc::clone(&shared), video::video_thread) else {
        irl_error!("Failed to create video thread");
        shared.flags.thread_active.store(false, Relaxed);
        let _ = audio.join();
        return;
    };
    let predecessor = state.stop_done.take();
    let Ok(receiver) = spawn_worker("irl-receiver", Arc::clone(&shared), move |shared| {
        if let Some(done) = predecessor {
            let _ = done.recv();
        }
        receiver::receiver_thread(shared);
    }) else {
        irl_error!("Failed to create receiver thread");
        shared.flags.thread_active.store(false, Relaxed);
        shared.video.wake_all();
        let _ = video.join();
        let _ = audio.join();
        return;
    };

    state.run = SourceRun::Running(Running {
        shared,
        receiver,
        audio,
        video,
    });
}

struct ReapJob {
    _done_tx: mpsc::Sender<()>,
    previous: Option<JoinHandle<()>>,
    running: Option<Running>,
    source: SourceHandle,
    clear: bool,
}

impl ReapJob {
    fn run(self) {
        if let Some(previous) = self.previous {
            let _ = previous.join();
        }
        if let Some(running) = self.running {
            let start_ns = obs::time::gettime_ns();
            let _ = running.video.join();
            let _ = running.audio.join();
            let _ = running.receiver.join();
            running.shared.video.drain();
            irl_info!(
                "Receiver stopped in {}ms",
                obs::time::gettime_ns().saturating_sub(start_ns) / 1_000_000
            );
        }
        if self.clear {
            self.source.output_video_none();
        }
    }
}

fn stop_receiver(state: &mut ObsState, source: SourceHandle, after: AfterStop) {
    let clear = match after {
        AfterStop::Keep => false,
        AfterStop::Clear => true,
        AfterStop::ClearOnDisconnect => state.config.hot.clear_on_disconnect.clears(),
    };
    let running = match std::mem::replace(&mut state.run, SourceRun::Idle) {
        SourceRun::Running(r) => Some(r),
        SourceRun::Idle => None,
        SourceRun::MediaStopped => {
            state.run = SourceRun::MediaStopped;
            None
        }
    };
    let previous = state.stopping.take();
    if running.is_none() && previous.is_none() {
        if clear {
            source.output_video_none();
        }
        return;
    }
    if let Some(running) = &running {
        running.shared.flags.thread_active.store(false, Relaxed);
        running.shared.video.wake_all();
    }

    let (done_tx, done_rx) = mpsc::channel();
    let slot = Arc::new(Mutex::new(Some(ReapJob {
        _done_tx: done_tx,
        previous,
        running,
        source,
        clear,
    })));
    let reaper_slot = Arc::clone(&slot);
    match std::thread::Builder::new()
        .name("irl-stop".to_owned())
        .spawn(move || {
            if let Some(job) = reaper_slot.lock().take() {
                job.run();
            }
        }) {
        Ok(reaper) => {
            state.stopping = Some(reaper);
            state.stop_done = Some(done_rx);
        }
        Err(err) => {
            irl_warn!("Failed to create the stop thread, stopping inline: {err}");
            if let Some(job) = slot.lock().take() {
                job.run();
            }
        }
    }
}

fn fit_to_canvas(source: SourceHandle) {
    let Some(ovi) = obs::scene::get_video_info() else {
        return;
    };
    let fit = TransformInfo {
        pos: (0.0, 0.0),
        rot: 0.0,
        scale: (1.0, 1.0),
        alignment: obs::sys::OBS_ALIGN_LEFT | obs::sys::OBS_ALIGN_TOP,
        bounds_alignment: obs::sys::OBS_ALIGN_CENTER,
        bounds: (ovi.base_width as f32, ovi.base_height as f32),
        crop_to_bounds: false,
    };
    obs::scene::enum_scenes(&mut |scene_source| {
        if let Some(scene) = Scene::from_source(scene_source) {
            scene.enum_items(&mut |item| {
                if item.source() == source && !item.is_locked() {
                    item.set_info2(&TransformInfo {
                        crop_to_bounds: item.bounds_crop(),
                        ..fit
                    });
                }
                true
            });
        }
        true
    });
}

// ── Stats ─────────────────────────────────────────────────────

#[must_use]
pub fn av_skew_ms(shared: &Shared, audio: &AudioState) -> i64 {
    let video_pts_ns = shared.conn.video_arrival_pts_ns.load(Relaxed);
    match (video_pts_ns != 0, audio.latest_audio_stream_pts) {
        (true, Some(audio_pts)) => (video_pts_ns - audio_pts.as_ns()) / 1_000_000,
        _ => 0,
    }
}

#[must_use]
pub fn av_drift_ms(audio: &AudioState) -> i64 {
    audio
        .mapping
        .drift_ns(audio.hold_ms)
        .map_or(0, |drift_ns| drift_ns / 1_000_000)
}

fn snapshot(state: &ObsState) -> StatsSnapshot {
    let mut snap = StatsSnapshot {
        current_speed: 1.0,
        ..StatsSnapshot::default()
    };
    let Some(running) = state.run.running() else {
        return snap;
    };
    let shared = &running.shared;
    let conn = &shared.conn;

    {
        let audio = shared.audio_state();
        snap.buffer_fill_ms = shared
            .audio_buf()
            .as_ref()
            .map_or(0, |buf| i64::from(buf.fill_ms()));
        snap.av_skew_ms = av_skew_ms(shared, &audio);
    }
    snap.current_speed = f64::from(conn.current_speed());
    snap.reconnecting = shared.flags.reconnecting.load(Relaxed);
    snap.total_audio_frames = conn.total_audio_frames.load(Relaxed) as i64;
    snap.total_video_frames = conn.total_video_frames.load(Relaxed) as i64;
    snap.pts_max_gap_ms = i64::from(conn.pts_max_gap_ms.load(Relaxed));
    snap.audio_underruns = conn.audio_underruns.load(Relaxed) as i64;
    snap.audio_output_restarts = conn.audio_output_restarts.load(Relaxed) as i64;
    snap.video_delay_ms = (conn.video_delay_ns.load(Relaxed) / 1_000_000) as i64;
    snap.audio_hold_ms = i64::from(conn.audio_hold_ms.load(Relaxed));
    snap
}

/// Write a snapshot into a calldata, walking [`FIELDS`].
pub fn write_stats(cd: &mut CallData, snap: &StatsSnapshot) {
    for ((name, _kind), value) in FIELDS.iter().zip(snap.values()) {
        match value {
            StatValue::Int(v) => cd.set_i64(name, v),
            StatValue::Float(v) => cd.set_f64(name, v),
            StatValue::Bool(v) => cd.set_bool(name, v),
        }
    }
}

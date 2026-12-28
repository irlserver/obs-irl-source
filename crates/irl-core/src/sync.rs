//! Unified A/V sync timing engines: sliding-window extremes, arrival liveness,
//! bounded wait gates, video delay floor, and audio hold / burst measurement.

use std::collections::VecDeque;

use crate::consts;
use crate::timing::{ObsNs, PtsNs};

// ── Shared sliding-window extreme, timed span & bounded wait gate ──

#[derive(Debug, Clone, Copy)]
enum Extreme {
    Lowest,
    Highest,
}

#[derive(Debug)]
struct WindowExtreme {
    window_ns: u64,
    extreme: Extreme,
    entries: VecDeque<(ObsNs, i64)>,
}

impl WindowExtreme {
    fn new(window_ns: u64, extreme: Extreme) -> Self {
        Self {
            window_ns,
            extreme,
            entries: VecDeque::new(),
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn push(&mut self, now: ObsNs, value: i64) {
        while let Some(&(_, last)) = self.entries.back() {
            let beaten = match self.extreme {
                Extreme::Lowest => last >= value,
                Extreme::Highest => last <= value,
            };
            if !beaten {
                break;
            }
            self.entries.pop_back();
        }
        self.entries.push_back((now, value));
        let horizon = now.sub_ns(self.window_ns);
        while self.entries.front().is_some_and(|&(at, _)| at < horizon) {
            self.entries.pop_front();
        }
    }

    fn value(&self) -> Option<i64> {
        self.entries.front().map(|&(_, v)| v)
    }
}

/// Result of pushing one sample into a [`TimedSpan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanStatus {
    /// A gap longer than `max_gap_ns` cleared the window on this sample.
    ResetByGap,
    /// Uninterrupted samples are accumulating (`< window_ns`).
    Warming,
    /// Uninterrupted samples span at least `window_ns`.
    Ready,
}

/// Gap-resetting sliding window tracking extremes across `window_ns`.
/// Shared by [`VideoDelay`] (relax window) and [`AudioBursts`] (burst spread).
#[derive(Debug)]
struct TimedSpan {
    window_ns: u64,
    max_gap_ns: u64,
    span: Option<(ObsNs, ObsNs)>,
    lowest: Option<WindowExtreme>,
    highest: WindowExtreme,
}

impl TimedSpan {
    fn highest_only(window_ns: u64, max_gap_ns: u64) -> Self {
        Self {
            window_ns,
            max_gap_ns,
            span: None,
            lowest: None,
            highest: WindowExtreme::new(window_ns, Extreme::Highest),
        }
    }

    fn min_max(window_ns: u64, max_gap_ns: u64) -> Self {
        Self {
            window_ns,
            max_gap_ns,
            span: None,
            lowest: Some(WindowExtreme::new(window_ns, Extreme::Lowest)),
            highest: WindowExtreme::new(window_ns, Extreme::Highest),
        }
    }

    fn clear(&mut self) {
        self.span = None;
        if let Some(low) = &mut self.lowest {
            low.clear();
        }
        self.highest.clear();
    }

    fn push(&mut self, now: ObsNs, value: i64) -> SpanStatus {
        let reset_by_gap = self
            .span
            .is_some_and(|(_, last)| now.saturating_sub(last) > self.max_gap_ns);
        if reset_by_gap {
            self.clear();
        }
        let since = self.span.map_or(now, |(s, _)| s);
        self.span = Some((since, now));
        if let Some(low) = &mut self.lowest {
            low.push(now, value);
        }
        self.highest.push(now, value);
        if reset_by_gap {
            SpanStatus::ResetByGap
        } else if now.saturating_sub(since) >= self.window_ns {
            SpanStatus::Ready
        } else {
            SpanStatus::Warming
        }
    }

    fn high(&self) -> Option<i64> {
        self.highest.value()
    }

    fn spread(&self) -> Option<i64> {
        Some(self.highest.value()? - self.lowest.as_ref()?.value()?)
    }
}

/// Bounded one-shot wait gate shared by audio-hold prime wait and video anchor wait.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WaitGate {
    /// Not started waiting yet.
    #[default]
    Idle,
    /// Waiting since this OBS clock timestamp.
    Waiting(ObsNs),
    /// Finished (condition satisfied or timed out).
    Done,
}

/// Result of polling a [`WaitGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStatus {
    /// Keep waiting.
    Wait,
    /// Proceed (already done or condition met).
    Ready,
    /// Just timed out on this poll (caller may log once).
    TimedOut,
}

impl WaitGate {
    /// Poll the gate at `now` against `max_wait_ns`.
    pub fn poll(&mut self, now: ObsNs, max_wait_ns: u64, condition_met: bool) -> WaitStatus {
        if matches!(self, Self::Done) {
            return WaitStatus::Ready;
        }
        if condition_met {
            *self = Self::Done;
            return WaitStatus::Ready;
        }
        let since = match *self {
            Self::Waiting(since) => since,
            Self::Idle => {
                *self = Self::Waiting(now);
                now
            }
            Self::Done => return WaitStatus::Ready,
        };
        if now.saturating_sub(since) < max_wait_ns {
            WaitStatus::Wait
        } else {
            *self = Self::Done;
            WaitStatus::TimedOut
        }
    }

    /// Reset back to [`Self::Idle`].
    pub fn reset(&mut self) {
        *self = Self::Idle;
    }
}

// ── ArrivalFloor (live vs relay catch-up) ──

/// Tracks `min(arrival - PTS)` to distinguish live video from a relay's catch-up replay.
#[derive(Debug)]
pub struct ArrivalFloor {
    lookback_ns: u64,
    tolerance_ns: i64,
    max_wait_ns: u64,
    first: Option<ObsNs>,
    floor_ns: i64,
    history: VecDeque<(ObsNs, i64)>,
}

impl ArrivalFloor {
    /// Create with explicit lookback, tolerance, and max wait (ns).
    pub fn new(lookback_ns: u64, tolerance_ns: u64, max_wait_ns: u64) -> Self {
        Self {
            lookback_ns,
            tolerance_ns: tolerance_ns as i64,
            max_wait_ns,
            first: None,
            floor_ns: i64::MAX,
            history: VecDeque::new(),
        }
    }

    /// Forget history (new connection / reset).
    pub fn reset(&mut self) {
        self.first = None;
        self.floor_ns = i64::MAX;
        self.history.clear();
    }

    /// Record a video packet arriving at `received` with timestamp `pts`.
    pub fn note(&mut self, received: ObsNs, pts: PtsNs) {
        let first = *self.first.get_or_insert(received);
        if received.saturating_sub(first) >= self.max_wait_ns {
            self.history.clear();
            return;
        }
        self.floor_ns = self.floor_ns.min(received.offset_from_pts(pts));
        self.history.push_back((received, self.floor_ns));
        let horizon = received.sub_ns(self.lookback_ns);
        while self.history.len() > 1 && self.history[1].0 <= horizon {
            self.history.pop_front();
        }
    }

    /// Whether video arriving now is live rather than catching up.
    pub fn live(&self, now: ObsNs) -> bool {
        let Some(first) = self.first else {
            return false;
        };
        if now.saturating_sub(first) >= self.max_wait_ns {
            return true;
        }
        let (Some(&(oldest, floor_then)), Some(&(newest, _))) =
            (self.history.front(), self.history.back())
        else {
            return false;
        };
        newest.saturating_sub(oldest) >= self.lookback_ns
            && floor_then - self.floor_ns <= self.tolerance_ns
    }
}

impl Default for ArrivalFloor {
    fn default() -> Self {
        Self::new(
            consts::VIDEO_LIVE_LOOKBACK_MS * 1_000_000,
            consts::VIDEO_LIVE_TOLERANCE_MS * 1_000_000,
            consts::VIDEO_LIVE_MAX_WAIT_MS * 1_000_000,
        )
    }
}

// ── VideoDelay (floor under video schedule) ──

/// One raise of the video delay floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelayRaise {
    /// Delay before (ns).
    pub from_ns: u64,
    /// Delay now (ns).
    pub to_ns: u64,
    /// Late frames in the window (0 before anchor).
    pub frames: u32,
    /// Shortfall exceeded `VIDEO_DELAY_MAX_MS`.
    pub capped: bool,
}

/// How the picture gets back to its audio once a delay is no longer needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelaxPace {
    /// Video plays at the Catch-Up Speed until the delay is gone.
    Slew,
    /// The delay goes at once and the frames it held are dropped: a delay of
    /// [`consts::VIDEO_DELAY_JUMP_MIN_MS`] or more would take minutes to slew
    /// off, out of sync all the while.
    Jump,
}

/// A relax started because a full window needed less floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelayRelax {
    /// Current delay (ns).
    pub from_ns: u64,
    /// Delay once the relax is done (ns).
    pub to_ns: u64,
    /// Slew or jump.
    pub pace: RelaxPace,
}

/// Arrival metadata of one handed-over video frame for relax observation.
#[derive(Debug, Clone, Copy)]
pub struct FrameArrival {
    /// OBS clock at hand-over.
    pub now: ObsNs,
    /// OBS clock when the compressed packet reached the video thread.
    pub received: ObsNs,
    /// Decoded frame PTS.
    pub pts: PtsNs,
    /// Active playout offset (ns).
    pub offset_ns: i64,
    /// OBS canvas tick interval (ns).
    pub tick_ns: u64,
}

/// One step of a video-delay relax slew.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RampStep {
    /// Delay now (ns).
    pub delay_ns: u64,
    /// Slew reached target.
    pub done: bool,
}

/// Late frames handed over since `since`. `first` and `last` are the
/// arrival and PTS of the first and last of them.
#[derive(Debug, Clone, Copy)]
struct LateWindow {
    since: ObsNs,
    first: (ObsNs, PtsNs),
    last: (ObsNs, PtsNs),
    frames: u32,
    worst_ns: i64,
}

impl LateWindow {
    /// Whether the late frames describe a sender whose video runs late, not
    /// one burst. They must have reached the plugin across half the window,
    /// and at no more than [`consts::VIDEO_DELAY_BACKLOG_PACE`] times real
    /// time: a stall's backlog arrives faster than that, and takes as long to
    /// decode as it takes, so when it is handed over says nothing.
    fn recurring(&self, window_ns: u64, min_frames: u32) -> bool {
        let arrived_ns = self.last.0.delta_ns(self.first.0);
        let media_ns = self.last.1.delta_ns(self.first.1);
        self.frames >= min_frames
            && arrived_ns >= (window_ns / 2) as i64
            && arrived_ns.saturating_mul(consts::VIDEO_DELAY_BACKLOG_PACE) >= media_ns
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum DelayFloor {
    #[default]
    None,
    Steady {
        floor_ns: i64,
    },
    Slewing {
        floor_ns: i64,
        to_ns: i64,
        at: ObsNs,
    },
}

impl DelayFloor {
    fn current(self) -> Option<i64> {
        match self {
            Self::None => None,
            Self::Steady { floor_ns } | Self::Slewing { floor_ns, .. } => Some(floor_ns),
        }
    }
}

/// Derived floor under the video schedule (`pts + max(O, min(F, O + max))`).
#[derive(Debug)]
pub struct VideoDelay {
    floor: DelayFloor,
    max_ns: u64,
    window_ns: u64,
    min_frames: u32,
    late_window: Option<LateWindow>,
    relax_min_ns: u64,
    jump_min_ns: u64,
    /// Frames before this PTS were held by a delay that jumped away: they are
    /// dropped, and say nothing about the delay.
    stale_before: Option<PtsNs>,
    needs: TimedSpan,
    live: ArrivalFloor,
}

impl VideoDelay {
    /// Build with explicit parameters (used by tests and [`Default`]).
    pub fn new(max_ns: u64, window_ns: u64, min_frames: u32) -> Self {
        Self {
            floor: DelayFloor::None,
            max_ns,
            window_ns,
            min_frames,
            late_window: None,
            relax_min_ns: consts::VIDEO_DELAY_RELAX_MIN_MS * 1_000_000,
            jump_min_ns: consts::VIDEO_DELAY_JUMP_MIN_MS * 1_000_000,
            stale_before: None,
            needs: TimedSpan::highest_only(
                consts::VIDEO_DELAY_RELAX_WINDOW_MS * 1_000_000,
                window_ns,
            ),
            live: ArrivalFloor::default(),
        }
    }

    /// Delay a frame scheduled at `offset_ns` carries (ns).
    pub fn delay_ns(&self, offset_ns: i64) -> u64 {
        self.floor.current().map_or(0, |floor_ns| {
            floor_ns
                .saturating_sub(offset_ns)
                .clamp(0, self.max_ns as i64) as u64
        })
    }

    /// Due time of a frame at `pts` whose undelayed due time is `base`.
    pub fn due_ns(&self, pts: PtsNs, base: ObsNs) -> ObsNs {
        base.add_ns(self.delay_ns(base.offset_from_pts(pts)))
    }

    /// Whether the delay at `offset_ns` sits at its ceiling.
    pub fn at_ceiling(&self, offset_ns: i64) -> bool {
        self.delay_ns(offset_ns) >= self.max_ns
    }

    /// Forget floor and all history.
    pub fn reset(&mut self) {
        self.floor = DelayFloor::None;
        self.late_window = None;
        self.stale_before = None;
        self.forget_needs();
        self.live.reset();
    }

    /// Whether a frame at `pts` was held by a delay that has since jumped away.
    pub fn stale(&self, pts: PtsNs) -> bool {
        self.stale_before.is_some_and(|before| pts < before)
    }

    /// Record a video packet arrival for the liveness check.
    pub fn note_packet(&mut self, received: ObsNs, pts: PtsNs) {
        self.live.note(received, pts);
    }

    /// Whether video arriving now is live.
    pub fn live(&self, now: ObsNs) -> bool {
        self.live.live(now)
    }

    /// Pre-anchor immediate floor raise for a late head candidate.
    pub fn before_anchor(
        &mut self,
        received: ObsNs,
        pts: PtsNs,
        offset_ns: i64,
        tick_ns: u64,
    ) -> Option<DelayRaise> {
        self.late_window = None;
        self.raise_to(
            received.offset_from_pts(pts) + tick_ns as i64,
            offset_ns,
            tick_ns,
            0,
        )
    }

    /// Post-anchor observation of a handed-over frame; raises only on
    /// recurring lateness, by the most a late frame missed its due time by.
    /// A frame counts as late only if it reached the plugin too late to be
    /// decoded by its due time: a decoder or libobs falling behind for a
    /// moment hands frames over late that no delay would have helped.
    pub fn note(&mut self, a: FrameArrival) -> Option<DelayRaise> {
        let raise = self.expire(a.now, a.offset_ns, a.tick_ns);
        let due_offset_ns = a.offset_ns + self.delay_ns(a.offset_ns) as i64;
        let arrived_ns = a.received.offset_from_pts(a.pts) + a.tick_ns as i64;
        if arrived_ns > due_offset_ns {
            let arrival = (a.received, a.pts);
            let w = self.late_window.get_or_insert(LateWindow {
                since: a.now,
                first: arrival,
                last: arrival,
                frames: 0,
                worst_ns: i64::MIN,
            });
            w.last = arrival;
            w.frames += 1;
            w.worst_ns = w.worst_ns.max(a.now.offset_from_pts(a.pts));
        }
        raise
    }

    /// Close and judge an elapsed late-frame window.
    pub fn expire(&mut self, now: ObsNs, offset_ns: i64, tick_ns: u64) -> Option<DelayRaise> {
        let w = self.late_window?;
        if now.saturating_sub(w.since) < self.window_ns {
            return None;
        }
        self.late_window = None;
        w.recurring(self.window_ns, self.min_frames)
            .then(|| self.raise_to(w.worst_ns, offset_ns, tick_ns, w.frames))
            .flatten()
    }

    /// Record arrival margin of a handed-over frame; starts a relax once a
    /// full continuous relax window needed strictly less floor.
    pub fn note_arrival(&mut self, a: FrameArrival) -> Option<DelayRelax> {
        if matches!(self.floor, DelayFloor::None) {
            return None;
        }
        let tick = a.tick_ns as i64;
        let need_ns = a.received.offset_from_pts(a.pts) + tick;
        if let DelayFloor::Slewing {
            floor_ns,
            to_ns,
            at,
        } = self.floor
        {
            let keep_ns = need_ns + tick;
            self.floor = if keep_ns >= floor_ns {
                DelayFloor::Steady { floor_ns }
            } else {
                DelayFloor::Slewing {
                    floor_ns,
                    to_ns: to_ns.max(keep_ns),
                    at,
                }
            };
        }

        if self.needs.push(a.now, need_ns) != SpanStatus::Ready {
            return None;
        }
        let to_ns = self.needs.high()? + tick;
        let from_ns = self.delay_ns(a.offset_ns);
        let target_ns = to_ns
            .saturating_sub(a.offset_ns)
            .clamp(0, self.max_ns as i64) as u64;
        let jump = from_ns.saturating_sub(target_ns) >= self.jump_min_ns;
        match self.floor {
            DelayFloor::None => None,
            DelayFloor::Slewing { .. } if jump => Some(self.jump(a, to_ns, from_ns, target_ns)),
            DelayFloor::Slewing {
                floor_ns,
                to_ns: slewing_to_ns,
                at,
            } => {
                self.floor = DelayFloor::Slewing {
                    floor_ns,
                    to_ns: to_ns.min(slewing_to_ns),
                    at,
                };
                None
            }
            DelayFloor::Steady { floor_ns }
                if floor_ns <= to_ns.saturating_add(self.relax_min_ns as i64) =>
            {
                None
            }
            DelayFloor::Steady { .. } if jump => Some(self.jump(a, to_ns, from_ns, target_ns)),
            DelayFloor::Steady { floor_ns } => {
                self.floor = DelayFloor::Slewing {
                    floor_ns,
                    to_ns,
                    at: a.now,
                };
                Some(DelayRelax {
                    from_ns,
                    to_ns: target_ns,
                    pace: RelaxPace::Slew,
                })
            }
        }
    }

    /// Drop the floor to `floor_ns` at once; the frames it held are stale.
    fn jump(&mut self, a: FrameArrival, floor_ns: i64, from_ns: u64, to_ns: u64) -> DelayRelax {
        self.floor = DelayFloor::Steady { floor_ns };
        self.late_window = None;
        let due_now_ns = a.offset_ns + to_ns as i64 + a.tick_ns as i64;
        self.stale_before = Some(PtsNs(a.now.offset_from_pts(PtsNs(due_now_ns))));
        DelayRelax {
            from_ns,
            to_ns,
            pace: RelaxPace::Jump,
        }
    }

    /// Advance an active relax slew to `now` at `rate`.
    pub fn ramp(&mut self, now: ObsNs, rate: f64, offset_ns: i64) -> Option<RampStep> {
        let DelayFloor::Slewing {
            floor_ns,
            to_ns,
            at,
        } = self.floor
        else {
            return None;
        };
        let before_ns = self.delay_ns(offset_ns);
        let start_ns = floor_ns.min(offset_ns.saturating_add(self.max_ns as i64));
        let mut next_ns = if to_ns >= start_ns {
            to_ns
        } else {
            let step_ns = (now.saturating_sub(at) as f64 * rate.max(0.0)) as i64;
            (start_ns - step_ns).max(to_ns)
        };
        if next_ns <= offset_ns {
            next_ns = to_ns;
        }
        let done = next_ns <= to_ns;
        self.floor = if done {
            DelayFloor::Steady { floor_ns: next_ns }
        } else {
            DelayFloor::Slewing {
                floor_ns: next_ns,
                to_ns,
                at: now,
            }
        };
        let delay_ns = self.delay_ns(offset_ns);
        (delay_ns < before_ns || done).then_some(RampStep { delay_ns, done })
    }

    fn raise_to(
        &mut self,
        need_ns: i64,
        offset_ns: i64,
        tick_ns: u64,
        frames: u32,
    ) -> Option<DelayRaise> {
        let shortfall = need_ns.saturating_sub(offset_ns);
        if shortfall <= 0 {
            return None;
        }
        let wanted_ns = if tick_ns == 0 {
            shortfall as u64
        } else {
            (shortfall as u64).div_ceil(tick_ns) * tick_ns
        };
        let to_ns = wanted_ns.min(self.max_ns);
        let from_ns = self.delay_ns(offset_ns);
        if to_ns <= from_ns {
            return None;
        }
        self.floor = DelayFloor::Steady {
            floor_ns: offset_ns + to_ns as i64,
        };
        self.forget_needs();
        Some(DelayRaise {
            from_ns,
            to_ns,
            frames,
            capped: wanted_ns > self.max_ns,
        })
    }

    fn forget_needs(&mut self) {
        self.needs.clear();
        if let DelayFloor::Slewing { floor_ns, .. } = self.floor {
            self.floor = DelayFloor::Steady { floor_ns };
        }
    }
}

impl Default for VideoDelay {
    fn default() -> Self {
        Self::new(
            consts::VIDEO_DELAY_MAX_MS * 1_000_000,
            consts::VIDEO_DELAY_WINDOW_MS * 1_000_000,
            consts::VIDEO_DELAY_MIN_FRAMES,
        )
    }
}

// ── AudioHold & AudioBursts ──

const RAISE_WINDOW_NS: u64 = consts::AUDIO_HOLD_RAISE_WINDOW_MS * 1_000_000;
const RELAX_WINDOW_NS: u64 = consts::AUDIO_HOLD_RELAX_WINDOW_MS * 1_000_000;
const BURST_WINDOW_NS: u64 = consts::AUDIO_BURST_WINDOW_MS * 1_000_000;

/// Uncovered part of `skew_ms` plus `margin_ms`, clamped to `[0, max_ms]`.
pub fn hold_ms(skew_ms: i64, covered_ms: i32, margin_ms: i32, max_ms: i32) -> i32 {
    (skew_ms + i64::from(margin_ms) - i64::from(covered_ms)).clamp(0, i64::from(max_ms)) as i32
}

/// What one video packet gives the audio hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkewSample {
    /// The video DTS started a new timeline: readings from the old one no
    /// longer describe the sender.
    NewVideoTimeline,
    /// No reading: no audio yet, or the two streams are on different timelines.
    Skip,
    /// How far the video DTS lies behind the newest audio PTS (ns).
    Reading(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Audio,
    Video,
}

/// One stream has started a new timeline and the other has not followed yet.
#[derive(Debug, Clone, Copy)]
struct Crossing {
    stream: Stream,
    /// The first video DTS paired since.
    since: Option<PtsNs>,
}

/// Pairs each video DTS with the newest audio PTS, and only while both streams
/// are on the same timeline.
///
/// A new sender on a live connection, or a sender that restarts, starts both
/// streams over, and in mux order one of them crosses first. Until the other
/// follows, the pair compares two timelines: a reading of hours would ask for
/// the full hold, and one of a second, from a new sender whose timeline starts
/// just behind the old one, would raise it by that second for nothing (#51).
/// So a stream that starts a new timeline holds readings back until the other
/// has too. A stream starts one when its timestamps jump back by
/// [`consts::SMALL_GAP_MS`] or more, or either way by [`consts::LARGE_GAP_MS`]
/// or more: the rule PTS repair applies to audio. A stream can also jump
/// alone (a long audio outage that PTS repair resets on), so readings come
/// back once `LARGE_GAP_MS` of video has passed with the two streams within
/// that gap of each other.
#[derive(Debug, Default)]
pub struct SkewPairing {
    last_dts: Option<PtsNs>,
    crossing: Option<Crossing>,
}

impl SkewPairing {
    /// Forget everything (new connection).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Audio started a new timeline (PTS repair reset).
    pub fn audio_restarted(&mut self) {
        self.crossed(Stream::Audio);
    }

    /// Pair a video packet's `dts` with the newest decoded audio PTS.
    pub fn sample(&mut self, dts: PtsNs, audio_pts: Option<PtsNs>) -> SkewSample {
        let large_ns = i64::from(consts::LARGE_GAP_MS) * 1_000_000;
        let small_ns = i64::from(consts::SMALL_GAP_MS) * 1_000_000;
        if let Some(last) = self.last_dts.replace(dts) {
            let step_ns = dts.delta_ns(last);
            if step_ns <= -small_ns || step_ns >= large_ns {
                self.crossed(Stream::Video);
                return SkewSample::NewVideoTimeline;
            }
        }
        let Some(audio_pts) = audio_pts else {
            return SkewSample::Skip;
        };
        let reading = audio_pts.delta_ns(dts);
        if let Some(crossing) = &mut self.crossing {
            let since = *crossing.since.get_or_insert(dts);
            if dts.delta_ns(since) < large_ns || reading.abs() >= large_ns {
                return SkewSample::Skip;
            }
            self.crossing = None;
        }
        SkewSample::Reading(reading)
    }

    fn crossed(&mut self, stream: Stream) {
        self.crossing = match self.crossing {
            Some(other) if other.stream != stream => None,
            _ => Some(Crossing {
                stream,
                since: None,
            }),
        };
    }
}

/// A hold transition to apply and log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldChange {
    /// Previous hold (ms).
    pub from_ms: i32,
    /// New hold (ms).
    pub to_ms: i32,
    /// Underlying skew or burst-span reading (ms).
    pub reading_ms: i64,
    /// Reading exceeded `AUDIO_HOLD_MAX_MS`.
    pub capped: bool,
}

/// Sustained-raise / slow-relax hysteresis tracker over skew or burst readings.
#[derive(Debug)]
pub struct AudioHold {
    first: Option<ObsNs>,
    lowest: WindowExtreme,
    highest: WindowExtreme,
}

impl AudioHold {
    /// Forget every reading.
    pub fn reset(&mut self) {
        self.first = None;
        self.lowest.clear();
        self.highest.clear();
    }

    /// Whether any reading has been taken since the last reset.
    pub fn measured(&self) -> bool {
        self.first.is_some()
    }

    /// Record a reading (ns) at `now`.
    pub fn observe(&mut self, now: ObsNs, reading_ns: i64) {
        self.first.get_or_insert(now);
        self.lowest.push(now, reading_ns);
        self.highest.push(now, reading_ns);
    }

    /// Pre-prime sizing: raise only, based on the worst reading so far.
    pub fn before_prime(&self, current_ms: i32, covered_ms: i32) -> Option<HoldChange> {
        Self::sized(self.highest.value()?, current_ms, covered_ms).filter(|c| c.to_ms > current_ms)
    }

    /// Post-prime regulation: raise on sustained skew, release on sustained calm.
    pub fn regulate(&self, now: ObsNs, current_ms: i32, covered_ms: i32) -> Option<HoldChange> {
        let elapsed = now.saturating_sub(self.first?);
        if elapsed >= RAISE_WINDOW_NS
            && let Some(c) = self
                .lowest
                .value()
                .and_then(|v| Self::sized(v, current_ms, covered_ms))
            && c.to_ms >= current_ms + consts::AUDIO_HOLD_RAISE_MIN_MS
        {
            return Some(c);
        }
        if elapsed >= RELAX_WINDOW_NS
            && let Some(c) = self
                .highest
                .value()
                .and_then(|v| Self::sized(v, current_ms, covered_ms))
            && c.to_ms + consts::AUDIO_HOLD_RELAX_MIN_MS < current_ms
        {
            return Some(c);
        }
        None
    }

    fn sized(reading_ns: i64, current_ms: i32, covered_ms: i32) -> Option<HoldChange> {
        let reading_ms = reading_ns / 1_000_000;
        let to_ms = hold_ms(
            reading_ms,
            covered_ms,
            consts::AUDIO_HOLD_MARGIN_MS,
            consts::AUDIO_HOLD_MAX_MS,
        );
        let wanted = reading_ms + i64::from(consts::AUDIO_HOLD_MARGIN_MS) - i64::from(covered_ms);
        (to_ms != current_ms).then_some(HoldChange {
            from_ms: current_ms,
            to_ms,
            reading_ms,
            capped: wanted > i64::from(consts::AUDIO_HOLD_MAX_MS),
        })
    }
}

impl Default for AudioHold {
    fn default() -> Self {
        Self {
            first: None,
            lowest: WindowExtreme::new(RAISE_WINDOW_NS, Extreme::Lowest),
            highest: WindowExtreme::new(RELAX_WINDOW_NS, Extreme::Highest),
        }
    }
}

/// Measures audio arrival burstiness (`max(arrival - PTS) - min(arrival - PTS)`)
/// and feeds it through an [`AudioHold`] hysteresis filter.
#[derive(Debug)]
pub struct AudioBursts {
    window: TimedSpan,
    readings: AudioHold,
}

impl AudioBursts {
    /// Forget every reading.
    pub fn reset(&mut self) {
        self.window.clear();
        self.readings.reset();
    }

    /// Record an audio frame stamped `pts` arriving at `received`.
    pub fn observe(&mut self, received: ObsNs, pts: PtsNs) {
        match self.window.push(received, received.offset_from_pts(pts)) {
            SpanStatus::ResetByGap => self.readings.reset(),
            SpanStatus::Warming => {}
            SpanStatus::Ready => {
                if let Some(spread) = self.window.spread() {
                    self.readings.observe(received, spread);
                }
            }
        }
    }

    /// Pre-prime hold decision over burst spans.
    pub fn before_prime(&self, current_ms: i32, covered_ms: i32) -> Option<HoldChange> {
        self.readings.before_prime(current_ms, covered_ms)
    }

    /// Post-prime hold decision over burst spans.
    pub fn regulate(&self, now: ObsNs, current_ms: i32, covered_ms: i32) -> Option<HoldChange> {
        self.readings.regulate(now, current_ms, covered_ms)
    }
}

impl Default for AudioBursts {
    fn default() -> Self {
        Self {
            window: TimedSpan::min_max(BURST_WINDOW_NS, BURST_WINDOW_NS),
            readings: AudioHold::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const FRAME: u64 = 33_333_333;
    const TICK: u64 = 16_666_667;

    #[test]
    fn arrival_floor_distinguishes_catchup_from_live() {
        let mut f = ArrivalFloor::default();
        let t0 = ObsNs(10_000 * MS);
        let mut now = t0;
        for i in 0..39u64 {
            now = t0.add_ns(i * FRAME / 4);
            f.note(now, PtsNs((i * FRAME) as i64));
            assert!(!f.live(now));
        }
        let mut live = false;
        for i in 39..60u64 {
            now = now.add_ns(FRAME);
            f.note(now, PtsNs((i * FRAME) as i64));
            live |= f.live(now);
        }
        assert!(live);
    }

    #[test]
    fn video_delay_raises_and_slews_back() {
        let mut d = VideoDelay::default();
        let o = -7_000 * MS as i64;
        let pts = PtsNs(10_000 * MS as i64);
        // Arrives 200 ms after undelayed due time -> immediate pre-anchor raise.
        let r = d
            .before_anchor(pts.with_offset(o).add_ns(200 * MS), pts, o, TICK)
            .unwrap();
        assert!(r.to_ns >= 200 * MS);

        // Clean frames over the relax window start a slew down.
        let mut now = ObsNs(20_000 * MS);
        let mut relaxed = None;
        for i in 0..400u64 {
            now = now.add_ns(FRAME);
            let p = pts.add_ns((i * FRAME) as i64);
            if let Some(rel) = d.note_arrival(FrameArrival {
                now,
                received: p.with_offset(o).sub_ns(50 * MS),
                pts: p,
                offset_ns: o,
                tick_ns: TICK,
            }) {
                relaxed = Some(rel);
                break;
            }
        }
        assert!(relaxed.is_some());
        let step = d.ramp(now.add_ns(10_000 * MS), 0.05, o).unwrap();
        assert!(step.done);
        assert_eq!(step.delay_ns, 0);
    }

    #[test]
    fn video_delay_reads_a_backlog_as_no_lateness() {
        let at = |ms: u64| ObsNs(ms * MS);
        let pts = |i: u64| PtsNs((7_000 * MS + i * TICK) as i64);

        // Three seconds of frames reach the plugin at once and take the
        // decoder 1.4 s to work through: handed over late across the window.
        let mut d = VideoDelay::default();
        for i in 0..180 {
            let raise = d.note(FrameArrival {
                now: at(10_000).add_ns(i * 8 * MS),
                received: at(10_000),
                pts: pts(i),
                offset_ns: 0,
                tick_ns: TICK,
            });
            assert_eq!(raise, None);
        }
        assert_eq!(d.expire(at(15_000), 0, TICK), None);

        // The same lateness at the sender's own pace is video running late.
        let mut d = VideoDelay::default();
        let mut raised = None;
        for i in 0..120 {
            let received = at(10_000).add_ns(i * TICK);
            raised = raised.or(d.note(FrameArrival {
                now: received,
                received,
                pts: pts(i),
                offset_ns: 0,
                tick_ns: TICK,
            }));
        }
        assert!(raised.is_some_and(|r| r.to_ns >= 3_000 * MS), "{raised:?}");
    }

    #[test]
    fn audio_hold_raises_and_releases_with_hysteresis() {
        let mut h = AudioHold::default();
        let mut t = ObsNs(0);
        for _ in 0..100 {
            t = t.add_ns(FRAME);
            h.observe(t, 400 * MS as i64);
        }
        let raised = h.regulate(t, 0, 200).unwrap();
        assert_eq!(raised.to_ms, 300);

        let mut released = None;
        for _ in 0..400 {
            t = t.add_ns(FRAME);
            h.observe(t, 150 * MS as i64);
            if let Some(c) = h.regulate(t, 300, 200) {
                released = Some(c);
                break;
            }
        }
        assert_eq!(released.unwrap().to_ms, 50);
    }

    #[test]
    fn wait_gate_transitions_cleanly() {
        let mut gate = WaitGate::Idle;
        assert_eq!(gate.poll(ObsNs(100), 50, false), WaitStatus::Wait);
        assert_eq!(gate.poll(ObsNs(149), 50, false), WaitStatus::Wait);
        assert_eq!(gate.poll(ObsNs(150), 50, false), WaitStatus::TimedOut);
        assert_eq!(gate.poll(ObsNs(200), 50, false), WaitStatus::Ready);
    }

    const OLD: i64 = 96_116_000 * MS as i64;
    const NEW: i64 = 23_848_000 * MS as i64;

    #[test]
    fn skew_pairing_reads_video_behind_audio() {
        let mut p = SkewPairing::default();
        assert_eq!(p.sample(PtsNs(OLD), None), SkewSample::Skip);
        assert_eq!(
            p.sample(PtsNs(OLD), Some(PtsNs(OLD + 3000 * MS as i64))),
            SkewSample::Reading(3000 * MS as i64),
            "a large skew on one timeline is a reading, not a break"
        );
    }

    #[test]
    fn skew_pairing_skips_video_ahead_on_a_new_timeline_until_audio_follows() {
        let mut p = SkewPairing::default();
        let old_audio = Some(PtsNs(OLD));
        assert!(matches!(
            p.sample(PtsNs(OLD), old_audio),
            SkewSample::Reading(0)
        ));

        assert_eq!(
            p.sample(PtsNs(NEW), old_audio),
            SkewSample::NewVideoTimeline
        );
        assert_eq!(
            p.sample(PtsNs(NEW + 20 * MS as i64), old_audio),
            SkewSample::Skip
        );

        p.audio_restarted();
        let new_audio = Some(PtsNs(NEW + 3040 * MS as i64));
        assert_eq!(
            p.sample(PtsNs(NEW + 40 * MS as i64), new_audio),
            SkewSample::Reading(3000 * MS as i64),
            "once both crossed, a sender's own large skew reads again"
        );
    }

    #[test]
    fn skew_pairing_skips_old_video_behind_audio_on_a_new_timeline() {
        let mut p = SkewPairing::default();
        assert!(matches!(
            p.sample(PtsNs(OLD), Some(PtsNs(OLD))),
            SkewSample::Reading(0)
        ));

        p.audio_restarted();
        assert_eq!(
            p.sample(PtsNs(OLD + 20 * MS as i64), Some(PtsNs(NEW))),
            SkewSample::Skip
        );
        assert_eq!(
            p.sample(PtsNs(NEW), Some(PtsNs(NEW))),
            SkewSample::NewVideoTimeline
        );
        assert_eq!(
            p.sample(
                PtsNs(NEW + 20 * MS as i64),
                Some(PtsNs(NEW + 20 * MS as i64))
            ),
            SkewSample::Reading(0)
        );
    }

    #[test]
    fn skew_pairing_resumes_when_one_stream_jumps_alone() {
        let mut p = SkewPairing::default();
        assert!(matches!(
            p.sample(PtsNs(OLD), Some(PtsNs(OLD))),
            SkewSample::Reading(0)
        ));

        // A long audio outage: PTS repair resets, video stays on its timeline.
        p.audio_restarted();
        let at = |ms: i64| PtsNs(OLD + ms * MS as i64);
        assert_eq!(p.sample(at(20), Some(at(60))), SkewSample::Skip);
        assert_eq!(p.sample(at(1990), Some(at(2030))), SkewSample::Skip);
        assert_eq!(
            p.sample(at(2020), Some(at(2060))),
            SkewSample::Reading(40 * MS as i64),
            "readings come back once the video has run on for the large gap"
        );
    }

    #[test]
    fn skew_pairing_skips_a_new_timeline_just_behind_the_old_one() {
        let mut p = SkewPairing::default();
        let at = |ms: i64| PtsNs(OLD + ms * MS as i64);
        assert!(matches!(
            p.sample(at(0), Some(at(0))),
            SkewSample::Reading(0)
        ));

        // The new sender's video, a second behind, crosses before its audio.
        assert_eq!(
            p.sample(at(-1000), Some(at(0))),
            SkewSample::NewVideoTimeline
        );
        assert_eq!(
            p.sample(at(-980), Some(at(20))),
            SkewSample::Skip,
            "a second between two senders is not a skew"
        );

        p.audio_restarted();
        assert_eq!(
            p.sample(at(-960), Some(at(-940))),
            SkewSample::Reading(20 * MS as i64)
        );
    }
}

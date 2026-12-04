//! Video pacing queue: decoded frames in system memory waiting for their due
//! time, bounded by frame count and bytes, with due times re-derived from the
//! live audio playout offset.

use std::collections::VecDeque;

use crate::consts;

/// Decision for the head frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueVerdict {
    /// Emit now (due, or within slack).
    Emit,
    /// Emit now although not due: a ceiling is binding (counted as overflow).
    EmitEarly,
    /// Sleep this many nanoseconds (capped by the caller).
    Wait(u64),
}

/// The queue.
#[derive(Debug)]
pub struct PacingQueue<F> {
    entries: VecDeque<Entry<F>>,
    bytes: usize,
    peak: usize,
    overflows: u64,
    max_frames: usize,
    max_bytes: usize,
    lead_ns: i64,
}

#[derive(Debug)]
struct Entry<F> {
    frame: F,
    pts_ns: i64,
    due_ns: u64,
    bytes: usize,
}

impl<F> PacingQueue<F> {
    /// Empty queue holding `lead_ns` of media, under hard ceilings of
    /// `max_frames` and `max_bytes`.
    ///
    /// `lead_ns` is the *soft* bound: how far ahead of display the caller
    /// decodes. Reaching it is normal and means "stop decoding for now".
    /// `max_frames` / `max_bytes` are the *hard* bound on memory; reaching one
    /// means pacing has failed and frames go out early
    /// ([`DueVerdict::EmitEarly`], counted).
    pub fn new(lead_ns: i64, max_frames: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            peak: 0,
            overflows: 0,
            max_frames,
            max_bytes,
            lead_ns,
        }
    }

    /// Whether the caller should decode another frame: the queue holds less
    /// than its lead and is under both hard ceilings.
    pub fn has_room(&self) -> bool {
        self.span_ns() < self.lead_ns && !self.at_hard_ceiling()
    }

    /// Media time between the oldest and newest queued frame.
    pub fn span_ns(&self) -> i64 {
        match (self.entries.front(), self.entries.back()) {
            (Some(front), Some(back)) => (back.pts_ns - front.pts_ns).max(0),
            _ => 0,
        }
    }

    /// At a memory ceiling: pacing cannot hold what it has been given.
    fn at_hard_ceiling(&self) -> bool {
        self.entries.len() >= self.max_frames || self.bytes >= self.max_bytes
    }

    /// Append a frame with its stream PTS in nanoseconds, the bytes it holds
    /// and its current due time.
    pub fn push(&mut self, frame: F, pts_ns: i64, bytes: usize, due_ns: u64) {
        let entry = Entry {
            frame,
            pts_ns,
            bytes,
            due_ns,
        };
        self.bytes += entry.bytes;
        self.entries.push_back(entry);
        if self.entries.len() > self.peak {
            self.peak = self.entries.len();
        }
    }

    /// Drop every queued frame when a frame stamped `pts_ns` starts a new
    /// timeline: it lies [`consts::LARGE_GAP_MS`] or more behind the newest
    /// queued frame. Returns how many frames went.
    ///
    /// The queue is first in, first out, which holds only while PTS rises.
    /// Across a backward jump (a new sender on the same connection, or a
    /// sender that restarted) the old timeline's frames stay ahead of the new
    /// one's, and rescheduled against the new timeline's playout offset they
    /// come due as far in the future as the jump was long. Until then they
    /// hold up every frame behind them, so the picture freezes for as long as
    /// the old sender had been streaming. A smaller step back is reordering
    /// or timestamp wobble, and costs at most that step.
    pub fn drop_older_timeline(&mut self, pts_ns: i64) -> usize {
        let Some(newest) = self.entries.back() else {
            return 0;
        };
        if newest.pts_ns - pts_ns < i64::from(consts::LARGE_GAP_MS) * 1_000_000 {
            return 0;
        }
        self.drain().len()
    }

    /// Re-derive every due time: `due = map(pts, frame)`. The frame is
    /// passed so the caller can keep its own scheduling state on it.
    ///
    /// Rescheduling against one offset per cycle preserves the spacing
    /// between frames and moves the whole queue with the audio it is mapped
    /// to, so video follows a latency change instead of trailing it for the
    /// depth of the queue.
    pub fn reschedule(&mut self, mut map: impl FnMut(i64, &mut F) -> u64) {
        for entry in &mut self.entries {
            entry.due_ns = map(entry.pts_ns, &mut entry.frame);
        }
    }

    /// Head frame verdict at `now_ns`.
    ///
    /// Over the ceilings the head goes out early rather than being dropped,
    /// since early video beats a hole in the picture. A cycle spent over a
    /// ceiling counts an overflow even if the head was due anyway.
    /// `slack_ns` is how early a frame may go out: the emit slack plus the
    /// delivery lead (see [`crate::consts::VIDEO_PACING_LEAD_TICKS`]). The
    /// caller samples it per cycle, because the canvas frame rate can change
    /// while the source runs.
    /// `allow_early` is false while the caller still needs a frame at its exact
    /// due time (the one that re-anchors libobs's play head). Emitting that one
    /// early would anchor the whole connection early, so a hard ceiling waits
    /// instead of overflowing.
    pub fn due_now(&mut self, now_ns: u64, slack_ns: i64, allow_early: bool) -> Option<DueVerdict> {
        let due_ns = self.entries.front()?.due_ns;
        // Only a *hard* ceiling forces a frame out early. Sitting at the decode
        // lead is the normal steady state and must not.
        let over = self.at_hard_ceiling() && allow_early;
        let delta = due_ns as i64 - now_ns as i64;

        if !over && delta > slack_ns {
            return Some(DueVerdict::Wait(delta as u64));
        }
        if over {
            self.overflows += 1;
            return Some(DueVerdict::EmitEarly);
        }
        Some(DueVerdict::Emit)
    }

    /// Due time of the head frame, for the caller's sleep computation.
    pub fn next_due(&self) -> Option<u64> {
        self.entries.front().map(|e| e.due_ns)
    }

    /// The head frame itself, for the caller's per-frame bookkeeping before
    /// it decides whether to pop it.
    pub fn head(&self) -> Option<&F> {
        self.entries.front().map(|e| &e.frame)
    }

    /// Pop the head.
    pub fn pop(&mut self) -> Option<F> {
        let entry = self.entries.pop_front()?;
        self.bytes -= entry.bytes;
        Some(entry.frame)
    }

    /// Drain everything (clear / exit).
    pub fn drain(&mut self) -> Vec<F> {
        self.bytes = 0;
        self.entries.drain(..).map(|e| e.frame).collect()
    }

    /// Frames queued.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes queued.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// High-water mark of frames queued.
    pub fn peak(&self) -> usize {
        self.peak
    }

    /// Frames emitted early because a ceiling bound.
    pub fn overflows(&self) -> u64 {
        self.overflows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1080p NV12 frame's worth of bytes.
    const FRAME_BYTES: usize = 1920 * 1080 * 3 / 2;

    #[derive(Debug, PartialEq, Eq)]
    struct TestFrame {
        pts_ns: i64,
        bytes: usize,
    }

    fn frame(pts_ns: i64) -> TestFrame {
        TestFrame {
            pts_ns,
            bytes: FRAME_BYTES,
        }
    }

    fn push(q: &mut PacingQueue<TestFrame>, frame: TestFrame, due_ns: u64) {
        let (pts_ns, bytes) = (frame.pts_ns, frame.bytes);
        q.push(frame, pts_ns, bytes, due_ns);
    }

    fn queue() -> PacingQueue<TestFrame> {
        PacingQueue::new(
            i64::MAX,
            consts::VIDEO_PACING_MAX_FRAMES,
            consts::VIDEO_PACING_MAX_BYTES,
        )
    }

    #[test]
    fn frame_ceiling_bounds_the_queue() {
        let mut q = PacingQueue::new(i64::MAX, consts::VIDEO_PACING_MAX_FRAMES, usize::MAX);
        for i in 0..consts::VIDEO_PACING_MAX_FRAMES {
            assert!(q.has_room(), "room at {i}");
            push(&mut q, frame(i as i64), 0);
        }
        assert!(!q.has_room());
        assert_eq!(q.len(), consts::VIDEO_PACING_MAX_FRAMES);
    }

    #[test]
    fn byte_ceiling_bounds_the_queue() {
        let mut q = PacingQueue::new(i64::MAX, usize::MAX, consts::VIDEO_PACING_MAX_BYTES);
        let mut pushed = 0;
        while q.has_room() {
            push(&mut q, frame(pushed), 0);
            pushed += 1;
        }
        // 1 GiB of 1080p NV12 is ~345 frames, well inside the frame ceiling.
        assert!(q.bytes() >= consts::VIDEO_PACING_MAX_BYTES);
        assert_eq!(q.bytes(), pushed as usize * FRAME_BYTES);
        assert!(pushed < consts::VIDEO_PACING_MAX_FRAMES as i64);
    }

    #[test]
    fn bytes_track_push_and_pop() {
        let mut q = queue();
        push(&mut q, frame(0), 0);
        push(&mut q, frame(1), 0);
        assert_eq!(q.bytes(), 2 * FRAME_BYTES);
        assert_eq!(q.pop().unwrap().pts_ns, 0, "frames come back in push order");
        assert_eq!(q.bytes(), FRAME_BYTES);
        assert_eq!(q.pop().unwrap().pts_ns, 1);
        assert_eq!(q.bytes(), 0);
        assert!(q.is_empty());
        assert_eq!(q.pop(), None);
    }

    /// A 30fps frame interval.
    const FRAME_NS: i64 = 33_333_333;

    #[test]
    fn a_jump_back_to_a_new_timeline_drops_the_old_one() {
        let mut q = queue();
        // The first sender, eight seconds in.
        let old = 8_000_000_000;
        for i in 0..9 {
            push(&mut q, frame(old + i * FRAME_NS), 0);
        }

        assert_eq!(q.drop_older_timeline(1_400_000_000), 9);
        assert!(q.is_empty());
        assert_eq!(q.bytes(), 0);
    }

    #[test]
    fn a_small_step_back_keeps_the_queue() {
        let mut q = queue();
        for i in 0..9 {
            push(&mut q, frame(10_000_000_000 + i * FRAME_NS), 0);
        }
        let newest = 10_000_000_000 + 8 * FRAME_NS;
        let just_short = newest - i64::from(consts::LARGE_GAP_MS) * 1_000_000 + 1;

        // Reordering, and anything short of the reset threshold.
        assert_eq!(q.drop_older_timeline(newest - 3 * FRAME_NS), 0);
        assert_eq!(q.drop_older_timeline(just_short), 0);
        // Forward, however far: a stall, whose frames still play.
        assert_eq!(q.drop_older_timeline(newest + 60_000_000_000), 0);
        assert_eq!(q.len(), 9);

        assert_eq!(q.drop_older_timeline(just_short - 1), 9);
    }

    #[test]
    fn an_empty_queue_has_no_timeline_to_drop() {
        let mut q = queue();
        assert_eq!(q.drop_older_timeline(0), 0);
    }

    #[test]
    fn reschedule_shifts_the_queue_and_preserves_spacing() {
        let mut q = queue();
        for i in 0..5 {
            push(&mut q, frame(i * 16_000_000), 1_000 + i as u64 * 16_000_000);
        }

        // The offset the audio side publishes moves by +250 ms.
        q.reschedule(|pts, _| (pts + 250_000_000) as u64);
        let dues: Vec<u64> = q.entries.iter().map(|e| e.due_ns).collect();
        assert_eq!(dues[0], 250_000_000);
        for w in dues.windows(2) {
            assert_eq!(w[1] - w[0], 16_000_000, "spacing follows the PTS deltas");
        }

        // And back the other way: every due time is re-derived, not adjusted.
        q.reschedule(|pts, _| (pts + 100_000_000) as u64);
        assert_eq!(q.next_due(), Some(100_000_000));
    }

    #[test]
    fn empty_queue_has_no_verdict() {
        let mut q = queue();
        assert_eq!(q.due_now(1_000, consts::VIDEO_PACING_SLACK_NS, true), None);
        assert_eq!(q.next_due(), None);
    }

    #[test]
    fn a_frame_in_the_future_waits() {
        let mut q = queue();
        push(&mut q, frame(0), 100_000_000);
        assert_eq!(
            q.due_now(50_000_000, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Wait(50_000_000))
        );
        assert_eq!(q.overflows(), 0);
    }

    #[test]
    fn slack_emits_rather_than_sleeping_again() {
        let mut q = queue();
        push(&mut q, frame(0), 100_000_000);

        // Exactly one slack unit out: emit.
        let now = 100_000_000 - consts::VIDEO_PACING_SLACK_NS as u64;
        assert_eq!(
            q.due_now(now, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Emit)
        );
        // One nanosecond further out: sleep.
        assert_eq!(
            q.due_now(now - 1, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Wait(1_000_001))
        );
    }

    #[test]
    fn a_due_or_late_frame_emits() {
        let mut q = queue();
        push(&mut q, frame(0), 100_000_000);
        assert_eq!(
            q.due_now(100_000_000, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Emit)
        );
        assert_eq!(
            q.due_now(500_000_000, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Emit)
        );
        assert_eq!(q.overflows(), 0);
    }

    #[test]
    fn over_the_hard_ceiling_emits_early_and_counts_an_overflow() {
        let mut q = PacingQueue::new(i64::MAX, 2, usize::MAX);
        push(&mut q, frame(0), 1_000_000_000);
        push(&mut q, frame(1), 1_016_000_000);
        assert!(!q.has_room());

        // Not remotely due, but a memory ceiling binds.
        assert_eq!(
            q.due_now(0, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::EmitEarly)
        );
        assert_eq!(q.overflows(), 1);
        q.pop();

        // Back under the ceiling: normal pacing resumes.
        assert_eq!(
            q.due_now(0, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Wait(1_016_000_000))
        );
        assert_eq!(q.overflows(), 1);
    }

    /// While the caller still needs a frame at its exact due time — the one
    /// that re-anchors libobs's play head — a hard ceiling must wait rather
    /// than force the head out early. Anchoring from an early frame runs the
    /// whole connection early by the delivery lead.
    #[test]
    fn a_hard_ceiling_does_not_emit_early_while_early_is_forbidden() {
        let mut q = PacingQueue::new(i64::MAX, 2, usize::MAX);
        push(&mut q, frame(0), 1_000_000_000);
        push(&mut q, frame(1), 1_016_000_000);
        assert!(!q.has_room(), "at the hard ceiling");

        // Allowed: the ceiling forces it out.
        assert_eq!(
            q.due_now(0, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::EmitEarly)
        );
        assert_eq!(q.overflows(), 1);

        // Forbidden: it waits, and nothing is counted as an overflow.
        assert_eq!(
            q.due_now(0, consts::VIDEO_PACING_SLACK_NS, false),
            Some(DueVerdict::Wait(1_000_000_000))
        );
        assert_eq!(q.overflows(), 1);
    }

    /// Holding the decode lead is the normal steady state and must never emit
    /// a frame early; only a memory ceiling does.
    #[test]
    fn reaching_the_decode_lead_stops_intake_without_emitting_early() {
        // 100ms of lead, 30fps frames, no memory ceiling in reach.
        let mut q = PacingQueue::new(100_000_000, usize::MAX, usize::MAX);
        let mut pts = 0;
        while q.has_room() {
            push(&mut q, frame(pts), 1_000_000_000 + pts as u64);
            pts += 33_000_000;
        }
        assert!(q.span_ns() >= 100_000_000, "span {}", q.span_ns());
        assert!(!q.has_room());

        // Full, but nothing is due: it waits, and nothing is counted as an
        // overflow.
        assert!(matches!(
            q.due_now(0, consts::VIDEO_PACING_SLACK_NS, true),
            Some(DueVerdict::Wait(_))
        ));
        assert_eq!(q.overflows(), 0);
    }

    #[test]
    fn the_span_is_the_media_time_held() {
        let mut q = PacingQueue::new(i64::MAX, usize::MAX, usize::MAX);
        assert_eq!(q.span_ns(), 0);
        push(&mut q, frame(1_000), 0);
        assert_eq!(q.span_ns(), 0);
        push(&mut q, frame(34_000_000), 0);
        assert_eq!(q.span_ns(), 33_999_000);
    }

    #[test]
    fn peak_is_a_high_water_mark() {
        let mut q = queue();
        for i in 0..7 {
            push(&mut q, frame(i), 0);
        }
        assert_eq!(q.peak(), 7);
        for _ in 0..7 {
            q.pop();
        }
        assert_eq!(q.len(), 0);
        assert_eq!(q.peak(), 7, "peak survives the drain");
        push(&mut q, frame(99), 0);
        assert_eq!(q.peak(), 7);
    }

    #[test]
    fn drain_returns_every_frame_in_order() {
        let mut q = queue();
        for i in 0..4 {
            push(&mut q, frame(i * 1000), 0);
        }
        let frames = q.drain();
        assert_eq!(
            frames.iter().map(|f| f.pts_ns).collect::<Vec<_>>(),
            vec![0, 1000, 2000, 3000]
        );
        assert!(q.is_empty());
        assert_eq!(q.bytes(), 0);
        assert!(q.has_room());
        assert_eq!(q.drain().len(), 0);
    }
}

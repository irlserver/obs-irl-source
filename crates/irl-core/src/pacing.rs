//! Video pacing queue: decoded frames in system memory waiting for their due
//! time, bounded by decode lead and hard memory ceilings.

use std::collections::VecDeque;

use crate::consts;
use crate::timing::{ObsNs, PtsNs};

/// Decision for the head frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueVerdict {
    /// Emit now (due, or within slack).
    Emit,
    /// Emit early because a hard memory ceiling is binding.
    EmitEarly,
    /// Sleep this many nanoseconds.
    Wait(u64),
}

#[derive(Debug)]
struct Entry<F> {
    frame: F,
    pts: PtsNs,
    due: ObsNs,
    bytes: usize,
}

/// Decoded-frame pacing queue.
#[derive(Debug)]
pub struct PacingQueue<F> {
    entries: VecDeque<Entry<F>>,
    bytes: usize,
    peak: usize,
    max_frames: usize,
    max_bytes: usize,
    lead_ns: i64,
}

impl<F> PacingQueue<F> {
    /// Empty queue holding `lead_ns` of media under hard ceilings.
    pub fn new(lead_ns: i64, max_frames: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            peak: 0,
            max_frames,
            max_bytes,
            lead_ns,
        }
    }

    /// Whether the caller should decode another frame.
    pub fn has_room(&self) -> bool {
        self.span_ns() < self.lead_ns && !self.at_hard_ceiling()
    }

    /// Media duration between oldest and newest queued frame.
    pub fn span_ns(&self) -> i64 {
        match (self.entries.front(), self.entries.back()) {
            (Some(front), Some(back)) => back.pts.delta_ns(front.pts).max(0),
            _ => 0,
        }
    }

    fn at_hard_ceiling(&self) -> bool {
        self.entries.len() >= self.max_frames || self.bytes >= self.max_bytes
    }

    /// Append a frame with its stream PTS, byte size, and initial due time.
    pub fn push(&mut self, frame: F, pts: PtsNs, bytes: usize, due: ObsNs) {
        self.bytes += bytes;
        self.entries.push_back(Entry {
            frame,
            pts,
            due,
            bytes,
        });
        self.peak = self.peak.max(self.entries.len());
    }

    /// Drop queued frames when `pts` jumps back by `>= LARGE_GAP_MS` (new sender).
    pub fn drop_older_timeline(&mut self, pts: PtsNs) -> usize {
        let Some(newest) = self.entries.back() else {
            return 0;
        };
        if newest.pts.delta_ns(pts) < i64::from(consts::LARGE_GAP_MS) * 1_000_000 {
            return 0;
        }
        self.clear()
    }

    /// Re-derive every queued frame's due time from the current offset/floor.
    pub fn reschedule(&mut self, mut map: impl FnMut(PtsNs, &mut F) -> ObsNs) {
        for entry in &mut self.entries {
            entry.due = map(entry.pts, &mut entry.frame);
        }
    }

    /// Head frame verdict at `now`.
    pub fn due_now(&self, now: ObsNs, slack_ns: i64, allow_early: bool) -> Option<DueVerdict> {
        let due = self.entries.front()?.due;
        let over = self.at_hard_ceiling() && allow_early;
        let delta = due.delta_ns(now);
        if !over && delta > slack_ns {
            Some(DueVerdict::Wait(delta as u64))
        } else if over {
            Some(DueVerdict::EmitEarly)
        } else {
            Some(DueVerdict::Emit)
        }
    }

    /// Due time of the head frame.
    pub fn next_due(&self) -> Option<ObsNs> {
        self.entries.front().map(|e| e.due)
    }

    /// Reference to the head frame.
    pub fn head(&self) -> Option<&F> {
        self.entries.front().map(|e| &e.frame)
    }

    /// Pop the head frame.
    pub fn pop(&mut self) -> Option<F> {
        let entry = self.entries.pop_front()?;
        self.bytes -= entry.bytes;
        Some(entry.frame)
    }

    /// Drop all queued frames in place without allocating; returns count dropped.
    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        self.entries.clear();
        self.bytes = 0;
        n
    }

    /// Drain everything.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_timeline_drop_and_due_verdict() {
        let mut q = PacingQueue::new(250_000_000, 4, 400);
        q.push(1, PtsNs(8_000_000_000), 100, ObsNs(1_000_000_000));
        assert_eq!(
            q.due_now(ObsNs(900_000_000), 1_000_000, true),
            Some(DueVerdict::Wait(100_000_000))
        );
        assert_eq!(
            q.due_now(ObsNs(999_500_000), 1_000_000, true),
            Some(DueVerdict::Emit)
        );
        assert_eq!(q.drop_older_timeline(PtsNs(1_000_000_000)), 1);
        assert!(q.is_empty());

        for i in 0..4 {
            q.push(i, PtsNs(i * 10_000_000), 100, ObsNs(5_000_000_000));
        }
        assert!(!q.has_room());
        assert_eq!(q.due_now(ObsNs(0), 0, true), Some(DueVerdict::EmitEarly));
        assert_eq!(
            q.due_now(ObsNs(0), 0, false),
            Some(DueVerdict::Wait(5_000_000_000))
        );
    }
}

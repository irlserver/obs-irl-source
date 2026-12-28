//! Three-tier PTS discontinuity repair.

use crate::{consts, timing};

/// What the caller should do with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtsAction {
    /// Use the PTS as is.
    Pass,
    /// PTS was repaired by interpolation.
    Interpolate,
    /// Insert `duration_ms` of silence before the frame.
    Silence {
        /// Silence to insert (ms).
        duration_ms: i32,
    },
    /// Large gap: full timeline reset.
    Reset,
    /// The frame starts half a frame or more inside audio already taken:
    /// a packet the sender or the link delivered again. Drop it, or the
    /// buffer holds the same audio twice.
    Repeat,
}

/// Result of one evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// Action to take.
    pub action: PtsAction,
    /// The PTS to use (may differ from the input).
    pub corrected_pts: i64,
    /// Magnitude of the gap observed (ms).
    pub gap_ms: i32,
}

#[derive(Debug, Clone, Copy)]
enum SmallGap {
    Idle,
    Counting { gap_ms: i32, streak: i32 },
    Relocking,
}

#[derive(Debug, Clone, Copy)]
struct Timeline {
    last_pts: i64,
    last_duration: i64,
    small_gap: SmallGap,
}

/// Per-stream PTS repair state machine.
#[derive(Debug, Clone)]
pub struct PtsRepair {
    tb_num: i32,
    tb_den: i32,
    small_gap_ms: i32,
    large_gap_ms: i32,
    relock_step: i64,
    state: Option<Timeline>,
}

impl PtsRepair {
    /// Create repair state for a stream time base and gap thresholds (ms).
    pub fn new(small_gap_ms: i32, large_gap_ms: i32, tb_num: i32, tb_den: i32) -> Self {
        let mut repair = Self {
            tb_num,
            tb_den,
            small_gap_ms,
            large_gap_ms,
            relock_step: 1,
            state: None,
        };
        repair.relock_step = repair.ms_to_ts_ceil(consts::PTS_RELOCK_STEP_MS);
        repair
    }

    /// Forget the timeline; the next frame starts a new one.
    pub fn reset(&mut self) {
        self.state = None;
    }

    /// Last known-good `(pts, duration)` in stream time base, or `None` before the first frame.
    pub fn last(&self) -> Option<(i64, i64)> {
        self.state.map(|t| (t.last_pts, t.last_duration))
    }

    /// The stream time base `(num, den)`.
    pub fn time_base(&self) -> (i32, i32) {
        (self.tb_num, self.tb_den)
    }

    /// Judge one frame's `pts` and `duration` (stream time base).
    pub fn evaluate(&mut self, pts: i64, duration: i64) -> Verdict {
        let Some(prev) = self.state else {
            self.state = Some(Timeline {
                last_pts: pts,
                last_duration: duration.max(1),
                small_gap: SmallGap::Idle,
            });
            return Verdict {
                action: PtsAction::Pass,
                corrected_pts: pts,
                gap_ms: 0,
            };
        };

        let next_dur = if duration > 0 {
            duration
        } else {
            prev.last_duration
        };
        let expected = prev.last_pts + prev.last_duration;
        let gap = pts - expected;
        if gap == 0 {
            return self.set_aligned(pts, next_dur, PtsAction::Pass, 0);
        }
        let gap_ms = self.ts_to_ms(gap.abs());

        // Aligned (under 1 ms or within 1 time-base tick, e.g. 44.1 kHz on 90 kHz).
        if gap_ms < 1 || gap.abs() <= 1 {
            return self.set_aligned(pts, next_dur, PtsAction::Pass, gap_ms);
        }

        if gap < 0 {
            return if gap_ms < self.small_gap_ms && -gap * 2 >= prev.last_duration {
                Verdict {
                    action: PtsAction::Repeat,
                    corrected_pts: pts,
                    gap_ms,
                }
            } else if gap_ms < self.small_gap_ms {
                // Small backward wobble: pass through without shifting leading-edge baseline.
                Verdict {
                    action: PtsAction::Pass,
                    corrected_pts: pts,
                    gap_ms,
                }
            } else {
                self.set_aligned(pts, next_dur, PtsAction::Reset, gap_ms)
            };
        }

        if gap_ms < self.small_gap_ms {
            return self.handle_small_forward(prev, pts, next_dur, gap_ms);
        }

        let action = if gap_ms < self.large_gap_ms {
            PtsAction::Silence {
                duration_ms: gap_ms,
            }
        } else {
            PtsAction::Reset
        };
        self.set_aligned(pts, next_dur, action, gap_ms)
    }

    fn handle_small_forward(
        &mut self,
        prev: Timeline,
        pts: i64,
        next_dur: i64,
        gap_ms: i32,
    ) -> Verdict {
        let expected = prev.last_pts + prev.last_duration;
        let gap = pts - expected;
        let step = self.relock_step;
        let next_small_gap = match prev.small_gap {
            SmallGap::Relocking => SmallGap::Relocking,
            SmallGap::Counting {
                gap_ms: prev_gap,
                streak,
            } if (gap_ms - prev_gap).abs() <= consts::PTS_SMALL_GAP_TOLERANCE_MS => {
                if streak + 1 >= consts::PTS_SMALL_GAP_RELOCK_COUNT {
                    SmallGap::Relocking
                } else {
                    SmallGap::Counting {
                        gap_ms,
                        streak: streak + 1,
                    }
                }
            }
            SmallGap::Idle | SmallGap::Counting { .. } => SmallGap::Counting { gap_ms, streak: 1 },
        };

        let (action, corrected_pts, small_gap) = match next_small_gap {
            SmallGap::Relocking if gap <= step => (PtsAction::Pass, pts, SmallGap::Idle),
            SmallGap::Relocking => (PtsAction::Interpolate, expected + step, SmallGap::Relocking),
            other @ (SmallGap::Idle | SmallGap::Counting { .. }) => {
                (PtsAction::Interpolate, expected, other)
            }
        };

        self.state = Some(Timeline {
            last_pts: corrected_pts,
            last_duration: next_dur,
            small_gap,
        });
        Verdict {
            action,
            corrected_pts,
            gap_ms,
        }
    }

    fn set_aligned(&mut self, pts: i64, dur: i64, action: PtsAction, gap_ms: i32) -> Verdict {
        self.state = Some(Timeline {
            last_pts: pts,
            last_duration: dur,
            small_gap: SmallGap::Idle,
        });
        Verdict {
            action,
            corrected_pts: pts,
            gap_ms,
        }
    }

    fn ts_to_ms(&self, ts: i64) -> i32 {
        if self.tb_den <= 0 || self.tb_num <= 0 {
            return 0;
        }
        timing::rescale_q_near(ts, self.tb_num as i64, self.tb_den as i64, 1, 1000)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    fn ms_to_ts_ceil(&self, ms: i32) -> i64 {
        if self.tb_num <= 0 || self.tb_den <= 0 || ms <= 0 {
            return 1;
        }
        timing::rescale_q_up(ms as i64, 1, 1000, self.tb_num as i64, self.tb_den as i64).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUR: i64 = 960;

    fn repair() -> PtsRepair {
        PtsRepair::new(consts::SMALL_GAP_MS, consts::LARGE_GAP_MS, 1, 48_000)
    }

    #[test]
    fn rounding_wobble_on_90khz_passes() {
        for (rate, tb_den) in [(44_100i64, 90_000i64), (44_100, 1_000), (48_000, 90_000)] {
            let mut r =
                PtsRepair::new(consts::SMALL_GAP_MS, consts::LARGE_GAP_MS, 1, tb_den as i32);
            let dur = (1024 * tb_den + rate / 2) / rate;
            for chunk in 0..500i64 {
                let pts = (chunk * 1024 * tb_den + rate / 2) / rate;
                assert_eq!(r.evaluate(pts, dur).action, PtsAction::Pass);
            }
        }
    }

    #[test]
    fn three_tiers_and_backward_handling() {
        let mut r = repair();
        assert_eq!(r.evaluate(0, DUR).action, PtsAction::Pass);

        // Small forward gap (20 ms) -> Interpolate.
        let v = r.evaluate(DUR + 960, DUR);
        assert_eq!(v.action, PtsAction::Interpolate);
        assert_eq!(v.corrected_pts, DUR);

        // Small backward wobble -> Pass without moving baseline.
        let v = r.evaluate(2 * DUR - 48 * 5, DUR);
        assert_eq!(v.action, PtsAction::Pass);

        // Medium gap (200 ms) -> Silence.
        let v = r.evaluate(2 * DUR + 9600, DUR);
        assert_eq!(v.action, PtsAction::Silence { duration_ms: 200 });

        // Large forward & backward gaps -> Reset.
        assert_eq!(
            r.evaluate(2 * DUR + 9600 + DUR + 48_000 * 3, DUR).action,
            PtsAction::Reset
        );
        assert_eq!(r.evaluate(0, DUR).action, PtsAction::Reset);
    }

    /// An unstable link that delivers audio packets again (#51): each copy
    /// would be buffered next to the original, and Low Latency Audio cut the
    /// surplus many times a second.
    #[test]
    fn a_frame_delivered_again_is_a_repeat() {
        let mut r = repair();
        for i in 0..10i64 {
            assert_eq!(r.evaluate(i * DUR, DUR).action, PtsAction::Pass);
            assert_eq!(r.evaluate(i * DUR, DUR).action, PtsAction::Repeat);
            assert_eq!(r.evaluate(i * DUR, DUR).action, PtsAction::Repeat);
        }
        assert_eq!(r.evaluate(9 * DUR + DUR / 2, DUR).action, PtsAction::Repeat);
        assert_eq!(r.evaluate(10 * DUR - DUR / 4, DUR).action, PtsAction::Pass);
        assert_eq!(r.evaluate(10 * DUR, DUR).action, PtsAction::Pass);
    }

    #[test]
    fn persistent_small_gap_triggers_relock() {
        let mut r = repair();
        r.evaluate(0, DUR);
        // Shift sender timeline +20 ms and hold steady.
        let shift = 20 * 48;
        let mut passed = false;
        for i in 1..40i64 {
            let v = r.evaluate(i * DUR + shift, DUR);
            if v.action == PtsAction::Pass {
                passed = true;
                break;
            }
        }
        assert!(passed, "relock should converge back to Pass");
    }
}

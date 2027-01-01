//! Per-renderer requests for the next draw. The view owns the display link
//! and wake timer and supplies monotonic time in seconds.

const MIN_DELAY: f64 = 0.25;
const MAX_DELAY: f64 = 4.;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameSchedule {
    pub deadline: f64,
    pub delay: f64,
    pub pending: bool,
    pub immediate: bool,
    pub retrying: bool,
}

impl FrameSchedule {
    #[unsafe(export_name = "thurm_frame_reset")]
    pub extern "C" fn reset() -> Self {
        Self {
            deadline: 0.,
            delay: MIN_DELAY,
            pending: false,
            immediate: false,
            retrying: false,
        }
    }

    /// Consume both requests, remembering whether this draw retries an
    /// allocation. Other events can trigger the draw before its deadline.
    #[unsafe(export_name = "thurm_frame_begin")]
    pub extern "C" fn begin(self) -> Self {
        Self {
            delay: self.delay,
            retrying: self.pending,
            ..Self::reset()
        }
    }

    /// Multiple failures in the same draw share the earliest wake time.
    #[unsafe(export_name = "thurm_frame_retry")]
    pub extern "C" fn retry(mut self, now: f64) -> Self {
        let at = now + self.delay;
        if !self.pending || at < self.deadline {
            self.deadline = at;
        }
        self.pending = true;
        self
    }

    /// Backoff affects only subsequent draws, never the current deadline.
    #[unsafe(export_name = "thurm_frame_finish")]
    pub extern "C" fn finish(mut self) -> Self {
        if !self.pending {
            self.delay = MIN_DELAY;
        } else if self.retrying {
            self.delay = (self.delay * 2.).min(MAX_DELAY);
        }
        self.retrying = false;
        self
    }

    #[unsafe(export_name = "thurm_frame_wants")]
    pub extern "C" fn wants(self, now: f64) -> bool {
        self.immediate || (self.pending && now >= self.deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_once_per_failed_draw_and_recover() {
        let mut schedule = FrameSchedule::reset();
        for delay in [0.25, 0.25, 0.5, 1., 2., 4., 4.] {
            let now = schedule.deadline;
            schedule = schedule
                .begin()
                .retry(now + 0.1)
                .retry(now)
                .retry(now + 1.)
                .finish();
            assert_eq!(schedule.deadline, now + delay);
            assert!(!schedule.wants(now + delay - 0.01));
            assert!(schedule.wants(now + delay));
        }
        assert_eq!(schedule.begin().finish(), FrameSchedule::reset());
    }

    #[test]
    fn immediate_work_preempts_an_unexpired_deadline() {
        let mut schedule = FrameSchedule::reset().begin().retry(10.).finish();
        assert!(!schedule.wants(10.));
        schedule.immediate = true;
        assert!(schedule.wants(10.));
        let drawing = schedule.begin();
        assert!(drawing.retrying);
        assert!(!drawing.wants(11.));
        assert_eq!(drawing.retry(10.125).finish().delay, 0.5);
    }

    #[test]
    fn atlas_rebuild_discards_only_the_first_pass_failure() {
        let mut rebuilding = FrameSchedule::reset()
            .begin()
            .retry(1.)
            .finish()
            .begin()
            .retry(2.);
        rebuilding.immediate = true;
        // The host clears retryAt before the second pass.
        rebuilding.pending = false;
        rebuilding.deadline = 0.;
        let success = rebuilding.finish();
        assert!(!success.pending);
        assert!(success.immediate);
        assert_eq!(success.delay, MIN_DELAY);
        let failure = rebuilding.retry(3.).finish();
        assert_eq!(failure.deadline, 3.25);
        assert_eq!(failure.delay, 0.5);
    }
}

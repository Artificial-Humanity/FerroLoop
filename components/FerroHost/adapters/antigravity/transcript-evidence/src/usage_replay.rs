use crate::{UsageEvidence, UsageKind};

/// Native step and planner watermarks borrowed from the caller's persisted cursor.
pub struct UsageReplayCursor<'a> {
    pub last_step: &'a mut Option<u64>,
    pub last_planner_ms: &'a mut Option<u64>,
    pub last_planner_step: &'a mut Option<u64>,
    pub unsafe_replay: &'a mut bool,
}

impl UsageReplayCursor<'_> {
    /// Observe all step kinds. A rewind can invalidate the sequence even when
    /// this returns false; a safe step advances it before usage is examined.
    pub fn observe_step(&mut self, evidence: &UsageEvidence<'_>, event_ms: Option<u64>) -> bool {
        let step = evidence.step_index;
        let planner = matches!(evidence.kind, UsageKind::PlannerResponse(_));
        let newer_than_planner = match (event_ms, *self.last_planner_ms) {
            (Some(current), Some(previous)) if current > previous => true,
            (Some(current), Some(previous)) if current == previous => matches!(
                (step, *self.last_planner_step),
                (Some(current), Some(previous)) if current > previous
            ),
            _ => false,
        };
        if planner && event_ms.is_some() && self.last_planner_ms.is_some() && !newer_than_planner {
            return false;
        }
        if *self.unsafe_replay {
            if !newer_than_planner
                && !matches!((step, *self.last_step), (Some(step), Some(previous)) if step > previous)
            {
                return false;
            }
            *self.unsafe_replay = false;
        }
        if let Some(step) = step {
            if let Some(previous) = *self.last_step
                && (step < previous
                    || (step <= 1 && step <= previous)
                    || (planner && step == previous))
                && !newer_than_planner
            {
                *self.unsafe_replay = true;
                return false;
            }
            *self.last_step = Some(step);
        }
        true
    }

    /// Advance the planner watermark only after the caller accepts a timed charge.
    pub fn confirm_planner(&mut self, step: Option<u64>, event_ms: Option<u64>) {
        if let Some(event_ms) = event_ms {
            *self.last_planner_ms = Some(event_ms);
            *self.last_planner_step = step;
        }
    }
}

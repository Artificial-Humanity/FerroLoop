use super::UsageCounters;

/// In-memory accounting state supplied by the consumer for Codex token snapshots.
#[derive(Debug, Default)]
pub struct SnapshotCursor {
    pub totals: Option<UsageCounters>,
    pub legacy_unsafe: bool,
    pub baseline_only: bool,
    pub fork_start_ordinal: Option<u64>,
    pub fork_unbounded: bool,
    pub fork_baseline_seen: bool,
    pub model_changed: bool,
}

/// The usage established by a single cumulative snapshot.
#[derive(Debug, PartialEq, Eq)]
pub enum SnapshotReconciliation {
    Ignore,
    Incomplete,
    Delta(UsageCounters),
    AmbiguousModelDelta(UsageCounters),
}

impl SnapshotCursor {
    /// Reconcile one token-count row with a total. That total becomes the next baseline
    /// even when the snapshot contributes no usage.
    pub fn reconcile(
        &mut self,
        total: UsageCounters,
        last: Option<UsageCounters>,
        ordinal: Option<u64>,
    ) -> SnapshotReconciliation {
        let previous = self.totals.replace(total);
        if self.fork_unbounded {
            self.fork_unbounded = false;
            if last != Some(total) || total == UsageCounters::default() {
                return SnapshotReconciliation::Incomplete;
            }
        }
        if let Some(start) = self.fork_start_ordinal {
            match ordinal {
                Some(ordinal) if ordinal < start => {
                    self.fork_baseline_seen = true;
                    return SnapshotReconciliation::Ignore;
                }
                Some(_) if !self.fork_baseline_seen => {
                    self.fork_baseline_seen = true;
                    return SnapshotReconciliation::Incomplete;
                }
                None => return SnapshotReconciliation::Incomplete,
                Some(_) => {}
            }
        }
        if self.baseline_only {
            self.baseline_only = false;
            self.legacy_unsafe = false;
            return SnapshotReconciliation::Incomplete;
        }
        if self.legacy_unsafe {
            // Older documents could be left unsafe indefinitely after a
            // counter reset. Establish one conservative baseline and resume.
            self.legacy_unsafe = false;
            return SnapshotReconciliation::Incomplete;
        }
        let delta = if let Some(previous) = previous {
            let Some(delta) = total.delta_since(previous) else {
                return SnapshotReconciliation::Incomplete;
            };
            delta
        } else {
            total
        };
        if delta.is_zero_or_missing() {
            return SnapshotReconciliation::Ignore;
        }
        // The last-response counters prove the entire delta belongs to the
        // new model. Otherwise a late snapshot may straddle models.
        if std::mem::take(&mut self.model_changed) && last != Some(delta) {
            return SnapshotReconciliation::AmbiguousModelDelta(delta);
        }
        SnapshotReconciliation::Delta(delta)
    }
}

impl UsageCounters {
    fn delta_since(self, previous: Self) -> Option<Self> {
        fn delta(now: Option<u64>, before: Option<u64>) -> Option<Option<u64>> {
            match (now, before) {
                (Some(now), Some(before)) => now.checked_sub(before).map(Some),
                (None, None) => Some(None),
                _ => None,
            }
        }
        Some(Self {
            input: delta(self.input, previous.input)?,
            output: delta(self.output, previous.output)?,
            cache_read: delta(self.cache_read, previous.cache_read)?,
            cache_write: delta(self.cache_write, previous.cache_write)?,
        })
    }

    fn is_zero_or_missing(self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .all(|count| count.unwrap_or(0) == 0)
    }
}

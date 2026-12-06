//! Per-task lifecycle event types and registration-time event filter.

use std::ops::{BitOr, BitOrAssign};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use crate::hooks::WorkerEvent;
use crate::worker_policy::WorkerGroupId;

/// Shared callback invoked for subscribed per-task lifecycle transitions.
///
/// Its captures need not be unwind-safe because Vicinal invokes the callback only at infrastructure
/// failure boundaries.
pub(crate) type TaskHook = AssertUnwindSafe<Arc<dyn Fn(TaskEvent<'_>) + Send + Sync>>;

/// Per-task lifecycle transition reported to [`PoolBuilder::on_task`](crate::PoolBuilder::on_task).
///
/// Additional event variants may be added in future versions; match expressions should handle
/// unknown variants. Only Vicinal constructs the `Started` and `Finished` variants; match their
/// fields with `..` to allow for additional metadata.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum TaskEvent<'a> {
    /// The task was admitted into its worker group's queue.
    ///
    /// Delivered on the submitting thread after the queue lock is released. Because a worker
    /// may dequeue and start the task as soon as the lock is released, this event can arrive
    /// concurrently with or after [`TaskEvent::Started`].
    Admitted {
        /// Metadata for the admitted task.
        task: TaskInfo<'a>,
    },

    /// A worker began preparing the task for execution.
    ///
    /// If the task observer fails to start, this event can be followed by
    /// [`TaskEvent::Cancelled`] without running the task closure.
    ///
    /// ```compile_fail
    /// use vicinal::hooks::{TaskEvent, TaskInfo, WorkerEvent};
    /// fn event<'a>(task: TaskInfo<'a>, worker: WorkerEvent<'a>) -> TaskEvent<'a> {
    ///     TaskEvent::Started { task, worker }
    /// }
    /// ```
    #[non_exhaustive]
    Started {
        /// Metadata for the task.
        task: TaskInfo<'a>,
        /// Metadata for the executing worker.
        worker: WorkerEvent<'a>,
    },

    /// A worker finished executing the task.
    ///
    /// ```compile_fail
    /// use vicinal::hooks::{TaskEvent, TaskInfo, TaskOutcome, WorkerEvent};
    /// fn event<'a>(
    ///     task: TaskInfo<'a>, worker: WorkerEvent<'a>, outcome: TaskOutcome,
    /// ) -> TaskEvent<'a> {
    ///     TaskEvent::Finished { task, worker, outcome }
    /// }
    /// ```
    #[non_exhaustive]
    Finished {
        /// Metadata for the task.
        task: TaskInfo<'a>,
        /// Metadata for the executing worker.
        worker: WorkerEvent<'a>,
        /// Whether the task closure returned normally or panicked.
        outcome: TaskOutcome,
    },

    /// An admitted task was cancelled before its closure began executing.
    Cancelled {
        /// Metadata for the cancelled task.
        task: TaskInfo<'a>,
    },
}

/// Bitmask selecting which per-task lifecycle events a hook receives.
///
/// Combine flags with [`TaskEvents::union`] or the `|` operator. Events not included in the
/// mask are never emitted to the callback.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct TaskEvents(u8);

impl TaskEvents {
    /// No task events.
    pub const NONE: Self = Self(0);

    /// Task was admitted into a worker group's queue.
    pub const ADMITTED: Self = Self(1 << 0);

    /// Worker began preparing the task for execution.
    pub const STARTED: Self = Self(1 << 1);

    /// Worker finished executing the task closure (returned or panicked).
    pub const FINISHED: Self = Self(1 << 2);

    /// Admitted task was cancelled before its closure began executing.
    pub const CANCELLED: Self = Self(1 << 3);

    /// All terminal task events ([`Self::FINISHED`] and [`Self::CANCELLED`]).
    pub const TERMINAL: Self = Self(Self::FINISHED.0 | Self::CANCELLED.0);

    /// All task events.
    pub const ALL: Self = Self(Self::ADMITTED.0 | Self::STARTED.0 | Self::TERMINAL.0);

    /// Combines two event masks.
    #[must_use]
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether all bits in `other` are set in `self`.
    #[must_use]
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Keeps only event bits present in both masks.
    #[inline]
    pub(crate) const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns whether no events are selected.
    #[must_use]
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) const fn bits(self) -> u8 {
        self.0
    }

    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }
}

impl BitOr for TaskEvents {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for TaskEvents {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

/// Queue priority of a submitted task.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TaskPriority {
    /// Normal queue priority (`spawn` / `spawn_and_forget`).
    Regular,

    /// Urgent queue priority (`spawn_urgent` / `spawn_urgent_and_forget`).
    Urgent,
}

impl TaskPriority {
    pub(crate) const fn from_urgent(urgent: bool) -> Self {
        if urgent { Self::Urgent } else { Self::Regular }
    }
}

/// Result-delivery mode of a submitted task.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TaskKind {
    /// Submitted with a [`JoinHandle`](crate::JoinHandle) to observe the result.
    Joined,

    /// Submitted without a result channel (`*_and_forget`).
    FireAndForget,
}

/// Execution outcome of a task that started running on a worker.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TaskOutcome {
    /// The task closure returned normally.
    Returned,

    /// The task closure panicked.
    Panicked,
}

/// Metadata describing a task in a [`TaskEvent`].
#[derive(Clone, Copy, Debug)]
pub struct TaskInfo<'a> {
    pool_name: &'a str,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    kind: TaskKind,
}

impl<'a> TaskInfo<'a> {
    pub(crate) fn new(
        pool_name: &'a str,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) -> Self {
        Self {
            pool_name,
            group_id,
            priority,
            kind,
        }
    }

    /// Name of the pool owning this task.
    #[must_use]
    #[inline]
    pub fn pool_name(&self) -> &'a str {
        self.pool_name
    }

    /// Identifier of the worker group to which this task was routed.
    #[must_use]
    #[inline]
    pub fn group_id(&self) -> WorkerGroupId {
        self.group_id
    }

    /// Queue priority selected when the task was submitted.
    #[must_use]
    #[inline]
    pub fn priority(&self) -> TaskPriority {
        self.priority
    }

    /// Whether the task was submitted with a [`JoinHandle`](crate::JoinHandle) or fire-and-forget.
    #[must_use]
    #[inline]
    pub fn kind(&self) -> TaskKind {
        self.kind
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(TaskEvents: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskPriority: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskKind: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskOutcome: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskInfo<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskEvent<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);

    #[test]
    fn task_events_bitops() {
        let mut mask = TaskEvents::NONE;
        assert!(mask.is_empty());
        assert!(!mask.contains(TaskEvents::ADMITTED));

        mask |= TaskEvents::ADMITTED | TaskEvents::FINISHED;
        assert!(!mask.is_empty());
        assert!(mask.contains(TaskEvents::ADMITTED));
        assert!(mask.contains(TaskEvents::FINISHED));
        assert!(!mask.contains(TaskEvents::STARTED));
        assert!(!mask.contains(TaskEvents::CANCELLED));
        assert!(TaskEvents::ALL.contains(TaskEvents::TERMINAL));
        assert!(TaskEvents::TERMINAL.contains(TaskEvents::FINISHED));
        assert!(TaskEvents::TERMINAL.contains(TaskEvents::CANCELLED));
    }
}

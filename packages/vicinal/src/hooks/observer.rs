//! Per-task stateful observer trait and submission metadata.

use std::panic::AssertUnwindSafe;

use crate::hooks::{TaskKind, TaskOutcome, TaskPriority, WorkerEvent};
use crate::worker_policy::WorkerGroupId;

/// Type-erased observer factory stored in [`PoolHooks`](crate::hooks::PoolHooks).
///
/// Invoked behind [`contain_hook_panic`](crate::hooks::registry::contain_hook_panic), so its
/// captures do not need to be unwind-safe.
pub(crate) type TaskObserverFactory = AssertUnwindSafe<
    Box<dyn Fn(TaskSubmission<'_>) -> Option<Box<dyn ErasedTaskObserver>> + Send + Sync>,
>;

/// Submission-time metadata passed to [`PoolBuilder::observe_tasks`](crate::PoolBuilder::observe_tasks).
#[derive(Clone, Copy, Debug)]
pub struct TaskSubmission<'a> {
    pool_name: &'a str,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    kind: TaskKind,
}

impl<'a> TaskSubmission<'a> {
    #[inline]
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

    /// Name of the pool accepting this submission.
    #[must_use]
    #[inline]
    pub fn pool_name(&self) -> &'a str {
        self.pool_name
    }

    /// Identifier of the worker group selected for this task.
    #[must_use]
    #[inline]
    pub fn group_id(&self) -> WorkerGroupId {
        self.group_id
    }

    /// Queue priority selected for this task.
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

/// Terminal disposition reported to [`TaskObserver::finished`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TaskObserverEnd {
    /// The task was never admitted into a queue (for example, due to shutdown or poisoning).
    NotAdmitted,

    /// The task was admitted into a queue and cancelled before a worker started executing it.
    Cancelled,

    /// A worker executed the task closure and it returned normally.
    Returned,

    /// A worker executed the task closure and it panicked.
    Panicked,
}

impl From<TaskOutcome> for TaskObserverEnd {
    #[inline]
    fn from(outcome: TaskOutcome) -> Self {
        match outcome {
            TaskOutcome::Returned => Self::Returned,
            TaskOutcome::Panicked => Self::Panicked,
        }
    }
}

/// Per-task observer created on the submitting thread and moved to the executing worker.
///
/// Register a factory with [`PoolBuilder::observe_tasks`](crate::PoolBuilder::observe_tasks) to
/// attach per-task state—such as a `tracing::Span`, start timestamp, or correlation handle—at
/// submission time and bracket execution on the worker thread without external map lookups.
///
/// Every observer returned by the factory is guaranteed to receive [`finished`](Self::finished)
/// exactly once, whether the task runs, is cancelled, or is rejected before admission. Any panic
/// raised by [`started`](Self::started), [`finished`](Self::finished), or dropping the observer
/// is caught, logged via [`tracing`], and discarded without poisoning the pool.
pub trait TaskObserver: Send + 'static {
    /// Invoked on the worker thread immediately before the task closure executes.
    fn started(&mut self, worker: WorkerEvent<'_>);

    /// Invoked once when the task reaches its terminal disposition.
    ///
    /// Runs on the worker thread for [`TaskObserverEnd::Returned`] and
    /// [`TaskObserverEnd::Panicked`], or on whichever thread drains or rejects the task for
    /// [`TaskObserverEnd::Cancelled`] and [`TaskObserverEnd::NotAdmitted`].
    fn finished(self, outcome: TaskObserverEnd);
}

/// Internal object-safe bridge allowing `ObservedTask` to store any [`TaskObserver`].
pub(crate) trait ErasedTaskObserver: Send + 'static {
    fn started(&mut self, worker: WorkerEvent<'_>);
    fn finished(self: Box<Self>, outcome: TaskObserverEnd);
}

impl<T: TaskObserver> ErasedTaskObserver for T {
    fn started(&mut self, worker: WorkerEvent<'_>) {
        TaskObserver::started(self, worker);
    }

    fn finished(self: Box<Self>, outcome: TaskObserverEnd) {
        TaskObserver::finished(*self, outcome);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(TaskSubmission<'_>: Copy, Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskObserverEnd: Copy, Send, Sync, UnwindSafe, RefUnwindSafe);
}

//! Per-task stateful observer trait and submission metadata.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use crate::hooks::{TaskKind, TaskOutcome, TaskPriority, WorkerEvent, contain_hook_panic};
use crate::worker_policy::WorkerGroupId;

/// Type-erased observer factory stored in [`PoolHooks`](crate::hooks::PoolHooks).
///
/// Invoked behind [`contain_hook_panic`](crate::hooks::registry::contain_hook_panic), so its
/// captures do not need to be unwind-safe.
pub(crate) type TaskObserverFactory = AssertUnwindSafe<
    Arc<dyn Fn(TaskSubmission<'_>) -> Option<Box<dyn ErasedTaskObserver>> + Send + Sync>,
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
/// [`started`](Self::started) returns a worker-local [`Guard`](Self::Guard) that stays alive on
/// the worker stack while the task closure executes and drops on that same thread before
/// [`finished`](Self::finished) runs. Because [`Guard`](Self::Guard) is not required to be
/// [`Send`], observers can return thread-affine guards such as `tracing::span::Entered<'_>`
/// (borrowing from `&self`) or `tracing::span::EnteredSpan`.
///
/// Every observer returned by the factory is guaranteed to receive [`finished`](Self::finished)
/// exactly once, whether the task runs, is cancelled, or is rejected before admission. Any panic
/// raised by [`started`](Self::started), dropping [`Guard`](Self::Guard),
/// [`finished`](Self::finished), or dropping the observer is caught, logged via [`tracing`], and
/// discarded without poisoning the pool.
pub trait TaskObserver: Send + 'static {
    /// Worker-local guard held on the worker thread while the task closure executes.
    ///
    /// Does not require [`Send`], enabling thread-affine guards such as
    /// `tracing::span::Entered<'_>` or `tracing::span::EnteredSpan`. Use `type Guard<'a> = ();`
    /// when no worker-local guard is needed.
    type Guard<'a>
    where
        Self: 'a;

    /// Invoked on the worker thread immediately before the task closure executes.
    ///
    /// The returned guard stays alive on the worker thread across the task closure and drops
    /// before [`finished`](Self::finished) runs.
    fn started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_>;

    /// Invoked once when the task reaches its terminal disposition.
    ///
    /// Runs on the worker thread for [`TaskObserverEnd::Returned`] and
    /// [`TaskObserverEnd::Panicked`], or on whichever thread drains or rejects the task for
    /// [`TaskObserverEnd::Cancelled`] and [`TaskObserverEnd::NotAdmitted`].
    fn finished(self, outcome: TaskObserverEnd);
}

/// Internal object-safe bridge allowing `ObservedTask` to store any [`TaskObserver`].
pub(crate) trait ErasedTaskObserver: Send + 'static {
    /// Invokes [`TaskObserver::started`] behind panic containment, executes `body` while holding
    /// the returned worker-local guard on the stack, and drops the guard behind panic containment.
    fn run_started(&mut self, pool_name: &str, worker: WorkerEvent<'_>, body: &mut dyn FnMut());

    fn finished(self: Box<Self>, outcome: TaskObserverEnd);
}

impl<T: TaskObserver> ErasedTaskObserver for T {
    fn run_started(&mut self, pool_name: &str, worker: WorkerEvent<'_>, body: &mut dyn FnMut()) {
        // Keep `guard` on the worker stack across `body()` so `!Send` and borrowing guards
        // (`T::Guard<'_>`) require no extra heap allocation and always drop on the worker thread.
        let guard = contain_hook_panic(pool_name, "TaskObserver::started", || {
            TaskObserver::started(self, worker)
        });
        body();
        contain_hook_panic(pool_name, "TaskObserver::Guard::drop", || {
            drop(guard);
        });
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

    assert_impl_all!(TaskSubmission<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskObserverEnd: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
}

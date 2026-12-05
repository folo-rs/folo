//! Per-task stateful observer trait and execution bridges.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use crate::hooks::{TaskOutcome, WorkerEvent, contain_hook_panic};

/// Per-task observer supplied by the submitting caller and moved to the executing worker.
///
/// Create the observer for one task and pass it to
/// [`Scheduler::task`](crate::Scheduler::task) with
/// [`TaskBuilder::observe`](crate::TaskBuilder::observe). This lets the caller construct the
/// observer with the same correlation state as the task body without pool-wide registry lookups
/// or ambient context.
///
/// [`started`](Self::started) returns a worker-local [`Guard`](Self::Guard) that stays alive on
/// the worker stack while the task closure executes and drops on that same thread before
/// [`finished`](Self::finished) runs. Because [`Guard`](Self::Guard) is not required to be
/// [`Send`], observers can return thread-affine guards such as `tracing::span::Entered<'_>`
/// (borrowing from `&self`) or `tracing::span::EnteredSpan`.
///
/// Every observer passed to the task builder receives [`finished`](Self::finished) exactly once,
/// whether the task runs, is cancelled, or is rejected before admission. Panics raised by
/// [`started`](Self::started), dropping [`Guard`](Self::Guard), [`finished`](Self::finished), or
/// dropping the observer are caught, logged via [`tracing`], and discarded when they reach
/// Vicinal's panic boundary without poisoning the pool. A second panic during unwinding—for
/// example, a panicking observer destructor while [`finished`](Self::finished) is unwinding—uses
/// Rust's normal double-panic behavior and can terminate the process. Vicinal does not suppress
/// that panic. Dropping the observed task builder without spawning also reports
/// [`TaskObserverEnd::NotAdmitted`].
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

/// Internal concrete bridge for observed and pool-task-hook-only task wrappers.
pub(crate) trait TaskExecutionObserver: Send + 'static {
    /// Brackets `body` with any worker-local observer guard.
    fn run_started(&mut self, pool_name: &str, worker: WorkerEvent<'_>, body: &mut dyn FnMut());

    /// Reports a terminal outcome once.
    fn finished(self, pool_name: &str, outcome: TaskObserverEnd);
}

/// Stores a caller-provided observer inline in a task's pooled storage.
pub(crate) struct InlineTaskObserver<O> {
    // Caller metadata remains concrete while the task occupies pooled storage.
    observer: O,
}

impl<O> InlineTaskObserver<O> {
    pub(crate) fn new(observer: O) -> Self {
        Self { observer }
    }
}

impl<O: TaskObserver> TaskExecutionObserver for InlineTaskObserver<O> {
    fn run_started(&mut self, pool_name: &str, worker: WorkerEvent<'_>, body: &mut dyn FnMut()) {
        // Keep `guard` on the worker stack across `body()` so `!Send` and borrowing guards
        // (`O::Guard<'_>`) require no extra heap allocation and always drop on the worker thread.
        let guard = contain_hook_panic(pool_name, "TaskObserver::started", || {
            TaskObserver::started(&mut self.observer, worker)
        });
        // User task panics are converted to outcomes inside the task body. This boundary handles
        // infrastructure panics in body preparation while keeping observer guard teardown within
        // the same panic containment contract.
        let body_result = catch_unwind(AssertUnwindSafe(body));
        contain_hook_panic(pool_name, "TaskObserver::Guard::drop", || {
            drop(guard);
        });
        if let Err(payload) = body_result {
            resume_unwind(payload);
        }
    }

    fn finished(self, pool_name: &str, outcome: TaskObserverEnd) {
        contain_hook_panic(pool_name, "TaskObserver::finished", || {
            TaskObserver::finished(self.observer, outcome);
        });
    }
}

/// Supplies the no-observer branch for tasks wrapped only by pool task hooks.
pub(crate) struct NoTaskObserver;

impl TaskExecutionObserver for NoTaskObserver {
    fn run_started(&mut self, _pool_name: &str, _worker: WorkerEvent<'_>, body: &mut dyn FnMut()) {
        body();
    }

    fn finished(self, _pool_name: &str, _outcome: TaskObserverEnd) {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::sync::atomic::{AtomicBool, Ordering};

    use static_assertions::assert_impl_all;
    use testing::assert_panics_with;

    use super::*;
    use crate::PoolRuntime;
    use crate::hooks::PoolHooksConfig;
    use crate::worker_policy::WorkerGroups;

    assert_impl_all!(TaskObserverEnd: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);

    #[test]
    fn infrastructure_panic_keeps_guard_drop_contained() {
        struct PanickingGuard;

        impl Drop for PanickingGuard {
            fn drop(&mut self) {
                panic!("guard cleanup panic");
            }
        }

        struct GuardObserver {
            started: AtomicBool,
        }

        impl TaskObserver for GuardObserver {
            type Guard<'a> = PanickingGuard;

            fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {
                self.started.store(true, Ordering::Relaxed);
                PanickingGuard
            }

            fn finished(self, _outcome: TaskObserverEnd) {}
        }

        let mut observer = InlineTaskObserver::new(GuardObserver {
            started: AtomicBool::new(false),
        });
        let worker = WorkerEvent::new(
            "test",
            WorkerGroups::new(PoolRuntime::new(
                0,
                "test".to_owned(),
                None,
                PoolHooksConfig::default(),
            ))
            .add("test")
            .id(),
        );

        assert_panics_with(
            || {
                observer.run_started("test", worker, &mut || {
                    panic!("infrastructure body panic");
                });
            },
            |message| assert!(message.contains("infrastructure body panic")),
        );
        assert!(observer.observer.started.load(Ordering::Relaxed));
    }
}

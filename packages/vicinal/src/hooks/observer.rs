//! Per-task stateful observer trait and execution bridges.

use std::any::Any;
use std::panic::resume_unwind;

use crate::hooks::{TaskOutcome, WorkerEvent};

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
/// whether the task runs, is cancelled, or is rejected before admission. Panics from called
/// observer methods and from destruction of observer or guard state follow the pool's
/// infrastructure-failure boundary at the invoking task operation. A second incidental panic
/// during unwinding uses Rust's normal double-panic behavior and can terminate the process.
/// Dropping the observed task builder without spawning also reports
/// [`TaskObserverEnd::NotAdmitted`]. If that callback causes the first pool failure outside an
/// existing unwind, the drop propagates its panic. During an existing unwind, the pool records
/// the first failure instead. Later callback failures do not replace the first failure.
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
    fn run_started(&mut self, _pool_name: &str, worker: WorkerEvent<'_>, body: &mut dyn FnMut()) {
        // Keep `guard` on the worker stack across `body()` so `!Send` and borrowing guards
        // (`O::Guard<'_>`) require no extra heap allocation and always drop on the worker thread.
        let guard = TaskObserver::started(&mut self.observer, worker);
        body();
        drop(guard);
    }

    fn finished(self, _pool_name: &str, outcome: TaskObserverEnd) {
        TaskObserver::finished(self.observer, outcome);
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

/// Identifies an observer failure at submission cleanup and panic-ownership boundaries.
pub(crate) struct TaskObserverPanic(Box<dyn Any + Send>);

impl TaskObserverPanic {
    pub(crate) fn new(payload: Box<dyn Any + Send>) -> Self {
        Self(payload)
    }

    pub(crate) fn payload(&self) -> &Box<dyn Any + Send> {
        &self.0
    }

    pub(crate) fn into_payload(self) -> Box<dyn Any + Send> {
        self.0
    }
}

/// Wraps an observer panic without crossing the natural double-panic path.
pub(crate) fn wrap_observer_panic(payload: Box<dyn Any + Send>) -> ! {
    resume_unwind(Box::new(TaskObserverPanic::new(payload)));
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
    fn guard_double_panic_keeps_natural_behavior() {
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

        // This direct assertion cannot observe an aborting double panic in the test process.
        // The single guard-destructor panic remains the directly testable precedence behavior.
        assert_panics_with(
            || observer.run_started("test", worker, &mut || {}),
            |message| assert!(message.contains("guard cleanup panic")),
        );
        assert!(observer.observer.started.load(Ordering::Relaxed));
    }
}

//! Worker thread logic for executing tasks from queues.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{self, Ordering};

#[cfg(test)]
use crate::ShardScanCursor;
use crate::hooks::WorkerEvent;
use crate::{ErasedTaskHandle, PoolRuntime, WorkerGroupState};

/// The body of a worker thread's main loop, isolated from thread management.
///
/// `WorkerGroupState` owns priority-aware dequeue selection. This adapter executes or cancels
/// an already-selected task and lets tests cross that boundary without spawning a worker or
/// constructing a pool.
pub(crate) struct WorkerCore<'a> {
    #[cfg(test)]
    state: &'a WorkerGroupState,
    #[cfg(not(test))]
    /// Ties the worker core to the borrowed `WorkerGroupState` lifetime.
    lifetime: std::marker::PhantomData<&'a WorkerGroupState>,
}

impl WorkerCore<'_> {
    #[cfg(test)]
    pub(crate) fn new(state: &WorkerGroupState) -> WorkerCore<'_> {
        WorkerCore {
            #[cfg(test)]
            state,
            #[cfg(not(test))]
            lifetime: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    pub(crate) fn run_one_iteration(&self) -> IterationResult {
        if self.shutdown_before_iteration() {
            return IterationResult::Shutdown;
        }

        let local_runtime = PoolRuntime::new(
            0,
            "test".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let groups = crate::worker_policy::WorkerGroups::new(Arc::clone(&local_runtime));
        let group = groups.add("test");
        self.run_one_iteration_with_worker(
            Some(&local_runtime),
            WorkerEvent::new("test", group.id()),
            || true,
            |_| ((), false),
        )
        .unwrap_or(IterationResult::Shutdown)
    }

    #[cfg(test)]
    pub(crate) fn run_one_iteration_with<P>(
        &self,
        runtime: Option<&PoolRuntime>,
        before_task: impl FnOnce() -> bool,
        stop_pool: impl FnOnce(Box<dyn Any + Send>) -> (P, bool),
    ) -> Result<IterationResult, WorkerTaskFailure<P>> {
        if self.shutdown_before_iteration() {
            return Ok(IterationResult::Shutdown);
        }

        let local_runtime = PoolRuntime::new(
            0,
            "test".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let groups = crate::worker_policy::WorkerGroups::new(Arc::clone(&local_runtime));
        let group = groups.add("test");
        self.run_one_iteration_with_worker(
            Some(runtime.unwrap_or(&local_runtime)),
            WorkerEvent::new("test", group.id()),
            before_task,
            stop_pool,
        )
    }

    // The worker loop checks shutdown before calling this method and refreshes lifecycle updates
    // again in `before_task` after dequeue. Keeping a separate pre-pop check here would duplicate
    // the worker loop's check without eliminating the required post-dequeue cancellation point.
    // Mutating worker-exit decisions can strand independently scheduled lifecycle tests.
    #[cfg_attr(test, mutants::skip)]
    #[cfg(test)]
    pub(crate) fn run_one_iteration_with_worker<P>(
        &self,
        runtime: Option<&PoolRuntime>,
        worker: WorkerEvent<'_>,
        before_task: impl FnOnce() -> bool,
        stop_pool: impl FnOnce(Box<dyn Any + Send>) -> (P, bool),
    ) -> Result<IterationResult, WorkerTaskFailure<P>> {
        let queued = self.state.pop(&mut ShardScanCursor::new(0));
        if let Some((task, urgent)) = queued {
            return Self::run_dequeued_with_worker(
                (task, urgent),
                runtime,
                worker,
                before_task,
                stop_pool,
            );
        }

        Ok(IterationResult::WaitingForWork)
    }

    /// Executes a task already removed from the group queue.
    pub(crate) fn run_dequeued_with_worker<P>(
        (task, urgent): (ErasedTaskHandle, bool),
        runtime: Option<&PoolRuntime>,
        worker: WorkerEvent<'_>,
        before_task: impl FnOnce() -> bool,
        stop_pool: impl FnOnce(Box<dyn Any + Send>) -> (P, bool),
    ) -> Result<IterationResult, WorkerTaskFailure<P>> {
        if !execute_task(task, runtime, worker, before_task, stop_pool)? {
            return Ok(IterationResult::Shutdown);
        }

        Ok(if urgent {
            IterationResult::ExecutedUrgent
        } else {
            IterationResult::ExecutedRegular
        })
    }

    /// Checks shutdown for test entry points that do not have a worker-loop precheck.
    #[cfg(test)]
    fn shutdown_before_iteration(&self) -> bool {
        // Relaxed observation is sufficient for the hot decision because the following fence
        // synchronizes with Release in signal_shutdown before returning the observed stop.
        if self.state.shutdown_flag().load(Ordering::Relaxed) {
            atomic::fence(Ordering::Acquire);
            true
        } else {
            false
        }
    }
}

/// Tells the worker loop whether to continue, stop or wait for a notification.
///
/// The execution outcomes stay distinct so tests can verify queue priority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IterationResult {
    ExecutedUrgent,
    ExecutedRegular,
    Shutdown,
    WaitingForWork,
}

/// Preserves which failure the worker was handling when it released a dequeued task.
#[derive(Debug)]
pub(crate) enum WorkerTaskFailure<P> {
    /// The caller's publication result and any panic raised by disposing of that same task.
    Execution(P, Option<Box<dyn Any + Send>>),
    /// Shutdown prevented execution. Its cause determines whether cancellation was cleanup.
    Cancellation {
        cleanup: Box<dyn Any + Send>,
        handling_selected_failure: bool,
    },
}

/// Contains task execution and destruction in the worker's outer infrastructure boundary.
// Returning the wrong execution outcome can strand lifecycle tests after all workers exit.
#[cfg_attr(test, mutants::skip)]
fn execute_task<P>(
    task: ErasedTaskHandle,
    runtime: Option<&PoolRuntime>,
    worker: WorkerEvent<'_>,
    before_task: impl FnOnce() -> bool,
    stop_pool: impl FnOnce(Box<dyn Any + Send>) -> (P, bool),
) -> Result<bool, WorkerTaskFailure<P>> {
    let mut task = Some(task);
    match panic::catch_unwind(AssertUnwindSafe(|| {
        if before_task() {
            let current = task
                .as_mut()
                .expect("execution retains the dequeued task until call completes");
            let runtime = runtime.expect("production task execution supplies pool runtime");
            current.as_pin_mut().call(worker, runtime);
            drop(
                task.take()
                    .expect("successful execution retains the task for the final drop"),
            );
            true
        } else {
            false
        }
    })) {
        Ok(true) => Ok(true),
        Ok(false) => {
            let handling_selected_failure =
                runtime.is_some_and(PoolRuntime::has_retained_selected_failure);
            let mut task = task.expect("cancellation retains the dequeued task");
            let cleanup = panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(runtime) = runtime {
                    task.as_pin_mut().cancel(runtime);
                }
                drop(task);
            }))
            .err();
            match cleanup {
                Some(cleanup) => Err(WorkerTaskFailure::Cancellation {
                    cleanup,
                    handling_selected_failure,
                }),
                None => Ok(false),
            }
        }
        Err(payload) => {
            // Retain the original and stop admission before a dequeued capture destructor can
            // re-enter submission. Keep its cleanup paired with this publication, not with
            // whichever unrelated worker happened to publish first.
            let (publication, _selected_failure) = stop_pool(payload);
            let cleanup = task.and_then(|mut task| {
                panic::catch_unwind(AssertUnwindSafe(move || {
                    if let Some(runtime) = runtime {
                        task.as_pin_mut().cancel(runtime);
                    }
                    drop(task);
                }))
                .err()
            });
            Err(WorkerTaskFailure::Execution(publication, cleanup))
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::panic_any;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU32;

    use plurality::MultiPool;

    use super::*;
    use crate::metrics::CLOCK;
    use crate::pool_inner::OnDrop;
    use crate::{VicinalTask, init_task, wrap_task_and_forget};

    fn alloc_task(pool: &MultiPool, task: impl VicinalTask) -> ErasedTaskHandle {
        init_task(pool.alloc_uninit_box(), task)
    }

    /// A simple task that increments a counter when called.
    struct CountingTask {
        counter: &'static AtomicU32,
        called: bool,
    }

    impl CountingTask {
        fn new(counter: &'static AtomicU32) -> Self {
            Self {
                counter,
                called: false,
            }
        }
    }

    impl VicinalTask for CountingTask {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {
            let this = self.get_mut();
            if !this.called {
                this.called = true;
                this.counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn empty_queues_no_shutdown_returns_waiting() {
        let state = WorkerGroupState::new("empty");

        let core = WorkerCore::new(&state);

        assert_eq!(core.run_one_iteration(), IterationResult::WaitingForWork);
    }

    #[test]
    fn empty_queues_with_shutdown_returns_shutdown() {
        let state = WorkerGroupState::new("shutdown");
        // The fixture injects shutdown on this thread; it does not test cross-thread publication.
        state.shutdown_flag().store(true, Ordering::Relaxed);

        let core = WorkerCore::new(&state);

        assert_eq!(core.run_one_iteration(), IterationResult::Shutdown);
    }

    #[test]
    fn boundary_shutdown_abandons_dequeued_task_outside_queue_lock() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let state = WorkerGroupState::new("cancelled");
        let pool = MultiPool::new();

        for urgent in [false, true] {
            state.test_push(0, alloc_task(&pool, CountingTask::new(&COUNTER)), urgent);
            let core = WorkerCore::new(&state);

            assert_eq!(
                core.run_one_iteration_with(
                    None,
                    || {
                        drop(state.test_shard_queues(0).try_lock().unwrap());
                        false
                    },
                    |_| -> ((), bool) { panic!("clean shutdown must not poison the pool") },
                )
                .unwrap(),
                IterationResult::Shutdown
            );
            assert_eq!(COUNTER.load(Ordering::Relaxed), 0);
            assert!(pool.is_empty());
        }
    }

    #[test]
    fn cancellation_reports_cleanup_ownership_of_selected_failure() {
        let state = WorkerGroupState::new("selected-cancellation");
        let pool = MultiPool::new();
        let runtime = PoolRuntime::new(
            0,
            "selected-cancellation".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        state.test_push(
            0,
            alloc_task(
                &pool,
                OnDrop(Some(Box::new({
                    move || {
                        panic_any("cancellation callback failure");
                    }
                }))),
            ),
            false,
        );
        assert!(runtime.fail(Box::new("selected failure")));
        let core = WorkerCore::new(&state);

        let failure = core
            .run_one_iteration_with(
                Some(&runtime),
                || false,
                |_| -> ((), bool) { panic!("the task does not execute after shutdown") },
            )
            .unwrap_err();
        let WorkerTaskFailure::Cancellation {
            cleanup,
            handling_selected_failure,
        } = failure
        else {
            panic!("cancellation cleanup owns its scope classification");
        };

        assert!(handling_selected_failure);
        assert_eq!(
            cleanup.downcast_ref::<&str>(),
            Some(&"cancellation callback failure")
        );
    }

    #[test]
    fn selected_execution_failure_precedes_clean_stop_reason_for_cleanup() {
        let state = WorkerGroupState::new("clean-stop-before-failure");
        let pool = MultiPool::new();
        let runtime = PoolRuntime::new(
            0,
            "clean-stop-before-failure".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        state.test_push(0, alloc_task(&pool, OnDrop(None)), false);
        let core = WorkerCore::new(&state);

        let failure = core
            .run_one_iteration_with(
                Some(&runtime),
                || {
                    runtime.stop_workers();
                    panic_any("callback failure after clean stop")
                },
                |failures| {
                    let selected = runtime.fail(failures);
                    (selected, selected)
                },
            )
            .unwrap_err();
        let WorkerTaskFailure::Execution(true, None) = failure else {
            panic!("the running callback publishes and owns the first failure");
        };

        assert!(runtime.is_shutdown());
        assert!(runtime.is_poisoned());
        assert_eq!(
            runtime.take_failure().unwrap().downcast_ref::<&str>(),
            Some(&"callback failure after clean stop")
        );
    }

    #[test]
    fn secondary_execution_failure_cleans_dequeued_task_without_selected_scope() {
        let state = WorkerGroupState::new("secondary-execution");
        let pool = MultiPool::new();
        let runtime = PoolRuntime::new(
            0,
            "secondary-execution".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        state.test_push(0, alloc_task(&pool, OnDrop(None)), false);
        assert!(runtime.fail(Box::new("selected failure")));
        let core = WorkerCore::new(&state);

        let failure = core
            .run_one_iteration_with(
                Some(&runtime),
                || panic_any("independent worker failure"),
                |failures| (runtime.fail(failures), false),
            )
            .unwrap_err();
        let WorkerTaskFailure::Execution(false, None) = failure else {
            panic!("a secondary worker failure does not own the selected cleanup scope");
        };

        assert_eq!(
            runtime.take_failure().unwrap().downcast_ref::<&str>(),
            Some(&"selected failure")
        );
    }

    /// Retains the preparation panic before the task capture's secondary destruction.
    #[test]
    fn boundary_failure_contains_panicking_capture_and_payload() {
        /// Identifies the injected pinning failure while task cleanup crosses the boundary.
        struct AffinityFailure;

        /// Identifies the panic from dropping the unexecuted task capture.
        struct CaptureDropFailure;

        let state = WorkerGroupState::new("boundary-failure");
        let pool = MultiPool::new();

        for urgent in [true, false] {
            state.test_push(
                0,
                alloc_task(
                    &pool,
                    OnDrop(Some(Box::new(|| panic_any(CaptureDropFailure)))),
                ),
                urgent,
            );
            let core = WorkerCore::new(&state);

            let failure = core
                .run_one_iteration_with(
                    None,
                    || {
                        drop(state.test_shard_queues(0).try_lock().unwrap());
                        panic_any(AffinityFailure);
                    },
                    |failure| (failure, true),
                )
                .unwrap_err();
            let WorkerTaskFailure::Execution(payload, Some(cleanup)) = failure else {
                panic!("the worker reports the failed preparation and its capture cleanup");
            };
            assert!(payload.is::<AffinityFailure>());
            assert!(cleanup.is::<CaptureDropFailure>());
            assert!(state.test_queue_is_empty());
            assert!(pool.is_empty());
        }
    }

    /// A metric failure before invoking user code must leave captures available for safe disposal.
    #[test]
    fn task_preparation_failure_contains_panicking_capture() {
        /// Identifies the panic from dropping the unexecuted task capture.
        struct CaptureDropFailure;

        let pool = MultiPool::new();
        let capture = OnDrop(Some(Box::new(|| panic_any(CaptureDropFailure))));
        let wrapped = wrap_task_and_forget(
            move || drop(capture),
            CLOCK.with_borrow_mut(fast_time::Clock::now),
        );
        let task = alloc_task(&pool, wrapped);
        let runtime = PoolRuntime::new(
            0,
            "test".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let runtime_ref = Arc::clone(&runtime);
        let groups = crate::worker_policy::WorkerGroups::new(runtime);
        let group = groups.add("test");

        let failure = CLOCK
            .with_borrow_mut(|_| {
                execute_task(
                    task,
                    Some(runtime_ref.as_ref()),
                    WorkerEvent::new("test", group.id()),
                    || true,
                    |failure| (failure, true),
                )
            })
            .unwrap_err();
        let WorkerTaskFailure::Execution(payload, Some(cleanup)) = failure else {
            panic!("the failed metric leaves its task capture for cleanup");
        };
        assert!(!payload.is::<CaptureDropFailure>());
        assert!(cleanup.is::<CaptureDropFailure>());

        assert!(pool.is_empty());
    }

    #[test]
    fn urgent_task_executes_and_returns_executed_urgent() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let state = WorkerGroupState::new("urgent-task");

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        state.test_push(0, task, true);

        let core = WorkerCore::new(&state);

        assert_eq!(core.run_one_iteration(), IterationResult::ExecutedUrgent);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn urgent_takes_priority_over_regular() {
        static URGENT_COUNTER: AtomicU32 = AtomicU32::new(0);
        static REGULAR_COUNTER: AtomicU32 = AtomicU32::new(0);
        URGENT_COUNTER.store(0, Ordering::Relaxed);
        REGULAR_COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let state = WorkerGroupState::new("urgent-priority");

        let urgent_task = alloc_task(&pool, CountingTask::new(&URGENT_COUNTER));
        let regular_task = alloc_task(&pool, CountingTask::new(&REGULAR_COUNTER));
        state.test_push(0, urgent_task, true);
        state.test_push(0, regular_task, false);

        let core = WorkerCore::new(&state);

        // First iteration should execute urgent task only.
        assert_eq!(core.run_one_iteration(), IterationResult::ExecutedUrgent);
        assert_eq!(URGENT_COUNTER.load(Ordering::Relaxed), 1);
        assert_eq!(REGULAR_COUNTER.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn regular_task_executes_when_urgent_empty() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let state = WorkerGroupState::new("regular-task");

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        state.test_push(0, task, false);

        let core = WorkerCore::new(&state);

        assert_eq!(core.run_one_iteration(), IterationResult::ExecutedRegular);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shutdown_prevents_regular_task_execution() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let state = WorkerGroupState::new("shutdown-before-task");
        // The fixture injects shutdown on this thread; it does not test cross-thread publication.
        state.shutdown_flag().store(true, Ordering::Relaxed);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        state.test_push(0, task, false);

        let core = WorkerCore::new(&state);

        // Shutdown takes priority over regular tasks.
        assert_eq!(core.run_one_iteration(), IterationResult::Shutdown);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 0);
    }
}

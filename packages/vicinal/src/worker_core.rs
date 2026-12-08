//! Worker thread logic for executing tasks from queues.

use std::panic::{self, AssertUnwindSafe};
#[cfg(test)]
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::sync::atomic::{self, Ordering};

#[cfg(test)]
use crate::NEVER_POISONED;
use crate::hooks::WorkerEvent;
use crate::worker_group::TaskQueues;
use crate::{ErasedTaskHandle, PanicFailures, PoolRuntime, discard_task_after_failure};

/// The body of a worker thread's main loop, isolated from thread management.
///
/// It borrows only the parts of a group's state that executing work needs, which lets a
/// single iteration be driven directly by tests without spawning a thread or constructing a
/// pool. Priority between the two queues lives here and nowhere else.
pub(crate) struct WorkerCore<'a> {
    #[cfg(test)]
    queues: &'a Mutex<TaskQueues>,
    #[cfg(test)]
    shutdown_flag: &'a AtomicBool,
    #[cfg(not(test))]
    /// Retains the queue borrow even though production iterations receive the popped task directly.
    lifetime: std::marker::PhantomData<&'a Mutex<TaskQueues>>,
}

impl WorkerCore<'_> {
    #[cfg(test)]
    pub(crate) fn new<'a>(
        _queues: &'a Mutex<TaskQueues>,
        _shutdown_flag: &'a AtomicBool,
    ) -> WorkerCore<'a> {
        WorkerCore {
            #[cfg(test)]
            queues: _queues,
            #[cfg(test)]
            shutdown_flag: _shutdown_flag,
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
        stop_pool: impl FnOnce(PanicFailures) -> (P, bool),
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
        stop_pool: impl FnOnce(PanicFailures) -> (P, bool),
    ) -> Result<IterationResult, WorkerTaskFailure<P>> {
        let queued = self.queues.lock().expect(NEVER_POISONED).pop();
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
        stop_pool: impl FnOnce(PanicFailures) -> (P, bool),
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
        if self.shutdown_flag.load(Ordering::Relaxed) {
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
    Execution(P, Option<PanicFailures>),
    /// Shutdown prevented execution. Its cause determines whether cancellation was cleanup.
    Cancellation {
        cleanup: PanicFailures,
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
    stop_pool: impl FnOnce(PanicFailures) -> (P, bool),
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
            let cleanup = if let Some(runtime) = runtime {
                panic::catch_unwind(AssertUnwindSafe(|| {
                    task.as_pin_mut().cancel(runtime);
                    drop(task);
                }))
                .err()
                .map(PanicFailures::new)
            } else {
                discard_task_after_failure(task)
            };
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
            let (publication, _selected_failure) = stop_pool(PanicFailures::new(payload));
            let cleanup = task.and_then(|mut task| {
                if let Some(runtime) = runtime {
                    panic::catch_unwind(AssertUnwindSafe(move || {
                        task.as_pin_mut().cancel(runtime);
                        drop(task);
                    }))
                    .err()
                    .map(PanicFailures::new)
                } else {
                    discard_task_after_failure(task)
                }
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
    use crate::pool_inner::{OnDrop, PanickingPayload};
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
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);

        let core = WorkerCore::new(&queues, &shutdown);

        assert_eq!(core.run_one_iteration(), IterationResult::WaitingForWork);
    }

    #[test]
    fn empty_queues_with_shutdown_returns_shutdown() {
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(true);

        let core = WorkerCore::new(&queues, &shutdown);

        assert_eq!(core.run_one_iteration(), IterationResult::Shutdown);
    }

    #[test]
    fn boundary_shutdown_abandons_dequeued_task_outside_queue_lock() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();

        for urgent in [false, true] {
            queues
                .lock()
                .unwrap()
                .push(alloc_task(&pool, CountingTask::new(&COUNTER)), urgent);
            let core = WorkerCore::new(&queues, &shutdown);

            assert_eq!(
                core.run_one_iteration_with(
                    None,
                    || {
                        drop(queues.try_lock().unwrap());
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
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();
        let runtime = PoolRuntime::new(
            0,
            "selected-cancellation".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        queues.lock().unwrap().push(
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
        assert!(runtime.fail(PanicFailures::new(Box::new("selected failure"))));
        let core = WorkerCore::new(&queues, &shutdown);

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
            cleanup.primary().downcast_ref::<&str>(),
            Some(&"cancellation callback failure")
        );
    }

    #[test]
    fn selected_execution_failure_precedes_clean_stop_reason_for_cleanup() {
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();
        let runtime = PoolRuntime::new(
            0,
            "clean-stop-before-failure".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        queues
            .lock()
            .unwrap()
            .push(alloc_task(&pool, OnDrop(None)), false);
        let core = WorkerCore::new(&queues, &shutdown);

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
            runtime
                .take_failure()
                .unwrap()
                .primary()
                .downcast_ref::<&str>(),
            Some(&"callback failure after clean stop")
        );
    }

    #[test]
    fn secondary_execution_failure_cleans_dequeued_task_without_selected_scope() {
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();
        let runtime = PoolRuntime::new(
            0,
            "secondary-execution".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        queues
            .lock()
            .unwrap()
            .push(alloc_task(&pool, OnDrop(None)), false);
        assert!(runtime.fail(PanicFailures::new(Box::new("selected failure"))));
        let core = WorkerCore::new(&queues, &shutdown);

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
            runtime
                .take_failure()
                .unwrap()
                .primary()
                .downcast_ref::<&str>(),
            Some(&"selected failure")
        );
    }

    /// Retains the preparation panic before the task capture's secondary destruction.
    #[test]
    fn boundary_failure_contains_panicking_capture_and_payload() {
        /// Identifies the injected pinning failure while task cleanup crosses the boundary.
        struct AffinityFailure;

        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();

        for urgent in [true, false] {
            queues.lock().unwrap().push(
                alloc_task(
                    &pool,
                    OnDrop(Some(Box::new(|| panic_any(PanickingPayload)))),
                ),
                urgent,
            );
            let core = WorkerCore::new(&queues, &shutdown);

            let failure = core
                .run_one_iteration_with(
                    None,
                    || {
                        drop(queues.try_lock().unwrap());
                        panic_any(AffinityFailure);
                    },
                    |failures| (failures.into_primary(), true),
                )
                .unwrap_err();
            let WorkerTaskFailure::Execution(payload, Some(cleanup)) = failure else {
                panic!("the worker reports the failed preparation and its capture cleanup");
            };
            assert!(payload.is::<AffinityFailure>());
            assert!(cleanup.primary().is::<PanickingPayload>());
            assert!(queues.lock().unwrap().is_empty());
            assert!(pool.is_empty());
        }
    }

    /// A metric failure before invoking user code must leave captures available for safe disposal.
    #[test]
    fn task_preparation_failure_contains_panicking_capture() {
        let pool = MultiPool::new();
        let capture = OnDrop(Some(Box::new(|| panic_any(PanickingPayload))));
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
                    |failures| (failures.into_primary(), true),
                )
            })
            .unwrap_err();
        let WorkerTaskFailure::Execution(payload, Some(cleanup)) = failure else {
            panic!("the failed metric leaves its task capture for cleanup");
        };
        assert!(!payload.is::<PanickingPayload>());
        assert!(cleanup.primary().is::<PanickingPayload>());

        assert!(pool.is_empty());
    }

    #[test]
    fn urgent_task_executes_and_returns_executed_urgent() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        queues.lock().unwrap().push(task, true);

        let core = WorkerCore::new(&queues, &shutdown);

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
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);

        let urgent_task = alloc_task(&pool, CountingTask::new(&URGENT_COUNTER));
        let regular_task = alloc_task(&pool, CountingTask::new(&REGULAR_COUNTER));
        queues.lock().unwrap().push(urgent_task, true);
        queues.lock().unwrap().push(regular_task, false);

        let core = WorkerCore::new(&queues, &shutdown);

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
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(false);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        queues.lock().unwrap().push(task, false);

        let core = WorkerCore::new(&queues, &shutdown);

        assert_eq!(core.run_one_iteration(), IterationResult::ExecutedRegular);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shutdown_prevents_regular_task_execution() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let queues = Mutex::new(TaskQueues::new());
        let shutdown = AtomicBool::new(true);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        queues.lock().unwrap().push(task, false);

        let core = WorkerCore::new(&queues, &shutdown);

        // Shutdown takes priority over regular tasks.
        assert_eq!(core.run_one_iteration(), IterationResult::Shutdown);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 0);
    }
}

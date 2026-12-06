//! Worker thread logic for executing tasks from queues.

use std::collections::VecDeque;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Mutex;
use std::sync::atomic::{self, AtomicBool, Ordering};

use crate::{
    ErasedTaskHandle, NEVER_POISONED, PanicFailures, PoolRuntime, discard_task_after_failure,
};

/// The body of a worker thread's main loop, isolated from thread management.
///
/// It borrows only the parts of a group's state that executing work needs, which lets a
/// single iteration be driven directly by tests without spawning a thread or constructing a
/// pool. Priority between the two queues lives here and nowhere else.
pub(crate) struct WorkerCore<'a> {
    urgent_queue: &'a Mutex<VecDeque<ErasedTaskHandle>>,
    regular_queue: &'a Mutex<VecDeque<ErasedTaskHandle>>,
    shutdown_flag: &'a AtomicBool,
}

impl<'a> WorkerCore<'a> {
    pub(crate) fn new(
        urgent_queue: &'a Mutex<VecDeque<ErasedTaskHandle>>,
        regular_queue: &'a Mutex<VecDeque<ErasedTaskHandle>>,
        shutdown_flag: &'a AtomicBool,
    ) -> Self {
        Self {
            urgent_queue,
            regular_queue,
            shutdown_flag,
        }
    }

    #[cfg(test)]
    pub(crate) fn run_one_iteration(&self) -> IterationResult {
        self.run_one_iteration_with(None, || true, |_| {})
            .unwrap_or(IterationResult::Shutdown)
    }

    /// Refreshes worker affinity and checks whether execution can start after dequeueing,
    /// outside the queue lock.
    // Mutating worker-exit decisions can strand independently scheduled lifecycle tests.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn run_one_iteration_with<P>(
        &self,
        cleanup_runtime: Option<&PoolRuntime>,
        before_task: impl FnOnce() -> bool,
        stop_pool: impl FnOnce(PanicFailures) -> P,
    ) -> Result<IterationResult, WorkerTaskFailure<P>> {
        // We first check with Relaxed to minimize overhead, as this will be called often.
        if self.shutdown_flag.load(Ordering::Relaxed) {
            // Acquire ordering synchronizes with Release in signal_shutdown, ensuring we see
            // the latest value of the shutdown flag after all prior writes from the signaler.
            atomic::fence(Ordering::Acquire);

            return Ok(IterationResult::Shutdown);
        }

        let task = self.urgent_queue.lock().expect(NEVER_POISONED).pop_front();
        if let Some(task) = task {
            if !execute_task(task, cleanup_runtime, before_task, stop_pool)? {
                return Ok(IterationResult::Shutdown);
            }

            return Ok(IterationResult::ExecutedUrgent);
        }

        let task = self.regular_queue.lock().expect(NEVER_POISONED).pop_front();
        if let Some(task) = task {
            if !execute_task(task, cleanup_runtime, before_task, stop_pool)? {
                return Ok(IterationResult::Shutdown);
            }

            return Ok(IterationResult::ExecutedRegular);
        }

        Ok(IterationResult::WaitingForWork)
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
    Cancellation(PanicFailures),
}

/// Keeps preparation/execution infrastructure and capture destruction in separate
/// unwind boundaries.
// Returning the wrong execution outcome can strand lifecycle tests after all workers exit.
#[cfg_attr(test, mutants::skip)]
fn execute_task<P>(
    mut task: ErasedTaskHandle,
    cleanup_runtime: Option<&PoolRuntime>,
    before_task: impl FnOnce() -> bool,
    stop_pool: impl FnOnce(PanicFailures) -> P,
) -> Result<bool, WorkerTaskFailure<P>> {
    match panic::catch_unwind(AssertUnwindSafe(|| {
        if before_task() {
            task.as_pin_mut().call();
            true
        } else {
            false
        }
    })) {
        Ok(true) => Ok(true),
        Ok(false) => panic::catch_unwind(AssertUnwindSafe(|| drop(task)))
            .map(|()| false)
            .map_err(|payload| WorkerTaskFailure::Cancellation(PanicFailures::new(payload))),
        Err(payload) => {
            // Retain the original and stop admission before a dequeued capture destructor can
            // re-enter submission. Keep its cleanup paired with this publication, not with
            // whichever unrelated worker happened to publish first.
            let publication = stop_pool(PanicFailures::new(payload));
            Err(WorkerTaskFailure::Execution(
                publication,
                discard_task_after_failure(cleanup_runtime, task),
            ))
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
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
        fn call(self: Pin<&mut Self>) {
            let this = self.get_mut();
            if !this.called {
                this.called = true;
                this.counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn empty_queues_no_shutdown_returns_waiting() {
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(false);

        let core = WorkerCore::new(&urgent, &regular, &shutdown);

        assert_eq!(core.run_one_iteration(), IterationResult::WaitingForWork);
    }

    #[test]
    fn empty_queues_with_shutdown_returns_shutdown() {
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(true);

        let core = WorkerCore::new(&urgent, &regular, &shutdown);

        assert_eq!(core.run_one_iteration(), IterationResult::Shutdown);
    }

    #[test]
    fn boundary_shutdown_abandons_dequeued_task_outside_queue_lock() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();

        for queue in [&regular, &urgent] {
            queue
                .lock()
                .unwrap()
                .push_back(alloc_task(&pool, CountingTask::new(&COUNTER)));
            let core = WorkerCore::new(&urgent, &regular, &shutdown);

            assert_eq!(
                core.run_one_iteration_with(
                    None,
                    || {
                        drop(urgent.try_lock().unwrap());
                        drop(regular.try_lock().unwrap());
                        false
                    },
                    |_| panic!("clean shutdown must not poison the pool"),
                )
                .unwrap(),
                IterationResult::Shutdown
            );
            assert_eq!(COUNTER.load(Ordering::Relaxed), 0);
            assert!(pool.is_empty());
        }
    }

    /// Retains the preparation panic before the task capture's secondary destruction.
    #[test]
    fn boundary_failure_contains_panicking_capture_and_payload() {
        /// Identifies the injected pinning failure while task cleanup crosses the boundary.
        struct AffinityFailure;

        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(false);
        let pool = MultiPool::new();

        for queue in [&urgent, &regular] {
            queue.lock().unwrap().push_back(alloc_task(
                &pool,
                OnDrop(Some(Box::new(|| panic::panic_any(PanickingPayload)))),
            ));
            let core = WorkerCore::new(&urgent, &regular, &shutdown);

            let failure = core
                .run_one_iteration_with(
                    None,
                    || {
                        drop(urgent.try_lock().unwrap());
                        drop(regular.try_lock().unwrap());
                        panic::panic_any(AffinityFailure);
                    },
                    PanicFailures::into_primary,
                )
                .unwrap_err();
            let WorkerTaskFailure::Execution(payload, Some(cleanup)) = failure else {
                panic!("the worker reports the failed preparation and its capture cleanup");
            };
            assert!(payload.is::<AffinityFailure>());
            assert!(cleanup.primary().is::<PanickingPayload>());
            assert!(queue.lock().unwrap().is_empty());
            assert!(pool.is_empty());
        }
    }

    /// A metric failure before invoking user code must leave captures available for safe disposal.
    #[test]
    fn task_preparation_failure_contains_panicking_capture() {
        let pool = MultiPool::new();
        let capture = OnDrop(Some(Box::new(|| panic::panic_any(PanickingPayload))));
        let wrapped = wrap_task_and_forget(
            move || drop(capture),
            CLOCK.with_borrow_mut(fast_time::Clock::now),
        );
        let task = alloc_task(&pool, wrapped);

        let failure = CLOCK
            .with_borrow_mut(|_| execute_task(task, None, || true, PanicFailures::into_primary))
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
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(false);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        urgent.lock().unwrap().push_back(task);

        let core = WorkerCore::new(&urgent, &regular, &shutdown);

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
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(false);

        let urgent_task = alloc_task(&pool, CountingTask::new(&URGENT_COUNTER));
        let regular_task = alloc_task(&pool, CountingTask::new(&REGULAR_COUNTER));
        urgent.lock().unwrap().push_back(urgent_task);
        regular.lock().unwrap().push_back(regular_task);

        let core = WorkerCore::new(&urgent, &regular, &shutdown);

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
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(false);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        regular.lock().unwrap().push_back(task);

        let core = WorkerCore::new(&urgent, &regular, &shutdown);

        assert_eq!(core.run_one_iteration(), IterationResult::ExecutedRegular);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shutdown_prevents_regular_task_execution() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        COUNTER.store(0, Ordering::Relaxed);

        let pool = MultiPool::new();
        let urgent = Mutex::new(VecDeque::new());
        let regular = Mutex::new(VecDeque::new());
        let shutdown = AtomicBool::new(true);

        let task = alloc_task(&pool, CountingTask::new(&COUNTER));
        regular.lock().unwrap().push_back(task);

        let core = WorkerCore::new(&urgent, &regular, &shutdown);

        // Shutdown takes priority over regular tasks.
        assert_eq!(core.run_one_iteration(), IterationResult::Shutdown);
        assert_eq!(COUNTER.load(Ordering::Relaxed), 0);
    }
}

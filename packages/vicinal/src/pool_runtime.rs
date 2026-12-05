//! Pool-wide terminal state shared by every policy-created worker group.

use std::any::Any;
use std::collections::VecDeque;
use std::mem::replace;
use std::ops::ControlFlow;
#[cfg(test)]
use std::panic::panic_any;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(test)]
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(test)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Result as ThreadResult;

use events_once::EventLake;
use tracing::error;

use crate::hooks::{
    ErasedTaskObserver, PoolHooks, PoolHooksConfig, RetainedLifecycleHook, RetainedTaskHook,
    TaskEvents, TaskHook, TaskKind, TaskObserverEnd, TaskOutcome, TaskPriority, WorkerEvent,
    contain_hook_panic, invoke_retained_task_cancelled,
};
use crate::pool_inner::POOL_LOG_TARGET;
use crate::worker_policy::WorkerGroupId;
use crate::{
    ErasedTaskHandle, NEVER_POISONED, PanicFailures, ThreadInit, WorkerGroupState,
    extract_panic_message,
};

/// Coordinates terminal state, group registration, failure ownership and worker participation.
///
/// It is shared by the pool, schedulers and every policy-created worker. Ref:
/// docs/implementation/ownership-and-coordination.md and docs/implementation/worker-lifecycle.md.
pub(crate) struct PoolRuntime {
    pool_id: u64,
    pool_name: Arc<str>,
    // Failed construction must release the callback on the builder, even while
    // a departed policy thread still owns a runtime handle.
    thread_init: Mutex<Option<Arc<ThreadInit>>>,
    hooks: PoolHooks,
    shutdown: AtomicBool,
    poisoned: AtomicBool,
    groups: Mutex<Vec<RegisteredGroup>>,
    workers: Mutex<WorkerLifecycle>,
    workers_changed: Condvar,
    #[cfg(test)]
    pub(crate) before_worker_wait:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    // Signals the fixture while a live reservation still holds the builder at the wait.
    #[cfg(test)]
    pub(crate) before_binding_wait: OnceLock<Sender<()>>,
    failure: Mutex<FailureState>,
    pub(crate) result_channel_pool: EventLake,
}

impl PoolRuntime {
    pub(crate) fn new(
        pool_id: u64,
        pool_name: String,
        thread_init: Option<ThreadInit>,
        hooks: PoolHooksConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool_id,
            pool_name: Arc::from(pool_name),
            thread_init: Mutex::new(thread_init.map(Arc::new)),
            hooks: PoolHooks::new(hooks),
            shutdown: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            groups: Mutex::new(Vec::new()),
            workers: Mutex::new(WorkerLifecycle::default()),
            workers_changed: Condvar::new(),
            #[cfg(test)]
            before_worker_wait: OnceLock::new(),
            #[cfg(test)]
            before_binding_wait: OnceLock::new(),
            failure: Mutex::new(FailureState::Vacant),
            result_channel_pool: EventLake::new(),
        })
    }

    // Pool IDs identify diagnostic events; the dedicated tracing integration target checks their
    // presence separately from the library-only mutation boundary.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn pool_id(&self) -> u64 {
        self.pool_id
    }

    pub(crate) fn pool_name(&self) -> &str {
        &self.pool_name
    }

    /// Gives an initializing worker a callback reference without holding the slot lock.
    pub(crate) fn thread_init(&self) -> Option<Arc<ThreadInit>> {
        self.thread_init.lock().expect(NEVER_POISONED).clone()
    }

    /// Releases the initializer after participating workers have left its owning lifecycle.
    pub(crate) fn release_thread_init(&self) {
        let callback = self.thread_init.lock().expect(NEVER_POISONED).take();
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(callback))) {
            self.fail(PanicFailures::new(payload));
        }
    }

    pub(crate) fn notify_group_added(&self, group_id: WorkerGroupId) {
        self.hooks.notify_group_added(&self.pool_name, group_id);
    }

    pub(crate) fn notify_worker_ready(&self, group_id: WorkerGroupId) {
        self.hooks.notify_worker_ready(&self.pool_name, group_id);
    }

    pub(crate) fn notify_worker_leaving(&self, group_id: WorkerGroupId) {
        self.hooks.notify_worker_leaving(&self.pool_name, group_id);
    }

    pub(crate) fn notify_pool_stopped(&self) {
        self.hooks.notify_pool_stopped(&self.pool_name);
    }

    pub(crate) fn release_hooks(&self) {
        self.hooks.release(&self.pool_name);
    }

    pub(crate) fn task_event_mask(&self) -> TaskEvents {
        self.hooks.task_event_mask()
    }

    pub(crate) fn retain_admitted_task_hook(&self) -> Option<RetainedTaskHook<'_>> {
        self.hooks.retain_admitted_task_hook(&self.pool_name)
    }

    pub(crate) fn notify_task_started(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        self.hooks
            .notify_task_started(&self.pool_name, group_id, priority, kind);
    }

    pub(crate) fn notify_task_finished(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
        outcome: TaskOutcome,
    ) {
        self.hooks
            .notify_task_finished(&self.pool_name, group_id, priority, kind, outcome);
    }

    pub(crate) fn has_lifecycle_hook(&self) -> bool {
        self.hooks.has_lifecycle()
    }

    pub(crate) fn retain_cancelled_task_hook(&self) -> Option<TaskHook> {
        self.hooks.retain_cancelled_task_hook()
    }

    pub(crate) fn invoke_retained_task_cancelled(
        &self,
        hook: TaskHook,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        invoke_retained_task_cancelled(hook, &self.pool_name, group_id, priority, kind);
    }

    pub(crate) fn notify_task_cancelled(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        self.hooks
            .notify_task_cancelled(&self.pool_name, group_id, priority, kind);
    }

    pub(crate) fn create_task_observer(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) -> Option<Box<dyn ErasedTaskObserver>> {
        self.hooks
            .create_task_observer(&self.pool_name, group_id, priority, kind)
    }

    /// Invokes `TaskObserver::started` behind panic containment, runs `body` while holding the
    /// returned worker-local guard on the stack, and drops the guard behind panic containment.
    pub(crate) fn run_observer_started(
        &self,
        observer: &mut dyn ErasedTaskObserver,
        group_id: WorkerGroupId,
        body: &mut dyn FnMut(),
    ) {
        observer.run_started(
            &self.pool_name,
            WorkerEvent::new(&self.pool_name, group_id),
            body,
        );
    }

    /// Invokes `TaskObserver::finished` behind panic containment, transferring the owned box to
    /// the terminal callback.
    pub(crate) fn run_observer_finished(
        &self,
        observer: Box<dyn ErasedTaskObserver>,
        outcome: TaskObserverEnd,
    ) {
        contain_hook_panic(&self.pool_name, "TaskObserver::finished", || {
            observer.finished(outcome);
        });
    }

    // A false shutdown predicate prevents workers from leaving their terminal-state wait.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn is_shutdown(&self) -> bool {
        // Acquisition observes terminal state published by stop_workers.
        self.shutdown.load(Ordering::Acquire)
    }

    pub(crate) fn is_poisoned(&self) -> bool {
        // Poison is only an admission/terminal signal; failure payload ownership is separately
        // protected by the failure mutex and FailureState.
        self.poisoned.load(Ordering::Acquire)
    }

    // Omitting terminal registration strands participating workers outside shutdown scans.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn register_group(&self, group: &Arc<WorkerGroupState>) {
        let mut groups = self.groups.lock().expect(NEVER_POISONED);
        if self.is_poisoned() {
            drop(groups);
            panic!("cannot add a worker group to a poisoned pool");
        }

        groups.push(RegisteredGroup {
            state: Arc::clone(group),
        });
        if self.is_shutdown() {
            group.signal_shutdown();
        }
    }

    pub(crate) fn begin_worker(&self) -> ControlFlow<()> {
        // The worker mutex synchronizes participation with the shutdown waiter. Checking
        // shutdown while holding it prevents a worker from entering after the last wait ends.
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        if self.is_shutdown() {
            return ControlFlow::Break(());
        }

        workers.active = workers.active.checked_add(1).expect(
            "the process cannot allocate more participating workers than addressable memory",
        );
        ControlFlow::Continue(())
    }

    /// Enables builder-owned tracking for workers reserved by policy binding.
    pub(crate) fn begin_worker_binding(&self) {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        assert!(
            !workers.binding,
            "policy binding begins only once per pool runtime"
        );
        workers.binding = true;
    }

    /// Returns whether a worker belongs to the current policy-binding phase.
    pub(crate) fn reserve_binding_worker(&self) -> bool {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        if !workers.binding {
            return false;
        }

        workers.binding_workers = workers
            .binding_workers
            .checked_add(1)
            .expect("reserved workers cannot exceed the process's addressable handle capacity");
        true
    }

    /// Releases the builder's readiness target after initialization or cancellation.
    // Omitting this decrement and notification can leave binding waiting forever.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn complete_binding_worker(&self) {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        workers.binding_workers = workers
            .binding_workers
            .checked_sub(1)
            .expect("completing a binding reservation requires one outstanding reservation");
        self.workers_changed.notify_all();
    }

    /// Stops assigning newly reserved workers to the completed binding phase.
    pub(crate) fn end_worker_binding(&self) {
        self.workers.lock().expect(NEVER_POISONED).binding = false;
    }

    /// Waits for binding-time worker reservations to resolve unless the pool is poisoned.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn wait_for_binding_workers(&self) {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        while workers.binding_workers != 0 && !self.is_poisoned() {
            #[cfg(test)]
            if let Some(waiting) = self.before_binding_wait.get() {
                // Holding the mutex ensures cancellation cannot overtake the wait.
                _ = waiting.send(());
            }
            workers = self.workers_changed.wait(workers).expect(NEVER_POISONED);
        }
    }

    // Omitting this decrement can leave the shutdown barrier waiting forever.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn end_worker(&self) {
        // Releases the shutdown participation barrier; every successful begin has one end.
        // The notification can satisfy wait_for_workers only after failure cleanup completed.
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        workers.active = workers
            .active
            .checked_sub(1)
            .expect("end_worker pairs exactly with one successful begin_worker call");
        self.workers_changed.notify_all();
    }

    #[cfg_attr(test, mutants::skip)]
    /// Publishes pool shutdown and wakes every registered group to leave its worker loop.
    pub(crate) fn stop_workers(&self) {
        // Release publishes the pool-wide terminal transition before the per-group wakeups.
        let groups = self.groups.lock().expect(NEVER_POISONED);
        self.shutdown.store(true, Ordering::Release);

        for group in groups.iter() {
            group.state.signal_shutdown();
            #[cfg(test)]
            {
                group.state.notify_initialization_failure();
                group
                    .state
                    .mark_startup_failed_if_started(self.is_poisoned());
            }
        }
        self.workers_changed.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn stop_admission(&self) {
        // Release/Acquire publishes only permanent rejection. Failure payload ownership uses
        // the mutex-protected FailureState independently.
        self.poisoned.store(true, Ordering::Release);
        self.stop_workers();
    }

    // A false predicate can wait forever after the last worker has already exited.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn wait_for_workers(&self) {
        // This is the pool-owned barrier, not a join of policy-owned OS threads.
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        while workers.active != 0 {
            #[cfg(test)]
            if let Some(before_wait) = self.before_worker_wait.get() {
                before_wait();
            }
            workers = self.workers_changed.wait(workers).expect(NEVER_POISONED);
        }
    }

    #[cfg(test)]
    pub(crate) fn active_workers(&self) -> usize {
        self.workers.lock().expect(NEVER_POISONED).active
    }

    /// Retains the original worker failure and reports later failures as secondary.
    ///
    /// Ref: docs/implementation/worker-lifecycle.md, "Affinity and failure coordination".
    pub(crate) fn fail(&self, failures: PanicFailures) {
        let (message, lifecycle_hook, secondary) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            match &mut *failure {
                FailureState::Vacant => {
                    let message = extract_panic_message(failures.primary());
                    // Reserve the lifecycle hook before publishing poison so concurrent shutdown
                    // cannot detach the hook in the window between poison publication and
                    // `complete_failure`.
                    let lifecycle_hook = self.hooks.retain_lifecycle_hook(&self.pool_name);
                    *failure = FailureState::Retained(failures);
                    // Publication and permanent admission rejection become one decision for
                    // submissions and reentrant cleanup. Tracing runs only after this release.
                    self.poisoned.store(true, Ordering::Release);
                    (Some(message), lifecycle_hook, None)
                }
                FailureState::Retained(_) => (None, None, Some(failures)),
                FailureState::Unavailable => {
                    drop(failure);
                    (None, None, Some(failures))
                }
            }
        };

        if let Some(secondary) = secondary {
            self.report_secondary_failure(secondary);
            return;
        }

        let Some(message) = message else {
            return;
        };

        if let Some(cleanup) = self.complete_failure(&message, lifecycle_hook) {
            self.report_secondary_failure(cleanup);
        }
    }

    /// Publishes a failure whose submitting thread owns the payload through diagnostic reentry.
    ///
    /// Only first publication performs diagnostics. An already-retained infrastructure panic
    /// remains primary; a new submission panic joins the owned secondary payloads.
    pub(crate) fn fail_for_submission(
        &self,
        payload: Box<dyn Any + Send>,
    ) -> Option<PanicFailures> {
        let (mut failures, message, lifecycle_hook) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            let previous = replace(&mut *failure, FailureState::Unavailable);
            match previous {
                FailureState::Vacant => {
                    let failures = PanicFailures::new(payload);
                    let message = extract_panic_message(failures.primary());
                    // Reserve the lifecycle hook before publishing poison so concurrent shutdown
                    // cannot detach the hook before `complete_failure` delivers `PoolPoisoned`.
                    let lifecycle_hook = self.hooks.retain_lifecycle_hook(&self.pool_name);
                    self.poisoned.store(true, Ordering::Release);
                    (failures, Some(message), lifecycle_hook)
                }
                FailureState::Retained(mut retained) => {
                    retained.append(PanicFailures::new(payload));
                    (retained, None, None)
                }
                FailureState::Unavailable => {
                    drop(failure);
                    self.report_secondary_failure(PanicFailures::new(payload));
                    return None;
                }
            }
        };

        if let Some(message) = message
            && let Some(cleanup) = self.complete_failure(&message, lifecycle_hook)
        {
            failures.append(cleanup);
        }

        Some(failures)
    }

    /// Reports first publication and drains queues without disposing of caught payloads.
    fn complete_failure(
        &self,
        message: &str,
        lifecycle_hook: Option<RetainedLifecycleHook<'_>>,
    ) -> Option<PanicFailures> {
        // Terminal state must be visible before diagnostics can re-enter the pool.
        // The failure-state mutex is no longer held while tracing invokes subscribers.
        self.stop_workers();
        let mut failures = catch_unwind(AssertUnwindSafe(|| {
            error!(
                target: POOL_LOG_TARGET,
                pool_id = self.pool_id,
                message,
                "worker pool infrastructure failed"
            );
        }))
        .err()
        .map(PanicFailures::new);
        self.drain_groups(|result| {
            if let Err(payload) = result {
                let message = extract_panic_message(&payload);
                let mut cleanup = PanicFailures::new(payload);
                cleanup.record_diagnostic(|| {
                    error!(message, "failure during worker pool cleanup");
                });
                PanicFailures::accumulate(&mut failures, cleanup);
            }
        });
        // Emit `PoolPoisoned` after terminal state is published and queues are drained,
        // outside all locks. Hook panics are contained internally and never poison recursively.
        if let Some(hook) = lifecycle_hook {
            hook.notify_pool_poisoned();
        }
        failures
    }

    /// Reports a secondary failure without replacing or re-panicking the retained cause.
    // A no-op still safely disposes of `failures`. Only its diagnostic disappears; the
    // process-isolated tracing integration target, not library mutation tests, observes it.
    #[cfg_attr(test, mutants::skip)]
    fn report_secondary_failure(&self, mut failures: PanicFailures) {
        let message = extract_panic_message(failures.primary());
        failures.record_diagnostic(|| {
            trace_secondary_failure(self.pool_id, &message);
        });
    }

    /// Drains every registered queue outside the registry lock after terminal publication.
    pub(crate) fn drain_groups(&self, mut record_failure: impl FnMut(ThreadResult<()>)) {
        let groups = self
            .groups
            .lock()
            .expect(NEVER_POISONED)
            .iter()
            .map(|group| Arc::clone(&group.state))
            .collect::<Vec<_>>();
        for group in groups {
            drain_queue(&group.urgent_queue, &mut record_failure);
            drain_queue(&group.regular_queue, &mut record_failure);
        }
    }

    /// Transfers a runtime-retained failure exactly once to the next scheduler submission.
    ///
    /// An unavailable submission-owned payload remains unavailable so reentrant shutdown
    /// cannot consume it.
    pub(crate) fn take_failure(&self) -> Option<PanicFailures> {
        let mut failure = self.failure.lock().expect(NEVER_POISONED);
        match replace(&mut *failure, FailureState::Unavailable) {
            FailureState::Retained(failures) => Some(failures),
            FailureState::Vacant => {
                *failure = FailureState::Vacant;
                None
            }
            FailureState::Unavailable => None,
        }
    }
}

/// Keeps one group state alive for runtime-wide signaling and terminal cleanup.
///
/// Registration decouples worker lifecycle management from policy-owned `WorkerGroup` handles,
/// so shutdown can reach every created group even if a policy drops its own handle.
struct RegisteredGroup {
    state: Arc<WorkerGroupState>,
}

/// Tracks which boundary owns propagation of infrastructure and incidental failures.
///
/// The retained owner keeps the first payload primary and later failures secondary. Ownership
/// stays explicit so a worker, submission and later cleanup cannot consume the same payload
/// concurrently.
enum FailureState {
    Vacant,
    Retained(PanicFailures),
    Unavailable,
}

/// Counts live participation and outstanding binding targets for shutdown barriers.
///
/// The runtime uses one synchronized lifecycle so policy binding, worker startup and
/// pool destruction agree on when every participating thread has left the pool.
#[derive(Default)]
struct WorkerLifecycle {
    active: usize,
    binding: bool,
    binding_workers: usize,
}

fn drain_queue(
    queue: &Mutex<VecDeque<ErasedTaskHandle>>,
    record_failure: &mut impl FnMut(ThreadResult<()>),
) {
    loop {
        let task = queue.lock().expect(NEVER_POISONED).pop_front();
        let Some(task) = task else {
            return;
        };

        record_failure(catch_unwind(AssertUnwindSafe(|| drop(task))));
    }
}

/// Emits the common incidental infrastructure-failure event from its owner boundary.
// Output assertions belong to the process-isolated tracing integration target.
#[cfg_attr(test, mutants::skip)]
fn trace_secondary_failure(pool_id: u64, message: &str) {
    error!(
        target: POOL_LOG_TARGET,
        pool_id,
        message,
        "secondary worker pool infrastructure failure"
    );
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::any::Any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::with_default;
    use tracing::{Event, Metadata, Subscriber};

    use super::*;

    /// Verifies failure state before a tracing callback attempts to re-enter runtime access.
    struct InspectingSubscriber {
        runtime: Arc<PoolRuntime>,
        state_was_ready: Arc<AtomicBool>,
    }

    impl Subscriber for InspectingSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, _event: &Event<'_>) {
            // The callback runs synchronously in with_default; this flag communicates the
            // observation back to the same thread, not a cross-thread lifecycle barrier.
            self.state_was_ready.store(
                self.runtime.is_shutdown()
                    && self.runtime.is_poisoned()
                    && self.runtime.failure.try_lock().is_ok(),
                Ordering::Relaxed,
            );
            panic_any("failure subscriber panicked");
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[test]
    fn ending_worker_binding_rejects_later_reservations() {
        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());

        runtime.begin_worker_binding();
        assert!(runtime.reserve_binding_worker());
        runtime.complete_binding_worker();
        runtime.end_worker_binding();

        assert!(!runtime.reserve_binding_worker());
    }

    #[test]
    fn diagnostic_panic_does_not_replace_retained_infrastructure_failure() {
        /// Identifies the original infrastructure payload before diagnostics run.
        struct OriginalFailure;

        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());
        let state_was_ready = Arc::new(AtomicBool::new(false));
        let subscriber = InspectingSubscriber {
            runtime: Arc::clone(&runtime),
            state_was_ready: Arc::clone(&state_was_ready),
        };

        with_default(subscriber, || {
            let failure: Box<dyn Any + Send> = Box::new(OriginalFailure);
            runtime.fail(PanicFailures::new(failure));
        });

        assert!(state_was_ready.load(Ordering::Relaxed));
        let failure = runtime
            .take_failure()
            .expect("the infrastructure failure remains claimable")
            .into_primary();
        assert!(failure.is::<OriginalFailure>());
    }

    #[test]
    fn secondary_payload_is_disposed_without_entering_shared_retention() {
        struct SecondaryPayload(Arc<AtomicUsize>);

        impl Drop for SecondaryPayload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());
        runtime.fail(PanicFailures::new(Box::new("primary")));
        let drops = Arc::new(AtomicUsize::new(0));

        runtime.fail(PanicFailures::new(Box::new(SecondaryPayload(Arc::clone(
            &drops,
        )))));

        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let failure = runtime.take_failure().unwrap().into_primary();
        assert_eq!(failure.downcast_ref::<&str>(), Some(&"primary"));
    }

    #[test]
    fn submission_releases_secondary_payload_outside_failure_lock() {
        /// Observes whether payload destruction can re-enter failure ownership without blocking.
        struct ReentrantPayload {
            runtime: Arc<PoolRuntime>,
            unlocked: Arc<AtomicBool>,
        }

        impl Drop for ReentrantPayload {
            fn drop(&mut self) {
                // Destruction and observation run on this test's thread. try_lock makes a
                // broken callback boundary fail immediately rather than deadlocking reentry.
                self.unlocked
                    .store(self.runtime.failure.try_lock().is_ok(), Ordering::Relaxed);
            }
        }

        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());
        runtime.fail(PanicFailures::new(Box::new("primary")));
        let unlocked = Arc::new(AtomicBool::new(false));
        let failures = runtime.fail_for_submission(Box::new(ReentrantPayload {
            runtime: Arc::clone(&runtime),
            unlocked: Arc::clone(&unlocked),
        }));
        drop(failures);

        assert!(unlocked.load(Ordering::Relaxed));
    }
}

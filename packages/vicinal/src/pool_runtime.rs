//! Pool-wide terminal state shared by every policy-created worker group.

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::mem::replace;
use std::ops::ControlFlow;
#[cfg(test)]
use std::panic::panic_any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
#[cfg(test)]
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::Result as ThreadResult;

use events_once::EventLake;
use tracing::error;

use crate::hooks::{
    PoolHooks, PoolHooksConfig, RetainedLifecycleHook, RetainedTaskHook, TaskExecutionObserver,
    TaskHookPanic, TaskHookSnapshot, TaskObserverEnd, TaskObserverPanic, wrap_observer_panic,
};
use crate::pool_inner::POOL_LOG_TARGET;
use crate::worker_policy::WorkerGroupId;
use crate::{
    ErasedTaskHandle, NEVER_POISONED, PanicFailures, ThreadInit, WorkerGroupState,
    extract_panic_message, with_task_failure_cleanup,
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
    // The first stop request decides whether workers leaving the loop are cleaning up poison
    // or ordinary shutdown. A later failure must not reclassify a clean stop.
    shutdown: OnceLock<StopReason>,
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
    // Signals that a worker is registered and is about to wait for binding to finish.
    #[cfg(test)]
    pub(crate) before_worker_binding_wait: OnceLock<Sender<()>>,
    #[cfg(test)]
    // Lets a publishing policy thread finish once construction reaches the publication barrier.
    pub(crate) before_build_failure_wait: OnceLock<Sender<()>>,
    #[cfg(test)]
    before_group_registration: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    // Pauses after reporting cleanup and before ending publication.
    pub(crate) before_failure_publication_finish:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    failure: Mutex<FailureState>,
    // Cleanup scopes use per-runtime thread membership when their thread-local key is being
    // destroyed. This map never calls user code while locked, so destructor reentry remains safe.
    failure_cleanup_scopes: Mutex<HashMap<usize, usize>>,
    // Only construction waits for a publisher; reentrant submissions must never wait on it.
    failure_published: Condvar,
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
            shutdown: OnceLock::new(),
            poisoned: AtomicBool::new(false),
            groups: Mutex::new(Vec::new()),
            workers: Mutex::new(WorkerLifecycle::default()),
            workers_changed: Condvar::new(),
            #[cfg(test)]
            before_worker_wait: OnceLock::new(),
            #[cfg(test)]
            before_binding_wait: OnceLock::new(),
            #[cfg(test)]
            before_worker_binding_wait: OnceLock::new(),
            #[cfg(test)]
            before_build_failure_wait: OnceLock::new(),
            #[cfg(test)]
            before_group_registration: OnceLock::new(),
            #[cfg(test)]
            before_failure_publication_finish: OnceLock::new(),
            failure: Mutex::new(FailureState::Vacant),
            failure_cleanup_scopes: Mutex::new(HashMap::new()),
            failure_published: Condvar::new(),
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

    /// Returns the pool-name handle for one-time group observation setup.
    pub(crate) fn pool_name_arc(&self) -> &Arc<str> {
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

    /// Keeps the group notification callback alive until its failure is published.
    pub(crate) fn retain_group_added_hook(&self) -> Option<RetainedLifecycleHook<'_>> {
        self.hooks.retain_lifecycle_hook(&self.pool_name)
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

    /// Detaches pool and group hook ownership after terminal task cleanup.
    pub(crate) fn release_hooks(&self) {
        let task_hooks = {
            let groups = self.groups.lock().expect(NEVER_POISONED);
            groups
                .iter()
                .filter_map(|group| group.state.release_task_dispatch())
                .collect::<Vec<_>>()
        };
        self.hooks.release(&self.pool_name);
        drop(task_hooks);
    }

    pub(crate) fn retain_admitted_task_hook(&self) -> Option<RetainedTaskHook<'_>> {
        self.hooks.retain_admitted_task_hook(&self.pool_name)
    }

    pub(crate) fn has_lifecycle_hook(&self) -> bool {
        self.hooks.has_lifecycle()
    }

    pub(crate) fn retain_task_hook_snapshot(&self) -> Option<TaskHookSnapshot> {
        self.hooks.retain_task_hook_snapshot(&self.pool_name)
    }

    /// Returns whether submissions need execution-side task observation wrappers.
    pub(crate) fn has_worker_task_hook(&self) -> bool {
        !self
            .hooks
            .task_event_mask()
            .intersection(
                crate::hooks::TaskEvents::STARTED
                    | crate::hooks::TaskEvents::FINISHED
                    | crate::hooks::TaskEvents::CANCELLED,
            )
            .is_empty()
    }

    /// Runs the consuming terminal callback and identifies its panic as an observer failure.
    pub(crate) fn run_observation_finished<O: TaskExecutionObserver>(
        &self,
        observer: O,
        outcome: TaskObserverEnd,
    ) {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            observer.finished(&self.pool_name, outcome);
        })) {
            wrap_observer_panic(payload);
        }
    }

    // A false shutdown predicate prevents workers from leaving their terminal-state wait.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.get().is_some()
    }

    pub(crate) fn is_poisoned(&self) -> bool {
        // Poison is only an admission/terminal signal; failure payload ownership is separately
        // protected by the failure mutex and FailureState.
        self.poisoned.load(Ordering::Acquire)
    }

    // Omitting terminal registration strands participating workers outside shutdown scans.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn register_group(self: &Arc<Self>, group: &Arc<WorkerGroupState>) {
        #[cfg(test)]
        if let Some(before_registration) = self.before_group_registration.get() {
            before_registration();
        }
        let mut groups = self.groups.lock().expect(NEVER_POISONED);
        if self.is_poisoned() {
            drop(groups);
            panic!("cannot add a worker group to a poisoned pool");
        }

        let task_hook = if self.is_shutdown() {
            None
        } else {
            self.retain_task_hook_snapshot()
        };
        group.initialize_task_dispatch(self, task_hook);
        groups.push(RegisteredGroup {
            state: Arc::clone(group),
        });
        let late_task_hook = if self.is_shutdown() {
            // A group can finish snapshot construction just after shutdown release inspected the
            // registry. Detach that late copy before exposing the terminal group.
            group.signal_shutdown();
            group.release_task_dispatch()
        } else {
            None
        };
        drop(groups);
        drop(late_task_hook);
    }

    #[cfg(test)]
    pub(crate) fn observe_group_registration(
        &self,
        observe: impl Fn() + Send + Sync + UnwindSafe + RefUnwindSafe + 'static,
    ) {
        assert!(
            self.before_group_registration
                .set(Box::new(observe))
                .is_ok(),
            "registration observation is installed once"
        );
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

    /// Releases workers to initialize after binding has finished.
    pub(crate) fn end_worker_binding(&self) {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        workers.binding = false;
        self.workers_changed.notify_all();
    }

    /// Holds registered workers until binding finishes or shutdown interrupts it.
    // A mutated wait predicate can leave a registered worker asleep after the final binding or
    // shutdown notification. No later event can distinguish that from a slow worker without
    // using a timeout, and construction then waits indefinitely for its participation to end.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn wait_for_worker_binding(&self) -> ControlFlow<()> {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        while workers.binding && !self.is_shutdown() {
            #[cfg(test)]
            if let Some(waiting) = self.before_worker_binding_wait.get() {
                _ = waiting.send(());
            }
            workers = self.workers_changed.wait(workers).expect(NEVER_POISONED);
        }
        if self.is_shutdown() || self.is_poisoned() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Waits for binding-time worker reservations unless startup has stopped.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn wait_for_binding_workers(&self) {
        let mut workers = self.workers.lock().expect(NEVER_POISONED);
        while workers.binding_workers != 0 && !self.is_shutdown() && !self.is_poisoned() {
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
        self.signal_stop(StopReason::Shutdown);
    }

    /// Returns the reason for an observed stop, not whether the pool has since been poisoned.
    pub(crate) fn stopped_for_failure(&self) -> bool {
        matches!(self.shutdown.get(), Some(StopReason::Failure))
    }

    /// Returns whether this runtime still owns the failure that stopped the pool.
    pub(crate) fn has_retained_selected_failure(&self) -> bool {
        if !self.stopped_for_failure() {
            return false;
        }

        matches!(
            *self.failure.lock().expect(NEVER_POISONED),
            FailureState::Publishing(_) | FailureState::Retained(_)
        )
    }

    /// Records one cleanup scope for this thread in the TLS-teardown fallback.
    pub(crate) fn enter_failure_cleanup_scope(&self, thread_token: usize) {
        let mut scopes = self.failure_cleanup_scopes.lock().expect(NEVER_POISONED);
        let depth = scopes.entry(thread_token).or_default();
        *depth = depth
            .checked_add(1)
            .expect("nested cleanup depth cannot exceed the process address space");
    }

    /// Removes one cleanup scope after its user callback has finished.
    pub(crate) fn leave_failure_cleanup_scope(&self, thread_token: usize) {
        let mut scopes = self.failure_cleanup_scopes.lock().expect(NEVER_POISONED);
        let depth = scopes
            .get_mut(&thread_token)
            .expect("a fallback cleanup guard owns one runtime scope");
        *depth = depth
            .checked_sub(1)
            .expect("a fallback cleanup scope cannot be removed twice");
        if *depth == 0 {
            scopes.remove(&thread_token);
        }
    }

    /// Returns whether this thread has a cleanup scope in the TLS-teardown fallback.
    pub(crate) fn failure_cleanup_scope_in_fallback(&self, thread_token: usize) -> bool {
        self.failure_cleanup_scopes
            .lock()
            .expect(NEVER_POISONED)
            .contains_key(&thread_token)
    }

    fn signal_stop(&self, reason: StopReason) {
        // Publish the stop reason before waking any worker. Registration uses this same lock,
        // so every group either receives this signal or observes the stop during registration.
        let groups = self.groups.lock().expect(NEVER_POISONED);
        {
            // Serialize stop publication with the worker's predicate check and wait. Otherwise
            // the notification could precede the wait and leave a binding worker stranded.
            let _workers = self.workers.lock().expect(NEVER_POISONED);
            _ = self.shutdown.set(reason);
            self.workers_changed.notify_all();
        }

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

    /// Returns whether this boundary published the first failure.
    ///
    /// Ref: docs/implementation/worker-lifecycle.md, "Affinity and failure coordination".
    pub(crate) fn fail(&self, failures: PanicFailures) -> bool {
        let failures = unwrap_hook_failures(failures);
        let (message, mut lifecycle_hook) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            if !matches!(*failure, FailureState::Vacant) {
                drop(failure);
                self.report_secondary_failure(failures);
                return false;
            }
            let message = extract_panic_message(failures.primary());
            // Reserve the hook before publishing poison so shutdown cannot detach it before
            // reporting. Release the lock before any diagnostic or callback can reenter.
            let lifecycle_hook = self.hooks.retain_lifecycle_hook(&self.pool_name);
            *failure = FailureState::Publishing(Some(failures));
            self.poisoned.store(true, Ordering::Release);
            (message, lifecycle_hook)
        };

        match catch_unwind(AssertUnwindSafe(|| {
            self.complete_failure(&message, lifecycle_hook.as_mut())
        })) {
            Ok(cleanup) => self.finish_failure_publication(cleanup),
            Err(payload) => {
                self.finish_failure_publication(Some(PanicFailures::new(payload)));
            }
        }
        drop(lifecycle_hook);
        true
    }

    /// Reserves the first callback failure without completing publication.
    ///
    /// The caller has invoked a terminal callback and must run any remaining terminal hook while
    /// admission is already closed. Submissions can claim the panic before reporting finishes.
    pub(crate) fn reserve_callback_failure(
        &self,
        failures: PanicFailures,
    ) -> Result<ReservedCallbackFailure<'_>, PanicFailures> {
        let failures = unwrap_hook_failures(failures);
        let (lifecycle_hook, message) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            if !matches!(*failure, FailureState::Vacant) {
                return Err(failures);
            }

            let lifecycle_hook = self.hooks.retain_lifecycle_hook(&self.pool_name);
            let message = extract_panic_message(failures.primary());
            *failure = FailureState::Publishing(Some(failures));
            self.poisoned.store(true, Ordering::Release);
            (lifecycle_hook, message)
        };
        // The terminal callback that reserved this failure still needs to finish running its
        // remaining hooks. Stop workers now so another worker cannot take queued work while that
        // callback is blocked.
        self.signal_stop(StopReason::Failure);

        Ok(ReservedCallbackFailure {
            runtime: self,
            lifecycle_hook,
            message,
        })
    }

    /// Reports a later hook failure without replacing the first cause.
    pub(crate) fn fail_cleanup_hook(&self, failures: PanicFailures) -> bool {
        self.fail(failures)
    }

    /// Reports task cleanup failures without replacing an earlier failure.
    pub(crate) fn fail_task_cleanup(
        &self,
        failures: PanicFailures,
        _handling_failure: bool,
    ) -> bool {
        self.fail(failures)
    }

    /// Claims a policy panic before unwinding the selection guard wakes the group's workers.
    pub(crate) fn propagate_selection_failure(&self, payload: Box<dyn Any + Send>) -> ! {
        let claim = self.fail_for_submission(payload);
        resume_unwind(Box::new(ClaimedSelectionFailure(claim)));
    }

    /// Publishes a failure whose submitting thread owns the payload through diagnostic reentry.
    ///
    /// Only first publication performs diagnostics. An already-retained infrastructure panic
    /// remains primary; a new submission panic is reported separately.
    pub(crate) fn fail_for_submission(
        &self,
        payload: Box<dyn Any + Send>,
    ) -> Option<PanicFailures> {
        let payload = match payload.downcast::<ClaimedSelectionFailure>() {
            Ok(claimed) => return claimed.0,
            Err(payload) => payload,
        };
        let payload = unwrap_hook_payload(payload);
        let (failures, message, mut lifecycle_hook) = {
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
                FailureState::Retained(retained) => {
                    drop(failure);
                    self.report_secondary_failure(PanicFailures::new(payload));
                    (retained, None, None)
                }
                FailureState::Publishing(mut publishing) => {
                    let retained = publishing.take();
                    *failure = FailureState::Publishing(publishing);
                    drop(failure);
                    self.report_secondary_failure(PanicFailures::new(payload));
                    return retained;
                }
                FailureState::Unavailable => {
                    drop(failure);
                    self.report_secondary_failure(PanicFailures::new(payload));
                    return None;
                }
            }
        };

        if let Some(message) = message {
            match catch_unwind(AssertUnwindSafe(|| {
                self.complete_failure(&message, lifecycle_hook.as_mut())
            })) {
                Ok(Some(cleanup)) => self.report_secondary_failure(unwrap_hook_failures(cleanup)),
                Ok(None) => {}
                Err(payload) => {
                    self.report_secondary_failure(PanicFailures::new(payload));
                }
            }
            if let Some(payload) = lifecycle_hook.and_then(RetainedLifecycleHook::release) {
                self.report_secondary_failure(PanicFailures::new(payload));
            }
        }

        Some(failures)
    }

    /// Claims the first callback panic for direct propagation, discarding later failures.
    pub(crate) fn fail_for_direct_callback(
        &self,
        payload: Box<dyn Any + Send>,
    ) -> Option<PanicFailures> {
        self.fail_for_direct_propagation_inner(payload, true)
    }

    /// Claims a cleanup panic so reentrant submission cannot steal its payload.
    pub(crate) fn fail_for_direct_propagation(
        &self,
        payload: Box<dyn Any + Send>,
    ) -> PanicFailures {
        self.fail_for_direct_propagation_inner(payload, false)
            .expect("incidental cleanup panics are propagated even after a pool failure")
    }

    /// Distinguishes callback failures from incidental cleanup panics at the direct boundary.
    fn fail_for_direct_propagation_inner(
        &self,
        payload: Box<dyn Any + Send>,
        discard_secondary: bool,
    ) -> Option<PanicFailures> {
        let payload = unwrap_hook_payload(payload);
        let (mut failures, message, mut lifecycle_hook) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            let previous = replace(&mut *failure, FailureState::Unavailable);
            match previous {
                FailureState::Vacant => {
                    let failures = PanicFailures::new(payload);
                    let message = extract_panic_message(failures.primary());
                    let lifecycle_hook = self.hooks.retain_lifecycle_hook(&self.pool_name);
                    self.poisoned.store(true, Ordering::Release);
                    (failures, message, lifecycle_hook)
                }

                previous => {
                    *failure = previous;
                    drop(failure);
                    let failures = PanicFailures::new(payload);
                    if discard_secondary {
                        self.report_secondary_failure(failures);
                        return None;
                    }
                    return Some(failures);
                }
            }
        };

        match catch_unwind(AssertUnwindSafe(|| {
            self.complete_failure(&message, lifecycle_hook.as_mut())
        })) {
            Ok(Some(cleanup)) => failures.append(unwrap_hook_failures(cleanup)),
            Ok(None) => {}
            Err(payload) => {
                failures.append(PanicFailures::new(payload));
            }
        }
        if let Some(payload) = lifecycle_hook.and_then(RetainedLifecycleHook::release) {
            failures.append(PanicFailures::new(payload));
        }

        Some(failures)
    }

    /// Completes reporting without changing ownership of the first failure.
    fn finish_failure_publication(&self, cleanup: Option<PanicFailures>) {
        if let Some(cleanup) = cleanup {
            self.report_secondary_failure(unwrap_hook_failures(cleanup));
        }
        #[cfg(test)]
        if let Some(before_finish) = self.before_failure_publication_finish.get() {
            before_finish();
        }

        // The publishing state persists after a submission claims the payload so construction
        // can still wait for reporting. No payload destructor runs while holding this lock.
        let mut failure = self.failure.lock().expect(NEVER_POISONED);
        let FailureState::Publishing(retained) = replace(&mut *failure, FailureState::Unavailable)
        else {
            unreachable!("the first failure remains publishing until reporting finishes");
        };
        if let Some(retained) = retained {
            *failure = FailureState::Retained(retained);
        }
        self.failure_published.notify_all();
    }

    /// Reports first publication and drains queues without disposing of caught payloads.
    fn complete_failure(
        &self,
        message: &str,
        lifecycle_hook: Option<&mut RetainedLifecycleHook<'_>>,
    ) -> Option<PanicFailures> {
        // Terminal state must be visible before diagnostics can re-enter the pool.
        // The failure-state mutex is no longer held while tracing invokes subscribers.
        self.signal_stop(StopReason::Failure);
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
        with_task_failure_cleanup(self, || {
            self.drain_groups(|result| {
                if let Err(payload) = result {
                    let hook_failure = is_hook_panic(&payload);
                    let payload = if hook_failure {
                        unwrap_hook_payload(payload)
                    } else {
                        payload
                    };
                    let message = extract_panic_message(&payload);
                    let primary: Box<dyn Any + Send> = if hook_failure {
                        Box::new(TaskHookPanic::new(payload))
                    } else {
                        payload
                    };
                    let mut cleanup = PanicFailures::new(primary);
                    cleanup.record_diagnostic(|| {
                        error!(message, "failure during worker pool cleanup");
                    });
                    failures = Some(match failures.take() {
                        Some(mut earlier) => {
                            earlier.append(cleanup);
                            earlier
                        }
                        None => cleanup,
                    });
                }
            });
        });
        // Emit `PoolPoisoned` after terminal state is published and queues are drained,
        // outside all locks.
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
        let groups = self.collect_groups_for_drain();
        drain_registered_groups(self, groups, &mut record_failure);
    }

    fn collect_groups_for_drain(&self) -> Vec<Arc<WorkerGroupState>> {
        self.groups
            .lock()
            .expect(NEVER_POISONED)
            .iter()
            .map(|group| Arc::clone(&group.state))
            .collect()
    }

    /// Transfers a runtime-retained failure exactly once to the next scheduler submission.
    ///
    /// An unavailable submission-owned payload remains unavailable so reentrant shutdown
    /// cannot consume it.
    pub(crate) fn take_failure(&self) -> Option<PanicFailures> {
        let mut failure = self.failure.lock().expect(NEVER_POISONED);
        failure.take_retained()
    }

    /// Claims a build failure after its publisher finishes reporting, even when a policy
    /// registers groups on a thread that never participates as a worker.
    pub(crate) fn take_build_failure(&self) -> Option<PanicFailures> {
        let failure = self.failure.lock().expect(NEVER_POISONED);
        self.failure_published
            .wait_while(failure, |state| {
                let publishing = matches!(state, FailureState::Publishing(_));
                #[cfg(test)]
                if publishing && let Some(waiting) = self.before_build_failure_wait.get() {
                    _ = waiting.send(());
                }
                publishing
            })
            .expect(NEVER_POISONED)
            .take_retained()
    }
}

fn is_hook_panic(payload: &Box<dyn Any + Send>) -> bool {
    payload.is::<TaskObserverPanic>() || payload.is::<TaskHookPanic>()
}

fn is_hook_failure(payload: &Box<dyn Any + Send>) -> bool {
    is_hook_panic(payload)
}

fn unwrap_hook_payload(payload: Box<dyn Any + Send>) -> Box<dyn Any + Send> {
    match payload.downcast::<TaskObserverPanic>() {
        Ok(failure) => failure.into_payload(),
        Err(payload) => match payload.downcast::<TaskHookPanic>() {
            Ok(failure) => failure.into_payload(),
            Err(payload) => payload,
        },
    }
}

fn unwrap_hook_failures(mut failures: PanicFailures) -> PanicFailures {
    if is_hook_failure(failures.primary()) {
        let payload = unwrap_hook_payload(failures.take_primary());
        failures.with_primary(payload)
    } else {
        failures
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
    Publishing(Option<PanicFailures>),
    Unavailable,
}

/// Owns lifecycle-hook delivery between callback-failure reservation and publication.
pub(crate) struct ReservedCallbackFailure<'a> {
    runtime: &'a PoolRuntime,
    lifecycle_hook: Option<RetainedLifecycleHook<'a>>,
    message: String,
}

impl ReservedCallbackFailure<'_> {
    /// Reports a later terminal callback panic and completes failure publication.
    pub(crate) fn finish(mut self, later_failure: Option<PanicFailures>) {
        if let Some(failures) = later_failure {
            _ = self.runtime.fail_cleanup_hook(failures);
        }

        match catch_unwind(AssertUnwindSafe(|| {
            self.runtime
                .complete_failure(&self.message, self.lifecycle_hook.as_mut())
        })) {
            Ok(cleanup) => self.runtime.finish_failure_publication(cleanup),
            Err(payload) => self
                .runtime
                .finish_failure_publication(Some(PanicFailures::new(payload))),
        }
        drop(self.lifecycle_hook.take());
    }
}

impl FailureState {
    /// Transfers the first cause even while its publisher is still running callbacks.
    fn take_retained(&mut self) -> Option<PanicFailures> {
        match self {
            Self::Publishing(failures) => failures.take(),
            Self::Retained(_) => match replace(self, Self::Unavailable) {
                Self::Retained(failures) => Some(failures),
                _ => unreachable!("the retained state was just observed"),
            },
            Self::Vacant | Self::Unavailable => None,
        }
    }
}

/// Carries the selecting submission's claim to its surrounding task cleanup boundary without
/// asking the runtime to publish or claim that panic a second time.
struct ClaimedSelectionFailure(Option<PanicFailures>);

/// Identifies the request that actually stopped workers, independently of subsequent failures.
enum StopReason {
    Shutdown,
    Failure,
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
    runtime: &PoolRuntime,
    queue: &Mutex<VecDeque<ErasedTaskHandle>>,
    record_failure: &mut impl FnMut(ThreadResult<()>),
) {
    loop {
        let task = queue.lock().expect(NEVER_POISONED).pop_front();
        let Some(task) = task else {
            return;
        };

        // Queued task cleanup normally poisons the pool. Shutdown retains that contract even when
        // invoked while another destructor is unwinding.
        let result = if runtime.has_retained_selected_failure() {
            with_task_failure_cleanup(runtime, || catch_unwind(AssertUnwindSafe(|| drop(task))))
        } else {
            catch_unwind(AssertUnwindSafe(|| drop(task)))
        };
        record_failure(result);
    }
}

fn drain_registered_groups(
    runtime: &PoolRuntime,
    groups: Vec<Arc<WorkerGroupState>>,
    record_failure: &mut impl FnMut(ThreadResult<()>),
) {
    for group in groups {
        drain_queue(runtime, &group.urgent_queue, record_failure);
        drain_queue(runtime, &group.regular_queue, record_failure);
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
    use std::sync::mpsc::channel;
    use std::thread::spawn;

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
        let later = ReentrantPayload {
            runtime: Arc::clone(&runtime),
            unlocked: Arc::clone(&unlocked),
        };
        let failures = runtime.fail_for_submission(Box::new(TaskHookPanic::new(Box::new(later))));

        // An independent submission hook failure neither replaces the worker cause nor
        // holds its lock while disposing of the secondary payload.
        assert_eq!(
            failures.unwrap().primary().downcast_ref::<&str>(),
            Some(&"primary")
        );
        assert!(unlocked.load(Ordering::Relaxed));
    }

    #[test]
    fn publishing_failure_is_claimable_before_cleanup_finishes() {
        testing::with_watchdog(check_publishing_failure_ownership);
    }

    fn check_publishing_failure_ownership() {
        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());
        let (entered, arrival) = channel();
        // Only the publishing thread owns the sender. If publication skips its checkpoint
        // or the thread unwinds, the receiver disconnects instead of awaiting a timeout.
        let entered = Arc::new(entered);
        let checkpoint = Arc::downgrade(&entered);
        let (release, wait) = channel();
        let wait = Mutex::new(wait);
        runtime
            .before_failure_publication_finish
            .set(Box::new(move || {
                checkpoint.upgrade().unwrap().send(()).unwrap();
                wait.lock().unwrap().recv().unwrap();
            }))
            .unwrap_or_else(|_| panic!("the publication pause is installed once"));

        let publisher = spawn({
            let runtime = Arc::clone(&runtime);
            move || {
                runtime.fail(PanicFailures::new(Box::new("primary")));
                drop(entered);
            }
        });
        arrival.recv().unwrap();
        runtime.fail(PanicFailures::new(Box::new(TaskObserverPanic::new(
            Box::new("unrelated observer"),
        ))));
        let failure = runtime
            .take_failure()
            .expect("the original cause is claimable during publication");
        assert_eq!(failure.primary().downcast_ref::<&str>(), Some(&"primary"));
        assert!(runtime.take_failure().is_none());
        release.send(()).unwrap();
        publisher.join().unwrap();
        assert!(runtime.take_failure().is_none());
    }

    #[test]
    fn unclaimed_failure_is_dropped_with_runtime() {
        struct Payload(Arc<AtomicUsize>);

        impl Drop for Payload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());
        runtime.fail(PanicFailures::new(Box::new(Payload(Arc::clone(&drops)))));
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(runtime);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shutdown_hook_panic_does_not_consume_retained_worker_failure() {
        struct WorkerFailure;

        let runtime = PoolRuntime::new(1, "test".to_string(), None, PoolHooksConfig::default());
        runtime.fail(PanicFailures::new(Box::new(WorkerFailure)));

        let shutdown = runtime.fail_for_direct_propagation(Box::new("shutdown hook failure"));
        assert_eq!(
            shutdown.primary().downcast_ref::<&str>(),
            Some(&"shutdown hook failure")
        );

        let worker = runtime.take_failure().unwrap();
        assert!(worker.primary().is::<WorkerFailure>());
    }

    #[test]
    fn later_failure_drain_retains_cleanup_scope() {
        let runtime = PoolRuntime::new(
            0,
            "later-drain".to_owned(),
            None,
            PoolHooksConfig::default(),
        );
        let groups = crate::worker_policy::WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("later-drain");
        let state = group.state();
        let scoped = Arc::new(AtomicBool::new(false));
        let task = crate::init_task(
            state.task_pool.lock().unwrap().alloc_uninit_box(),
            crate::pool_inner::OnDrop(Some(Box::new({
                let runtime = Arc::clone(&runtime);
                let scoped = Arc::clone(&scoped);
                move || {
                    scoped.store(
                        crate::cleaning_task_after_failure(&runtime),
                        Ordering::Release,
                    );
                }
            }))),
        );
        assert!(runtime.fail(PanicFailures::new(Box::new("selected failure"))));
        state.regular_queue.lock().unwrap().push_back(task);

        runtime.drain_groups(|result| result.unwrap());

        assert!(scoped.load(Ordering::Acquire));
    }
}

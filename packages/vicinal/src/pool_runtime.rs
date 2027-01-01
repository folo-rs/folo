//! Pool-wide terminal state shared by every policy-created worker group.

use std::any::Any;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::mem::replace;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(test)]
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::Result as ThreadResult;

use tracing::error;

use crate::hooks::{PoolHooks, PoolHooksConfig, RetainedLifecycleHook};
use crate::pool_inner::POOL_LOG_TARGET;
use crate::worker_policy::WorkerGroupId;
use crate::{NEVER_POISONED, ShardScanCursor, ThreadInit, WorkerGroupState, extract_panic_message};

/// Coordinates terminal state, group registration, failure ownership and worker participation.
///
/// It is shared by the pool, schedulers and every policy-created worker. Ref:
/// docs/implementation/ownership-and-coordination.md and docs/implementation/worker-lifecycle.md.
pub(crate) struct PoolRuntime {
    pool_id: u64,
    pool_name: Arc<str>,
    task_dispatch: Option<crate::TaskDispatch>,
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
    /// Runs with the participation mutex held immediately before each condition-variable wait.
    ///
    /// The teardown caller invokes the hook while workers remain active, including the first wait,
    /// and may invoke it again without a participation change.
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
    // Only construction waits for a publisher; reentrant submissions must never wait on it.
    failure_published: Condvar,
}

impl PoolRuntime {
    pub(crate) fn new(
        pool_id: u64,
        pool_name: String,
        thread_init: Option<ThreadInit>,
        mut hooks: PoolHooksConfig,
    ) -> Arc<Self> {
        let pool_name = Arc::from(pool_name);
        let task_dispatch = hooks
            .task
            .take()
            .map(|factory| crate::TaskDispatch::new(Arc::clone(&pool_name), factory));
        Arc::new(Self {
            pool_id,
            pool_name,
            task_dispatch,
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
            failure_published: Condvar::new(),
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
            self.fail(payload);
        }
    }

    /// Keeps the group notification callback alive until its failure is published.
    pub(crate) fn retain_group_added_hook(&self) -> Option<RetainedLifecycleHook> {
        self.hooks.retain_lifecycle_hook()
    }

    pub(crate) fn notify_worker_joined(&self, group_id: WorkerGroupId) {
        self.hooks.notify_worker_joined(&self.pool_name, group_id);
    }

    pub(crate) fn notify_worker_left(&self, group_id: WorkerGroupId) {
        self.hooks.notify_worker_left(&self.pool_name, group_id);
    }

    pub(crate) fn notify_pool_stopped(&self) {
        self.hooks.notify_pool_stopped(&self.pool_name);
    }

    /// Detaches pool and group hook ownership after terminal task cleanup.
    pub(crate) fn release_hooks(&self) {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            self.hooks.release(&self.pool_name);
        })) {
            self.fail(payload);
        }
    }

    pub(crate) fn has_lifecycle_hook(&self) -> bool {
        self.hooks.has_lifecycle()
    }

    pub(crate) fn task_dispatch(&self) -> Option<&crate::TaskDispatch> {
        self.task_dispatch.as_ref()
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

        groups.push(RegisteredGroup {
            state: Arc::clone(group),
        });
        if self.is_shutdown() {
            // A group can finish snapshot construction just after shutdown release inspected the
            // registry. Signal that late group before exposing it to workers.
            group.signal_shutdown();
        }
        drop(groups);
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
    pub(crate) fn fail(&self, payload: Box<dyn Any + Send>) -> bool {
        let (message, lifecycle_hook) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            if !matches!(*failure, FailureState::Vacant) {
                drop(failure);
                self.report_secondary_failure(payload);
                return false;
            }
            let message = extract_panic_message(&payload);
            // Reserve the hook before publishing poison so shutdown cannot detach it before
            // reporting. Release the lock before any diagnostic or callback can reenter.
            let lifecycle_hook = self.hooks.retain_lifecycle_hook();
            *failure = FailureState::Publishing(Some(payload));
            self.poisoned.store(true, Ordering::Release);
            (message, lifecycle_hook)
        };

        // Ensure publication transitions out of `Publishing` even if cleanup reporting unwinds,
        // so `take_build_failure` cannot block indefinitely waiting for a departed publisher.
        let _finish_publication = FinishFailurePublicationGuard(self);
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            self.complete_failure(&message, lifecycle_hook.as_ref());
        })) {
            self.report_secondary_failure(payload);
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
        payload: Box<dyn Any + Send>,
    ) -> Result<ReservedCallbackFailure<'_>, Box<dyn Any + Send>> {
        let (lifecycle_hook, message) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            if !matches!(*failure, FailureState::Vacant) {
                return Err(payload);
            }

            let lifecycle_hook = self.hooks.retain_lifecycle_hook();
            let message = extract_panic_message(&payload);
            *failure = FailureState::Publishing(Some(payload));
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
            finished: false,
        })
    }

    /// Reports a later hook failure without replacing the first cause.
    pub(crate) fn fail_cleanup_hook(&self, payload: Box<dyn Any + Send>) -> bool {
        self.fail(payload)
    }

    /// Reports task cleanup failures without replacing an earlier failure.
    pub(crate) fn fail_task_cleanup(&self, payload: Box<dyn Any + Send>) -> bool {
        self.fail(payload)
    }

    /// Publishes a failure whose submitting thread owns the payload through diagnostic reentry.
    ///
    /// Only first publication performs diagnostics. An already-retained infrastructure panic
    /// remains primary; a new submission panic is reported separately.
    pub(crate) fn fail_for_submission(
        &self,
        payload: Box<dyn Any + Send>,
    ) -> Option<Box<dyn Any + Send>> {
        let (claimed, message, lifecycle_hook) = {
            let mut failure = self.failure.lock().expect(NEVER_POISONED);
            let previous = replace(&mut *failure, FailureState::Unavailable);
            match previous {
                FailureState::Vacant => {
                    let message = extract_panic_message(&payload);
                    // Reserve the lifecycle hook before publishing poison so concurrent shutdown
                    // cannot detach the hook before `complete_failure` delivers `PoolPoisoned`.
                    let lifecycle_hook = self.hooks.retain_lifecycle_hook();
                    self.poisoned.store(true, Ordering::Release);
                    (payload, Some(message), lifecycle_hook)
                }
                FailureState::Retained(retained) => {
                    drop(failure);
                    self.report_secondary_failure(payload);
                    (retained, None, None)
                }
                FailureState::Publishing(mut publishing) => {
                    let retained = publishing.take();
                    *failure = FailureState::Publishing(publishing);
                    drop(failure);
                    self.report_secondary_failure(payload);
                    return retained;
                }
                FailureState::Unavailable => {
                    drop(failure);
                    self.report_secondary_failure(payload);
                    return None;
                }
            }
        };

        if let Some(message) = message {
            if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| {
                self.complete_failure(&message, lifecycle_hook.as_ref());
            })) {
                self.report_secondary_failure(secondary);
            }
            drop(lifecycle_hook);
        }

        Some(claimed)
    }

    /// Completes reporting without changing ownership of the first failure.
    fn finish_failure_publication(&self) {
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

    /// Reports first publication and drains queues.
    fn complete_failure(&self, message: &str, lifecycle_hook: Option<&RetainedLifecycleHook>) {
        // Terminal state must be visible before diagnostics can re-enter the pool.
        // The failure-state mutex is no longer held while tracing invokes subscribers.
        self.signal_stop(StopReason::Failure);
        error!(
            target: POOL_LOG_TARGET,
            pool_id = self.pool_id,
            message,
            "worker pool infrastructure failed"
        );
        self.drain_groups(|result| {
            if let Err(payload) = result {
                let message = extract_panic_message(&payload);
                error!(message, "failure during worker pool cleanup");
            }
        });
        // Emit `PoolPoisoned` after terminal state is published and queues are drained,
        // outside all locks.
        if let Some(hook) = lifecycle_hook {
            hook.notify_pool_poisoned(&self.pool_name);
        }
    }

    /// Reports a secondary failure without replacing or re-panicking the retained cause.
    // A no-op still drops `payload`. Only its diagnostic disappears; the
    // process-isolated tracing integration target, not library mutation tests, observes it.
    #[cfg_attr(test, mutants::skip)]
    fn report_secondary_failure(&self, payload: Box<dyn Any + Send>) {
        let message = extract_panic_message(&payload);
        _ = catch_unwind(AssertUnwindSafe(|| {
            trace_secondary_failure(self.pool_id, &message);
        }));
        drop(payload);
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
    pub(crate) fn take_failure(&self) -> Option<Box<dyn Any + Send>> {
        let mut failure = self.failure.lock().expect(NEVER_POISONED);
        failure.take_retained()
    }

    /// Claims a build failure after its publisher finishes reporting, even when a policy
    /// registers groups on a thread that never participates as a worker.
    pub(crate) fn take_build_failure(&self) -> Option<Box<dyn Any + Send>> {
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

/// Keeps one group state alive for runtime-wide signaling and terminal cleanup.
///
/// Registration decouples worker lifecycle management from policy-owned `WorkerGroup` handles,
/// so shutdown can reach every created group even if a policy drops its own handle.
struct RegisteredGroup {
    state: Arc<WorkerGroupState>,
}

/// Tracks which boundary owns propagation of infrastructure and incidental failures.
///
/// Once a payload is recorded in the poison slot, later failures never overwrite it. Ownership
/// stays explicit so a worker, submission and later cleanup cannot consume the same payload
/// concurrently.
enum FailureState {
    Vacant,
    Retained(Box<dyn Any + Send>),
    Publishing(Option<Box<dyn Any + Send>>),
    Unavailable,
}

impl Debug for FailureState {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Vacant => f.write_str("Vacant"),
            Self::Retained(_) => f.write_str("Retained(..)"),
            Self::Publishing(_) => f.write_str("Publishing(..)"),
            Self::Unavailable => f.write_str("Unavailable"),
        }
    }
}

/// Finalizes failure publication on drop so waiters never block on a departed publisher.
struct FinishFailurePublicationGuard<'a>(&'a PoolRuntime);

impl Drop for FinishFailurePublicationGuard<'_> {
    fn drop(&mut self) {
        self.0.finish_failure_publication();
    }
}

/// Owns lifecycle-hook delivery between callback-failure reservation and publication.
pub(crate) struct ReservedCallbackFailure<'a> {
    runtime: &'a PoolRuntime,
    lifecycle_hook: Option<RetainedLifecycleHook>,
    message: String,
    finished: bool,
}

impl ReservedCallbackFailure<'_> {
    /// Reports a later terminal callback panic and completes failure publication.
    pub(crate) fn finish(mut self, later_failure: Option<Box<dyn Any + Send>>) {
        if let Some(payload) = later_failure {
            _ = self.runtime.fail_cleanup_hook(payload);
        }

        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            self.runtime
                .complete_failure(&self.message, self.lifecycle_hook.as_ref());
        })) {
            self.runtime.report_secondary_failure(payload);
        }
        self.finished = true;
        self.runtime.finish_failure_publication();
        drop(self.lifecycle_hook.take());
    }
}

impl Drop for ReservedCallbackFailure<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.runtime.finish_failure_publication();
        }
    }
}

impl FailureState {
    /// Transfers the first cause even while its publisher is still running callbacks.
    fn take_retained(&mut self) -> Option<Box<dyn Any + Send>> {
        match self {
            Self::Publishing(payload) => payload.take(),
            Self::Retained(_) => match replace(self, Self::Unavailable) {
                Self::Retained(payload) => Some(payload),
                _ => unreachable!("the retained state was just observed"),
            },
            Self::Vacant | Self::Unavailable => None,
        }
    }
}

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

fn drain_registered_group(
    runtime: &PoolRuntime,
    group: &WorkerGroupState,
    record_failure: &mut impl FnMut(ThreadResult<()>),
) {
    let mut cursor = ShardScanCursor::new(0);
    // Pop one task at a time so remaining queued tasks stay visible if a task's cancellation or
    // destructor reentrantly triggers shutdown.
    loop {
        let Some((mut task, _urgent)) = group.pop(&mut cursor) else {
            break;
        };
        // Queued task cleanup normally poisons the pool. Shutdown retains that contract even when
        // invoked while another destructor is unwinding.
        let result = catch_unwind(AssertUnwindSafe(|| task.as_pin_mut().cancel(runtime)));
        record_failure(result);
        let result = catch_unwind(AssertUnwindSafe(|| drop(task)));
        record_failure(result);
    }
}

fn drain_registered_groups(
    runtime: &PoolRuntime,
    groups: Vec<Arc<WorkerGroupState>>,
    record_failure: &mut impl FnMut(ThreadResult<()>),
) {
    for group in groups {
        drain_registered_group(runtime, &group, record_failure);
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
    use std::assert_matches;
    use std::panic::panic_any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use std::thread::spawn;

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::with_default;
    use tracing::{Event, Metadata, Subscriber};

    use super::*;
    use crate::hooks::{LifecycleEvent, LifecycleHook};
    use crate::worker_policy::{
        BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
    };
    use crate::{Pool, Scheduler};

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
            runtime.fail(failure);
        });

        assert!(state_was_ready.load(Ordering::Relaxed));
        let failure = runtime
            .take_failure()
            .expect("the infrastructure failure remains claimable");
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
        runtime.fail(Box::new("primary"));
        let drops = Arc::new(AtomicUsize::new(0));

        runtime.fail(Box::new(SecondaryPayload(Arc::clone(&drops))));

        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let failure = runtime.take_failure().unwrap();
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
        runtime.fail(Box::new("primary"));
        let unlocked = Arc::new(AtomicBool::new(false));
        let later = ReentrantPayload {
            runtime: Arc::clone(&runtime),
            unlocked: Arc::clone(&unlocked),
        };
        let failure = runtime.fail_for_submission(Box::new(later));

        // An independent submission hook failure neither replaces the worker cause nor
        // holds its lock while disposing of the secondary payload.
        assert_eq!(failure.unwrap().downcast_ref::<&str>(), Some(&"primary"));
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
                runtime.fail(Box::new("primary"));
                drop(entered);
            }
        });
        arrival.recv().unwrap();
        runtime.fail(Box::new("unrelated observer"));
        let failure = runtime
            .take_failure()
            .expect("the original cause is claimable during publication");
        assert_eq!(failure.downcast_ref::<&str>(), Some(&"primary"));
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
        runtime.fail(Box::new(Payload(Arc::clone(&drops))));
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(runtime);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn stop_reason_distinguishes_clean_shutdown_from_failure() {
        let fresh = PoolRuntime::new(1, "fresh".to_owned(), None, PoolHooksConfig::default());
        assert!(!fresh.stopped_for_failure());

        let clean = PoolRuntime::new(2, "clean".to_owned(), None, PoolHooksConfig::default());
        clean.stop_workers();
        assert!(clean.fail(Box::new("late failure")));
        assert!(!clean.stopped_for_failure());

        let failed = PoolRuntime::new(3, "failed".to_owned(), None, PoolHooksConfig::default());
        assert!(failed.fail(Box::new("primary")));
        assert!(failed.stopped_for_failure());
    }

    #[test]
    fn selected_failure_is_retained_only_until_claimed() {
        let clean = PoolRuntime::new(1, "clean".to_owned(), None, PoolHooksConfig::default());
        clean.stop_workers();
        assert!(!clean.has_retained_selected_failure());

        let failed = PoolRuntime::new(2, "failed".to_owned(), None, PoolHooksConfig::default());
        assert!(failed.fail(Box::new("primary")));
        assert!(failed.has_retained_selected_failure());
        assert_eq!(
            failed.take_failure().unwrap().downcast_ref::<&str>(),
            Some(&"primary")
        );
        assert!(!failed.has_retained_selected_failure());
    }

    #[test]
    fn cleanup_hook_failure_keeps_first_payload() {
        let runtime = PoolRuntime::new(1, "test".to_owned(), None, PoolHooksConfig::default());

        assert!(runtime.fail_cleanup_hook(Box::new("first")));
        assert!(runtime.is_poisoned());
        assert!(!runtime.fail_cleanup_hook(Box::new("second")));
        assert_eq!(
            runtime.take_failure().unwrap().downcast_ref::<&str>(),
            Some(&"first")
        );
    }

    #[test]
    fn reserved_callback_failure_finishes_poison_notification() {
        let poison_notifications = Arc::new(AtomicUsize::new(0));
        let lifecycle: LifecycleHook = AssertUnwindSafe(Arc::new({
            let poison_notifications = Arc::clone(&poison_notifications);
            move |event| {
                if let LifecycleEvent::PoolPoisoned(_) = event {
                    poison_notifications.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
        let runtime = PoolRuntime::new(
            1,
            "reserved".to_owned(),
            None,
            PoolHooksConfig {
                lifecycle: Some(lifecycle),
                task: None,
            },
        );
        let reserved = runtime
            .reserve_callback_failure(Box::new("observer failure"))
            .unwrap();

        reserved.finish(Some(Box::new("cleanup failure")));

        assert_eq!(poison_notifications.load(Ordering::Relaxed), 1);
        assert_eq!(
            runtime.take_failure().unwrap().downcast_ref::<&str>(),
            Some(&"observer failure")
        );
    }

    #[test]
    fn dropped_callback_reservation_finishes_failure_publication() {
        for claim_during_publication in [false, true] {
            let runtime =
                PoolRuntime::new(1, "reserved".to_owned(), None, PoolHooksConfig::default());
            let reserved = runtime
                .reserve_callback_failure(Box::new("primary"))
                .unwrap();
            if claim_during_publication {
                assert_eq!(
                    runtime.take_failure().unwrap().downcast_ref::<&str>(),
                    Some(&"primary")
                );
            }

            drop(reserved);

            if claim_during_publication {
                assert_matches!(
                    *runtime.failure.lock().expect(NEVER_POISONED),
                    FailureState::Unavailable
                );
            } else {
                assert_matches!(
                    *runtime.failure.lock().expect(NEVER_POISONED),
                    FailureState::Retained(_)
                );
            }
        }
    }

    #[test]
    fn pool_drop_notifies_stopped_before_releasing_scheduler() {
        #[derive(Debug)]
        struct NoWorkerPolicy;

        impl WorkerPolicy for NoWorkerPolicy {
            fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                Ok(self)
            }
        }

        impl BoundPolicy for NoWorkerPolicy {
            fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
                unreachable!("no tasks can route through the empty policy")
            }
        }

        struct Capture(Arc<AtomicUsize>);

        impl Drop for Capture {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let stopped = Arc::new(AtomicUsize::new(0));
        let capture_drops = Arc::new(AtomicUsize::new(0));
        let capture = Capture(Arc::clone(&capture_drops));
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy)
            .on_lifecycle({
                let stopped = Arc::clone(&stopped);
                move |event| {
                    _ = &capture;
                    if let LifecycleEvent::PoolStopped(_) = event {
                        stopped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler: Scheduler = pool.scheduler();

        drop(pool);

        assert_eq!(stopped.load(Ordering::Relaxed), 1);
        assert_eq!(capture_drops.load(Ordering::Relaxed), 1);
        drop(scheduler);
        assert_eq!(capture_drops.load(Ordering::Relaxed), 1);
    }
}

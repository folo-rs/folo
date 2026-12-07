//! Shared state and participation handles for a worker group.

use std::any::type_name;
use std::collections::VecDeque;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::num::NonZero;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(test)]
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(test)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
#[cfg(test)]
use std::thread::Builder;
#[cfg(test)]
use std::thread::JoinHandle;

use event_listener::Event;
use events_once::EventLake;
#[cfg(test)]
use many_cpus::ProcessorSet;
use plurality::MultiPool;
use tracing::{debug, error};

#[cfg(test)]
use crate::GroupId;
use crate::hooks::RetainedLifecycleHook;
use crate::pool_inner::{POOL_LOG_TARGET, worker_loop_with};
use crate::worker_groups::GroupRegistration;
use crate::worker_policy::{Worker, WorkerGroupId};
use crate::{
    BindingReservation, ErasedTaskHandle, NEVER_POISONED, PanicFailures, PoolRuntime, TaskDispatch,
    extract_panic_message,
};

/// Owns a policy-provided formatter and contains failures from destroying it.
pub(crate) struct WorkerGroupDescription {
    description: Option<AssertUnwindSafe<Box<dyn Display + Send + Sync>>>,
}

impl WorkerGroupDescription {
    fn new(description: impl Display + Send + Sync + 'static) -> Self {
        Self {
            description: Some(AssertUnwindSafe(Box::new(description))),
        }
    }
}

impl Display for WorkerGroupDescription {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        self.description
            .as_deref()
            .expect("worker group descriptions remain owned until state destruction")
            .fmt(f)
    }
}

impl Debug for WorkerGroupDescription {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(self, f)
    }
}

impl Drop for WorkerGroupDescription {
    fn drop(&mut self) {
        if let Some(description) = self.description.take()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(description)))
        {
            let message = extract_panic_message(&payload);
            let mut failures = PanicFailures::new(payload);
            failures.record_diagnostic(|| {
                error!(
                    target: POOL_LOG_TARGET,
                    message,
                    "worker group description destruction failed"
                );
            });
            drop(failures);
        }
    }
}

/// A handle to a group of workers that share task queues.
///
/// A policy can retain a handle to add workers later and return its [`WorkerGroupId`] when
/// routing a task. Clones refer to the same group; cloning does not reserve or start a worker.
#[derive(Clone)]
pub struct WorkerGroup {
    id: WorkerGroupId,
    state: Arc<WorkerGroupState>,
    runtime: Arc<PoolRuntime>,
}

impl WorkerGroup {
    #[cfg(test)]
    pub(crate) fn pool_is_poisoned(&self) -> bool {
        self.runtime.is_poisoned()
    }

    pub(crate) fn new(runtime: Arc<PoolRuntime>, registration: GroupRegistration) -> Self {
        let (id, state) = registration.into_parts();
        runtime.register_group(&state);

        Self { id, state, runtime }
    }

    /// Returns the pool-bound routing identity for this group.
    ///
    /// Cache this copyable value in the bound policy for established submission paths instead of
    /// retaining and cloning this handle solely to route tasks.
    #[must_use]
    #[inline]
    pub fn id(&self) -> WorkerGroupId {
        self.id
    }

    #[cfg(test)]
    pub(crate) fn retain_task_dispatch(&self, runtime: &Arc<PoolRuntime>) -> Arc<TaskDispatch> {
        self.state.retain_task_dispatch(runtime)
    }

    /// Pauses after a submission retains group observation state but before it reaches admission.
    #[cfg(test)]
    pub(crate) fn observe_task_dispatch(
        &self,
        observe: impl Fn() + Send + Sync + UnwindSafe + RefUnwindSafe + 'static,
    ) {
        assert!(
            self.state
                .after_task_dispatch
                .set(Box::new(observe))
                .is_ok(),
            "one test observation owns this submission boundary"
        );
    }

    /// Observes how many workers currently participate in this group.
    ///
    /// Participation begins when a worker enters the pool lifecycle, so this includes workers
    /// waiting for policy binding or still running their initializer. It excludes
    /// [`Self::add_worker`] reservations that have not reached [`Worker::run`]. The value is an
    /// instantaneous observation, not a capacity reservation.
    #[must_use]
    #[inline]
    pub fn worker_count(&self) -> usize {
        self.state.worker_count()
    }

    /// Reserves one worker for the policy to run in a policy-owned thread.
    ///
    /// Reservation precedes thread creation. A worker reserved while
    /// [`WorkerPolicy::bind`][crate::worker_policy::WorkerPolicy::bind] runs
    /// contributes a reservation that [`Worker::run`] completes upon initialization.
    /// Dropping the unrun worker cancels the reservation. Run or drop every binding-time
    /// reservation without waiting for pool construction to return. Worker initialization
    /// cannot begin until binding returns.
    #[inline]
    pub fn add_worker(&self) -> Worker {
        Worker::new(
            self.clone(),
            Arc::clone(&self.runtime),
            self.runtime.reserve_binding_worker(),
        )
    }

    /// Requests every update-enabled worker to refresh its policy state.
    ///
    /// The request coalesces with other pending updates and does not wait for a worker. An
    /// update that arrives during a callback remains pending for the next task boundary.
    pub fn enqueue_update(&self) {
        // Release publishes policy state written before this method. Each worker acquires the
        // revision before invoking its callback on its own thread.
        self.state.update_revision.fetch_add(1, Ordering::Release);
        self.state.wake_event.notify(usize::MAX);
    }

    /// Lets the cancellation fixture wait for a live builder readiness wait.
    #[cfg(test)]
    pub(crate) fn observe_binding_wait(&self, waiting: Sender<()>) {
        self.runtime.before_binding_wait.set(waiting).unwrap();
    }

    /// Signals that a worker reached the binding barrier.
    #[cfg(test)]
    pub(crate) fn observe_worker_binding_wait(&self, waiting: Sender<()>) {
        self.runtime
            .before_worker_binding_wait
            .set(waiting)
            .unwrap();
    }

    /// Signals that failed construction started waiting for a participating fixture worker.
    #[cfg(test)]
    pub(crate) fn observe_worker_wait<
        T: Copy + Send + Sync + RefUnwindSafe + UnwindSafe + 'static,
    >(
        &self,
        waiting: Sender<T>,
        event: T,
    ) {
        assert!(
            self.runtime
                .before_worker_wait
                .set(Box::new(move || {
                    _ = waiting.send(event);
                }))
                .is_ok()
        );
    }

    /// Observes the existing urgent and regular backlog in this group.
    ///
    /// This is an instantaneous observation for policy decisions, not a reservation. Tasks
    /// and policy callbacks may change the queues immediately before or after this method
    /// returns. The task currently being submitted is not included because policy selection
    /// happens before its admission to a queue.
    #[must_use]
    pub fn queue_len(&self) -> usize {
        // Both queues are held to prevent workers from changing the observed total between
        // the two lengths. Existing queue operations lock at most one queue at a time.
        let urgent = self.state.urgent_queue.lock().expect(NEVER_POISONED);
        let regular = self.state.regular_queue.lock().expect(NEVER_POISONED);

        urgent
            .len()
            .checked_add(regular.len())
            .expect("both queue allocations coexist in one addressable process space")
    }

    pub(crate) fn execute_worker(
        &self,
        reservation: BindingReservation,
        update: Option<Box<dyn FnMut() + Send>>,
    ) {
        if self.runtime.begin_worker().is_break() {
            self.discard_update(update);
            return;
        }
        let exit = WorkerExitGuard {
            group: self,
            phase: WorkerExitPhase::Registered,
            handling_failure: false,
            #[cfg(test)]
            initialized: false,
        };
        self.run_worker(reservation, update, exit);
    }

    /// Runs one already-registered worker through initialization, work and cleanup.
    ///
    /// The runtime participation count remains held until failure containment and group
    /// accounting finish. Ref: docs/implementation/worker-lifecycle.md, "Affinity and failure coordination".
    fn run_worker(
        &self,
        mut reservation: BindingReservation,
        mut update: Option<Box<dyn FnMut() + Send>>,
        mut exit: WorkerExitGuard<'_>,
    ) {
        let result = catch_unwind(AssertUnwindSafe(|| {
            self.mark_worker_participating();
            exit.phase = WorkerExitPhase::Participating;
            if self.runtime.wait_for_worker_binding().is_break() {
                return Ok(());
            }

            // This counter identifies workers in diagnostics; runtime participation publishes the
            // worker-count handshake separately. Participation is published before startup
            // tracing, which can re-enter submission or drop the pool.
            let worker_index = self.state.next_worker_index.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            if let Some(before_startup_trace) = self.state.before_startup_trace.get() {
                before_startup_trace();
            }

            let applied_revision = if let Some(update) = &mut update {
                // Capture before invoking the callback. A request published during it is newer
                // than this cursor and remains pending for the next task boundary.
                let revision = self.state.update_revision.load(Ordering::Acquire);
                update();
                revision
            } else {
                self.state.update_revision.load(Ordering::Acquire)
            };

            self.trace_worker_started(worker_index);

            if let Some(thread_init) = self.runtime.thread_init() {
                (thread_init.0)();
            }

            // Wait for `GroupAdded` to finish before emitting `WorkerJoined`. If shutdown
            // interrupts the wait (for example when `GroupAdded` itself drops the pool), exit
            // without emitting `WorkerJoined` so pool destruction cannot deadlock waiting for
            // this worker.
            if self.state.wait_for_group_added(&self.runtime).is_break() {
                self.trace_worker_exiting(worker_index);
                return Ok(());
            }

            // Emit `WorkerJoined` after initialization and before unblocking the builder's
            // binding barrier so eager-build callers see `WorkerJoined` before `build()` returns.
            exit.phase = WorkerExitPhase::Joined;
            self.runtime.notify_worker_joined(self.id);

            #[cfg(test)]
            let binding_pending = reservation.is_binding_pending();
            reservation.initialize();
            #[cfg(test)]
            {
                self.observe_worker_initialized(binding_pending);
                exit.initialized = true;
            }
            exit.handling_failure = worker_loop_with(
                &self.runtime,
                &self.state,
                worker_index,
                applied_revision,
                &mut update,
            );

            self.trace_worker_exiting(worker_index);
            Ok(())
        }));

        if let Err(failures) = result.map_err(PanicFailures::new).flatten() {
            exit.handling_failure |= self.runtime.fail(failures);
            #[cfg(test)]
            self.state.notify_initialization_failure();
            #[cfg(test)]
            if let Some(before_exit) = self.state.before_failure_exit.get() {
                before_exit();
            }
        }
        exit.handling_failure |= self.discard_update(update);
    }

    /// Contains failure from dropping an update callback that the worker never executes or owns
    /// after leaving the worker loop.
    fn discard_update(&self, update: Option<Box<dyn FnMut() + Send>>) -> bool {
        if let Some(update) = update
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(update)))
        {
            return self.runtime.fail(PanicFailures::new(payload));
        }
        false
    }

    // Lifecycle events are covered by the process-isolated tracing integration target; omitting
    // only their emission is not observable through the library-only mutation tests.
    #[cfg_attr(test, mutants::skip)]
    /// Records the start of a worker with the policy's diagnostic group description.
    fn trace_worker_started(&self, worker_index: u32) {
        debug!(
            target: POOL_LOG_TARGET,
            pool_name = self.runtime.pool_name(),
            pool_id = self.runtime.pool_id(),
            description = %self.state.description,
            worker_index,
            "worker thread started"
        );
    }

    // Lifecycle events are covered by the process-isolated tracing integration target; omitting
    // only their emission is not observable through the library-only mutation tests.
    #[cfg_attr(test, mutants::skip)]
    /// Records the end of a worker with the policy's diagnostic group description.
    fn trace_worker_exiting(&self, worker_index: u32) {
        debug!(
            target: POOL_LOG_TARGET,
            pool_name = self.runtime.pool_name(),
            pool_id = self.runtime.pool_id(),
            description = %self.state.description,
            worker_index,
            "worker thread exiting"
        );
    }

    // Replacing lazy startup with an empty body can strand joined submissions forever because no
    // participation source remains for the readiness wait. Ref: docs/testing.md, "Tests must not
    // hang".
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn start_workers(
        &self,
        locality: GroupId,
        affinity: &Arc<ProcessorSet>,
        count: NonZero<u32>,
    ) {
        let expected = self.participation_target(count);
        self.spawn_workers(locality, affinity, count)
            .unwrap_or_else(|error| panic!("failed to start worker in {locality:?}: {error}"));
        self.wait_for_workers(expected);
        #[cfg(test)]
        {
            _ = self.state.startup.get_or_init(|| Ok(()));
        }
    }

    /// Counts all participants the lazy readiness wait must account for after spawning.
    #[cfg(test)]
    fn participation_target(&self, count: NonZero<u32>) -> usize {
        // Ref: docs/implementation/worker-lifecycle.md, "Worker initialization".
        // Lazy startup reserves participation only; initializer completion remains a separate
        // eager/custom policy target.
        self.state
            .worker_count
            .load(Ordering::Acquire)
            .checked_add(count.get() as usize)
            .expect(
                "the topology count and existing workers both fit in the process's Vec capacity",
            )
    }

    /// Starts detached workers, leaving readiness and refusal handling to the caller.
    // Removing thread creation leaves the lazy readiness wait without a producer.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn spawn_workers(
        &self,
        locality: GroupId,
        affinity: &Arc<ProcessorSet>,
        count: NonZero<u32>,
    ) -> io::Result<()> {
        for (builder, entry) in self.prepare_workers(
            locality,
            affinity,
            count,
            ProcessorSet::pin_current_thread_to,
        ) {
            _ = builder.spawn(entry)?;
        }
        Ok(())
    }

    /// Prepares concrete entries that share one startup mask.
    #[cfg(test)]
    fn prepare_workers(
        &self,
        locality: GroupId,
        affinity: &Arc<ProcessorSet>,
        count: NonZero<u32>,
        pin: impl Fn(&ProcessorSet) + Clone + Send + 'static,
    ) -> impl Iterator<Item = (Builder, impl FnOnce() + Send + 'static)> {
        (0..count.get()).map(move |worker_index| {
            let entry = worker_entry(self.add_worker(), Arc::clone(affinity), pin.clone());
            let builder = Builder::new().name(format!(
                "{}-{locality}-{worker_index}",
                self.runtime.pool_name()
            ));
            (builder, entry)
        })
    }

    // Omitting the participation publication can leave lazy startup waiting forever.
    #[cfg_attr(test, mutants::skip)]
    fn mark_worker_participating(&self) {
        self.state.worker_count.fetch_add(1, Ordering::Release);
        #[cfg(test)]
        {
            // The fixture readiness condition and notification share this mutex with the waiter.
            let progress = self
                .state
                .initialization
                .lock()
                .expect("worker initialization state remains valid");
            self.state.initialization_changed.notify_all();
            drop(progress);
        }
    }

    /// Publishes test readiness only after the production reservation has completed.
    #[cfg(test)]
    // Omitting the initializer observation can strand fixture waiters indefinitely.
    #[cfg_attr(test, mutants::skip)]
    fn observe_worker_initialized(&self, binding_pending: bool) {
        // The group mutex closes the predicate/wait gap only for the test observer.
        let progress = self
            .state
            .initialization
            .lock()
            .expect("worker initialization state remains valid");
        if binding_pending {
            _ = self.state.startup.get_or_init(|| Ok(()));
        }
        self.state
            .initialized_workers
            .fetch_add(1, Ordering::Release);
        self.state.initialization_changed.notify_all();
        drop(progress);
    }

    // Omitting worker-count removal can make shutdown wait forever for a nonexistent decrement.
    #[cfg_attr(test, mutants::skip)]
    fn mark_worker_finished(&self) {
        self.state.worker_count.fetch_sub(1, Ordering::Release);
        #[cfg(test)]
        {
            // Test readiness observes this decrement through the same locked predicate and wakeup.
            let progress = self
                .state
                .initialization
                .lock()
                .expect("worker initialization state remains valid");
            self.state.initialization_changed.notify_all();
            drop(progress);
        }
    }

    // A wrong participation predicate can wait for a worker that startup never creates.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    fn wait_for_workers(&self, expected: usize) {
        self.wait_for_worker_count(expected, || {
            // Acquire pairs with the participating worker's mutex-protected Release.
            self.state.worker_count.load(Ordering::Acquire)
        });
    }

    #[cfg(test)]
    pub(crate) fn wait_for_initialized_workers(&self, count: NonZero<usize>) {
        self.wait_for_worker_count(count.get(), || {
            // Acquire pairs with the test-only initializer-completion Release.
            self.state.initialized_workers.load(Ordering::Acquire)
        });
    }

    // A wrong predicate or a skipped wake can strand every readiness waiter without another
    // producer. The condition-variable and mutex keep each transition observable by a waiter.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    fn wait_for_worker_count(&self, expected: usize, ready: impl Fn() -> usize) {
        let mut progress = self
            .state
            .initialization
            .lock()
            .expect("worker initialization state remains valid");
        loop {
            if ready() >= expected {
                return;
            }
            if self.runtime.is_poisoned() {
                drop(progress);
                panic!("worker pool was poisoned before the workers were ready");
            }
            if self.runtime.is_shutdown() {
                return;
            }

            progress = self
                .state
                .initialization_changed
                .wait(progress)
                .expect("worker initialization state remains valid");
        }
    }

    #[cfg(test)]
    // Removing the injected startup path can leave its readiness wait without a producer.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn start_workers_with(
        &self,
        locality: GroupId,
        affinity: &Arc<ProcessorSet>,
        count: NonZero<u32>,
        handles: &mut Vec<JoinHandle<()>>,
        mut spawn: impl FnMut(Builder, WorkerEntry) -> io::Result<JoinHandle<()>>,
        pin: impl Fn(&ProcessorSet) + Clone + Send + 'static,
    ) {
        let expected = self.participation_target(count);
        self.spawn_workers_with(locality, affinity, count, pin, |builder, entry| {
            handles.push(spawn(builder, entry)?);
            Ok(())
        })
        .unwrap_or_else(|error| panic!("failed to start worker in {locality:?}: {error}"));
        self.wait_for_workers(expected);
        _ = self.state.startup.get_or_init(|| Ok(()));
    }

    /// Erases worker entries only at the test boundary, where spawning can be intercepted.
    #[cfg(test)]
    pub(crate) fn spawn_workers_with(
        &self,
        locality: GroupId,
        affinity: &Arc<ProcessorSet>,
        count: NonZero<u32>,
        pin: impl Fn(&ProcessorSet) + Clone + Send + 'static,
        mut spawn: impl FnMut(Builder, WorkerEntry) -> io::Result<()>,
    ) -> io::Result<()> {
        for (builder, entry) in self.prepare_workers(locality, affinity, count, pin) {
            spawn(builder, Box::new(entry))?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &WorkerGroupState {
        &self.state
    }
}

impl Debug for WorkerGroup {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("id", &self.id())
            .field("workers", &self.worker_count())
            .finish_non_exhaustive()
    }
}

/// Tracks how far a worker progressed during startup so drop cleanup pairs every transition.
#[derive(Clone, Copy, Eq, PartialEq)]
enum WorkerExitPhase {
    /// Registered with the runtime, before group participation was recorded.
    Registered,
    /// Participating in the group, before `WorkerJoined` was emitted.
    Participating,
    /// `WorkerJoined` was emitted, so `WorkerLeft` must pair with it on exit.
    Joined,
}

/// Releases worker lifecycle accounting and emits `WorkerLeft` if startup or execution
/// completes or unwinds.
struct WorkerExitGuard<'a> {
    group: &'a WorkerGroup,
    phase: WorkerExitPhase,
    // WorkerLeft is cleanup of the primary cause only if that cause stopped this worker.
    handling_failure: bool,
    #[cfg(test)]
    initialized: bool,
}

impl Drop for WorkerExitGuard<'_> {
    fn drop(&mut self) {
        let mut accounting = WorkerExitAccounting {
            group: self.group,
            phase: self.phase,
            group_released: false,
            #[cfg(test)]
            initialized: self.initialized,
        };
        accounting.release_group_participation();

        if self.phase == WorkerExitPhase::Joined
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                self.group.runtime.notify_worker_left(self.group.id);
            }))
        {
            let failures = PanicFailures::new(payload);
            if self.handling_failure {
                _ = self.group.runtime.fail_cleanup_hook(failures);
            } else {
                self.group.runtime.fail(failures);
            }
        }
        drop(accounting);
    }
}

/// Releases worker participation even when `WorkerLeft` notification unwinds.
struct WorkerExitAccounting<'a> {
    group: &'a WorkerGroup,
    phase: WorkerExitPhase,
    group_released: bool,
    #[cfg(test)]
    initialized: bool,
}

impl WorkerExitAccounting<'_> {
    /// Removes the worker from group participation before reporting `WorkerLeft`.
    fn release_group_participation(&mut self) {
        if self.group_released {
            return;
        }

        #[cfg(test)]
        if self.initialized {
            self.group
                .state
                .initialized_workers
                .fetch_sub(1, Ordering::Release);
        }

        if matches!(
            self.phase,
            WorkerExitPhase::Participating | WorkerExitPhase::Joined
        ) {
            self.group.mark_worker_finished();
        }
        self.group_released = true;
    }
}

impl Drop for WorkerExitAccounting<'_> {
    fn drop(&mut self) {
        self.release_group_participation();
        self.group.runtime.end_worker();
    }
}

/// Builds the concrete thread entry before the chosen spawn boundary.
#[cfg(test)]
fn worker_entry(
    worker: Worker,
    affinity: Arc<ProcessorSet>,
    pin: impl Fn(&ProcessorSet) + Clone + Send + 'static,
) -> impl FnOnce() + Send + 'static {
    move || worker.on_update(move || pin(&affinity)).run()
}

/// Tracks `LifecycleEvent::GroupAdded` delivery for one worker group so workers never emit
/// `WorkerJoined` before `GroupAdded` completes while remaining interruptible by shutdown.
#[derive(Clone, Copy, Eq, PartialEq)]
enum GroupAddedState {
    /// Notification has not started yet (either deferred in `select_group` or about to run).
    Pending,
    /// Notification is currently running on the creator/selecting thread.
    Notifying,
    /// Notification completed (or no lifecycle hook was configured when the group was created).
    Done,
    /// Selection unwound before `GroupAdded` ran; workers exit without emitting `WorkerJoined`.
    Aborted,
}

/// Owns the queues and shared state of one worker group.
///
/// `WorkerGroup` handles retain this allocation so every clone observes the same queues,
/// update requests and participating workers.
pub(crate) struct WorkerGroupState {
    pub(crate) description: WorkerGroupDescription,

    pub(crate) urgent_queue: Mutex<VecDeque<ErasedTaskHandle>>,
    pub(crate) regular_queue: Mutex<VecDeque<ErasedTaskHandle>>,
    pub(crate) wake_event: Event,
    pub(crate) shutdown_flag: AtomicBool,
    pub(crate) update_revision: AtomicUsize,

    pub(crate) task_pool: Mutex<MultiPool>,
    pub(crate) result_channel_pool: EventLake,
    pub(crate) admitted_tasks: AtomicU64,
    task_dispatch: Mutex<Option<Arc<TaskDispatch>>>,
    #[cfg(test)]
    after_task_dispatch: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,

    next_worker_index: AtomicU32,
    // Acquire observations in worker_count() pair with Release updates from worker threads.
    // Test fixtures additionally lock and notify `initialization` around those transitions.
    worker_count: AtomicUsize,
    // Fast-path bit indicating `GroupAdded` notification has finished (or no lifecycle hook
    // was registered when this group was created). Workers check this with Acquire before
    // falling back to the condition variable.
    group_added_done: AtomicBool,
    // Coordinates `GroupAdded` delivery with worker startup so `WorkerJoined` never precedes
    // `GroupAdded`, while remaining interruptible by `signal_shutdown`.
    group_added_state: Mutex<GroupAddedState>,
    group_added_changed: Condvar,
    #[cfg(test)]
    // Observes what a worker can do immediately after an aborted gate releases it.
    pub(crate) after_group_added_abort:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    // Test-only initializer-completion observations. Completion publishes Release while holding
    // initialization; the startup test acquires while holding that same mutex. Exit removal is
    // outside the mutex and publishes only a current-snapshot decrement, not a readiness wakeup.
    initialized_workers: AtomicUsize,
    #[cfg(test)]
    pub(crate) startup: OnceLock<Result<(), ()>>,
    #[cfg(test)]
    pub(crate) before_startup_trace:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    pub(crate) before_wait:
        OnceLock<Box<dyn Fn(u32, usize) + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    pub(crate) before_failure_exit:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Pauses the submitting thread after a successful queue release for admission-order tests.
    pub(crate) after_admission: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    initialization: Mutex<()>,
    #[cfg(test)]
    initialization_changed: Condvar,
}

impl WorkerGroupState {
    #[cfg(test)]
    pub(crate) fn new(
        description: impl Display + Send + Sync + 'static,
        needs_group_added_notification: bool,
    ) -> Self {
        Self::with_dispatch(
            description,
            needs_group_added_notification,
            TaskDispatch::unbound(""),
        )
    }

    /// Creates group state with stable runtime observation owned once by the group.
    pub(crate) fn new_with_runtime(
        description: impl Display + Send + Sync + 'static,
        needs_group_added_notification: bool,
        runtime: &Arc<PoolRuntime>,
    ) -> Self {
        Self::with_dispatch(
            description,
            needs_group_added_notification,
            TaskDispatch::new(runtime, None),
        )
    }

    fn with_dispatch(
        description: impl Display + Send + Sync + 'static,
        needs_group_added_notification: bool,
        task_dispatch: TaskDispatch,
    ) -> Self {
        let initial_state = if needs_group_added_notification {
            GroupAddedState::Pending
        } else {
            GroupAddedState::Done
        };
        Self {
            description: WorkerGroupDescription::new(description),
            urgent_queue: Mutex::new(VecDeque::new()),
            regular_queue: Mutex::new(VecDeque::new()),
            wake_event: Event::new(),
            shutdown_flag: AtomicBool::new(false),
            update_revision: AtomicUsize::new(0),
            task_pool: Mutex::new(MultiPool::new()),
            result_channel_pool: EventLake::new(),
            admitted_tasks: AtomicU64::new(0),
            task_dispatch: Mutex::new(Some(Arc::new(task_dispatch))),
            #[cfg(test)]
            after_task_dispatch: OnceLock::new(),
            next_worker_index: AtomicU32::new(0),
            worker_count: AtomicUsize::new(0),
            group_added_done: AtomicBool::new(!needs_group_added_notification),
            group_added_state: Mutex::new(initial_state),
            group_added_changed: Condvar::new(),
            #[cfg(test)]
            after_group_added_abort: OnceLock::new(),
            #[cfg(test)]
            initialized_workers: AtomicUsize::new(0),
            #[cfg(test)]
            startup: OnceLock::new(),
            #[cfg(test)]
            before_startup_trace: OnceLock::new(),
            #[cfg(test)]
            before_wait: OnceLock::new(),
            #[cfg(test)]
            before_failure_exit: OnceLock::new(),
            #[cfg(test)]
            after_admission: OnceLock::new(),
            #[cfg(test)]
            initialization: Mutex::new(()),
            #[cfg(test)]
            initialization_changed: Condvar::new(),
        }
    }

    /// Retains the group-local dispatch allocation for an observed submission.
    pub(crate) fn retain_task_dispatch(&self, runtime: &Arc<PoolRuntime>) -> Arc<TaskDispatch> {
        let dispatch = {
            let dispatch = self.task_dispatch.lock().expect(NEVER_POISONED);
            match dispatch.as_ref() {
                Some(dispatch) => Arc::clone(dispatch),
                None => Arc::new(TaskDispatch::new(runtime, None)),
            }
        };
        #[cfg(test)]
        if let Some(observe) = self.after_task_dispatch.get() {
            observe();
        }
        dispatch
    }

    /// Installs the hook snapshot while group registration still owns terminal-state eligibility.
    pub(crate) fn initialize_task_dispatch(
        &self,
        runtime: &Arc<PoolRuntime>,
        task_hook: Option<crate::hooks::TaskHookSnapshot>,
    ) {
        let mut dispatch = self.task_dispatch.lock().expect(NEVER_POISONED);
        let current = dispatch
            .take()
            .expect("group registration initializes dispatch once");
        drop(current);
        *dispatch = Some(Arc::new(TaskDispatch::new(runtime, task_hook)));
    }

    /// Detaches group ownership while in-flight tasks retain their observation copy.
    pub(crate) fn release_task_dispatch(&self) -> Option<Arc<TaskDispatch>> {
        self.task_dispatch.lock().expect(NEVER_POISONED).take()
    }

    /// Emits `LifecycleEvent::GroupAdded` at most once for this group, outside the coordination
    /// lock, and wakes any workers waiting for the notification to complete.
    pub(crate) fn notify_group_added(&self, runtime: &PoolRuntime, id: WorkerGroupId) {
        {
            let mut state = self
                .group_added_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if *state != GroupAddedState::Pending {
                return;
            }
            *state = GroupAddedState::Notifying;
        }
        let mut completion = GroupAddedCompletion::new(self);
        let hook = runtime.retain_group_added_hook();
        let callback = catch_unwind(AssertUnwindSafe(|| {
            if let Some(hook) = &hook {
                hook.notify_group_added(id);
            }
        }));
        let callback_failed = callback.is_err();
        if let Err(payload) = callback {
            // Publish before releasing the callback: its last capture may reenter the pool
            // and publish a later failure. Shutdown also wakes waiting workers.
            runtime.fail(PanicFailures::new(payload));
        }
        let release_failure = hook.and_then(RetainedLifecycleHook::release);
        let release_failed = release_failure.is_some();
        if let Some(payload) = release_failure {
            runtime.fail(PanicFailures::new(payload));
        }
        if !callback_failed && !release_failed {
            completion.finish();
        }
    }

    /// Marks a deferred `GroupAdded` notification aborted without invoking the hook.
    ///
    /// Called when `BoundPolicy::select_group` unwinds so any worker spawned before the panic
    /// wakes and exits without emitting `WorkerJoined` or `WorkerLeft` for the unannounced group.
    pub(crate) fn abort_deferred_group_added(&self) {
        self.abort_group_added(GroupAddedState::Pending);
    }

    fn abort_group_added(&self, expected: GroupAddedState) {
        let mut state = self
            .group_added_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *state == expected {
            *state = GroupAddedState::Aborted;
            self.group_added_changed.notify_all();
            #[cfg(test)]
            {
                drop(state);
                if let Some(observe) = self.after_group_added_abort.get() {
                    observe();
                }
            }
        }
    }

    /// Waits until `GroupAdded` completes, is aborted, or shutdown interrupts startup.
    ///
    /// Continues startup when `GroupAdded` has completed and stops it when shutdown or selection
    /// unwind aborted startup before notification finished.
    pub(crate) fn wait_for_group_added(&self, runtime: &PoolRuntime) -> ControlFlow<()> {
        if self.group_added_done.load(Ordering::Acquire) {
            return ControlFlow::Continue(());
        }
        let mut state = self
            .group_added_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            match *state {
                GroupAddedState::Done => return ControlFlow::Continue(()),
                GroupAddedState::Aborted => return ControlFlow::Break(()),
                GroupAddedState::Pending | GroupAddedState::Notifying => {
                    if self.shutdown_flag.load(Ordering::Acquire) || runtime.is_shutdown() {
                        return ControlFlow::Break(());
                    }
                    state = self
                        .group_added_changed
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    fn finish_group_added_notification(&self) {
        let mut state = self
            .group_added_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *state = GroupAddedState::Done;
        self.group_added_done.store(true, Ordering::Release);
        self.group_added_changed.notify_all();
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn signal_shutdown(&self) {
        // This group-local terminal bit is distinct from the runtime shutdown and poison flags.
        // The worker's post-listener Acquire observes this Release and the caller's preceding
        // terminal-state writes, then the event notification closes the register/recheck/wait
        // gap. The atomic does not replace queue locks or publish all queue access.
        self.shutdown_flag.store(true, Ordering::Release);
        self.wake_event.notify(usize::MAX);
        // The mutex serializes notification with the worker's shutdown check and transition
        // into Condvar::wait, preventing a missed wakeup when shutdown interrupts GroupAdded.
        if !self.group_added_done.load(Ordering::Acquire) {
            let _state = self
                .group_added_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.group_added_changed.notify_all();
        }
    }

    pub(crate) fn record_task_admitted(&self) {
        // This is a value-only monotonic observation counter; no other state is published
        // through it, so Relaxed is sufficient.
        self.admitted_tasks.fetch_add(1, Ordering::Relaxed);
    }

    // A missed initialization wake leaves a readiness waiter blocked until another unrelated
    // transition, which cannot be detected deterministically without a real-time timeout.
    #[cfg_attr(test, mutants::skip)]
    #[cfg(test)]
    pub(crate) fn notify_initialization_failure(&self) {
        let progress = self
            .initialization
            .lock()
            .expect("worker initialization state remains valid");
        self.initialization_changed.notify_all();
        drop(progress);
    }

    pub(crate) fn admitted_tasks(&self) -> u64 {
        // Pair with record_task_admitted(): inspection reads only the counter value.
        self.admitted_tasks.load(Ordering::Relaxed)
    }

    pub(crate) fn worker_count(&self) -> usize {
        // Match WorkerGroup::worker_count's Acquire observation of participation transitions.
        // Inspection reads this value only for itself; it does not publish or synchronize any
        // other sampled state through the load.
        self.worker_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn mark_startup_failed_if_started(&self, poisoned: bool) {
        if poisoned {
            _ = self.startup.set(Err(()));
        }
    }
}

/// Completes worker startup coordination even when `GroupAdded` notification unwinds.
struct GroupAddedCompletion<'a> {
    state: &'a WorkerGroupState,
    pending: bool,
}

impl<'a> GroupAddedCompletion<'a> {
    fn new(state: &'a WorkerGroupState) -> Self {
        Self {
            state,
            pending: true,
        }
    }

    fn finish(&mut self) {
        self.pending = false;
        self.state.finish_group_added_notification();
    }
}

impl Drop for GroupAddedCompletion<'_> {
    fn drop(&mut self) {
        if self.pending {
            self.state.abort_group_added(GroupAddedState::Notifying);
        }
    }
}

/// Erases the shared worker-spawn entry only at injected test spawn boundaries.
#[cfg(test)]
pub(crate) type WorkerEntry = Box<dyn FnOnce() + Send>;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::{Display, Formatter, Result as FmtResult};
    use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind, panic_any};

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::WorkerGroupDescription;
    use crate::Pool;
    use crate::worker_policy::{
        BindContext, BindError, BoundPolicy, Worker, WorkerGroupId, WorkerGroups, WorkerPolicy,
    };

    assert_impl_all!(Worker: Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_not_impl_any!(Worker: Copy, Clone);

    /// Supplies one routable group without workers so admitted tasks remain observable.
    #[derive(Debug)]
    struct NoWorkerPolicy;

    impl WorkerPolicy for NoWorkerPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(BoundNoWorkerPolicy {
                group: context.groups().add("").id(),
            })
        }
    }

    /// Keeps tasks in the empty group so tests can observe queued work.
    #[derive(Debug)]
    struct BoundNoWorkerPolicy {
        group: WorkerGroupId,
    }

    impl BoundPolicy for BoundNoWorkerPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            self.group
        }
    }

    #[test]
    fn queue_len_combines_both_priorities() {
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy)
            .build()
            .unwrap();
        let group = pool
            .inner
            .groups
            .iter()
            .next()
            .expect("the policy creates one group");
        let scheduler = pool.scheduler();

        let _regular = scheduler.spawn(|| ());
        let _urgent = scheduler.spawn_urgent(|| ());

        assert_eq!(group.queue_len(), 2);
    }

    #[test]
    fn description_destruction_contains_its_panic() {
        /// Models policy-owned description state that fails during terminal cleanup.
        struct PanickingDescription;

        impl Display for PanickingDescription {
            fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                f.write_str("test group")
            }
        }

        impl Drop for PanickingDescription {
            fn drop(&mut self) {
                panic!("description cleanup");
            }
        }

        drop(WorkerGroupDescription::new(PanickingDescription));
    }

    #[test]
    fn update_destruction_poisons_pool_and_preserves_its_payload() {
        /// Identifies the callback capture's failure after the submission claims it.
        struct UpdateCleanupFailure;

        /// Models an update callback whose captured state fails when the worker releases it.
        struct PanickingCapture;

        impl Drop for PanickingCapture {
            fn drop(&mut self) {
                panic_any(UpdateCleanupFailure);
            }
        }

        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy)
            .build()
            .unwrap();
        let group = pool.inner.groups.iter().next().unwrap();
        let capture = PanickingCapture;
        group.discard_update(Some(Box::new(move || {
            _ = &capture;
        })));

        assert!(pool.is_poisoned());
        let failure = catch_unwind(AssertUnwindSafe(|| pool.scheduler().spawn(|| ()))).unwrap_err();
        assert!(failure.is::<UpdateCleanupFailure>());
    }
}

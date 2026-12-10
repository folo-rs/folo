//! Shared state and participation handles for a worker group.

use std::any::type_name;
use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
#[cfg(test)]
use std::io;
use std::iter::repeat_with;
#[cfg(test)]
use std::num::NonZero;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(test)]
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
#[cfg(test)]
use std::thread::Builder;
#[cfg(test)]
use std::thread::JoinHandle;
use std::thread::{self, Thread};

#[cfg(test)]
use many_cpus::ProcessorSet;
use tracing::{debug, error};

#[cfg(test)]
use crate::GroupId;
use crate::pool_inner::{POOL_LOG_TARGET, worker_loop_with};
use crate::worker_groups::GroupRegistration;
use crate::worker_policy::{Worker, WorkerGroupId};
use crate::{
    BindingReservation, ErasedTaskHandle, NEVER_POISONED, PoolRuntime, extract_panic_message,
};

/// Separates contended synchronization objects from adjacent cache lines.
///
/// The wrapper preserves the inner type's auto traits and unwind-safety contracts.
#[cfg_attr(
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "powerpc64"
    ),
    repr(align(128))
)]
#[cfg_attr(
    not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "powerpc64"
    )),
    repr(align(64))
)]
struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    /// Stores a value on its own cache-line-aligned address.
    fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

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
            error!(
                target: POOL_LOG_TARGET,
                message,
                "worker group description destruction failed"
            );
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

    /// Controls the group's advisory idle-spinning hint.
    ///
    /// Spinning is enabled by default. When disabled, idle workers in this group avoid the
    /// bounded spin that may precede parking. Policies may disable it for groups restricted to one
    /// processor to avoid competing with submitters on that processor.
    ///
    /// This hint does not promise a specific spin duration or that a worker spins during every
    /// idle wait. Updates take effect eventually on subsequent idle waits.
    #[inline]
    pub fn set_idle_spinning(&self, enabled: bool) {
        self.state.set_idle_spinning(enabled);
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
        // SeqCst orders policy publication with the decoupled parking recheck and broadcast.
        self.state.update_revision.fetch_add(1, Ordering::SeqCst);
        self.state.notify_all_waiters();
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

    /// Approximately observes the existing urgent and regular backlog in this group.
    ///
    /// This is an instantaneous observation for policy decisions, not a reservation. Tasks
    /// and policy callbacks may change the queues immediately before or after this method
    /// returns. The task currently being submitted is not included because policy selection
    /// happens before its admission to a queue. This is not an atomic snapshot across shards
    /// during concurrent admission or execution.
    #[must_use]
    pub fn queue_len(&self) -> usize {
        let (regular, urgent, _admitted) = self.state.queue_observations();
        regular
            .checked_add(urgent)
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
    /// accounting finish. Ref: docs/implementation/worker-lifecycle.md, "Affinity and failure
    /// coordination".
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
            let worker_index = self.state.next_worker_index();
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
                self.id,
                worker_index,
                applied_revision,
                &mut update,
            );

            self.trace_worker_exiting(worker_index);
            Ok(())
        }));

        if let Err(payload) = result.flatten() {
            exit.handling_failure |= self.runtime.fail(payload);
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
            return self.runtime.fail(payload);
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
        self.state.mark_worker_participating();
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
            if self.handling_failure {
                _ = self.group.runtime.fail_cleanup_hook(payload);
            } else {
                self.group.runtime.fail(payload);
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

/// Stores queue state for one shard and its lock-protected cumulative admission count.
///
/// Task handles leave this scope before execution or destruction so user-provided destructors
/// cannot re-enter queue operations.
pub(crate) struct ShardQueues {
    pub(crate) urgent: VecDeque<ErasedTaskHandle>,
    pub(crate) regular: VecDeque<ErasedTaskHandle>,
    pub(crate) admitted_tasks: u64,
    pub(crate) closed: bool,
}

impl ShardQueues {
    /// Creates an open, empty shard.
    pub(crate) fn new() -> Self {
        Self {
            urgent: VecDeque::new(),
            regular: VecDeque::new(),
            admitted_tasks: 0,
            closed: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, task: ErasedTaskHandle, urgent: bool) {
        if urgent {
            self.urgent.push_back(task);
        } else {
            self.regular.push_back(task);
        }
        self.admitted_tasks = self.admitted_tasks.wrapping_add(1);
    }

    #[cfg(test)]
    pub(crate) fn pop(&mut self) -> Option<(ErasedTaskHandle, bool)> {
        self.urgent
            .pop_front()
            .map(|task| (task, true))
            .or_else(|| self.regular.pop_front().map(|task| (task, false)))
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.urgent.is_empty() && self.regular.is_empty()
    }
}

/// Owns one queue shard and its lock-free observational counters.
///
/// Counter stores occur only while holding `queues`. Acquire loads therefore observe the
/// corresponding queue transition even though observation is not an atomic snapshot across shards.
pub(crate) struct QueueShard {
    pub(crate) queues: Mutex<ShardQueues>,
    pub(crate) regular_len: AtomicUsize,
    pub(crate) urgent_len: AtomicUsize,
    pub(crate) admitted_tasks: AtomicU64,
}

impl QueueShard {
    /// Creates one independently synchronized queue shard.
    fn new() -> Self {
        Self {
            queues: Mutex::new(ShardQueues::new()),
            regular_len: AtomicUsize::new(0),
            urgent_len: AtomicUsize::new(0),
            admitted_tasks: AtomicU64::new(0),
        }
    }
}

/// Contains the infrequently used parking path for workers beyond the inline slot capacity.
struct OverflowPark {
    /// Serializes condvar predicate checks with notification and wakeup.
    mutex: Mutex<()>,
    /// Wakes overflow waiters without involving any queue-shard lock.
    condvar: Condvar,
    /// Counts overflow workers eligible for a condvar notification.
    sleeping: AtomicUsize,
}

impl OverflowPark {
    /// Creates an overflow gate with no sleeping workers.
    fn new() -> Self {
        Self {
            mutex: Mutex::new(()),
            condvar: Condvar::new(),
            sleeping: AtomicUsize::new(0),
        }
    }
}

/// Identifies the parking primitive owned by one worker.
#[derive(Clone, Copy)]
pub(crate) enum ParkSlot {
    /// Uses the lock-free sleeping mask and the worker's `Thread` handle.
    Inline(u8),
    /// Uses the shared condvar fallback.
    Overflow,
}

/// Reports why a worker left its parking path.
pub(crate) enum ParkOutcome {
    Shutdown,
    CheckWork,
}

/// Matches the fixed width used by the group bitmasks and common processor-count range.
const MULTI_SHARD_COUNT: usize = 32;
/// Keeps shard zero inline while allocating the remaining fixed set lazily.
const EXTRA_SHARD_COUNT: usize = 31;
/// Masks a producer or worker index to the fixed power-of-two shard range.
pub(crate) const SHARD_MASK: usize = 31;
/// Preserves the allocation and contention profile of a single-worker group.
const SINGLE_SHARD: usize = 1;
/// Matches the sleeping-mask width while keeping worker parking fully lock-free.
const INLINE_PARK_SLOTS: usize = 64;
/// Keeps slot zero inline while allocating the remaining thread handles lazily.
const EXTRA_PARK_SLOT_COUNT: usize = INLINE_PARK_SLOTS - 1;
/// Bounds the fast-path parking latency on native workers before they consume an OS wait.
#[cfg(not(miri))]
const PARK_SPIN_ITERATIONS: u32 = 64;
/// Avoids speculative spinning during interpreter execution.
#[cfg(miri)]
const PARK_SPIN_ITERATIONS: u32 = 0;
/// Supplies unique producer-shard starting points before wrapping.
static NEXT_PRODUCER_SHARD: AtomicUsize = AtomicUsize::new(0);

/// Keeps urgent and regular shard scans progressing independently.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShardScanCursor {
    urgent: usize,
    regular: usize,
}

impl ShardScanCursor {
    /// Starts both priority scans at the worker's home shard.
    pub(crate) fn new(home_shard: usize) -> Self {
        let home_shard = home_shard & SHARD_MASK;
        Self {
            urgent: home_shard,
            regular: home_shard,
        }
    }

    /// Advances only the scan that selected the dequeued task.
    fn advance_from_dequeue(&mut self, shard_index: usize, urgent: bool) {
        let next = shard_index.wrapping_add(1) & SHARD_MASK;
        if urgent {
            self.urgent = next;
        } else {
            self.regular = next;
        }
    }
}

thread_local! {
    /// Gives each submitting thread one stable shard after lazy expansion.
    static PRODUCER_SHARD: Cell<usize> = {
        // Relaxed assignment is unique only by the global counter; queue visibility uses
        // shard-local synchronization and the non-empty masks.
        let sequence = NEXT_PRODUCER_SHARD.fetch_add(1, Ordering::Relaxed);
        Cell::new(sequence & SHARD_MASK)
    };
}

/// Selects the set bit nearest to `home_shard`, wrapping through lower shard indexes.
fn pick_shard(mask: u32, home_shard: usize) -> usize {
    let home_shard = home_shard & SHARD_MASK;
    let home_shift = u32::try_from(home_shard).expect("the shard mask bounds the rotation");
    let rotated = mask.rotate_right(home_shift);
    let offset = usize::try_from(rotated.trailing_zeros()).expect("a u32 bit count fits in usize");
    home_shard
        .checked_add(offset)
        .expect("both terms are bounded by the shard count")
        & SHARD_MASK
}

/// Owns the queues and shared state of one worker group.
///
/// `WorkerGroup` handles retain this allocation so every clone observes the same queues,
/// update requests and participating workers.
pub(crate) struct WorkerGroupState {
    pub(crate) description: WorkerGroupDescription,
    shutdown_flag: AtomicBool,
    /// Advisory hint for speculative spinning before an idle worker enters its parking primitive.
    idle_spinning: AtomicBool,
    update_revision: AtomicUsize,
    active_shards: AtomicUsize,
    extra_shards: OnceLock<Box<[CachePadded<QueueShard>]>>,
    next_worker_index: AtomicU32,
    worker_count: AtomicUsize,

    /// Assigns one parking identity per worker for its entire worker-loop lifetime.
    next_park_slot: AtomicUsize,
    /// Stores the first worker's handle without allocating storage.
    slot0: OnceLock<Thread>,
    /// Publishes remaining inline handles on demand without contending during worker execution.
    extra_slots: OnceLock<Box<[OnceLock<Thread>]>>,
    /// Avoids touching cold overflow synchronization for the ordinary inline worker path.
    has_overflow: AtomicBool,
    /// Shares the condvar fallback only after worker identities exceed inline capacity.
    overflow: OnceLock<OverflowPark>,

    urgent_non_empty: CachePadded<AtomicU32>,
    regular_non_empty: CachePadded<AtomicU32>,
    /// Gives producers claimable per-worker sleep eligibility without taking a lock.
    sleeping_mask: CachePadded<AtomicU64>,
    shard0: CachePadded<QueueShard>,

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
    /// Pauses multi-shard expansion after storage initialization and before size publication.
    before_multi_shard_publish: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Pauses a regular dequeue before checking for urgent work on another shard.
    before_regular_dequeue: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Reports each parking registration after its waiter count becomes visible.
    after_sleeping_worker_registered:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Pauses enqueue notification immediately before its first sleeper probe.
    before_enqueue_sleep_probe: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    initialization: Mutex<()>,
    #[cfg(test)]
    initialization_changed: Condvar,
}

impl WorkerGroupState {
    pub(crate) fn new(description: impl Display + Send + Sync + 'static) -> Self {
        Self {
            description: WorkerGroupDescription::new(description),
            shutdown_flag: AtomicBool::new(false),
            idle_spinning: AtomicBool::new(true),
            update_revision: AtomicUsize::new(0),
            active_shards: AtomicUsize::new(SINGLE_SHARD),
            extra_shards: OnceLock::new(),
            next_worker_index: AtomicU32::new(0),
            worker_count: AtomicUsize::new(0),
            next_park_slot: AtomicUsize::new(0),
            slot0: OnceLock::new(),
            extra_slots: OnceLock::new(),
            has_overflow: AtomicBool::new(false),
            overflow: OnceLock::new(),
            urgent_non_empty: CachePadded::new(AtomicU32::new(0)),
            regular_non_empty: CachePadded::new(AtomicU32::new(0)),
            sleeping_mask: CachePadded::new(AtomicU64::new(0)),
            shard0: CachePadded::new(QueueShard::new()),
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
            before_multi_shard_publish: OnceLock::new(),
            #[cfg(test)]
            before_regular_dequeue: OnceLock::new(),
            #[cfg(test)]
            after_sleeping_worker_registered: OnceLock::new(),
            #[cfg(test)]
            before_enqueue_sleep_probe: OnceLock::new(),
            #[cfg(test)]
            initialization: Mutex::new(()),
            #[cfg(test)]
            initialization_changed: Condvar::new(),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn signal_shutdown(&self) {
        // SeqCst makes the terminal publication ordered with the parking recheck.
        self.shutdown_flag.store(true, Ordering::SeqCst);
        // SeqCst keeps the selected shard range stable relative to terminal publication.
        let active = self.active_shards.load(Ordering::SeqCst);
        for index in 0..active {
            self.shard(index)
                .queues
                .lock()
                .expect(NEVER_POISONED)
                .closed = true;
        }
        self.notify_all_waiters();
    }

    pub(crate) fn shard(&self, index: usize) -> &QueueShard {
        if index == 0 {
            return &self.shard0;
        }

        let extra_index = index
            .checked_sub(1)
            .expect("the shard-zero branch returned before accessing extra storage");
        self.extra_shards
            .get()
            .expect("multi-shard state initializes extra queues before publishing its size")
            .get(extra_index)
            .expect("active shard indexes stay within the fixed extra-shard allocation")
    }

    fn ensure_multi_shard(&self) {
        // Acquire observes expansion or terminal publication before allocating extra storage.
        if self.active_shards.load(Ordering::Acquire) > SINGLE_SHARD
            || self.shutdown_flag.load(Ordering::Acquire)
        {
            return;
        }

        _ = self.extra_shards.get_or_init(|| {
            repeat_with(|| CachePadded::new(QueueShard::new()))
                .take(EXTRA_SHARD_COUNT)
                .collect()
        });
        #[cfg(test)]
        if let Some(before_publish) = self.before_multi_shard_publish.get() {
            before_publish();
        }
        // SeqCst publishes fully initialized storage and orders competing worker expansion.
        self.active_shards
            .store(MULTI_SHARD_COUNT, Ordering::SeqCst);
    }

    pub(crate) fn mark_worker_participating(&self) {
        // Release publishes participation while preserving the caller's worker-count snapshot.
        let previous = self.worker_count.fetch_add(1, Ordering::Release);
        if previous >= 1 {
            self.ensure_multi_shard();
        }
    }

    pub(crate) fn next_worker_index(&self) -> u32 {
        // Worker indices are diagnostic and shard selectors; uniqueness is the only contract.
        self.next_worker_index.fetch_add(1, Ordering::Relaxed)
    }

    /// Updates the advisory hint without coordinating it with unrelated worker state.
    pub(crate) fn set_idle_spinning(&self, enabled: bool) {
        // This advisory hint does not publish worker state; each idle wait may observe it later.
        self.idle_spinning.store(enabled, Ordering::Relaxed);
    }

    /// Returns the current test-local observation of the advisory spinning hint.
    #[cfg(test)]
    pub(crate) fn is_idle_spinning(&self) -> bool {
        // The test observes only this independently toggled advisory hint.
        self.idle_spinning.load(Ordering::Relaxed)
    }

    /// Seeds the parking identity counter before concurrent test workers register.
    #[cfg(test)]
    pub(crate) fn set_next_park_slot(&self, next: usize) {
        // The test publishes this seed before starting any worker that consumes it.
        self.next_park_slot.store(next, Ordering::Relaxed);
    }

    /// Seeds the worker index counter before concurrent test workers participate.
    #[cfg(test)]
    pub(crate) fn set_next_worker_index(&self, next: u32) {
        // The test publishes this seed before starting any worker that consumes it.
        self.next_worker_index.store(next, Ordering::Relaxed);
    }

    pub(crate) fn try_pop(&self, cursor: &mut ShardScanCursor) -> Option<(ErasedTaskHandle, bool)> {
        // Acquire observes the queue publication associated with every set bit.
        if self.active_shards.load(Ordering::Acquire) == SINGLE_SHARD {
            if self.urgent_non_empty.load(Ordering::Acquire) == 0
                && self.regular_non_empty.load(Ordering::Acquire) == 0
            {
                return None;
            }
            if let Some((task, urgent)) = self.pop_from_shard(0, false) {
                cursor.advance_from_dequeue(0, urgent);
                return Some((task, urgent));
            }
            if self.urgent_non_empty.load(Ordering::Acquire) == 0 {
                return None;
            }
        }

        loop {
            let urgent = self.urgent_non_empty.load(Ordering::Acquire);
            if urgent != 0 {
                let shard = pick_shard(urgent, cursor.urgent);
                if let Some((task, urgent)) = self.pop_from_shard(shard, true) {
                    cursor.advance_from_dequeue(shard, urgent);
                    return Some((task, urgent));
                }
                continue;
            }

            let regular = self.regular_non_empty.load(Ordering::Acquire);
            if regular != 0 {
                let shard = pick_shard(regular, cursor.regular);
                if let Some((task, urgent)) = self.pop_from_shard(shard, false) {
                    cursor.advance_from_dequeue(shard, urgent);
                    return Some((task, urgent));
                }
                continue;
            }

            return None;
        }
    }

    fn pop_from_shard(&self, index: usize, urgent_only: bool) -> Option<(ErasedTaskHandle, bool)> {
        let shard = self.shard(index);
        let mut queues = shard.queues.lock().expect(NEVER_POISONED);

        if let Some(task) = queues.urgent.pop_front() {
            // Release publishes the counter update together with the queue transition.
            shard
                .urgent_len
                .store(queues.urgent.len(), Ordering::Release);
            if queues.urgent.is_empty() {
                // Release publishes that consumers emptied the shard before parking decisions.
                self.urgent_non_empty
                    .fetch_and(!(1_u32 << index), Ordering::Release);
            }
            return Some((task, true));
        }

        if queues.urgent.is_empty() {
            // Release clears a stale observation after the shard mutex confirms no urgent work.
            self.urgent_non_empty
                .fetch_and(!(1_u32 << index), Ordering::Release);
        }

        if urgent_only {
            return None;
        }

        #[cfg(test)]
        if let Some(before_dequeue) = self.before_regular_dequeue.get() {
            before_dequeue();
        }

        // A producer on another shard may have published urgent work after this worker selected a
        // regular shard. Retry urgent selection so a later regular admission cannot overtake it.
        // Acquire pairs with the producer's Release publication of the non-empty mask.
        if self.urgent_non_empty.load(Ordering::Acquire) != 0 {
            return None;
        }

        let task = queues.regular.pop_front();
        if let Some(task) = task {
            // Release publishes the counter update together with the queue transition.
            shard
                .regular_len
                .store(queues.regular.len(), Ordering::Release);
            if queues.regular.is_empty() {
                // Release publishes that consumers emptied the shard before parking decisions.
                self.regular_non_empty
                    .fetch_and(!(1_u32 << index), Ordering::Release);
            }
            return Some((task, false));
        }

        if queues.regular.is_empty() {
            // Release clears a stale observation after the shard mutex confirms no regular work.
            self.regular_non_empty
                .fetch_and(!(1_u32 << index), Ordering::Release);
        }
        None
    }

    pub(crate) fn active_shards(&self) -> usize {
        // Acquire pairs with lazy expansion and makes the corresponding shard storage visible.
        self.active_shards.load(Ordering::Acquire)
    }

    pub(crate) fn urgent_non_empty(&self) -> &AtomicU32 {
        &self.urgent_non_empty
    }

    pub(crate) fn regular_non_empty(&self) -> &AtomicU32 {
        &self.regular_non_empty
    }

    pub(crate) fn shutdown_flag(&self) -> &AtomicBool {
        &self.shutdown_flag
    }

    pub(crate) fn update_revision(&self) -> &AtomicUsize {
        &self.update_revision
    }

    pub(crate) fn producer_shard(&self) -> usize {
        // Acquire pairs with lazy expansion before any producer addresses a nonzero shard.
        if self.active_shards.load(Ordering::Acquire) == SINGLE_SHARD {
            0
        } else {
            PRODUCER_SHARD.with(Cell::get)
        }
    }

    /// Allocates the stable parking identity that this worker uses for its entire lifetime.
    pub(crate) fn register_park_slot(&self) -> ParkSlot {
        // Relaxed assignment creates unique identities; publication through each `OnceLock`
        // establishes the corresponding `Thread` handle before any notifier reads it.
        let slot = self.next_park_slot.fetch_add(1, Ordering::Relaxed);
        if slot < INLINE_PARK_SLOTS {
            self.park_slot_cell(slot)
                .set(thread::current())
                .expect("each worker registers its parking slot exactly once");
            return ParkSlot::Inline(
                u8::try_from(slot).expect("inline parking slots fit in the slot index type"),
            );
        }

        _ = self.overflow.get_or_init(OverflowPark::new);
        // SeqCst closes the initialization/read gap for notifiers that raced registration.
        self.has_overflow.store(true, Ordering::SeqCst);
        ParkSlot::Overflow
    }

    /// Returns the initialized storage cell for one inline parking slot.
    fn park_slot_cell(&self, slot: usize) -> &OnceLock<Thread> {
        if slot == 0 {
            return &self.slot0;
        }

        let index = slot
            .checked_sub(1)
            .expect("the slot-zero branch returned before accessing extra storage");
        self.extra_slots
            .get_or_init(|| {
                repeat_with(OnceLock::new)
                    .take(EXTRA_PARK_SLOT_COUNT)
                    .collect()
            })
            .get(index)
            .expect("inline parking indexes stay within the extra-slot allocation")
    }

    /// Wakes one sleeping worker after queue admission.
    pub(crate) fn notify_after_enqueue(&self) {
        #[cfg(test)]
        if let Some(before_sleep_probe) = self.before_enqueue_sleep_probe.get() {
            before_sleep_probe();
        }

        // This probe must remain SeqCst even when `was_empty == false`. The shard mutex orders
        // the earlier empty-to-nonempty `non_empty.fetch_or(..., SeqCst)` before the second
        // producer's probe, placing that probe after any worker that observed `non_empty == 0` in
        // the SeqCst total order. A weaker probe could miss a newly registered sleeper.
        let mut mask = self.sleeping_mask.load(Ordering::SeqCst);
        while mask != 0 {
            let slot = usize::try_from(mask.trailing_zeros())
                .expect("a sleeping-mask bit index fits in usize");
            let bit = 1_u64 << slot;
            // AcqRel claims one sleeper and publishes that its wake token now belongs to us.
            let previous = self.sleeping_mask.fetch_and(!bit, Ordering::AcqRel);
            if (previous & bit) != 0 {
                self.unpark_slot(slot);
                return;
            }
            mask = previous;
        }

        if self.has_overflow.load(Ordering::SeqCst)
            && let Some(overflow) = self.overflow.get()
            && overflow.sleeping.load(Ordering::SeqCst) > 0
        {
            let overflow_guard = overflow.mutex.lock().expect(NEVER_POISONED);
            // The mutex closes the predicate-check/wait gap; this relaxed recheck only decides
            // whether a notification can still be useful.
            if overflow.sleeping.load(Ordering::Relaxed) > 0 {
                overflow.condvar.notify_one();
            }
            drop(overflow_guard);
        }
    }

    /// Wakes every worker after a group-wide event.
    pub(crate) fn notify_all_waiters(&self) {
        // SeqCst clearing participates in the registration and event-publication handshake.
        let mut mask = self.sleeping_mask.swap(0, Ordering::SeqCst);
        while mask != 0 {
            let slot = usize::try_from(mask.trailing_zeros())
                .expect("a sleeping-mask bit index fits in usize");
            self.unpark_slot(slot);
            mask &= mask
                .checked_sub(1)
                .expect("broadcast iteration proceeds only while the mask is nonzero");
        }

        if self.has_overflow.load(Ordering::SeqCst)
            && let Some(overflow) = self.overflow.get()
            // SeqCst observes whether any overflow waiter can consume the terminal wakeup.
            && overflow.sleeping.load(Ordering::SeqCst) > 0
        {
            let overflow_guard = overflow.mutex.lock().expect(NEVER_POISONED);
            // The mutex closes the predicate-check/wait gap; this relaxed recheck only decides
            // whether a broadcast can still be useful.
            if overflow.sleeping.load(Ordering::Relaxed) > 0 {
                overflow.condvar.notify_all();
            }
            drop(overflow_guard);
        }
    }

    /// Unparks the thread registered in one inline slot.
    fn unpark_slot(&self, slot: usize) {
        self.park_slot_cell(slot)
            .get()
            .expect("sleeping-mask registration stores the worker thread first")
            .unpark();
    }

    /// Waits for work, a policy update or shutdown after a bounded spin.
    pub(crate) fn park_until_work_or_event(&self, slot: ParkSlot, revision: usize) -> ParkOutcome {
        // Relaxed observes this advisory hint independently; event visibility uses the poll
        // orderings below, so this load has no publication responsibility.
        if self.idle_spinning.load(Ordering::Relaxed) {
            for _ in 0..PARK_SPIN_ITERATIONS {
                if let Some(outcome) = self.poll_park_exit(revision, Ordering::Acquire) {
                    return outcome;
                }
                std::hint::spin_loop();
            }
        }

        match slot {
            ParkSlot::Inline(index) => self.park_inline(index, revision),
            ParkSlot::Overflow => self.park_overflow(revision),
        }
    }

    /// Parks one worker through its claimable bit in the lock-free sleeping mask.
    fn park_inline(&self, index: u8, revision: usize) -> ParkOutcome {
        let slot = usize::from(index);
        let bit = 1_u64 << slot;

        loop {
            // SeqCst registration orders with every producer claim and terminal broadcast.
            self.sleeping_mask.fetch_or(bit, Ordering::SeqCst);
            #[cfg(test)]
            if let Some(after_registration) = self.after_sleeping_worker_registered.get() {
                after_registration();
            }

            if let Some(outcome) = self.poll_park_exit(revision, Ordering::SeqCst) {
                // No wakeup can depend on this bit once the worker has observed its exit.
                self.sleeping_mask.fetch_and(!bit, Ordering::Relaxed);
                return outcome;
            }

            thread::park();

            // A claimed bit was removed by the notifier; this removes only a spurious or stale
            // registration while retaining the OS-provided wake token semantics.
            if (self.sleeping_mask.load(Ordering::Relaxed) & bit) != 0 {
                self.sleeping_mask.fetch_and(!bit, Ordering::Relaxed);
            }

            if let Some(outcome) = self.poll_park_exit(revision, Ordering::Acquire) {
                return outcome;
            }
        }
    }

    /// Parks one worker beyond the inline mask capacity through the cold condvar fallback.
    fn park_overflow(&self, revision: usize) -> ParkOutcome {
        let overflow = self
            .overflow
            .get()
            .expect("overflow parking slots initialize their shared gate during registration");
        let mut guard = overflow.mutex.lock().expect(NEVER_POISONED);

        loop {
            // SeqCst registration orders with the producer's predicate check and notification.
            overflow.sleeping.fetch_add(1, Ordering::SeqCst);
            #[cfg(test)]
            if let Some(after_registration) = self.after_sleeping_worker_registered.get() {
                after_registration();
            }

            if let Some(outcome) = self.poll_park_exit(revision, Ordering::SeqCst) {
                // The mutex remains held, so removing eligibility cannot race a waiter wakeup.
                overflow.sleeping.fetch_sub(1, Ordering::Relaxed);
                return outcome;
            }

            guard = overflow.condvar.wait(guard).expect(NEVER_POISONED);
            overflow.sleeping.fetch_sub(1, Ordering::Relaxed);

            if let Some(outcome) = self.poll_park_exit(revision, Ordering::Acquire) {
                return outcome;
            }
        }
    }

    /// Observes the events that allow a parking worker to resume normal worker-loop work.
    fn poll_park_exit(&self, revision: usize, order: Ordering) -> Option<ParkOutcome> {
        if self.shutdown_flag.load(order) {
            return Some(ParkOutcome::Shutdown);
        }
        if self.update_revision.load(order) != revision
            || self.urgent_non_empty.load(order) != 0
            || self.regular_non_empty.load(order) != 0
        {
            return Some(ParkOutcome::CheckWork);
        }
        None
    }

    pub(crate) fn queue_observations(&self) -> (usize, usize, u64) {
        let active = self.active_shards();
        let mut regular: usize = 0;
        let mut urgent: usize = 0;
        let mut admitted: u64 = 0;
        for index in 0..active {
            let shard = self.shard(index);
            // Acquire observes each counter's latest store while holding that shard's queue lock.
            regular = regular
                .checked_add(shard.regular_len.load(Ordering::Acquire))
                .expect("queue allocations coexist in one addressable process space");
            urgent = urgent
                .checked_add(shard.urgent_len.load(Ordering::Acquire))
                .expect("queue allocations coexist in one addressable process space");
            admitted = admitted
                .checked_add(shard.admitted_tasks.load(Ordering::Acquire))
                .expect("cumulative task admission count fits u64");
        }
        (regular, urgent, admitted)
    }

    #[cfg(test)]
    pub(crate) fn test_shard_queues(&self, index: usize) -> &Mutex<ShardQueues> {
        &self.shard(index).queues
    }

    #[cfg(test)]
    pub(crate) fn test_push(&self, index: usize, task: ErasedTaskHandle, urgent: bool) {
        let shard = self.shard(index);
        let mut queues = shard.queues.lock().expect(NEVER_POISONED);
        let admitted_tasks = queues
            .admitted_tasks
            .checked_add(1)
            .expect("cumulative shard admissions cannot exceed u64");
        let target = if urgent {
            &mut queues.urgent
        } else {
            &mut queues.regular
        };
        let was_empty = target.is_empty();
        target.push_back(task);
        queues.admitted_tasks = admitted_tasks;
        // Release publishes fixture insertion through the same observation path as admission.
        shard
            .admitted_tasks
            .store(queues.admitted_tasks, Ordering::Release);
        if urgent {
            shard
                .urgent_len
                .store(queues.urgent.len(), Ordering::Release);
        } else {
            shard
                .regular_len
                .store(queues.regular.len(), Ordering::Release);
        }
        if was_empty {
            let bit = 1_u32 << index;
            // SeqCst participates in the empty-queue transition's parking handshake.
            if urgent {
                self.urgent_non_empty.fetch_or(bit, Ordering::SeqCst);
            } else {
                self.regular_non_empty.fetch_or(bit, Ordering::SeqCst);
            }
        }
        drop(queues);
        self.notify_after_enqueue();
    }

    #[cfg(test)]
    fn register_overflow_park_slot(&self) -> ParkSlot {
        _ = self.overflow.get_or_init(OverflowPark::new);
        self.has_overflow.store(true, Ordering::SeqCst);
        ParkSlot::Overflow
    }

    #[cfg(test)]
    pub(crate) fn test_queue_is_empty(&self) -> bool {
        (0..self.active_shards()).all(|index| self.shard(index).queues.lock().unwrap().is_empty())
    }

    #[cfg(test)]
    pub(crate) fn try_lock_shard(&self, index: usize) -> bool {
        self.shard(index).queues.try_lock().is_ok()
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

/// Erases the shared worker-spawn entry only at injected test spawn boundaries.
#[cfg(test)]
pub(crate) type WorkerEntry = Box<dyn FnOnce() + Send>;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::{Display, Formatter, Result as FmtResult};
    use std::iter::repeat_with;
    use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind, panic_any};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use testing::with_watchdog;

    use super::{
        CachePadded, INLINE_PARK_SLOTS, MULTI_SHARD_COUNT, PRODUCER_SHARD, ParkOutcome, ParkSlot,
        SHARD_MASK, ShardScanCursor, WorkerGroupDescription, WorkerGroupState, pick_shard,
    };
    use crate::hooks::WorkerEvent;
    use crate::pool_inner::AdmissionOutcome;
    use crate::worker_policy::{
        BindContext, BindError, BoundPolicy, Worker, WorkerGroup, WorkerGroupId, WorkerGroups,
        WorkerPolicy,
    };
    use crate::{ErasedTaskHandle, Pool, PoolRuntime, VicinalTask, init_task};

    assert_impl_all!(Worker: Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(
        CachePadded<u8>: Send,
        Sync,
        Unpin,
        UnwindSafe,
        RefUnwindSafe
    );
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

    /// Supplies an inert task for direct queue-state tests.
    struct NoopTask;

    impl VicinalTask for NoopTask {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {}
    }

    fn test_task() -> ErasedTaskHandle {
        init_task(crate::alloc_uninit_task_slot(), NoopTask)
    }

    /// Runs a test callback when a worker executes its task.
    struct CallbackTask {
        callback: Option<Box<dyn FnOnce() + Send>>,
    }

    impl VicinalTask for CallbackTask {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {
            let this = self.get_mut();
            if let Some(callback) = this.callback.take() {
                callback();
            }
        }
    }

    /// Creates an executable queue task from one test callback.
    fn callback_task(callback: impl FnOnce() + Send + 'static) -> ErasedTaskHandle {
        init_task(
            crate::alloc_uninit_task_slot(),
            CallbackTask {
                callback: Some(Box::new(callback)),
            },
        )
    }

    /// Executes one queued test task through the same task boundary used by workers.
    fn execute_next(
        state: &WorkerGroupState,
        cursor: &mut ShardScanCursor,
        group: WorkerGroupId,
        runtime: &PoolRuntime,
    ) -> bool {
        let Some((mut task, _urgent)) = state.try_pop(cursor) else {
            return false;
        };
        task.as_pin_mut()
            .call(WorkerEvent::new("test", group), runtime);
        drop(task);
        true
    }

    /// Creates one pool-owned group while leaving worker startup under the test's control.
    fn no_worker_group() -> (Pool, WorkerGroup) {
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
        (pool, group)
    }

    #[test]
    fn pick_shard_prefers_home_and_wraps_for_every_bit() {
        for home in 0..MULTI_SHARD_COUNT {
            assert_eq!(pick_shard(u32::MAX, home), home);
        }

        for bit in 0..MULTI_SHARD_COUNT {
            let mask = 1_u32 << bit;
            for home in 0..MULTI_SHARD_COUNT {
                let expected = (0..MULTI_SHARD_COUNT)
                    .find(|offset| ((home + offset) & SHARD_MASK) == bit)
                    .map(|offset| (home + offset) & SHARD_MASK)
                    .unwrap();
                assert_eq!(pick_shard(mask, home), expected);
            }
        }
    }

    #[test]
    fn second_worker_expands_prequeued_single_shard() {
        let state = WorkerGroupState::new("expansion");
        state.test_push(0, test_task(), false);

        state.mark_worker_participating();
        assert_eq!(state.active_shards(), 1);
        state.mark_worker_participating();

        assert_eq!(state.active_shards(), MULTI_SHARD_COUNT);
        let mut cursor = ShardScanCursor::new(31);
        assert!(state.try_pop(&mut cursor).is_some());
        assert!(state.test_queue_is_empty());
    }

    #[test]
    fn urgent_cross_shard_precedes_regular() {
        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("priority"));
            state.ensure_multi_shard();
            state.test_push(0, test_task(), false);

            let (at_recheck_sender, at_recheck) = channel();
            let (release_sender, release) = channel();
            let release = Mutex::new(release);
            let paused = AtomicBool::new(false);
            assert!(
                state
                    .before_regular_dequeue
                    .set(Box::new(move || {
                        if !paused.swap(true, Ordering::AcqRel) {
                            at_recheck_sender.send(()).unwrap();
                            release.lock().unwrap().recv().unwrap();
                        }
                    }))
                    .is_ok()
            );

            thread::scope(|scope| {
                let worker = scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let mut cursor = ShardScanCursor::new(0);
                        state.try_pop(&mut cursor).unwrap()
                    }
                });

                at_recheck.recv().unwrap();
                state.test_push(1, test_task(), true);
                release_sender.send(()).unwrap();

                let (_, urgent) = worker.join().unwrap();
                assert!(urgent);
            });

            let mut cursor = ShardScanCursor::new(0);
            let (_, urgent) = state.try_pop(&mut cursor).unwrap();
            assert!(!urgent);
        });
    }

    #[test]
    fn rotating_scan_start_reaches_non_home_shards_under_replenishment() {
        let state = WorkerGroupState::new("scan-progress");
        state.ensure_multi_shard();
        state.test_push(SHARD_MASK, test_task(), false);
        let mut home_zero_cursor = ShardScanCursor::new(0);
        let mut home_one_cursor = ShardScanCursor::new(1);

        for home in [0, 1, 0] {
            state.test_push(1, test_task(), false);
            let cursor = if home == 0 {
                &mut home_zero_cursor
            } else {
                &mut home_one_cursor
            };
            drop(state.try_pop(cursor).unwrap());
        }

        assert!(
            state
                .test_shard_queues(SHARD_MASK)
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn urgent_replenishment_does_not_stall_regular_scan_progress() {
        let state = WorkerGroupState::new("mixed-priority-scan-progress");
        state.ensure_multi_shard();
        state.test_push(SHARD_MASK, test_task(), false);
        let mut cursor = ShardScanCursor::new(0);

        for _ in 0..MULTI_SHARD_COUNT {
            state.test_push(0, test_task(), true);
            state.test_push(1, test_task(), false);

            let (_, urgent) = state.try_pop(&mut cursor).unwrap();
            assert!(urgent);
            let (_, urgent) = state.try_pop(&mut cursor).unwrap();
            assert!(!urgent);
        }

        assert!(
            state
                .test_shard_queues(SHARD_MASK)
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn concurrent_push_and_park_stress_has_no_lost_wakeups() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const WORKERS: usize = 2;
            const TASKS_PER_PRODUCER: usize = 8;

            let state = Arc::new(WorkerGroupState::new("push-park"));
            state.mark_worker_participating();
            state.mark_worker_participating();
            let (completed_sender, completed) = channel();
            let start = Arc::new(Barrier::new(PRODUCERS + WORKERS));

            thread::scope(|scope| {
                for producer in 0..PRODUCERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let start = Arc::clone(&start);
                        move || {
                            start.wait();
                            for sequence in 0..TASKS_PER_PRODUCER {
                                state.test_push(
                                    (producer.checked_add(sequence).unwrap()) & SHARD_MASK,
                                    test_task(),
                                    sequence & 1 != 0,
                                );
                            }
                        }
                    });
                }

                for home in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let start = Arc::clone(&start);
                        let completed_sender = completed_sender.clone();
                        move || {
                            let mut cursor = ShardScanCursor::new(home);
                            let park_slot = state.register_park_slot();
                            start.wait();
                            loop {
                                if let Some((task, _urgent)) = state.try_pop(&mut cursor) {
                                    completed_sender.send(()).unwrap();
                                    drop(task);
                                    continue;
                                }
                                if matches!(
                                    state.park_until_work_or_event(park_slot, 0),
                                    ParkOutcome::Shutdown
                                ) {
                                    return;
                                }
                            }
                        }
                    });
                }
                drop(completed_sender);

                for _ in 0..PRODUCERS.checked_mul(TASKS_PER_PRODUCER).unwrap() {
                    completed.recv().unwrap();
                }
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
            assert_eq!(
                state.queue_observations().2,
                PRODUCERS.checked_mul(TASKS_PER_PRODUCER).unwrap() as u64
            );
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn single_shard_concurrent_enqueue_dequeue_and_park() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const TASKS_PER_PHASE: usize = 2;
            const PHASES: usize = 2;
            const TOTAL_TASKS: usize = PRODUCERS * TASKS_PER_PHASE * PHASES;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.mark_worker_participating();
            assert_eq!(state.active_shards(), 1);

            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || _ = sleeping_sender.send(())))
                    .is_ok()
            );
            let (completed_sender, completed) = channel();
            let start = Arc::new(Barrier::new(PRODUCERS + 1));
            let next_phase = Arc::new(Barrier::new(PRODUCERS + 1));

            thread::scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    let runtime = Arc::clone(&pool.inner.runtime);
                    let completed_sender = completed_sender.clone();
                    move || {
                        let slot = state.register_park_slot();
                        let mut cursor = ShardScanCursor::new(0);
                        loop {
                            while execute_next(&state, &mut cursor, group_id, &runtime) {
                                completed_sender.send(()).unwrap();
                            }
                            if matches!(
                                state.park_until_work_or_event(slot, 0),
                                ParkOutcome::Shutdown
                            ) {
                                return;
                            }
                        }
                    }
                });
                sleeping.recv().unwrap();

                for producer in 0..PRODUCERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let start = Arc::clone(&start);
                        let next_phase = Arc::clone(&next_phase);
                        move || {
                            start.wait();
                            for phase in 0..PHASES {
                                for sequence in 0..TASKS_PER_PHASE {
                                    let urgent = (producer + phase + sequence) & 1 != 0;
                                    state.test_push(0, test_task(), urgent);
                                }
                                next_phase.wait();
                            }
                        }
                    });
                }
                start.wait();

                let tasks_per_phase = PRODUCERS
                    .checked_mul(TASKS_PER_PHASE)
                    .expect("the fixed producer matrix fits in usize");
                for _ in 0..tasks_per_phase {
                    completed.recv().unwrap();
                }
                sleeping.recv().unwrap();
                next_phase.wait();
                for _ in 0..tasks_per_phase {
                    completed.recv().unwrap();
                }
                next_phase.wait();
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
            assert_eq!(state.queue_observations().2, TOTAL_TASKS as u64);
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn live_single_to_multi_shard_expansion_while_tasks_in_flight() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const TASKS_PER_PHASE: usize = 4;
            const TOTAL_TASKS: usize = 1 + PRODUCERS * TASKS_PER_PHASE * 2;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.mark_worker_participating();
            let (blocked_sender, blocked) = channel();
            let (release_sender, release) = channel();
            let release = Mutex::new(release);
            state.test_push(
                0,
                callback_task(move || {
                    blocked_sender.send(()).unwrap();
                    release.lock().unwrap().recv().unwrap();
                }),
                false,
            );

            let (completed_sender, completed) = channel();
            let initial_phase = Arc::new(Barrier::new(PRODUCERS + 1));
            let expanded_phase = Arc::new(Barrier::new(PRODUCERS + 1));
            thread::scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    let runtime = Arc::clone(&pool.inner.runtime);
                    let completed_sender = completed_sender.clone();
                    move || {
                        let slot = state.register_park_slot();
                        let mut cursor = ShardScanCursor::new(0);
                        loop {
                            if execute_next(&state, &mut cursor, group_id, &runtime) {
                                completed_sender.send(()).unwrap();
                                continue;
                            }
                            if matches!(
                                state.park_until_work_or_event(slot, 0),
                                ParkOutcome::Shutdown
                            ) {
                                return;
                            }
                        }
                    }
                });
                blocked.recv().unwrap();

                for producer in 0..PRODUCERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let initial_phase = Arc::clone(&initial_phase);
                        let expanded_phase = Arc::clone(&expanded_phase);
                        move || {
                            initial_phase.wait();
                            for sequence in 0..TASKS_PER_PHASE {
                                state.test_push(0, test_task(), (producer + sequence) & 1 != 0);
                            }
                            expanded_phase.wait();
                            for sequence in 0..TASKS_PER_PHASE {
                                let shard =
                                    (MULTI_SHARD_COUNT - 1 - producer - sequence) & SHARD_MASK;
                                state.test_push(shard, test_task(), sequence & 1 != 0);
                            }
                        }
                    });
                }
                initial_phase.wait();

                for worker in 1..=2 {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let completed_sender = completed_sender.clone();
                        move || {
                            state.mark_worker_participating();
                            let slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(worker);
                            loop {
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    completed_sender.send(()).unwrap();
                                    continue;
                                }
                                if matches!(
                                    state.park_until_work_or_event(slot, 0),
                                    ParkOutcome::Shutdown
                                ) {
                                    return;
                                }
                            }
                        }
                    });
                }
                while state.active_shards() != MULTI_SHARD_COUNT {
                    thread::yield_now();
                }
                expanded_phase.wait();
                release_sender.send(()).unwrap();

                for _ in 0..TOTAL_TASKS {
                    completed.recv().unwrap();
                }
                state.signal_shutdown();
            });

            assert_eq!(state.active_shards(), MULTI_SHARD_COUNT);
            assert_eq!(state.queue_observations().2, TOTAL_TASKS as u64);
            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn multi_shard_worker_index_wrapping_above_shard_count() {
        with_watchdog(|| {
            const WORKERS: usize = 4;
            const TASKS: usize = 8;
            const TASKS_PER_PRODUCER: usize = 4;
            const TARGET_SHARDS: [usize; 4] = [0, 1, 30, 31];

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.set_next_worker_index(
                u32::try_from(
                    MULTI_SHARD_COUNT
                        .checked_sub(2)
                        .expect("the fixed shard count exceeds the test offset"),
                )
                .expect("the fixed shard count fits in a worker index"),
            );
            for _ in 0..WORKERS {
                state.mark_worker_participating();
            }
            let (index_sender, indices) = channel();
            let (completed_sender, completed) = channel();
            let start = Arc::new(Barrier::new(3));

            thread::scope(|scope| {
                for _ in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let index_sender = index_sender.clone();
                        let completed_sender = completed_sender.clone();
                        move || {
                            let index = state.next_worker_index();
                            index_sender.send(index).unwrap();
                            let slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(index as usize);
                            loop {
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    completed_sender.send(()).unwrap();
                                    continue;
                                }
                                if matches!(
                                    state.park_until_work_or_event(slot, 0),
                                    ParkOutcome::Shutdown
                                ) {
                                    return;
                                }
                            }
                        }
                    });
                }
                for producer in 0_usize..2 {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let start = Arc::clone(&start);
                        move || {
                            start.wait();
                            for sequence in 0..TASKS_PER_PRODUCER {
                                let target = producer.checked_add(sequence).unwrap() & 3;
                                let shard = TARGET_SHARDS
                                    .get(target)
                                    .copied()
                                    .expect("the mask selects one target shard");
                                state.test_push(shard, test_task(), sequence & 1 != 0);
                            }
                        }
                    });
                }

                let mut observed = repeat_with(|| indices.recv().unwrap())
                    .take(WORKERS)
                    .collect::<Vec<_>>();
                observed.sort_unstable();
                assert_eq!(observed, [30, 31, 32, 33]);
                assert_eq!(
                    observed
                        .iter()
                        .map(|index| (*index as usize) & SHARD_MASK)
                        .collect::<Vec<_>>(),
                    [30, 31, 0, 1]
                );
                start.wait();

                for _ in 0..TASKS {
                    completed.recv().unwrap();
                }
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn inline_to_overflow_park_boundary_mixed_modality() {
        with_watchdog(|| {
            const WORKERS: usize = 4;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.set_next_park_slot(INLINE_PARK_SLOTS - 2);
            for _ in 0..WORKERS {
                state.mark_worker_participating();
            }

            let (slot_sender, slots) = channel();
            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );
            let task_barrier = Arc::new(Barrier::new(WORKERS));
            let (completed_sender, completed) = channel();
            let (updated_sender, updated) = channel();
            let (shutdown_sender, shutdown) = channel();

            thread::scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let slot_sender = slot_sender.clone();
                        let completed_sender = completed_sender.clone();
                        let updated_sender = updated_sender.clone();
                        let shutdown_sender = shutdown_sender.clone();
                        move || {
                            let slot = state.register_park_slot();
                            let slot_observation = match slot {
                                ParkSlot::Inline(index) => Some(index),
                                ParkSlot::Overflow => None,
                            };
                            slot_sender.send(slot_observation).unwrap();
                            let mut cursor = ShardScanCursor::new(worker);
                            loop {
                                let outcome = state.park_until_work_or_event(slot, 0);
                                assert!(matches!(outcome, ParkOutcome::CheckWork));
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    break;
                                }
                            }
                            completed_sender.send(()).unwrap();

                            let outcome = state.park_until_work_or_event(slot, 0);
                            assert!(matches!(outcome, ParkOutcome::CheckWork));
                            updated_sender.send(()).unwrap();

                            let outcome = state.park_until_work_or_event(slot, 1);
                            assert!(matches!(outcome, ParkOutcome::Shutdown));
                            shutdown_sender.send(()).unwrap();
                        }
                    });
                }

                let mut inline = (0..WORKERS)
                    .filter_map(|_| slots.recv().unwrap())
                    .collect::<Vec<_>>();
                inline.sort_unstable();
                assert_eq!(inline, [62, 63]);
                for _ in 0..WORKERS {
                    sleeping.recv().unwrap();
                }

                let enqueue = Arc::new(Barrier::new(WORKERS));
                for shard in [0, 1, 30, 31] {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let enqueue = Arc::clone(&enqueue);
                        let task_barrier = Arc::clone(&task_barrier);
                        move || {
                            enqueue.wait();
                            state.test_push(
                                shard,
                                callback_task(move || {
                                    task_barrier.wait();
                                }),
                                shard & 1 != 0,
                            );
                        }
                    });
                }
                for _ in 0..WORKERS {
                    completed.recv().unwrap();
                }

                for _ in 0..WORKERS {
                    sleeping.recv().unwrap();
                }
                state.update_revision.fetch_add(1, Ordering::SeqCst);
                state.notify_all_waiters();
                for _ in 0..WORKERS {
                    updated.recv().unwrap();
                }

                for _ in 0..WORKERS {
                    sleeping.recv().unwrap();
                }
                state.signal_shutdown();
                for _ in 0..WORKERS {
                    shutdown.recv().unwrap();
                }
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn overflow_only_concurrent_enqueue_and_broadcast() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const WORKERS: usize = 2;
            const TASKS_PER_PRODUCER: usize = 6;
            const UPDATES: usize = 6;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.set_next_park_slot(INLINE_PARK_SLOTS);
            for _ in 0..WORKERS {
                state.mark_worker_participating();
            }
            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );
            let start = Arc::new(Barrier::new(PRODUCERS + 2));
            let (completed_sender, completed) = channel();

            thread::scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let completed_sender = completed_sender.clone();
                        move || {
                            let slot = state.register_park_slot();
                            assert!(matches!(slot, ParkSlot::Overflow));
                            let mut cursor = ShardScanCursor::new(worker);
                            let mut revision = state.update_revision.load(Ordering::Acquire);
                            loop {
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    completed_sender.send(()).unwrap();
                                    continue;
                                }
                                match state.park_until_work_or_event(slot, revision) {
                                    ParkOutcome::Shutdown => return,
                                    ParkOutcome::CheckWork => {
                                        revision = state.update_revision.load(Ordering::Acquire);
                                    }
                                }
                            }
                        }
                    });
                }
                for _ in 0..WORKERS {
                    sleeping.recv().unwrap();
                }
                for producer in 0..PRODUCERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let start = Arc::clone(&start);
                        move || {
                            start.wait();
                            for sequence in 0..TASKS_PER_PRODUCER {
                                state.test_push(
                                    (producer + sequence * 7) & SHARD_MASK,
                                    test_task(),
                                    (producer + sequence) & 1 != 0,
                                );
                            }
                        }
                    });
                }
                scope.spawn({
                    let state = Arc::clone(&state);
                    let start = Arc::clone(&start);
                    move || {
                        start.wait();
                        for _ in 0..UPDATES {
                            state.update_revision.fetch_add(1, Ordering::SeqCst);
                            state.notify_all_waiters();
                            thread::yield_now();
                        }
                    }
                });
                start.wait();
                for _ in 0..PRODUCERS.checked_mul(TASKS_PER_PRODUCER).unwrap() {
                    completed.recv().unwrap();
                }
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn concurrent_updates_enqueues_and_shutdown_stress() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const WORKERS: usize = 2;
            const UPDATES: usize = 8;
            const TASKS_PER_PRODUCER: usize = 8;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            for _ in 0..WORKERS {
                state.mark_worker_participating();
            }
            let start = Arc::new(Barrier::new(PRODUCERS + WORKERS + 2));
            let (completed_sender, completed) = channel();

            thread::scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let start = Arc::clone(&start);
                        let completed_sender = completed_sender.clone();
                        move || {
                            let slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(worker);
                            let mut revision = state.update_revision.load(Ordering::Acquire);
                            start.wait();
                            loop {
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    completed_sender.send(()).unwrap();
                                    continue;
                                }
                                match state.park_until_work_or_event(slot, revision) {
                                    ParkOutcome::Shutdown => return,
                                    ParkOutcome::CheckWork => {
                                        revision = state.update_revision.load(Ordering::Acquire);
                                    }
                                }
                            }
                        }
                    });
                }
                for producer in 0..PRODUCERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let start = Arc::clone(&start);
                        move || {
                            start.wait();
                            for sequence in 0..TASKS_PER_PRODUCER {
                                state.test_push(
                                    (producer.checked_add(sequence).unwrap()) & SHARD_MASK,
                                    test_task(),
                                    sequence & 1 != 0,
                                );
                            }
                        }
                    });
                }
                scope.spawn({
                    let state = Arc::clone(&state);
                    let start = Arc::clone(&start);
                    move || {
                        start.wait();
                        for _ in 0..UPDATES {
                            state.update_revision.fetch_add(1, Ordering::SeqCst);
                            state.notify_all_waiters();
                            thread::yield_now();
                        }
                    }
                });
                start.wait();
                for _ in 0..PRODUCERS.checked_mul(TASKS_PER_PRODUCER).unwrap() {
                    completed.recv().unwrap();
                }
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn idle_spinning_hint_toggle_preserves_wakeups() {
        with_watchdog(|| {
            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            assert!(state.is_idle_spinning());
            group.set_idle_spinning(false);
            assert!(!state.is_idle_spinning());

            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );
            let (completed_sender, completed) = channel();
            let (updated_sender, updated) = channel();

            thread::scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    let runtime = Arc::clone(&pool.inner.runtime);
                    let completed_sender = completed_sender.clone();
                    let updated_sender = updated_sender.clone();
                    move || {
                        let slot = state.register_park_slot();
                        let mut cursor = ShardScanCursor::new(0);

                        assert!(matches!(
                            state.park_until_work_or_event(slot, 0),
                            ParkOutcome::CheckWork
                        ));
                        assert!(execute_next(&state, &mut cursor, group_id, &runtime));
                        completed_sender.send(()).unwrap();

                        assert!(matches!(
                            state.park_until_work_or_event(slot, 0),
                            ParkOutcome::CheckWork
                        ));
                        updated_sender.send(()).unwrap();

                        assert!(matches!(
                            state.park_until_work_or_event(slot, 1),
                            ParkOutcome::CheckWork
                        ));
                        assert!(execute_next(&state, &mut cursor, group_id, &runtime));
                        completed_sender.send(()).unwrap();

                        assert!(matches!(
                            state.park_until_work_or_event(slot, 1),
                            ParkOutcome::Shutdown
                        ));
                    }
                });

                sleeping.recv().unwrap();
                state.test_push(0, test_task(), false);
                completed.recv().unwrap();
                sleeping.recv().unwrap();

                group.set_idle_spinning(true);
                assert!(state.is_idle_spinning());
                group.enqueue_update();
                updated.recv().unwrap();
                sleeping.recv().unwrap();

                group.set_idle_spinning(false);
                assert!(!state.is_idle_spinning());
                state.test_push(0, test_task(), true);
                completed.recv().unwrap();
                sleeping.recv().unwrap();
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn second_producer_wakes_parked_worker_while_first_task_blocks() {
        with_watchdog(|| {
            const WORKERS: usize = 2;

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
            let group_id = group.id();
            let state = Arc::clone(&group.state);

            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );

            let (first_probe_sender, first_probe) = channel();
            let (release_first_probe_sender, release_first_probe) = channel();
            let release_first_probe = Mutex::new(release_first_probe);
            let first_notification = AtomicBool::new(true);
            assert!(
                state
                    .before_enqueue_sleep_probe
                    .set(Box::new(move || {
                        if first_notification.swap(false, Ordering::Relaxed) {
                            first_probe_sender.send(()).unwrap();
                            release_first_probe.lock().unwrap().recv().unwrap();
                        }
                    }))
                    .is_ok()
            );

            let (first_task_started_sender, first_task_started) = channel();
            let (second_task_started_sender, second_task_started) = channel();
            let (completed_sender, completed) = channel();

            thread::scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let completed_sender = completed_sender.clone();
                        let runtime = Arc::clone(&pool.inner.runtime);
                        move || {
                            let park_slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(worker);
                            loop {
                                if let Some((mut task, _urgent)) = state.try_pop(&mut cursor) {
                                    task.as_pin_mut()
                                        .call(WorkerEvent::new("test", group_id), &runtime);
                                    completed_sender.send(()).unwrap();
                                    drop(task);
                                    continue;
                                }

                                if matches!(
                                    state.park_until_work_or_event(park_slot, 0),
                                    ParkOutcome::Shutdown
                                ) {
                                    return;
                                }
                            }
                        }
                    });
                }
                drop(completed_sender);

                for _ in 0..WORKERS {
                    sleeping.recv().unwrap();
                }

                scope.spawn({
                    let inner = Arc::clone(&pool.inner);
                    let state = Arc::clone(&state);
                    move || {
                        inner.enqueue(
                            &state,
                            callback_task(move || {
                                first_task_started_sender.send(()).unwrap();
                                second_task_started.recv().unwrap();
                            }),
                            false,
                        );
                    }
                });
                first_probe.recv().unwrap();

                scope.spawn({
                    let inner = Arc::clone(&pool.inner);
                    let state = Arc::clone(&state);
                    move || {
                        inner.enqueue(
                            &state,
                            callback_task(move || {
                                second_task_started_sender.send(()).unwrap();
                            }),
                            false,
                        );
                    }
                });

                first_task_started.recv().unwrap();
                release_first_probe_sender.send(()).unwrap();
                completed.recv().unwrap();
                completed.recv().unwrap();
                state.signal_shutdown();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn update_broadcast_repark_does_not_lose_later_enqueue() {
        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("broadcast-repark"));
            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );
            let (woke_sender, woke) = channel();
            let (release_sender, release) = channel();

            thread::scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let park_slot = state.register_park_slot();
                        assert!(matches!(
                            state.park_until_work_or_event(park_slot, 0),
                            ParkOutcome::CheckWork
                        ));
                        woke_sender.send(()).unwrap();
                        release.recv().unwrap();
                        assert!(matches!(
                            state.park_until_work_or_event(park_slot, 1),
                            ParkOutcome::CheckWork
                        ));
                        let mut cursor = ShardScanCursor::new(0);
                        drop(state.try_pop(&mut cursor).unwrap());
                    }
                });

                sleeping.recv().unwrap();
                state.update_revision.fetch_add(1, Ordering::SeqCst);
                state.notify_all_waiters();
                woke.recv().unwrap();

                release_sender.send(()).unwrap();
                sleeping.recv().unwrap();
                state.test_push(0, test_task(), false);
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    fn overflow_parking_wakes_on_enqueue_and_broadcast() {
        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("overflow-parking"));
            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );
            let (woke_sender, woke) = channel();

            thread::scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let park_slot = state.register_overflow_park_slot();
                        assert!(matches!(
                            state.park_until_work_or_event(park_slot, 0),
                            ParkOutcome::CheckWork
                        ));
                        let mut cursor = ShardScanCursor::new(0);
                        drop(state.try_pop(&mut cursor).unwrap());
                        woke_sender.send(()).unwrap();

                        assert!(matches!(
                            state.park_until_work_or_event(park_slot, 0),
                            ParkOutcome::CheckWork
                        ));
                        woke_sender.send(()).unwrap();
                    }
                });

                sleeping.recv().unwrap();
                state.test_push(0, test_task(), false);
                woke.recv().unwrap();

                sleeping.recv().unwrap();
                state.update_revision.fetch_add(1, Ordering::SeqCst);
                state.notify_all_waiters();
                woke.recv().unwrap();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    fn concurrent_expansion_shutdown_and_enqueue_leaves_no_tasks() {
        with_watchdog(|| {
            const NONZERO_PRODUCER_SHARD: usize = 17;

            let pool = Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(NoWorkerPolicy)
                .build()
                .unwrap();
            let group = pool.inner.groups.iter().next().unwrap();
            let state = Arc::clone(&group.state);
            let outcome = match pool
                .inner
                .enqueue_result::<false>(&state, test_task(), false)
            {
                Ok(outcome) => outcome,
                Err(failure) => failure.resume(),
            };
            assert_eq!(outcome, AdmissionOutcome::Admitted);

            let (at_publish_sender, at_publish) = channel();
            let (release_sender, release) = channel();
            let release = Mutex::new(release);
            assert!(
                state
                    .before_multi_shard_publish
                    .set(Box::new(move || {
                        at_publish_sender.send(()).unwrap();
                        release.lock().unwrap().recv().unwrap();
                    }))
                    .is_ok()
            );

            thread::scope(|scope| {
                let expansion = scope.spawn({
                    let state = Arc::clone(&state);
                    move || state.ensure_multi_shard()
                });

                at_publish.recv().unwrap();
                assert_eq!(state.active_shards(), 1);
                pool.inner.runtime.stop_workers();
                pool.inner
                    .runtime
                    .drain_groups(|result| assert!(result.is_ok()));
                assert!(state.test_queue_is_empty());

                release_sender.send(()).unwrap();
                expansion.join().unwrap();
            });

            assert_eq!(state.active_shards(), MULTI_SHARD_COUNT);
            PRODUCER_SHARD.with(|producer| producer.set(NONZERO_PRODUCER_SHARD));
            assert_eq!(state.producer_shard(), NONZERO_PRODUCER_SHARD);
            let outcome = match pool
                .inner
                .enqueue_result::<false>(&state, test_task(), false)
            {
                Ok(outcome) => outcome,
                Err(failure) => failure.resume(),
            };
            assert_eq!(outcome, AdmissionOutcome::RejectedByShutdown);
            assert!(
                (0..MULTI_SHARD_COUNT)
                    .all(|index| { state.test_shard_queues(index).lock().unwrap().is_empty() })
            );

            drop(pool);
        });
    }

    #[test]
    fn queue_observation_sums_expanded_shards() {
        let state = WorkerGroupState::new("observations");
        state.ensure_multi_shard();
        state.test_push(0, test_task(), false);
        state.test_push(17, test_task(), true);
        state.test_push(31, test_task(), false);

        assert_eq!(state.queue_observations(), (2, 1, 3));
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

//! Shared state and participation handles for a worker group.

use std::any::type_name;
use std::array::from_fn;
use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::hint::spin_loop;
#[cfg(test)]
use std::io;
use std::iter::{from_fn as iter_from_fn, repeat_with};
use std::marker::PhantomData;
use std::num::NonZero;
use std::ops::{ControlFlow, Deref, DerefMut};
#[cfg(test)]
use std::panic::resume_unwind;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(test)]
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(test)]
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
#[cfg(test)]
use std::thread::Builder;
#[cfg(test)]
use std::thread::JoinHandle;
use std::thread::{Thread, current, park};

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

    /// Returns an observation that estimates the group's combined urgent and regular backlog.
    ///
    /// This approximate observation may not correspond to any single instant during the call.
    /// It is for policy decisions, not a reservation. Tasks and policy callbacks may change the
    /// queues immediately before or after this method returns. The task currently being submitted
    /// is not included because policy selection happens before its admission to a queue.
    #[must_use]
    #[inline]
    pub fn queue_len(&self) -> usize {
        self.state.queue_len()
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

/// Stores queue state for one shard.
///
/// Task handles leave this scope before execution or destruction so user-provided destructors
/// cannot re-enter queue operations.
pub(crate) struct ShardQueues {
    urgent: VecDeque<ErasedTaskHandle>,
    regular: VecDeque<ErasedTaskHandle>,
}

impl ShardQueues {
    /// Creates an empty shard.
    pub(crate) fn new() -> Self {
        Self {
            urgent: VecDeque::new(),
            regular: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.urgent.is_empty() && self.regular.is_empty()
    }
}

/// Owns one queue shard and its lock-free observational counters.
///
/// Counter stores publish queue transitions while holding `queues`. Independent Acquire loads can
/// synchronize with those publications, but they do not acquire `queues` and therefore do not
/// observe the latest concurrent values or a coherent snapshot across shards.
struct QueueShard {
    queues: Mutex<ShardQueues>,
    regular_len: AtomicUsize,
    urgent_len: AtomicUsize,
    /// Counts admitted tasks with wrapping arithmetic.
    admitted_tasks: AtomicU64,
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

/// Width of the atomic sleeper mask in each parking block.
const PARK_BLOCK_SLOTS: usize = 64;
/// Explains why a published sleeping bit always has a registered thread handle.
const REGISTERED_SLEEPER_HANDLE: &str =
    "sleeping worker registered its thread handle before setting the sleeping bit";

/// Keeps the target worker-count domain in directly indexed parking storage.
///
/// Direct indexing avoids following continuation links during registration and notification
/// across these blocks.
const INDEXED_PARK_BLOCKS: usize = 8;

/// Owns the parking handles and sleeping eligibility for one contiguous worker range.
struct ParkBlock {
    /// Identifies workers that have registered for a wake but have not left their sleep.
    sleeping_mask: CachePadded<AtomicU64>,
    /// Stores each worker handle before that worker exposes its corresponding sleeping bit.
    slots: [OnceLock<Thread>; PARK_BLOCK_SLOTS],
    /// Continues the worker range beyond the directly indexed blocks.
    next: OnceLock<Box<Self>>,
}

impl ParkBlock {
    /// Creates an empty parking block.
    fn new() -> Self {
        Self {
            sleeping_mask: CachePadded::new(AtomicU64::new(0)),
            slots: from_fn(|_| OnceLock::new()),
            next: OnceLock::new(),
        }
    }

    /// Claims and wakes one registered sleeper, starting near the queue shard.
    // Removing the wake leaves parking tests blocked while mutation runs have no watchdog.
    #[cfg_attr(test, mutants::skip)]
    fn try_wake_one(&self, start_bit: usize) -> ControlFlow<()> {
        let mut mask = self.sleeping_mask.load(Ordering::SeqCst);
        while let Some(mask_to_scan) = NonZero::new(mask) {
            let bit_idx = pick_shard(mask_to_scan, start_bit);
            let bit = 1_u64 << bit_idx;
            // AcqRel publishes ownership of the wake claim; the sleeping handle was published by
            // the worker's registration before its SeqCst bit became visible.
            let prev = self.sleeping_mask.fetch_and(!bit, Ordering::AcqRel);
            if (prev & bit) != 0 {
                self.slots
                    .get(bit_idx)
                    .expect("sleeping-mask indexes remain within the block width")
                    .get()
                    .expect(REGISTERED_SLEEPER_HANDLE)
                    .unpark();
                return ControlFlow::Break(());
            }
            mask = prev & !bit;
        }
        ControlFlow::Continue(())
    }

    /// Claims and wakes every registered sleeper.
    // Removing broadcast wakes leaves group-event tests blocked while mutation watchdogs are
    // disabled.
    #[cfg_attr(test, mutants::skip)]
    fn wake_all(&self) {
        // SeqCst clearing participates in the same total order as sleeper registration and event
        // publication, so a broadcast either claims the bit or is visible in the worker's exit
        // poll.
        let mut mask = self.sleeping_mask.swap(0, Ordering::SeqCst);
        while mask != 0 {
            let bit_idx = usize::try_from(mask.trailing_zeros())
                .expect("the sleeping bit position fits in a slot index");
            mask &= mask.wrapping_sub(1);
            self.slots
                .get(bit_idx)
                .expect("sleeping-mask indexes remain within the block width")
                .get()
                .expect(REGISTERED_SLEEPER_HANDLE)
                .unpark();
        }
    }
}

/// Owns the directly indexed parking prefix and the continuation-chain publication bound.
struct ParkBlocks {
    /// Exclusive upper bound for notifier probes, raised after slot registration. Out-of-order
    /// registration can leave uninitialized indexed blocks below it.
    published_blocks: AtomicUsize,
    /// Avoids continuation-link traversal for the target worker-count domain.
    indexed: [OnceLock<Box<ParkBlock>>; INDEXED_PARK_BLOCKS],
}

impl ParkBlocks {
    /// Creates parking storage whose blocks initialize on worker registration.
    fn new() -> Self {
        Self {
            published_blocks: AtomicUsize::new(0),
            indexed: from_fn(|_| OnceLock::new()),
        }
    }

    /// Returns the stable block owning `block_idx`, initializing a continuation if needed.
    fn get_or_init_block(&self, block_idx: usize) -> &ParkBlock {
        if block_idx < INDEXED_PARK_BLOCKS {
            return self
                .indexed
                .get(block_idx)
                .expect("direct block indexes are checked against the indexed prefix")
                .get_or_init(|| Box::new(ParkBlock::new()));
        }

        let last_indexed = INDEXED_PARK_BLOCKS
            .checked_sub(1)
            .expect("parking always reserves at least one directly indexed block");
        let mut current = self
            .indexed
            .get(last_indexed)
            .expect("the indexed prefix always contains its final block")
            .get_or_init(|| Box::new(ParkBlock::new()))
            .as_ref();
        for _ in last_indexed..block_idx {
            current = current.next.get_or_init(|| Box::new(ParkBlock::new()));
        }
        current
    }

    /// Walks continuation blocks in publication order beyond the directly indexed prefix.
    fn continuation_blocks(&self) -> impl Iterator<Item = &ParkBlock> {
        let last_indexed = INDEXED_PARK_BLOCKS
            .checked_sub(1)
            .expect("parking always reserves at least one directly indexed block");
        let mut next = self
            .indexed
            .get(last_indexed)
            .expect("the indexed prefix always contains its final block")
            .get()
            .and_then(|block| block.next.get())
            .map(Box::as_ref);

        iter_from_fn(move || {
            let block = next?;
            next = block.next.get().map(Box::as_ref);
            Some(block)
        })
    }
}

/// Identifies the stable parking block and bit owned by one worker.
pub(crate) struct ParkSlot<'a> {
    /// Binds this registration to the group whose events control its parking.
    state: &'a WorkerGroupState,
    /// Borrows the stable block allocated for this worker's slot.
    block: &'a ParkBlock,
    /// Marks this worker's eligibility in `block`.
    bit: u64,
    /// Prevents the parking identity from moving to another thread.
    _local: PhantomData<*const ()>,
}

/// Reports why a worker left its parking path.
pub(crate) enum ParkOutcome {
    /// The worker must leave its loop because the group is terminal.
    Shutdown,
    /// The worker must recheck policy state or task queues.
    CheckWork,
}

/// Matches the non-empty mask width while distributing producers across fixed shards.
pub(crate) const SHARD_COUNT: usize = 64;
/// Masks a producer or worker index to the fixed power-of-two shard range.
pub(crate) const SHARD_MASK: usize = SHARD_COUNT - 1;
// Bitwise masking must cover every shard in `0..SHARD_COUNT` without exceeding it.
const _: () = assert!(SHARD_COUNT.is_power_of_two() && SHARD_MASK.wrapping_add(1) == SHARD_COUNT);
/// Bounds the fast-path parking latency on native workers before they consume an OS wait.
///
/// This conservative heuristic budget catches immediate cross-processor handoffs without
/// prolonging spinning before the worker parks in the operating system.
const IDLE_SPIN_ATTEMPTS: u32 = 64;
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
    /// Gives each submitting thread one stable shard without atomic work on admission.
    static PRODUCER_SHARD: Cell<usize> = {
        // Relaxed assignment is unique only by the global counter; queue visibility uses
        // shard-local synchronization and the non-empty masks.
        let sequence = NEXT_PRODUCER_SHARD.fetch_add(1, Ordering::Relaxed);
        Cell::new(sequence & SHARD_MASK)
    };
}

/// Returns the first set bit at or after `start`, wrapping to index zero if needed.
fn pick_shard(mask: NonZero<u64>, start: usize) -> usize {
    let start = start & SHARD_MASK;
    let home_shift = u32::try_from(start).expect("the shard mask bounds the rotation");
    let rotated = mask.get().rotate_right(home_shift);
    let offset =
        usize::try_from(rotated.trailing_zeros()).expect("the shard offset fits in an index");
    start
        .checked_add(offset)
        .expect("both terms are bounded by the shard count")
        & SHARD_MASK
}

/// Describes the result of dequeuing from one shard after acquiring its mutex.
enum ShardPopOutcome {
    Popped(ErasedTaskHandle, bool),
    Empty,
    /// Restarts urgent selection after an urgent task interrupts a regular scan.
    ///
    /// A `()` mutant leaves synchronization fixtures parked because the worker cannot select
    /// queued urgent work ahead of regular work.
    RetryUrgent,
}

/// Describes whether a shard dequeuer acquired the shard mutex without waiting.
enum TryPopShardOutcome {
    Locked(ShardPopOutcome),
    Contended,
}

/// Owns the queues and shared state of one worker group.
///
/// `WorkerGroup` handles retain this allocation so every clone observes the same queues,
/// update requests and participating workers.
pub(crate) struct WorkerGroupState {
    pub(crate) description: WorkerGroupDescription,
    /// Prevents workers and new admission from continuing after terminal publication.
    shutdown_flag: AtomicBool,
    /// Advisory hint for speculative spinning before an idle worker enters its parking primitive.
    idle_spinning: AtomicBool,
    /// Coalesces policy refresh requests into one observable monotonic revision.
    update_revision: AtomicUsize,
    /// Keeps queue storage stable so admission never coordinates with layout expansion.
    shards: Box<[CachePadded<QueueShard>]>,
    /// Assigns diagnostic and queue-home identities to participating workers.
    next_worker_index: AtomicU32,
    /// Tracks workers retained by runtime participation and terminal waiting.
    worker_count: AtomicUsize,

    /// Assigns one parking identity per worker for its entire worker-loop lifetime.
    next_park_slot: AtomicUsize,
    /// Lazily expands parking storage while preserving stable `Thread` registration addresses.
    park_blocks: ParkBlocks,

    /// Identifies shards with urgent work without locking their queues.
    urgent_non_empty: CachePadded<AtomicU64>,
    /// Identifies shards with regular work without locking their queues.
    regular_non_empty: CachePadded<AtomicU64>,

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
    /// Pauses a regular dequeue before checking for urgent work on another shard.
    before_regular_dequeue: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Reports the shard index immediately before a final candidate starts waiting for its mutex.
    before_blocking_shard_lock:
        OnceLock<Box<dyn Fn(usize) + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Runs after the worker sets its sleeping bit, before it rechecks whether it needs to park.
    after_sleeping_worker_registered:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Pauses enqueue notification immediately before its first sleeper probe.
    before_enqueue_sleep_probe: OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Pauses admission after the terminal check while its shard remains locked.
    pub(crate) before_locked_push:
        OnceLock<Box<dyn Fn(usize) + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Pauses a parking worker after its final empty poll and immediately before parking.
    pub(crate) before_thread_park:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Observes shutdown after terminal publication and before its shard barrier.
    pub(crate) after_shutdown_published:
        OnceLock<Box<dyn Fn() + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    #[cfg(test)]
    /// Observes when shutdown's shard barrier encounters lock contention on a shard.
    pub(crate) on_shutdown_shard_barrier_contended:
        OnceLock<Box<dyn Fn(usize) + Send + Sync + UnwindSafe + RefUnwindSafe>>,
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
            shards: repeat_with(|| CachePadded::new(QueueShard::new()))
                .take(SHARD_COUNT)
                .collect(),
            next_worker_index: AtomicU32::new(0),
            worker_count: AtomicUsize::new(0),
            next_park_slot: AtomicUsize::new(0),
            park_blocks: ParkBlocks::new(),
            urgent_non_empty: CachePadded::new(AtomicU64::new(0)),
            regular_non_empty: CachePadded::new(AtomicU64::new(0)),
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
            before_regular_dequeue: OnceLock::new(),
            #[cfg(test)]
            before_blocking_shard_lock: OnceLock::new(),
            #[cfg(test)]
            after_sleeping_worker_registered: OnceLock::new(),
            #[cfg(test)]
            before_enqueue_sleep_probe: OnceLock::new(),
            #[cfg(test)]
            before_locked_push: OnceLock::new(),
            #[cfg(test)]
            before_thread_park: OnceLock::new(),
            #[cfg(test)]
            after_shutdown_published: OnceLock::new(),
            #[cfg(test)]
            on_shutdown_shard_barrier_contended: OnceLock::new(),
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
        #[cfg(test)]
        if let Some(after_publication) = self.after_shutdown_published.get() {
            after_publication();
        }
        // Workers and shutdown draining release this lock before running or destroying a task.
        // User code can therefore re-enter the pool without trying to acquire a shard lock already
        // held by the same thread. Admission that acquired a shard before publication must finish
        // before this barrier completes; later admission observes shutdown while holding the same
        // shard lock.
        for shard_index in 0..SHARD_COUNT {
            let shard = self.shard(shard_index);
            #[cfg(test)]
            if let Some(on_contended) = self.on_shutdown_shard_barrier_contended.get() {
                match shard.queues.try_lock() {
                    Ok(guard) => {
                        drop(guard);
                        continue;
                    }
                    Err(TryLockError::WouldBlock) => on_contended(shard_index),
                    Err(TryLockError::Poisoned(_)) => panic!("{NEVER_POISONED}"),
                }
            }
            drop(shard.queues.lock().expect(NEVER_POISONED));
        }
        self.notify_all_waiters();
    }

    /// Locks one shard together with its stable queue identity.
    pub(crate) fn lock_shard(&self, shard_index: usize) -> LockedShard<'_> {
        let queues = self.shard(shard_index).queues.lock().expect(NEVER_POISONED);
        LockedShard {
            state: self,
            shard_index,
            queues,
        }
    }

    /// Locks one shard without waiting if its worker has not claimed it.
    pub(crate) fn try_lock_shard(&self, shard_index: usize) -> Option<LockedShard<'_>> {
        match self.shard(shard_index).queues.try_lock() {
            Ok(queues) => Some(LockedShard {
                state: self,
                shard_index,
                queues,
            }),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(_)) => panic!("{NEVER_POISONED}"),
        }
    }

    fn shard(&self, index: usize) -> &QueueShard {
        self.shards
            .get(index)
            .expect("queue shard indexes remain within the eagerly allocated range")
    }

    // Omitting this increment blocks lazy-startup readiness waits; mutation watchdogs are disabled.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn mark_worker_participating(&self) {
        // Release publishes participation for worker-count readiness observations.
        _ = self.worker_count.fetch_add(1, Ordering::Release);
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

    /// Pops queued work, skipping contended shards while alternatives remain in the snapshot.
    ///
    /// The final candidate uses a blocking lock so advertised work cannot be mistaken for an
    /// empty queue merely because every eligible shard is temporarily contended.
    pub(crate) fn pop(&self, cursor: &mut ShardScanCursor) -> Option<(ErasedTaskHandle, bool)> {
        loop {
            if let Some(urgent) = NonZero::new(self.urgent_non_empty.load(Ordering::Acquire)) {
                if let Some((shard, task, is_urgent)) =
                    self.pop_from_mask(urgent, cursor.urgent, true)
                {
                    cursor.advance_from_dequeue(shard, is_urgent);
                    return Some((task, is_urgent));
                }
                continue;
            }

            let regular = NonZero::new(self.regular_non_empty.load(Ordering::Acquire))?;
            if let Some((shard, task, is_urgent)) =
                self.pop_from_mask(regular, cursor.regular, false)
            {
                cursor.advance_from_dequeue(shard, is_urgent);
                return Some((task, is_urgent));
            }
        }
    }

    /// Scans one sampled occupancy snapshot for the next task.
    ///
    /// `None` requires the caller to restart priority selection. This includes a regular scan
    /// interrupted by newly advertised urgent work.
    fn pop_from_mask(
        &self,
        candidates: NonZero<u64>,
        start: usize,
        urgent_only: bool,
    ) -> Option<(usize, ErasedTaskHandle, bool)> {
        let mut candidates = candidates.get();
        debug_assert_ne!(candidates, 0);
        while let Some(mask_to_scan) = NonZero::new(candidates) {
            let shard = pick_shard(mask_to_scan, start);
            debug_assert!(
                shard < SHARD_COUNT,
                "pick_shard must select a valid shard index"
            );
            debug_assert_ne!(
                mask_to_scan.get() & (1_u64 << shard),
                0,
                "pick_shard must select a bit set in the candidate mask so scanning makes progress"
            );
            let has_other_candidates =
                (mask_to_scan.get() & mask_to_scan.get().wrapping_sub(1)) != 0;
            let outcome = if has_other_candidates {
                match self.try_pop_from_shard(shard, urgent_only) {
                    TryPopShardOutcome::Locked(outcome) => outcome,
                    TryPopShardOutcome::Contended => {
                        candidates &= !(1_u64 << shard);
                        debug_assert_eq!(
                            candidates & (1_u64 << shard),
                            0,
                            "skipping a contended shard must remove it from the candidate mask"
                        );
                        debug_assert_ne!(
                            candidates, 0,
                            "the final advertised shard must block rather than skip as contended"
                        );
                        continue;
                    }
                }
            } else {
                self.pop_from_shard_blocking(shard, urgent_only)
            };

            match outcome {
                ShardPopOutcome::Popped(task, is_urgent) => {
                    return Some((shard, task, is_urgent));
                }
                ShardPopOutcome::RetryUrgent => return None,
                ShardPopOutcome::Empty => {
                    candidates &= !(1_u64 << shard);
                    debug_assert_eq!(
                        candidates & (1_u64 << shard),
                        0,
                        "observing an empty shard must remove it from the candidate mask"
                    );
                }
            }
        }

        None
    }

    fn pop_from_shard_blocking(&self, index: usize, urgent_only: bool) -> ShardPopOutcome {
        #[cfg(test)]
        if let Some(before_blocking) = self.before_blocking_shard_lock.get() {
            before_blocking(index);
        }

        self.lock_shard(index).pop(urgent_only)
    }

    fn try_pop_from_shard(&self, index: usize, urgent_only: bool) -> TryPopShardOutcome {
        match self.try_lock_shard(index) {
            Some(locked) => TryPopShardOutcome::Locked(locked.pop(urgent_only)),
            None => TryPopShardOutcome::Contended,
        }
    }

    pub(crate) fn shutdown_flag(&self) -> &AtomicBool {
        &self.shutdown_flag
    }

    pub(crate) fn update_revision(&self) -> &AtomicUsize {
        &self.update_revision
    }

    #[expect(
        clippy::unused_self,
        reason = "the shard selection is intentionally part of group state's admission API"
    )]
    pub(crate) fn producer_shard(&self) -> usize {
        PRODUCER_SHARD.with(Cell::get) & SHARD_MASK
    }

    /// Selects a shard for all admissions made by the current test thread.
    #[cfg(test)]
    #[expect(
        clippy::unused_self,
        reason = "the shard selection remains part of group state's admission test API"
    )]
    pub(crate) fn set_test_producer_shard(&self, shard_index: usize) {
        assert!(
            shard_index < SHARD_COUNT,
            "test producer shard must identify an allocated queue"
        );
        PRODUCER_SHARD.set(shard_index);
    }

    /// Allocates the stable parking identity that this worker uses for its entire lifetime.
    pub(crate) fn register_park_slot(&self) -> ParkSlot<'_> {
        // Relaxed allocation guarantees uniqueness while the later OnceLock and SeqCst publications
        // establish the stable handle and block path before any wake depends on this worker.
        let slot = self.next_park_slot.fetch_add(1, Ordering::Relaxed);
        let block_idx = slot.div_euclid(PARK_BLOCK_SLOTS);
        let bit_idx = slot.rem_euclid(PARK_BLOCK_SLOTS);
        let bit = 1_u64 << bit_idx;
        let block = self.park_blocks.get_or_init_block(block_idx);
        block
            .slots
            .get(bit_idx)
            .expect("registration divides each slot index within the block width")
            .set(current())
            .expect("each park slot index is unique");
        // SeqCst publishes the complete block path before notifiers can observe its bound.
        self.park_blocks.published_blocks.fetch_max(
            block_idx
                .checked_add(1)
                .expect("the process cannot allocate every possible block index"),
            Ordering::SeqCst,
        );
        ParkSlot {
            state: self,
            block,
            bit,
            _local: PhantomData,
        }
    }

    /// Wakes one sleeping worker after queue admission.
    // Suppressing this wake leaves admitted work parked while mutation watchdogs are disabled.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn notify_after_enqueue(&self, shard_index: usize) {
        #[cfg(test)]
        if let Some(before_sleep_probe) = self.before_enqueue_sleep_probe.get() {
            before_sleep_probe();
        }

        // SeqCst forms the notifier side of registration's block-bound publication. It may observe
        // out-of-order registrations, so absent indexed blocks are valid and must be skipped.
        let count = self.park_blocks.published_blocks.load(Ordering::SeqCst);
        if count == 0 {
            return;
        }

        if count == 1 {
            if let Some(block) = self
                .park_blocks
                .indexed
                .first()
                .expect("the indexed parking prefix is not empty")
                .get()
            {
                _ = block.try_wake_one(shard_index);
            }
            return;
        }

        let indexed_count = count.min(INDEXED_PARK_BLOCKS);
        let start_block = shard_index.rem_euclid(indexed_count);
        for offset in 0..indexed_count {
            let index = start_block.wrapping_add(offset).rem_euclid(indexed_count);
            if let Some(block) = self
                .park_blocks
                .indexed
                .get(index)
                .expect("rotating indexed block selections remain within the indexed prefix")
                .get()
                && block.try_wake_one(shard_index).is_break()
            {
                return;
            }
        }

        if count > INDEXED_PARK_BLOCKS {
            for block in self.park_blocks.continuation_blocks() {
                if block.try_wake_one(shard_index).is_break() {
                    return;
                }
            }
        }
    }

    /// Wakes every worker after a group-wide event.
    // Suppressing this broadcast leaves event waiters parked while mutation watchdogs are disabled.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn notify_all_waiters(&self) {
        // SeqCst forms the broadcast side of the block-bound publication and terminal event order.
        let count = self.park_blocks.published_blocks.load(Ordering::SeqCst);
        if count == 0 {
            return;
        }

        for indexed in self
            .park_blocks
            .indexed
            .iter()
            .take(count.min(INDEXED_PARK_BLOCKS))
        {
            if let Some(block) = indexed.get() {
                block.wake_all();
            }
        }

        if count > INDEXED_PARK_BLOCKS {
            for block in self.park_blocks.continuation_blocks() {
                block.wake_all();
            }
        }
    }

    /// Observes the events that allow a parking worker to resume normal worker-loop work.
    // Hiding exit conditions keeps parked workers blocked while mutation watchdogs are disabled.
    #[cfg_attr(test, mutants::skip)]
    fn poll_park_exit(&self, last_observed_epoch: usize, order: Ordering) -> Option<ParkOutcome> {
        if self.shutdown_flag.load(order) {
            return Some(ParkOutcome::Shutdown);
        }
        if self.update_revision.load(order) != last_observed_epoch
            || self.urgent_non_empty.load(order) != 0
            || self.regular_non_empty.load(order) != 0
        {
            return Some(ParkOutcome::CheckWork);
        }
        None
    }

    /// Observes the total queued work advertised by the shard masks.
    pub(crate) fn queue_len(&self) -> usize {
        // Acquire loads observe counter publications paired with each non-empty mask transition.
        let mut regular_mask = self.regular_non_empty.load(Ordering::Acquire);
        let mut urgent_mask = self.urgent_non_empty.load(Ordering::Acquire);
        let mut len: usize = 0;

        while regular_mask != 0 {
            let index = regular_mask.trailing_zeros() as usize;
            let previous = regular_mask;
            regular_mask &= regular_mask.wrapping_sub(1);
            debug_assert!(regular_mask < previous);
            len = len
                .checked_add(self.shard(index).regular_len.load(Ordering::Acquire))
                .expect("queue allocations coexist in one addressable process space");
        }

        while urgent_mask != 0 {
            let index = urgent_mask.trailing_zeros() as usize;
            let previous = urgent_mask;
            urgent_mask &= urgent_mask.wrapping_sub(1);
            debug_assert!(urgent_mask < previous);
            len = len
                .checked_add(self.shard(index).urgent_len.load(Ordering::Acquire))
                .expect("queue allocations coexist in one addressable process space");
        }

        len
    }

    /// Samples per-shard queue and admission counters without acquiring their shard locks.
    ///
    /// Each Acquire load synchronizes with the publication it observes. Independent loads may
    /// not be the latest concurrent values and do not form a coherent snapshot across shards.
    /// The cumulative admission sum retains each shard counter's wrapping semantics.
    pub(crate) fn queue_observations(&self) -> (usize, usize, u64) {
        let mut regular: usize = 0;
        let mut urgent: usize = 0;
        let mut admitted: u64 = 0;
        for index in 0..SHARD_COUNT {
            let shard = self.shard(index);
            regular = regular
                .checked_add(shard.regular_len.load(Ordering::Acquire))
                .expect("queue allocations coexist in one addressable process space");
            urgent = urgent
                .checked_add(shard.urgent_len.load(Ordering::Acquire))
                .expect("queue allocations coexist in one addressable process space");
            admitted = admitted.wrapping_add(shard.admitted_tasks.load(Ordering::Acquire));
        }
        (regular, urgent, admitted)
    }

    #[cfg(test)]
    pub(crate) fn test_shard_queues(&self, index: usize) -> &Mutex<ShardQueues> {
        &self.shard(index).queues
    }

    #[cfg(test)]
    pub(crate) fn test_push(&self, index: usize, task: ErasedTaskHandle, urgent: bool) {
        let mut locked = self.lock_shard(index);
        locked.push(task, urgent);
        drop(locked);
        self.notify_after_enqueue(index);
    }

    #[cfg(test)]
    pub(crate) fn test_queue_is_empty(&self) -> bool {
        (0..SHARD_COUNT).all(|index| self.shard(index).queues.lock().unwrap().is_empty())
    }

    #[cfg(test)]
    pub(crate) fn try_lock_all_shards(&self) -> bool {
        (0..SHARD_COUNT).all(|index| self.try_lock_shard(index).is_some())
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

impl ParkSlot<'_> {
    /// Waits for work, a policy update or shutdown after a bounded spin.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn park_until_event(&self, last_observed_epoch: usize) -> ParkOutcome {
        let state = self.state;

        // Relaxed observes this advisory hint independently; event visibility uses the poll
        // orderings below, so this load has no publication responsibility.
        if state.idle_spinning.load(Ordering::Relaxed) {
            for _ in 0..IDLE_SPIN_ATTEMPTS {
                if let Some(outcome) = state.poll_park_exit(last_observed_epoch, Ordering::Acquire)
                {
                    return outcome;
                }
                spin_loop();
            }
        }

        loop {
            // A notifier publishes work, a policy update or shutdown with SeqCst ordering before
            // scanning sleeper masks with the same ordering. This worker sets its sleeping bit
            // with SeqCst ordering before its final SeqCst poll for any of those events. The final
            // poll can observe the event and skip `park()`; it does not inspect claims on sleeping
            // bits. If a notifier claims this sleeping bit instead, that claimant supplies the
            // wake token. The token wakes an already-parked worker or is consumed immediately when
            // this worker next calls `park()`.
            self.block
                .sleeping_mask
                .fetch_or(self.bit, Ordering::SeqCst);
            #[cfg(test)]
            if let Some(after_registration) = state.after_sleeping_worker_registered.get() {
                after_registration();
            }

            if let Some(outcome) = state.poll_park_exit(last_observed_epoch, Ordering::SeqCst) {
                _ = self
                    .block
                    .sleeping_mask
                    .fetch_and(!self.bit, Ordering::Relaxed);
                return outcome;
            }

            #[cfg(test)]
            if let Some(before_park) = state.before_thread_park.get() {
                before_park();
            }
            park();

            // The notifier usually clears this bit before unparking us. Relaxed observation is
            // enough here and avoids an atomic RMW that would dirty the cache line across cores.
            if (self.block.sleeping_mask.load(Ordering::Relaxed) & self.bit) != 0 {
                _ = self
                    .block
                    .sleeping_mask
                    .fetch_and(!self.bit, Ordering::Relaxed);
            }

            if let Some(outcome) = state.poll_park_exit(last_observed_epoch, Ordering::Acquire) {
                return outcome;
            }
        }
    }
}

/// Binds a locked queue to the shard identity needed to publish its transitions.
pub(crate) struct LockedShard<'a> {
    /// Binds every queue publication to the owning worker-group state.
    state: &'a WorkerGroupState,
    /// Identifies the counters and mask bit associated with `queues`.
    shard_index: usize,
    /// Prevents queue transitions from interleaving with this transition.
    queues: MutexGuard<'a, ShardQueues>,
}

impl LockedShard<'_> {
    /// Inserts a task and publishes the corresponding shard state.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn push(&mut self, task: ErasedTaskHandle, urgent: bool) {
        let shard = self.state.shard(self.shard_index);
        let admitted_tasks = shard.admitted_tasks.load(Ordering::Relaxed).wrapping_add(1);
        let target = if urgent {
            &mut self.queues.urgent
        } else {
            &mut self.queues.regular
        };
        let was_empty = target.is_empty();
        target.push_back(task);

        // Release stores publish only while the shard mutex protects their queue transition.
        if urgent {
            shard.urgent_len.store(target.len(), Ordering::Release);
        } else {
            shard.regular_len.store(target.len(), Ordering::Release);
        }
        shard
            .admitted_tasks
            .store(admitted_tasks, Ordering::Release);
        if was_empty {
            let bit = 1_u64 << self.shard_index;
            // SeqCst participates in the empty-queue transition's parking handshake.
            if urgent {
                self.state.urgent_non_empty.fetch_or(bit, Ordering::SeqCst);
            } else {
                self.state.regular_non_empty.fetch_or(bit, Ordering::SeqCst);
            }
        }
    }

    /// Dequeues urgent work first, or reports that regular selection must restart urgently.
    #[cfg_attr(test, mutants::skip)]
    fn pop(mut self, urgent_only: bool) -> ShardPopOutcome {
        if let Some(task) = self.pop_queue(true) {
            return ShardPopOutcome::Popped(task, true);
        }

        // Every mask clear runs under the shard mutex. The bit starts clear or the last dequeue
        // cleared it, so an additional atomic RMW would duplicate work for an empty deque.
        debug_assert_eq!(
            self.state.urgent_non_empty.load(Ordering::Relaxed) & (1_u64 << self.shard_index),
            0,
            "empty urgent shard must already have its non-empty bit cleared"
        );

        if urgent_only {
            return ShardPopOutcome::Empty;
        }

        #[cfg(test)]
        if let Some(before_dequeue) = self.state.before_regular_dequeue.get()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                before_dequeue();
            }))
        {
            // Resume outside the mutex guard so a user hook panic does not poison the queue.
            drop(self);
            resume_unwind(payload);
        }

        // A producer on another shard may have published urgent work after this worker selected a
        // regular shard. Retry urgent selection so a later regular admission cannot overtake it.
        // Acquire pairs with the producer's Release publication of the non-empty mask.
        if NonZero::new(self.state.urgent_non_empty.load(Ordering::Acquire)).is_some() {
            return ShardPopOutcome::RetryUrgent;
        }

        if let Some(task) = self.pop_queue(false) {
            return ShardPopOutcome::Popped(task, false);
        }

        // Every mask clear runs under the shard mutex. The bit starts clear or the last dequeue
        // cleared it, so an additional atomic RMW would duplicate work for an empty deque.
        debug_assert_eq!(
            self.state.regular_non_empty.load(Ordering::Relaxed) & (1_u64 << self.shard_index),
            0,
            "empty regular shard must already have its non-empty bit cleared"
        );
        ShardPopOutcome::Empty
    }

    /// Removes one task while publishing all state derived from this locked shard.
    fn pop_queue(&mut self, urgent: bool) -> Option<ErasedTaskHandle> {
        let queue = if urgent {
            &mut self.queues.urgent
        } else {
            &mut self.queues.regular
        };
        let task = queue.pop_front()?;
        let len = queue.len();
        let shard = self.state.shard(self.shard_index);

        // Release publishes the counter update together with the queue transition.
        if urgent {
            shard.urgent_len.store(len, Ordering::Release);
        } else {
            shard.regular_len.store(len, Ordering::Release);
        }
        if len == 0 {
            let bit = 1_u64 << self.shard_index;
            // Every mask transition runs under this shard mutex, so the Release clear corresponds
            // exactly to this consumer changing the selected deque from non-empty to empty.
            if urgent {
                self.state
                    .urgent_non_empty
                    .fetch_and(!bit, Ordering::Release);
            } else {
                self.state
                    .regular_non_empty
                    .fetch_and(!bit, Ordering::Release);
            }
        }
        Some(task)
    }
}

/// Erases the shared worker-spawn entry only at injected test spawn boundaries.
#[cfg(test)]
pub(crate) type WorkerEntry = Box<dyn FnOnce() + Send>;

/// Separates contended synchronization objects from adjacent cache lines.
///
/// The wrapper preserves the inner type's auto traits and unwind-safety contracts.
/// The wider architectures here conventionally expose 128-byte cache lines or spatial
/// prefetching, so they follow crossbeam-utils's conservative padding rule; the others use the
/// fallback cache-line alignment.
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

impl<T> Deref for CachePadded<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for CachePadded<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::Cell;
    use std::fmt::{Display, Formatter, Result as FmtResult};
    use std::marker::PhantomPinned;
    use std::panic::{
        AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind, panic_any, resume_unwind,
    };
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::thread::{Thread, current, panicking, scope as thread_scope, yield_now};

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use pin_project::pin_project;
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use testing::with_watchdog;

    use super::{
        CachePadded, INDEXED_PARK_BLOCKS, NonZero, PARK_BLOCK_SLOTS, ParkOutcome, SHARD_COUNT,
        SHARD_MASK, ShardScanCursor, WorkerGroupDescription, WorkerGroupState, from_fn, pick_shard,
    };
    use crate::hooks::WorkerEvent;
    use crate::worker_policy::{
        BindContext, BindError, BoundPolicy, Worker, WorkerGroup, WorkerGroupId, WorkerGroups,
        WorkerPolicy,
    };
    use crate::{
        ErasedTaskHandle, NEVER_POISONED, Pool, PoolRuntime, VicinalTask, alloc_uninit_task_slot,
        init_task,
    };

    assert_impl_all!(Worker: Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(
        CachePadded<u8>: Send,
        Sync,
        Unpin,
        UnwindSafe,
        RefUnwindSafe
    );
    assert_not_impl_any!(CachePadded<Cell<u8>>: Sync, RefUnwindSafe);
    assert_not_impl_any!(CachePadded<Rc<u8>>: Send);
    assert_not_impl_any!(CachePadded<&mut u8>: UnwindSafe);
    assert_not_impl_any!(CachePadded<PhantomPinned>: Unpin);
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
        init_task(alloc_uninit_task_slot(), NoopTask)
    }

    /// Runs a test callback when a worker executes its task.
    #[pin_project]
    struct CallbackTask<F>
    where
        F: FnOnce() + Send + 'static,
    {
        callback: Option<F>,
    }

    impl<F> VicinalTask for CallbackTask<F>
    where
        F: FnOnce() + Send + 'static,
    {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {
            let this = self.project();
            if let Some(callback) = this.callback.take() {
                callback();
            }
        }
    }

    /// Creates an executable queue task from one test callback.
    fn callback_task<F>(callback: F) -> ErasedTaskHandle
    where
        F: FnOnce() + Send + 'static,
    {
        init_task(
            alloc_uninit_task_slot(),
            CallbackTask {
                callback: Some(callback),
            },
        )
    }

    /// Coordinates holding a worker right before `thread::park()` without consuming its park token.
    ///
    /// Uses `Condvar` instead of `mpsc::Receiver::recv()` because `mpsc` parks the receiving thread
    /// via `std::thread::park()`, which would consume an `unpark()` issued while the worker is held.
    struct ParkGate {
        state: Mutex<ParkGateState>,
        changed: Condvar,
    }

    struct ParkGateState {
        held_count: usize,
        released_count: usize,
        aborted: bool,
    }

    impl ParkGate {
        fn new() -> Self {
            Self {
                state: Mutex::new(ParkGateState {
                    held_count: 0,
                    released_count: 0,
                    aborted: false,
                }),
                changed: Condvar::new(),
            }
        }

        fn hold(&self) {
            let mut state = self.state.lock().unwrap();
            state.held_count = state.held_count.checked_add(1).unwrap();
            let phase = state.held_count;
            self.changed.notify_all();
            while state.released_count < phase && !state.aborted {
                state = self.changed.wait(state).unwrap();
            }
        }

        fn wait_until_held(&self, phase: usize) {
            let mut state = self.state.lock().unwrap();
            while state.held_count < phase && !state.aborted {
                state = self.changed.wait(state).unwrap();
            }
            let held_count = state.held_count;
            drop(state);
            assert!(
                held_count >= phase,
                "the gate was aborted before the worker reached the requested phase"
            );
        }

        fn release(&self) {
            let mut state = self.state.lock().unwrap();
            state.released_count = state.released_count.checked_add(1).unwrap();
            self.changed.notify_all();
        }

        fn abort(&self) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.aborted = true;
            self.changed.notify_all();
        }
    }

    /// Shuts workers down and aborts the gate if the coordinator unwinds.
    struct AbortParkGateOnDrop<'a> {
        state: &'a WorkerGroupState,
        gate: &'a ParkGate,
        armed: bool,
    }

    impl AbortParkGateOnDrop<'_> {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for AbortParkGateOnDrop<'_> {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }

            self.state.signal_shutdown();
            self.gate.abort();
        }
    }

    /// Aborts a gate if its participating worker exits before completing every phase.
    struct AbortParkGateOnWorkerExit<'a>(&'a ParkGate);

    impl Drop for AbortParkGateOnWorkerExit<'_> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    /// Uses production dequeue, then directly invokes and drops the fixture task.
    ///
    /// This intentionally bypasses the worker's production pre-task and failure/cleanup machinery.
    fn execute_next(
        state: &WorkerGroupState,
        cursor: &mut ShardScanCursor,
        group: WorkerGroupId,
        runtime: &PoolRuntime,
    ) -> bool {
        let Some((mut task, _urgent)) = state.pop(cursor) else {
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
        let mut all_correct = true;
        for home in 0..SHARD_COUNT {
            all_correct &= pick_shard(NonZero::new(u64::MAX).unwrap(), home) == home;
        }

        for bit in 0..SHARD_COUNT {
            let mask = NonZero::new(1_u64 << bit).unwrap();
            for home in 0..SHARD_COUNT {
                all_correct &= pick_shard(mask, home) == bit;
            }
        }

        for (first, second) in [(0_usize, 1), (0, SHARD_MASK), (7, 39), (31, 32)] {
            let mask = (1_u64 << first) | (1_u64 << second);
            for home in 0..SHARD_COUNT {
                let first_distance = first.wrapping_sub(home) & SHARD_MASK;
                let second_distance = second.wrapping_sub(home) & SHARD_MASK;
                let expected = if first_distance <= second_distance {
                    first
                } else {
                    second
                };
                all_correct &= pick_shard(NonZero::new(mask).unwrap(), home) == expected;
            }
        }
        assert!(all_correct);
    }

    #[test]
    fn queue_shards_are_eagerly_available() {
        let state = WorkerGroupState::new("eager-shards");
        state.test_push(0, test_task(), false);
        state.test_push(SHARD_MASK, test_task(), true);

        state.mark_worker_participating();
        let mut cursor = ShardScanCursor::new(SHARD_MASK);
        assert!(state.pop(&mut cursor).is_some());
        assert!(state.pop(&mut cursor).is_some());
        assert!(state.test_queue_is_empty());
    }

    /// Verifies that a contended home shard does not hide another advertised shard.
    fn pop_skips_contended_priority(urgent: bool) {
        with_watchdog(move || {
            let state = WorkerGroupState::new("priority-contention");
            assert!(
                state
                    .before_blocking_shard_lock
                    .set(Box::new(|shard| {
                        assert_ne!(
                            shard, 0,
                            "multi-shard pop must skip contended shards instead of blocking"
                        );
                    }))
                    .is_ok()
            );
            state.test_push(0, test_task(), urgent);
            state.test_push(1, test_task(), urgent);
            let shard_guard = state.test_shard_queues(0).lock().expect(NEVER_POISONED);

            let mut cursor = ShardScanCursor::new(0);
            let (task, is_urgent) = state.pop(&mut cursor).unwrap();
            drop(task);
            assert_eq!(is_urgent, urgent);
            assert!(
                state
                    .test_shard_queues(1)
                    .lock()
                    .expect(NEVER_POISONED)
                    .is_empty()
            );
            drop(shard_guard);
        });
    }

    #[test]
    fn pop_skips_contended_regular_shards() {
        pop_skips_contended_priority(false);
    }

    #[test]
    fn pop_skips_contended_urgent_shards() {
        pop_skips_contended_priority(true);
    }

    #[test]
    fn urgent_cross_shard_preempts_multi_shard_regular_scan() {
        #[derive(Debug, Eq, PartialEq)]
        enum RecheckEvent {
            AtRecheck,
            PopperExited,
        }

        /// Notifies the test if the popper exits before reaching the rendezvous hook.
        struct NotifyOnExit(Sender<RecheckEvent>);

        impl Drop for NotifyOnExit {
            fn drop(&mut self) {
                _ = self.0.send(RecheckEvent::PopperExited);
            }
        }

        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("multi-shard-priority"));
            state.test_push(0, test_task(), false);
            state.test_push(1, test_task(), false);

            let (event_sender, events) = channel();
            let (release_sender, release) = channel();
            let release = Mutex::new(release);
            let paused = AtomicBool::new(false);
            let hook_event_sender = event_sender.clone();
            assert!(
                state
                    .before_regular_dequeue
                    .set(Box::new(move || {
                        // The atomic only gates the first hook invocation; channels synchronize
                        // the participating threads.
                        if !paused.swap(true, Ordering::Relaxed) {
                            hook_event_sender.send(RecheckEvent::AtRecheck).unwrap();
                            release.lock().unwrap().recv().unwrap();
                        }
                    }))
                    .is_ok()
            );

            thread_scope(|scope| {
                let release_sender = release_sender;
                let worker = scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let notify_on_exit = NotifyOnExit(event_sender);
                        let mut cursor = ShardScanCursor::new(0);
                        let popped = state.pop(&mut cursor).unwrap();
                        drop(notify_on_exit);
                        popped
                    }
                });

                let event = events.recv().unwrap();
                state.test_push(2, test_task(), true);
                release_sender.send(()).unwrap();

                let popped = worker.join();
                assert_eq!(event, RecheckEvent::AtRecheck);
                let (task, is_urgent) = popped.unwrap();
                drop(task);
                assert!(is_urgent);
            });
        });
    }

    #[test]
    fn pop_blocks_when_all_advertised_shards_are_contended() {
        /// Ensures the waiting test observes failure if the popper unwinds early.
        struct NotifyOnExit(Sender<Option<usize>>);

        impl Drop for NotifyOnExit {
            fn drop(&mut self) {
                _ = self.0.send(None);
            }
        }

        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("all-shards-contended"));
            state.test_push(0, test_task(), false);
            state.test_push(1, test_task(), false);
            let shard_zero = state.test_shard_queues(0).lock().expect(NEVER_POISONED);
            let (contender_ready_sender, contender_ready) = channel();
            let (release_sender, release) = channel();
            let (event_sender, events) = channel();
            let blocking_event_sender = event_sender.clone();
            assert!(
                state
                    .before_blocking_shard_lock
                    .set(Box::new(move |shard| {
                        _ = blocking_event_sender.clone().send(Some(shard));
                    }))
                    .is_ok()
            );

            thread_scope(|scope| {
                let contender = scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let shard_one = state.test_shard_queues(1).lock().expect(NEVER_POISONED);
                        contender_ready_sender.send(()).unwrap();
                        release.recv().unwrap();
                        drop(shard_one);
                    }
                });
                contender_ready.recv().unwrap();

                let popper = scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let mut cursor = ShardScanCursor::new(0);
                        let notify_on_exit = NotifyOnExit(event_sender);
                        let popped = state.pop(&mut cursor);
                        drop(notify_on_exit);
                        popped
                    }
                });

                let first_event = events.recv().unwrap();
                release_sender.send(()).unwrap();
                drop(shard_zero);
                contender.join().unwrap();
                let popped = popper.join().unwrap();
                assert_eq!(
                    first_event,
                    Some(1),
                    "popper must skip contended shard 0 and block on final shard 1"
                );
                let (task, is_urgent) = popped.unwrap();
                drop(task);
                assert!(!is_urgent);
            });
        });
    }

    #[test]
    fn non_empty_bitmasks_clear_only_on_last_pop() {
        let state = WorkerGroupState::new("mask-transitions");
        let bit = 1_u64 << 3;

        state.test_push(3, test_task(), true);
        state.test_push(3, test_task(), true);
        let mut cursor = ShardScanCursor::new(3);

        drop(state.pop(&mut cursor).unwrap().0);
        assert_ne!(state.urgent_non_empty.load(Ordering::Relaxed) & bit, 0);
        drop(state.pop(&mut cursor).unwrap().0);
        assert_eq!(state.urgent_non_empty.load(Ordering::Relaxed) & bit, 0);

        state.test_push(3, test_task(), false);
        state.test_push(3, test_task(), false);

        drop(state.pop(&mut cursor).unwrap().0);
        assert_ne!(state.regular_non_empty.load(Ordering::Relaxed) & bit, 0);
        drop(state.pop(&mut cursor).unwrap().0);
        assert_eq!(state.regular_non_empty.load(Ordering::Relaxed) & bit, 0);
    }

    #[test]
    fn urgent_cross_shard_preempts_regular_dequeue_on_same_shard() {
        #[derive(Debug, Eq, PartialEq)]
        enum RecheckEvent {
            AtRecheck,
            PopperExited,
        }

        /// Notifies the test if the popper exits before reaching the rendezvous hook.
        struct NotifyOnExit(Sender<RecheckEvent>);

        impl Drop for NotifyOnExit {
            fn drop(&mut self) {
                _ = self.0.send(RecheckEvent::PopperExited);
            }
        }

        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("priority"));

            state.test_push(0, test_task(), false);

            let (event_sender, events) = channel();
            let (release_sender, release) = channel();
            let release = Mutex::new(release);
            let paused = AtomicBool::new(false);
            let hook_event_sender = event_sender.clone();
            assert!(
                state
                    .before_regular_dequeue
                    .set(Box::new(move || {
                        // The atomic only gates the first hook invocation; channels synchronize
                        // the participating threads.
                        if !paused.swap(true, Ordering::Relaxed) {
                            hook_event_sender.send(RecheckEvent::AtRecheck).unwrap();
                            release.lock().unwrap().recv().unwrap();
                        }
                    }))
                    .is_ok()
            );

            thread_scope(|scope| {
                let release_sender = release_sender;
                let worker = scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let notify_on_exit = NotifyOnExit(event_sender);
                        let mut cursor = ShardScanCursor::new(0);
                        let popped = state.pop(&mut cursor).unwrap();
                        drop(notify_on_exit);
                        popped
                    }
                });

                let event = events.recv().unwrap();
                state.test_push(1, test_task(), true);
                release_sender.send(()).unwrap();

                let popped = worker.join();
                assert_eq!(event, RecheckEvent::AtRecheck);
                let (_, urgent) = popped.unwrap();
                assert!(urgent);
            });

            let mut cursor = ShardScanCursor::new(0);
            let (_, urgent) = state.pop(&mut cursor).unwrap();
            assert!(!urgent);
        });
    }

    #[test]
    fn rotating_scan_start_reaches_non_home_shards_under_replenishment() {
        let state = WorkerGroupState::new("scan-progress");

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
            drop(state.pop(cursor).unwrap());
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
    fn regular_scan_advances_after_replenishing_dequeued_shard() {
        let state = WorkerGroupState::new("replenished-shard-scan-progress");
        state.test_push(0, test_task(), false);
        state.test_push(1, test_task(), false);
        let mut cursor = ShardScanCursor::new(0);

        drop(state.pop(&mut cursor).unwrap());
        state.test_push(0, test_task(), false);
        drop(state.pop(&mut cursor).unwrap());

        // Cursor advancement must prefer shard one before returning to the replenished shard.
        assert!(
            state
                .test_shard_queues(1)
                .lock()
                .expect(NEVER_POISONED)
                .is_empty()
        );
        assert_eq!(
            state
                .test_shard_queues(0)
                .lock()
                .expect(NEVER_POISONED)
                .regular
                .len(),
            1
        );
    }

    #[test]
    fn urgent_replenishment_does_not_stall_regular_scan_progress() {
        let state = WorkerGroupState::new("mixed-priority-scan-progress");

        state.test_push(SHARD_MASK, test_task(), false);
        let mut cursor = ShardScanCursor::new(0);

        for _ in 0..SHARD_COUNT {
            state.test_push(0, test_task(), true);
            state.test_push(1, test_task(), false);

            let (_, urgent) = state.pop(&mut cursor).unwrap();
            assert!(urgent);
            let (_, urgent) = state.pop(&mut cursor).unwrap();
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

            thread_scope(|scope| {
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
                                if let Some((task, _urgent)) = state.pop(&mut cursor) {
                                    completed_sender.send(()).unwrap();
                                    drop(task);
                                    continue;
                                }
                                if matches!(park_slot.park_until_event(0), ParkOutcome::Shutdown) {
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
    fn single_worker_concurrent_enqueue_dequeue_and_park() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const TASKS_PER_PHASE: usize = 2;
            const PHASES: usize = 2;
            const TOTAL_TASKS: usize = PRODUCERS * TASKS_PER_PHASE * PHASES;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.mark_worker_participating();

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

            thread_scope(|scope| {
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
                            if matches!(slot.park_until_event(0), ParkOutcome::Shutdown) {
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
                    .expect("the tasks per phase fit in the task count");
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
    fn multi_shard_worker_index_wrapping_above_shard_count() {
        with_watchdog(|| {
            const WORKERS: usize = 4;
            const TASKS: usize = 8;
            const TASKS_PER_PRODUCER: usize = 4;
            const HIGH_SHARD: usize = SHARD_COUNT - 2;
            const TARGET_SHARDS: [usize; 4] = [0, 1, HIGH_SHARD, SHARD_MASK];

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            let selected_shard = Arc::new(AtomicUsize::new(usize::MAX));
            state.test_push(
                0,
                callback_task({
                    let selected_shard = Arc::clone(&selected_shard);
                    move || selected_shard.store(0, Ordering::Release)
                }),
                false,
            );
            state.test_push(
                1,
                callback_task({
                    let selected_shard = Arc::clone(&selected_shard);
                    move || selected_shard.store(1, Ordering::Release)
                }),
                false,
            );
            let mut above_range_cursor = ShardScanCursor::new(SHARD_COUNT + 1);
            assert!(execute_next(
                &state,
                &mut above_range_cursor,
                group_id,
                &pool.inner.runtime,
            ));
            assert_eq!(selected_shard.load(Ordering::Acquire), 1);
            drop(state.pop(&mut above_range_cursor).unwrap());
            state.set_next_worker_index(
                u32::try_from(HIGH_SHARD).expect("the fixed shard count fits in a worker index"),
            );
            for _ in 0..WORKERS {
                state.mark_worker_participating();
            }
            let (index_sender, indices) = channel();
            let (completed_sender, completed) = channel();
            let start = Arc::new(Barrier::new(3));

            let (observed, masked_indices) = thread_scope(|scope| {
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
                                if matches!(slot.park_until_event(0), ParkOutcome::Shutdown) {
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

                let mut observed: [u32; WORKERS] = from_fn(|_| indices.recv().unwrap());
                observed.sort_unstable();
                let masked_indices =
                    observed.map(|value| ShardScanCursor::new(value as usize).urgent);
                start.wait();

                for _ in 0..TASKS {
                    completed.recv().unwrap();
                }
                state.signal_shutdown();
                (observed, masked_indices)
            });
            let high_index =
                u32::try_from(HIGH_SHARD).expect("the fixed shard count fits in a worker index");
            assert_eq!(
                observed,
                [
                    high_index,
                    high_index + 1,
                    u32::try_from(SHARD_COUNT).unwrap(),
                    u32::try_from(SHARD_COUNT + 1).unwrap(),
                ]
            );
            assert_eq!(masked_indices, [HIGH_SHARD, SHARD_MASK, 0, 1]);

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn cross_block_registration_wake_and_shutdown() {
        /// Aborts the task rendezvous and wakes every worker during controller unwinding.
        struct ControllerPanicGuard<'a> {
            state: &'a WorkerGroupState,
            task_barrier: &'a Arc<(Mutex<(usize, bool)>, Condvar)>,
            workers: &'a [Thread],
        }

        impl Drop for ControllerPanicGuard<'_> {
            fn drop(&mut self) {
                if panicking() {
                    let (lock, cvar) = &**self.task_barrier;
                    lock.lock().expect(NEVER_POISONED).1 = true;
                    cvar.notify_all();
                    self.state.signal_shutdown();
                    for worker in self.workers {
                        worker.unpark();
                    }
                }
            }
        }

        /// Releases the task rendezvous and wakes siblings if a worker unwinds.
        struct PanicShutdownGuard<'a> {
            state: &'a WorkerGroupState,
            task_barrier: &'a Arc<(Mutex<(usize, bool)>, Condvar)>,
        }

        impl Drop for PanicShutdownGuard<'_> {
            fn drop(&mut self) {
                if panicking() {
                    let (lock, cvar) = &**self.task_barrier;
                    lock.lock().expect(NEVER_POISONED).1 = true;
                    cvar.notify_all();
                    self.state.signal_shutdown();
                }
            }
        }

        with_watchdog(|| {
            const WORKERS: usize = 4;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.set_next_park_slot(PARK_BLOCK_SLOTS - 2);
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
            let (completed_sender, completed) = channel();
            let (updated_sender, updated) = channel();
            let (shutdown_sender, shutdown) = channel();
            let task_barrier = Arc::new((Mutex::new((0_usize, false)), Condvar::new()));

            thread_scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let slot_sender = slot_sender.clone();
                        let completed_sender = completed_sender.clone();
                        let updated_sender = updated_sender.clone();
                        let shutdown_sender = shutdown_sender.clone();
                        let task_barrier = Arc::clone(&task_barrier);
                        move || {
                            let _shutdown_on_panic = PanicShutdownGuard {
                                state: &state,
                                task_barrier: &task_barrier,
                            };
                            let slot = state.register_park_slot();
                            slot_sender.send((slot.bit, current())).unwrap();
                            let mut cursor = ShardScanCursor::new(worker);
                            loop {
                                let outcome = slot.park_until_event(0);
                                assert!(matches!(outcome, ParkOutcome::CheckWork));
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    break;
                                }
                            }
                            completed_sender.send(()).unwrap();

                            let outcome = slot.park_until_event(0);
                            assert!(matches!(outcome, ParkOutcome::CheckWork));
                            updated_sender.send(()).unwrap();

                            let outcome = slot.park_until_event(1);
                            assert!(matches!(outcome, ParkOutcome::Shutdown));
                            shutdown_sender.send(()).unwrap();
                        }
                    });
                }
                drop(slot_sender);
                drop(completed_sender);
                drop(updated_sender);
                drop(shutdown_sender);

                let mut bits = Vec::with_capacity(WORKERS);
                let mut workers = Vec::with_capacity(WORKERS);
                for _ in 0..WORKERS {
                    let (bit, thread) = slots.recv().expect("each worker reports its registration");
                    bits.push(bit);
                    workers.push(thread);
                }
                let _controller_panic_guard = ControllerPanicGuard {
                    state: &state,
                    task_barrier: &task_barrier,
                    workers: &workers,
                };
                bits.sort_unstable();
                assert_eq!(bits, [1, 2, 1 << 62, 1 << 63]);
                assert_eq!(state.park_blocks.published_blocks.load(Ordering::SeqCst), 2);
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
                                    let (lock, cvar) = &*task_barrier;
                                    let mut rendezvous = lock.lock().expect(NEVER_POISONED);
                                    rendezvous.0 += 1;
                                    if rendezvous.0 == WORKERS {
                                        cvar.notify_all();
                                    } else {
                                        while rendezvous.0 < WORKERS && !rendezvous.1 {
                                            rendezvous =
                                                cvar.wait(rendezvous).expect(NEVER_POISONED);
                                        }
                                    }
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
                let updater = scope.spawn({
                    let group = &group;
                    move || group.enqueue_update()
                });
                updater.join().unwrap();
                if state.update_revision().load(Ordering::Acquire) == 0 {
                    state.signal_shutdown();
                    panic!("enqueue_update did not publish a policy-update revision");
                }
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
    fn out_of_order_block_registration_skips_uninitialized_blocks() {
        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("out-of-order-registration"));
            state.set_next_park_slot(PARK_BLOCK_SLOTS);

            let (sleeping_sender, sleeping) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || sleeping_sender.send(()).unwrap()))
                    .is_ok()
            );
            let (woke_sender, woke) = channel();
            let (stopped_sender, stopped) = channel();

            thread_scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    move || {
                        let slot = state.register_park_slot();
                        let mut cursor = ShardScanCursor::new(0);
                        assert!(matches!(slot.park_until_event(0), ParkOutcome::CheckWork));
                        drop(state.pop(&mut cursor).unwrap());
                        woke_sender.send(()).unwrap();
                        assert!(matches!(slot.park_until_event(0), ParkOutcome::Shutdown));
                        stopped_sender.send(()).unwrap();
                    }
                });

                sleeping.recv().unwrap();
                assert!(state.park_blocks.indexed[0].get().is_none());
                assert!(state.park_blocks.indexed[1].get().is_some());
                state.test_push(0, test_task(), false);
                woke.recv().unwrap();
                sleeping.recv().unwrap();
                state.signal_shutdown();
                stopped.recv().unwrap();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn sole_tail_chain_sleeper_wakes_after_enqueue() {
        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("sole-tail-sleeper"));
            state.set_next_park_slot(INDEXED_PARK_BLOCKS * PARK_BLOCK_SLOTS);

            let (sleeping_sender, sleeping) = channel();
            let (release_registration_sender, release_registration) = channel();
            let release_registration = Mutex::new(release_registration);
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new(move || {
                        sleeping_sender.send(()).unwrap();
                        release_registration.lock().unwrap().recv().unwrap();
                    }))
                    .is_ok()
            );
            let (woke_sender, woke) = channel();

            let (indexed_blocks_before_tail_are_empty, sleeping_mask, remaining_sleeping_mask) =
                thread_scope(|scope| {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        move || {
                            let slot = state.register_park_slot();
                            assert!(matches!(slot.park_until_event(0), ParkOutcome::CheckWork));
                            let mut cursor = ShardScanCursor::new(0);
                            drop(state.pop(&mut cursor).unwrap());
                            woke_sender.send(()).unwrap();
                        }
                    });

                    sleeping.recv().unwrap();
                    let indexed_blocks_before_tail_are_empty = state.park_blocks.indexed
                        [..INDEXED_PARK_BLOCKS - 1]
                        .iter()
                        .all(|block| block.get().is_none());
                    let last_indexed = state
                        .park_blocks
                        .indexed
                        .get(INDEXED_PARK_BLOCKS - 1)
                        .and_then(|block| block.get());
                    let tail = last_indexed.and_then(|block| block.next.get());
                    let sleeping_mask = tail.map(|tail| tail.sleeping_mask.load(Ordering::SeqCst));

                    state.test_push(0, test_task(), false);
                    let remaining_sleeping_mask = sleeping_mask.and_then(|sleeping_mask| {
                        tail.map(|tail| tail.sleeping_mask.load(Ordering::SeqCst) & sleeping_mask)
                    });

                    release_registration_sender.send(()).unwrap();
                    woke.recv().unwrap();

                    (
                        indexed_blocks_before_tail_are_empty,
                        sleeping_mask,
                        remaining_sleeping_mask,
                    )
                });

            assert!(indexed_blocks_before_tail_are_empty);
            assert!(matches!(sleeping_mask, Some(mask) if mask != 0));
            assert_eq!(remaining_sleeping_mask, Some(0));
            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn tail_chain_continuation_supports_concurrent_workers() {
        with_watchdog(|| {
            const PRODUCERS: usize = 2;
            const WORKERS: usize = 4;
            const TASKS_PER_PRODUCER: usize = 6;
            const UPDATES: usize = 6;

            let (pool, group) = no_worker_group();
            let group_id = group.id();
            let state = Arc::clone(&group.state);
            state.set_next_park_slot(INDEXED_PARK_BLOCKS * PARK_BLOCK_SLOTS - 2);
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

            thread_scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        let completed_sender = completed_sender.clone();
                        move || {
                            let slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(worker);
                            let mut revision = state.update_revision.load(Ordering::Acquire);
                            loop {
                                if execute_next(&state, &mut cursor, group_id, &runtime) {
                                    completed_sender.send(()).unwrap();
                                    continue;
                                }
                                match slot.park_until_event(revision) {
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
                let final_indexed = state
                    .park_blocks
                    .indexed
                    .get(INDEXED_PARK_BLOCKS - 1)
                    .unwrap()
                    .get()
                    .unwrap();
                assert!(final_indexed.next.get().is_some());
                assert_eq!(
                    state.park_blocks.published_blocks.load(Ordering::SeqCst),
                    INDEXED_PARK_BLOCKS + 1
                );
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
                let updater = scope.spawn({
                    let group = &group;
                    let start = Arc::clone(&start);
                    move || {
                        start.wait();
                        for _ in 0..UPDATES {
                            group.enqueue_update();
                            yield_now();
                        }
                    }
                });
                start.wait();
                updater.join().unwrap();
                if state.update_revision().load(Ordering::Acquire) == 0 {
                    state.signal_shutdown();
                    panic!("enqueue_update did not publish a policy-update revision");
                }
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

            thread_scope(|scope| {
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
                                match slot.park_until_event(revision) {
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
                            yield_now();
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
    fn preexisting_work_exits_during_idle_spin_without_registering_sleeper() {
        let state = WorkerGroupState::new("spin-exit");
        assert!(
            state
                .after_sleeping_worker_registered
                .set(Box::new(|| {
                    panic!("preexisting work must exit before sleeper registration")
                }))
                .is_ok()
        );
        state.set_idle_spinning(true);
        state.test_push(0, test_task(), false);
        let park_slot = state.register_park_slot();

        assert!(matches!(
            park_slot.park_until_event(0),
            ParkOutcome::CheckWork
        ));
        assert_eq!(
            park_slot.block.sleeping_mask.load(Ordering::Relaxed),
            0,
            "the spin poll must exit before sleeper registration"
        );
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

            thread_scope(|scope| {
                scope.spawn({
                    let state = Arc::clone(&state);
                    let runtime = Arc::clone(&pool.inner.runtime);
                    let completed_sender = completed_sender.clone();
                    let updated_sender = updated_sender.clone();
                    move || {
                        let slot = state.register_park_slot();
                        let mut cursor = ShardScanCursor::new(0);

                        assert!(matches!(slot.park_until_event(0), ParkOutcome::CheckWork));
                        assert!(execute_next(&state, &mut cursor, group_id, &runtime));
                        completed_sender.send(()).unwrap();

                        assert!(matches!(slot.park_until_event(0), ParkOutcome::CheckWork));
                        updated_sender.send(()).unwrap();

                        assert!(matches!(slot.park_until_event(1), ParkOutcome::CheckWork));
                        assert!(execute_next(&state, &mut cursor, group_id, &runtime));
                        completed_sender.send(()).unwrap();

                        assert!(matches!(slot.park_until_event(1), ParkOutcome::Shutdown));
                    }
                });

                sleeping.recv().unwrap();
                state.test_push(0, test_task(), false);
                completed.recv().unwrap();
                sleeping.recv().unwrap();

                group.set_idle_spinning(true);
                assert!(state.is_idle_spinning());
                group.enqueue_update();
                if state.update_revision().load(Ordering::Acquire) == 0 {
                    state.signal_shutdown();
                    panic!("enqueue_update did not publish a policy-update revision");
                }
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
    fn later_enqueue_claims_registered_sleeper_while_first_task_blocks() {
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

            let hold_registration = Arc::new(AtomicBool::new(false));
            let (release_registration_sender, release_registration) = channel();
            let release_registration = Mutex::new(release_registration);
            let (phase2_held_sender, phase2_held) = channel();
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new({
                        let hold_registration = Arc::clone(&hold_registration);
                        move || {
                            // The atomic gates this hook once; the channels synchronize both
                            // participants around the pause.
                            if hold_registration.swap(false, Ordering::Relaxed) {
                                phase2_held_sender.send(()).unwrap();
                                release_registration.lock().unwrap().recv().unwrap();
                            }
                        }
                    }))
                    .is_ok()
            );

            let (first_task_started_sender, first_task_started) = channel();
            let (spare_worker_busy_sender, spare_worker_busy) = channel();
            let (release_spare_worker_sender, release_spare_worker) = channel();
            let (second_task_started_sender, second_task_started) = channel();
            let (completed_sender, completed) = channel();

            let (sleeping_mask, remaining_sleeping_mask) = thread_scope(|scope| {
                for worker in 0..WORKERS {
                    scope.spawn({
                        let state = Arc::clone(&state);
                        let completed_sender = completed_sender.clone();
                        let runtime = Arc::clone(&pool.inner.runtime);
                        move || {
                            let park_slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(worker);
                            let mut revision = state.update_revision.load(Ordering::Acquire);
                            loop {
                                if let Some((mut task, _urgent)) = state.pop(&mut cursor) {
                                    task.as_pin_mut()
                                        .call(WorkerEvent::new("test", group_id), &runtime);
                                    completed_sender.send(()).unwrap();
                                    drop(task);
                                    continue;
                                }

                                match park_slot.park_until_event(revision) {
                                    ParkOutcome::Shutdown => return,
                                    ParkOutcome::CheckWork => {
                                        revision = state.update_revision.load(Ordering::Acquire);
                                    }
                                }
                            }
                        }
                    });
                }
                drop(completed_sender);

                pool.inner.enqueue(
                    &state,
                    callback_task(move || {
                        first_task_started_sender.send(()).unwrap();
                        second_task_started.recv().unwrap();
                    }),
                    false,
                );
                pool.inner.enqueue(
                    &state,
                    callback_task(move || {
                        spare_worker_busy_sender.send(()).unwrap();
                        release_spare_worker.recv().unwrap();
                    }),
                    false,
                );
                first_task_started.recv().unwrap();
                spare_worker_busy.recv().unwrap();

                // Delay registration until the spare worker's hold is armed. Otherwise that worker
                // can clear its own sleeping bit while the producer compares the mask.
                hold_registration.store(true, Ordering::Relaxed);
                release_spare_worker_sender.send(()).unwrap();
                phase2_held.recv().unwrap();

                let sleeping_mask = state
                    .park_blocks
                    .indexed
                    .first()
                    .and_then(|block| block.get())
                    .map(|block| block.sleeping_mask.load(Ordering::SeqCst));

                pool.inner.enqueue(
                    &state,
                    callback_task(move || {
                        second_task_started_sender.send(()).unwrap();
                    }),
                    false,
                );
                let remaining_sleeping_mask = sleeping_mask.and_then(|sleeping_mask| {
                    state
                        .park_blocks
                        .indexed
                        .first()
                        .and_then(|block| block.get())
                        .map(|block| block.sleeping_mask.load(Ordering::SeqCst) & sleeping_mask)
                });

                release_registration_sender.send(()).unwrap();
                completed.recv().unwrap();
                completed.recv().unwrap();
                completed.recv().unwrap();
                state.signal_shutdown();

                (sleeping_mask, remaining_sleeping_mask)
            });

            assert!(matches!(sleeping_mask, Some(mask) if mask != 0));
            assert_eq!(remaining_sleeping_mask, Some(0));
            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn appending_to_nonempty_shard_still_claims_sleeper_bit() {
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
            let state = Arc::clone(&group.state);
            let group_id = group.id();

            let (completed_sender, completed) = channel();
            let (sleeping_sender, sleeping) = channel();
            let hold_registration = Arc::new(AtomicBool::new(true));
            let release_barrier = Arc::new(Barrier::new(WORKERS + 1));
            assert!(
                state
                    .after_sleeping_worker_registered
                    .set(Box::new({
                        let hold_registration = Arc::clone(&hold_registration);
                        let release_barrier = Arc::clone(&release_barrier);
                        move || {
                            if hold_registration.load(Ordering::Acquire) {
                                sleeping_sender.send(()).unwrap();
                                release_barrier.wait();
                            }
                        }
                    }))
                    .is_ok()
            );

            let (initial_sleepers, after_first_sleepers, after_first_queue_len, after_second_mask) =
                thread_scope(|scope| {
                    for worker_index in 0..WORKERS {
                        let state = Arc::clone(&state);
                        let runtime = Arc::clone(&pool.inner.runtime);
                        scope.spawn(move || {
                            let park_slot = state.register_park_slot();
                            let mut cursor = ShardScanCursor::new(worker_index);
                            let revision = state.update_revision.load(Ordering::Acquire);
                            assert!(matches!(
                                park_slot.park_until_event(revision),
                                ParkOutcome::CheckWork | ParkOutcome::Shutdown
                            ));
                            while execute_next(&state, &mut cursor, group_id, &runtime) {}
                        });
                    }

                    // Hold both workers after setting their sleeping bits and before rechecking
                    // work.
                    for _ in 0..WORKERS {
                        sleeping.recv().unwrap();
                    }

                    let block = state
                        .park_blocks
                        .indexed
                        .first()
                        .and_then(|block| block.get());
                    let initial_sleepers =
                        block.map(|block| block.sleeping_mask.load(Ordering::SeqCst).count_ones());

                    // First admission transitions this producer's shard from empty to non-empty
                    // and claims one sleeper while both workers remain held before dequeue.
                    pool.inner.enqueue(
                        &state,
                        callback_task({
                            let completed_sender = completed_sender.clone();
                            move || {
                                completed_sender.send(()).unwrap();
                            }
                        }),
                        false,
                    );
                    let after_first_sleepers =
                        block.map(|block| block.sleeping_mask.load(Ordering::SeqCst).count_ones());
                    let after_first_queue_len =
                        catch_unwind(AssertUnwindSafe(|| state.queue_len()));

                    // Second admission from the same producer appends to the already non-empty
                    // shard and must still claim the remaining sleeping worker bit.
                    pool.inner.enqueue(
                        &state,
                        callback_task(move || {
                            completed_sender.send(()).unwrap();
                        }),
                        false,
                    );
                    let after_second_mask =
                        block.map(|block| block.sleeping_mask.load(Ordering::SeqCst));

                    hold_registration.store(false, Ordering::Release);
                    release_barrier.wait();
                    completed.recv().unwrap();
                    completed.recv().unwrap();
                    state.signal_shutdown();

                    (
                        initial_sleepers,
                        after_first_sleepers,
                        after_first_queue_len,
                        after_second_mask,
                    )
                });
            let after_first_queue_len = match after_first_queue_len {
                Ok(len) => len,
                Err(payload) => resume_unwind(payload),
            };

            assert_eq!(initial_sleepers, Some(2));
            assert_eq!(after_first_sleepers, Some(1));
            assert_eq!(after_first_queue_len, 1);
            assert_eq!(after_second_mask, Some(0));
            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn update_broadcast_repark_does_not_lose_later_enqueue() {
        with_watchdog(|| {
            let state = Arc::new(WorkerGroupState::new("broadcast-repark"));
            let gate = Arc::new(ParkGate::new());
            assert!(
                state
                    .before_thread_park
                    .set({
                        let gate = Arc::clone(&gate);
                        Box::new(move || gate.hold())
                    })
                    .is_ok()
            );
            let (woke_sender, woke) = channel();
            let (release_sender, release) = channel();

            thread_scope(|scope| {
                let mut abort_on_unwind = AbortParkGateOnDrop {
                    state: &state,
                    gate: &gate,
                    armed: true,
                };
                let worker = scope.spawn({
                    let state = Arc::clone(&state);
                    let gate = Arc::clone(&gate);
                    move || {
                        let _abort_on_exit = AbortParkGateOnWorkerExit(&gate);
                        let park_slot = state.register_park_slot();
                        let mut cursor = ShardScanCursor::new(0);
                        assert!(matches!(
                            park_slot.park_until_event(0),
                            ParkOutcome::CheckWork
                        ));
                        woke_sender.send(()).unwrap();
                        release.recv().unwrap();
                        assert!(matches!(
                            park_slot.park_until_event(1),
                            ParkOutcome::CheckWork
                        ));
                        drop(state.pop(&mut cursor).unwrap());
                    }
                });

                gate.wait_until_held(1);
                state.update_revision.fetch_add(1, Ordering::SeqCst);
                state.notify_all_waiters();
                gate.release();
                woke.recv().unwrap();

                release_sender.send(()).unwrap();
                gate.wait_until_held(2);
                state.test_push(0, test_task(), false);
                gate.release();
                worker.join().unwrap();
                abort_on_unwind.disarm();
            });

            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    fn queue_observation_sums_all_shards() {
        let state = WorkerGroupState::new("observations");

        state.test_push(0, test_task(), false);
        state.test_push(17, test_task(), true);
        state.test_push(31, test_task(), false);

        assert_eq!(state.queue_observations(), (2, 1, 3));
    }

    #[test]
    fn queue_len_observes_non_empty_shards() {
        let state = WorkerGroupState::new("queue-length");
        let mut cursor = ShardScanCursor::new(0);

        assert_eq!(state.queue_len(), 0);

        state.test_push(3, test_task(), false);
        state.test_push(3, test_task(), false);
        assert_eq!(state.queue_len(), 2);
        drop(state.pop(&mut cursor).unwrap().0);
        drop(state.pop(&mut cursor).unwrap().0);
        assert_eq!(state.queue_len(), 0);

        state.test_push(19, test_task(), true);
        assert_eq!(state.queue_len(), 1);
        drop(state.pop(&mut cursor).unwrap().0);
        assert_eq!(state.queue_len(), 0);

        state.test_push(5, test_task(), false);
        state.test_push(19, test_task(), true);
        state.test_push(SHARD_MASK, test_task(), false);
        state.test_push(SHARD_MASK, test_task(), true);
        assert_eq!(state.queue_len(), 4);
        for _ in 0..4 {
            drop(state.pop(&mut cursor).unwrap().0);
        }
        assert_eq!(state.queue_len(), 0);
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

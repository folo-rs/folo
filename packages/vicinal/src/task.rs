//! Task representation and the wrappers that adapt user-provided closures to it.

use std::any::Any;
use std::mem::MaybeUninit;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::{Arc, Weak};

use events_once::PooledSender;
use fast_time::{Clock, Instant};
use pin_project::{pin_project, pinned_drop};
use plurality::{Box as PoolBox, coerce};
use tracing::error;

use crate::hooks::{
    InlineTaskObserver, NoTaskObserver, TaskExecutionObserver, TaskHookSnapshot, TaskKind,
    TaskObserver, TaskObserverEnd, TaskOutcome, TaskPriority, WorkerEvent,
};
use crate::metrics::{CLOCK, EXECUTION_TIME_MS, SCHEDULING_DELAY_MS};
use crate::worker_policy::WorkerGroupId;
use crate::{
    PanicFailures, PoolRuntime, TaskError, cleaning_task_after_failure, discard_panic,
    extract_panic_message,
};

/// Groups task execution and panic-disposal diagnostics under the task owner.
pub(crate) const TASK_LOG_TARGET: &str = module_path!();

/// Group-owned callback and failure state borrowed by task submissions in that group.
///
/// Submissions and observed tasks retain group-local `Arc` copies of immutable dispatch state.
/// Group shutdown detaches its shared slot without invalidating in-flight copies, so task
/// transitions use the fixed hook without locking group state or changing a pool-wide `Arc`
/// reference count.
pub(crate) struct TaskDispatch {
    // Upgraded only after callback or cleanup failure selects a pool-wide infrastructure path.
    runtime: Weak<PoolRuntime>,
    // Reused by every task event in this group without cloning the pool-wide name handle.
    pool_name: Arc<str>,
    // Immutable for the lifetime of every retaining task. Group shutdown detaches its Arc slot
    // but cannot revoke an in-flight task's callback snapshot.
    task_hook: Option<TaskHookSnapshot>,
}

impl TaskDispatch {
    #[cfg(test)]
    pub(crate) fn unbound(pool_name: &str) -> Self {
        Self {
            runtime: Weak::new(),
            pool_name: Arc::from(pool_name),
            task_hook: None,
        }
    }

    /// Creates the immutable observation allocation retained by one worker group.
    pub(crate) fn new(runtime: &Arc<PoolRuntime>, task_hook: Option<TaskHookSnapshot>) -> Self {
        Self {
            runtime: Arc::downgrade(runtime),
            pool_name: Arc::clone(runtime.pool_name_arc()),
            task_hook,
        }
    }

    /// Returns the group's fixed task hook without retaining a shared reference.
    fn task_hook(&self) -> Option<&TaskHookSnapshot> {
        self.task_hook.as_ref()
    }

    /// Emits `TaskEvent::Admitted` through the group's fixed snapshot.
    pub(crate) fn notify_admitted(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        if let Some(hook) = self.task_hook() {
            hook.notify_admitted(group_id, priority, kind);
        }
    }

    /// Returns the pool's immutable name for observer event construction.
    fn pool_name(&self) -> &str {
        &self.pool_name
    }

    /// Upgrades pool ownership only while publishing an infrastructure failure.
    fn runtime(&self) -> Arc<PoolRuntime> {
        self.runtime
            .upgrade()
            .expect("an observed task cannot outlive its runtime")
    }
}

/// Unit of work handed to a worker thread.
///
/// Every queued task is stored behind `dyn VicinalTask`, so this trait is what the worker
/// loop knows about a task: it can run it exactly once, in place, without knowing the
/// closure type or return type it was built from. The `Send` supertrait is what allows the
/// erased form to travel from the spawning thread to the worker thread.
pub(crate) trait VicinalTask: Send + 'static {
    fn call(self: Pin<&mut Self>);

    /// Records that this task has been pushed into a worker group's queue.
    ///
    /// Admission code calls this only for wrappers selected at compile time to require tracking.
    /// The call occurs under the queue lock without invoking user code. Observed tasks use the
    /// transition to distinguish admitted-then-cancelled drops from rejected admissions.
    fn mark_admitted(self: Pin<&mut Self>) {}
}

/// Selects admission bookkeeping from the concrete wrapper before task type erasure.
pub(crate) trait TaskAdmissionTracking {
    /// Whether the admission path must publish the transition into the concrete wrapper.
    const TRACK_ADMISSION: bool;
}

/// Owning handle to a type-erased task, as stored in a worker group's task queue.
///
/// The handle owns its pool slot, so queueing, dequeuing and executing a task need no further
/// contact with the pool or the lock that guards allocation.
pub(crate) type ErasedTaskHandle = PoolBox<dyn VicinalTask>;

/// A reserved task slot that can be initialized after releasing the pool lock.
pub(crate) type UninitTaskHandle<T> = PoolBox<MaybeUninit<T>>;

/// Initializes a reserved slot with `task` and erases its type.
pub(crate) fn init_task<T: VicinalTask>(
    mut handle: UninitTaskHandle<T>,
    task: T,
) -> ErasedTaskHandle {
    {
        let slot = handle.as_pin_mut();
        // SAFETY: The uniquely owned slot is still uninitialized, so there is no pinned `T`
        // that could be moved through this mutable reference. The task is written in place.
        let slot = unsafe { Pin::get_unchecked_mut(slot) };
        slot.write(task);
    }

    // SAFETY: The task was written into this slot immediately above.
    let handle = unsafe { handle.assume_init() };

    PoolBox::unsize(handle, coerce!(dyn VicinalTask))
}

/// A joined task's success, cancellation or panic.
pub(crate) type TaskResult<R> = Result<R, TaskError<R>>;

/// Adds timing around a once-only task body without changing its completion or panic handling.
#[pin_project]
struct TaskWrapper<F>
where
    F: FnOnce() + Send + 'static,
{
    task: Option<F>,
    spawn_time: Instant,
}

impl<F> TaskWrapper<F>
where
    F: FnOnce() + Send + 'static,
{
    fn new(task: F, spawn_time: Instant) -> Self {
        Self {
            task: Some(task),
            spawn_time,
        }
    }
}

impl<F> VicinalTask for TaskWrapper<F>
where
    F: FnOnce() + Send + 'static,
{
    // Omitting execution strands task-provided handshakes: cancellation retains their senders
    // in recoverable bodies. Ref: docs/implementation/worker-lifecycle.md, "Mutation-test termination".
    #[cfg_attr(test, mutants::skip)]
    fn call(self: Pin<&mut Self>) {
        let this = self.project();

        if this.task.is_none() {
            return;
        }

        // Record scheduling delay: time from spawn to execution start.
        let scheduling_delay = CLOCK.with_borrow_mut(|clock| this.spawn_time.elapsed(clock));
        SCHEDULING_DELAY_MS.with(|event| event.observe_millis(scheduling_delay));

        let start = CLOCK.with_borrow_mut(Clock::now);

        // Leave captures in their owning handle until fallible metric preparation completes.
        let task = this
            .task
            .take()
            .expect("call returns early if this task was already executed, so the body is present");
        task();

        let elapsed = CLOCK.with_borrow_mut(|clock| start.elapsed(clock));
        EXECUTION_TIME_MS.with(|event| event.observe_millis(elapsed));
    }
}

impl<F> TaskAdmissionTracking for TaskWrapper<F>
where
    F: FnOnce() + Send + 'static,
{
    const TRACK_ADMISSION: bool = false;
}

/// Preserves the original body until execution or cancellation transfers it to the caller.
struct JoinedTask<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    pending: Option<(F, PooledSender<TaskResult<R>>)>,
}

impl<F, R> JoinedTask<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // Omitting execution strands tests waiting for task-provided synchronization signals.
    #[cfg_attr(test, mutants::skip)]
    fn run(mut self) {
        let (task, sender) = self
            .pending
            .take()
            .expect("call consumes pending state before execution and runs only through Pin once");
        let result = panic::catch_unwind(AssertUnwindSafe(task)).map_err(TaskError::panicked);

        sender.send(result);
    }
}

impl<F, R> Drop for JoinedTask<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    fn drop(&mut self) {
        if let Some((task, sender)) = self.pending.take() {
            // Queue draining and rejected admission release tasks outside pool locks.
            cancel_joined_task(task, sender);
        }
    }
}

/// Returns the unexecuted body through its result channel without preparing execution metrics.
pub(crate) fn cancel_joined_task<R, F>(task: F, sender: PooledSender<TaskResult<R>>)
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    // Only cancellation boxes the body; successful dispatch retains pooled storage.
    sender.send(Err(TaskError::cancelled(task)));
}

/// Adds completion and cancellation delivery without boxing the submitted body.
pub(crate) fn wrap_task<R, F>(
    task: F,
    sender: PooledSender<TaskResult<R>>,
    spawn_time: Instant,
) -> impl VicinalTask + TaskAdmissionTracking
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    let joined = JoinedTask {
        pending: Some((task, sender)),
    };
    TaskWrapper::new(move || joined.run(), spawn_time)
}

/// Wraps a task for "fire-and-forget" execution without a result channel.
///
/// Panics are caught and logged instead of being forwarded through a channel.
/// Metrics for scheduling delay and execution time are still recorded.
pub(crate) fn wrap_task_and_forget<F>(
    task: F,
    spawn_time: Instant,
) -> impl VicinalTask + TaskAdmissionTracking
where
    F: FnOnce() + Send + 'static,
{
    TaskWrapper::new(
        move || {
            let result = panic::catch_unwind(AssertUnwindSafe(task));
            if let Err(payload) = result {
                let message = extract_panic_message(&payload);
                error!(message, "fire-and-forget task panicked");
                discard_panic(payload);
            }
        },
        spawn_time,
    )
}

/// Adapts either a joined or fire-and-forget task body to [`ObservedTask`].
trait ObservedBody: Send + 'static {
    const KIND: TaskKind;
    /// Post-hook completion payload (e.g., result channel delivery for joined tasks).
    type Completion: Send;

    fn run(self) -> (TaskOutcome, Self::Completion);
    fn finish(completion: Self::Completion);
    fn cancel(self);
}

/// Keeps terminal outcome and completion attached after body execution.
struct PendingTerminal<B: ObservedBody> {
    completion: B::Completion,
    outcome: TaskOutcome,
    /// True until `on_task(Finished)` is entered, preventing duplicate delivery if it panics.
    finished_hook_pending: bool,
}

impl<B: ObservedBody> PendingTerminal<B> {
    fn new(completion: B::Completion, outcome: TaskOutcome) -> Self {
        Self {
            completion,
            outcome,
            finished_hook_pending: true,
        }
    }
}

/// Moves completed execution state into the task only while stack execution is unwinding.
struct PendingTerminalGuard<'a, B: ObservedBody> {
    slot: &'a mut Option<PendingTerminal<B>>,
    pending: Option<PendingTerminal<B>>,
}

impl<B: ObservedBody> PendingTerminalGuard<'_, B> {
    fn set(&mut self, completion: B::Completion, outcome: TaskOutcome) {
        debug_assert!(self.pending.is_none(), "the body runs exactly once");
        self.pending = Some(PendingTerminal::new(completion, outcome));
    }

    fn mark_finished_hook_done(&mut self) {
        self.pending
            .as_mut()
            .expect("completed body installs pending terminal state")
            .finished_hook_pending = false;
    }

    fn take_completion(mut self) -> B::Completion {
        let pending = self
            .pending
            .take()
            .expect("happy-path terminal state remains on the stack");
        pending.completion
    }
}

impl<B: ObservedBody> Drop for PendingTerminalGuard<'_, B> {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            *self.slot = Some(pending);
        }
    }
}

/// Detaches one task's dispatch copy before a separately owned destructor can panic.
///
/// When this is the final copy, retain the runtime long enough to route either a final hook
/// capture destructor panic or the subsequently owned body/completion cleanup panic.
fn release_dispatch_catching(
    dispatch: &mut Option<Arc<TaskDispatch>>,
) -> (Option<Arc<PoolRuntime>>, Option<PanicFailures>) {
    let Some(dispatch) = dispatch.take() else {
        return (None, None);
    };
    let runtime = (Arc::strong_count(&dispatch) == 1).then(|| dispatch.runtime());
    let failure = panic::catch_unwind(AssertUnwindSafe(|| drop(dispatch)))
        .err()
        .map(PanicFailures::new);
    (runtime, failure)
}

/// Ensures cancellation reaches the body even when a terminal observer or hook panics.
struct PendingCancellation<B: ObservedBody> {
    body: Option<B>,
}

/// Runs outer cancellation observation and result cancellation after the observer fails.
struct PendingAdmittedCancellation<B: ObservedBody> {
    dispatch: Option<Arc<TaskDispatch>>,
    body: Option<PendingCancellation<B>>,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    finished: bool,
}

impl<B: ObservedBody> PendingAdmittedCancellation<B> {
    fn new(
        dispatch: Arc<TaskDispatch>,
        body: B,
        group_id: WorkerGroupId,
        priority: TaskPriority,
    ) -> Self {
        Self {
            dispatch: Some(dispatch),
            body: Some(PendingCancellation::new(body)),
            group_id,
            priority,
            finished: false,
        }
    }

    fn finish(mut self, observer_failure: Option<PanicFailures>, suppress_resume: bool) {
        self.finished = true;

        let dispatch = self
            .dispatch
            .as_deref()
            .expect("admitted cancellation owns dispatch state once");
        let (runtime, deferred_callback, publication_failure) = if let Some(observer_failure) =
            observer_failure
        {
            let runtime = dispatch.runtime();
            let observer_publication = reserve_callback_failure(&runtime, Some(observer_failure));
            let hook_failure = dispatch.task_hook().and_then(|hook| {
                panic::catch_unwind(AssertUnwindSafe(|| {
                    hook.notify_cancelled(self.group_id, self.priority, B::KIND);
                }))
                .err()
                .map(PanicFailures::new)
            });
            match panic::catch_unwind(AssertUnwindSafe(|| {
                finish_callback_failure(&runtime, observer_publication, hook_failure)
            })) {
                Ok(deferred) => (Some(runtime), deferred, None),
                Err(payload) => (Some(runtime), None, Some(PanicFailures::new(payload))),
            }
        } else {
            let hook_failure = dispatch.task_hook().and_then(|hook| {
                panic::catch_unwind(AssertUnwindSafe(|| {
                    hook.notify_cancelled(self.group_id, self.priority, B::KIND);
                }))
                .err()
                .map(PanicFailures::new)
            });
            let runtime = hook_failure.as_ref().map(|_| dispatch.runtime());
            let publication = runtime.as_deref().map(|runtime| {
                panic::catch_unwind(AssertUnwindSafe(|| {
                    publish_callback_failure(runtime, hook_failure)
                }))
            });
            let (deferred, publication_failure) = match publication {
                Some(Ok(deferred)) => (deferred, None),
                Some(Err(payload)) => (None, Some(PanicFailures::new(payload))),
                None => (None, None),
            };
            (runtime, deferred, publication_failure)
        };
        let cleanup_runtime = dispatch.runtime();
        let (dispatch_runtime, dispatch_failure) = release_dispatch_catching(&mut self.dispatch);
        let cancellation_failure = self
            .body
            .take()
            .and_then(|body| panic::catch_unwind(AssertUnwindSafe(|| body.cancel())).err())
            .map(PanicFailures::new);
        let runtime = runtime.or(dispatch_runtime).or(Some(cleanup_runtime));
        let cleanup_failure = append_cleanup_failure(publication_failure, dispatch_failure);

        finish_cleanup_failures(
            runtime.as_deref(),
            cleanup_failure,
            cancellation_failure,
            deferred_callback,
            suppress_resume,
        );
    }
}

impl<B: ObservedBody> Drop for PendingAdmittedCancellation<B> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }

        let dispatch = self
            .dispatch
            .as_deref()
            .expect("admitted cancellation drop owns dispatch state once");
        let hook_failure = dispatch.task_hook().and_then(|hook| {
            panic::catch_unwind(AssertUnwindSafe(|| {
                hook.notify_cancelled(self.group_id, self.priority, B::KIND);
            }))
            .err()
            .map(PanicFailures::new)
        });
        let callback_failure = combine_callback_failures(hook_failure, None);
        let runtime = callback_failure.as_ref().map(|_| dispatch.runtime());
        let (deferred_callback, publication_failure) = match runtime.as_deref().map(|runtime| {
            panic::catch_unwind(AssertUnwindSafe(|| {
                publish_callback_failure(runtime, callback_failure)
            }))
        }) {
            Some(Ok(deferred)) => (deferred, None),
            Some(Err(payload)) => (None, Some(PanicFailures::new(payload))),
            None => (None, None),
        };
        let (dispatch_runtime, dispatch_failure) = release_dispatch_catching(&mut self.dispatch);
        let cancellation_failure = self
            .body
            .take()
            .and_then(|body| panic::catch_unwind(AssertUnwindSafe(|| body.cancel())).err())
            .map(PanicFailures::new);
        let runtime = runtime.or(dispatch_runtime);
        let cleanup_failure = append_cleanup_failure(publication_failure, dispatch_failure);
        finish_cleanup_failures(
            runtime.as_deref(),
            cleanup_failure,
            cancellation_failure,
            deferred_callback,
            false,
        );
    }
}

impl<B: ObservedBody> PendingCancellation<B> {
    fn new(body: B) -> Self {
        Self { body: Some(body) }
    }

    fn cancel(mut self) {
        if let Some(body) = self.body.take() {
            body.cancel();
        }
    }
}

impl<B: ObservedBody> Drop for PendingCancellation<B> {
    fn drop(&mut self) {
        if let Some(body) = self.body.take() {
            body.cancel();
        }
    }
}

fn combine_callback_failures(
    hook_failure: Option<PanicFailures>,
    observer_failure: Option<PanicFailures>,
) -> Option<PanicFailures> {
    match (hook_failure, observer_failure) {
        (Some(hook), Some(observer)) => {
            drop(hook);
            Some(observer)
        }
        (Some(hook), None) => Some(hook),
        (None, observer) => observer,
    }
}

/// Preserves chronological failure ownership across publication and release cleanup.
fn append_cleanup_failure(
    earlier: Option<PanicFailures>,
    later: Option<PanicFailures>,
) -> Option<PanicFailures> {
    match (earlier, later) {
        (Some(mut earlier), Some(later)) => {
            earlier.append(later);
            Some(earlier)
        }
        (Some(earlier), None) | (None, Some(earlier)) => Some(earlier),
        (None, None) => None,
    }
}

enum CallbackFailureReservation<'a> {
    None,
    Deferred(PanicFailures),
    Reserved(crate::pool_runtime::ReservedCallbackFailure<'a>),
    Secondary(PanicFailures),
}

fn reserve_callback_failure(
    runtime: &PoolRuntime,
    observer_failure: Option<PanicFailures>,
) -> CallbackFailureReservation<'_> {
    let Some(observer_failure) = observer_failure else {
        return CallbackFailureReservation::None;
    };

    if cleaning_task_after_failure(runtime) {
        return CallbackFailureReservation::Deferred(observer_failure);
    }

    match runtime.reserve_callback_failure(observer_failure) {
        Ok(reservation) => CallbackFailureReservation::Reserved(reservation),
        Err(observer_failure) => CallbackFailureReservation::Secondary(observer_failure),
    }
}

fn finish_callback_failure(
    runtime: &PoolRuntime,
    observer_publication: CallbackFailureReservation<'_>,
    hook_failure: Option<PanicFailures>,
) -> Option<PanicFailures> {
    match observer_publication {
        CallbackFailureReservation::None => publish_callback_failure(runtime, hook_failure),
        CallbackFailureReservation::Deferred(observer_failure) => {
            combine_callback_failures(hook_failure, Some(observer_failure))
        }
        CallbackFailureReservation::Reserved(reservation) => {
            reservation.finish(hook_failure);
            None
        }
        CallbackFailureReservation::Secondary(observer_failure) => publish_callback_failure(
            runtime,
            combine_callback_failures(hook_failure, Some(observer_failure)),
        ),
    }
}

fn publish_callback_failure(
    runtime: &PoolRuntime,
    callback_failure: Option<PanicFailures>,
) -> Option<PanicFailures> {
    if let Some(callback_failure) = callback_failure {
        if cleaning_task_after_failure(runtime) {
            Some(callback_failure)
        } else {
            runtime.fail(callback_failure);
            None
        }
    } else {
        None
    }
}

fn finish_cleanup_failures(
    runtime: Option<&PoolRuntime>,
    primary_cleanup: Option<PanicFailures>,
    secondary_cleanup: Option<PanicFailures>,
    deferred_callback: Option<PanicFailures>,
    suppress_resume: bool,
) {
    let mut cleanup_failure = match (primary_cleanup, secondary_cleanup) {
        (Some(mut primary), Some(secondary)) => {
            primary.append(secondary);
            Some(primary)
        }
        (Some(primary), None) | (None, Some(primary)) => Some(primary),
        (None, None) => None,
    };

    // An outer unwind still needs to retain first-failure ownership without allowing a secondary
    // panic to cross that unwind. Combine all cleanup failures in chronological order and publish
    // them through the runtime, containing any incidental publication panic at this outer boundary.
    if suppress_resume {
        if let Some(callback) = deferred_callback {
            if let Some(cleanup) = cleanup_failure.as_mut() {
                cleanup.append(callback);
            } else {
                cleanup_failure = Some(callback);
            }
        }
        if let (Some(runtime), Some(cleanup_failure)) = (runtime, cleanup_failure) {
            _ = panic::catch_unwind(AssertUnwindSafe(|| {
                runtime.fail_cleanup_hook(cleanup_failure);
            }));
        }
        return;
    }

    if let Some(cleanup_failure) = cleanup_failure {
        if let Some(callback) = deferred_callback {
            _ = runtime
                .expect("a deferred callback owns its publishing runtime")
                .fail_cleanup_hook(callback);
        }
        cleanup_failure.resume();
    } else if let Some(callback) = deferred_callback {
        callback.resume();
    }
}

/// Joined task body whose result is delivered only after terminal task hooks finish.
struct ObservedJoinedBody<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    task: F,
    sender: PooledSender<TaskResult<R>>,
}

impl<F, R> ObservedBody for ObservedJoinedBody<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    const KIND: TaskKind = TaskKind::Joined;
    type Completion = (PooledSender<TaskResult<R>>, TaskResult<R>);

    fn run(self) -> (TaskOutcome, Self::Completion) {
        let result = panic::catch_unwind(AssertUnwindSafe(self.task)).map_err(TaskError::panicked);
        let outcome = if result.is_ok() {
            TaskOutcome::Returned
        } else {
            TaskOutcome::Panicked
        };
        (outcome, (self.sender, result))
    }

    fn finish((sender, result): Self::Completion) {
        sender.send(result);
    }

    fn cancel(self) {
        cancel_joined_task(self.task, self.sender);
    }
}

/// Fire-and-forget task body with panic logging and outcome reporting.
struct ObservedFireAndForgetBody<F>
where
    F: FnOnce() + Send + 'static,
{
    task: F,
}

impl<F> ObservedBody for ObservedFireAndForgetBody<F>
where
    F: FnOnce() + Send + 'static,
{
    const KIND: TaskKind = TaskKind::FireAndForget;
    type Completion = Option<Box<dyn Any + Send + 'static>>;

    fn run(self) -> (TaskOutcome, Self::Completion) {
        match panic::catch_unwind(AssertUnwindSafe(self.task)) {
            Ok(()) => (TaskOutcome::Returned, None),
            Err(payload) => (TaskOutcome::Panicked, Some(payload)),
        }
    }

    fn finish(completion: Self::Completion) {
        if let Some(payload) = completion {
            // Log and discard the panic payload only after terminal task hooks finish so a
            // panicking payload destructor cannot skip `observer.finished` or `on_task(Finished)`.
            let message = extract_panic_message(&payload);
            error!(message, "fire-and-forget task panicked");
            discard_panic(payload);
        }
    }

    fn cancel(self) {
        drop(self.task);
    }
}

/// Task wrapper used only when per-task lifecycle hooks are active.
///
/// Emits `Started`, `Finished`, and `Cancelled` transitions around execution or cancellation.
/// Delivering joined results after terminal hooks gives awaiting callers a happens-before
/// guarantee that terminal hooks have already completed when `JoinHandle::await` returns.
#[pin_project(PinnedDrop)]
struct ObservedTask<B: ObservedBody, O: TaskExecutionObserver> {
    body: Option<B>,
    spawn_time: Instant,
    dispatch: Option<Arc<TaskDispatch>>,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    // Concrete observation state remains inline in the pool's task storage.
    observer: Option<O>,
    // Retains terminal delivery only while unwinding after body execution.
    pending_terminal: Option<PendingTerminal<B>>,
    // Set under the queue lock by `mark_admitted`; false if rejected before admission.
    admitted: bool,
}

impl<B: ObservedBody, O: TaskExecutionObserver> VicinalTask for ObservedTask<B, O> {
    // Omitting `call` leaves every observed-task join handle permanently unresolved because no
    // worker ever completes the task or drops its sender.
    #[cfg_attr(test, mutants::skip)]
    fn call(self: Pin<&mut Self>) {
        let this = self.project();

        if this.body.is_none() {
            return;
        }

        // Keep `body` intact across clock and scheduling-delay metric preparation so a panic
        // here lets `PinnedDrop` report cancellation and release the body, matching `TaskWrapper`.
        let scheduling_delay = CLOCK.with_borrow_mut(|clock| this.spawn_time.elapsed(clock));
        SCHEDULING_DELAY_MS.with(|event| event.observe_millis(scheduling_delay));

        // Bracketing order: flat `on_task(Started)` outer, per-task `observer.started()` inner,
        // holding the observer's worker-local guard on the stack across body execution.
        let dispatch = this
            .dispatch
            .as_deref()
            .expect("unexecuted observed task retains dispatch state");
        if let Some(hook) = dispatch.task_hook() {
            hook.notify_started(*this.group_id, *this.priority, B::KIND);
        }

        let mut guard = PendingTerminalGuard {
            slot: this.pending_terminal,
            pending: None,
        };
        let outcome;

        if O::HAS_OBSERVER {
            let observer = this
                .observer
                .as_mut()
                .expect("observer-bearing tasks retain concrete observer state");
            outcome = observer.run_started(
                WorkerEvent::new(dispatch.pool_name(), *this.group_id),
                || {
                    let start = CLOCK.with_borrow_mut(Clock::now);
                    let body = this
                        .body
                        .take()
                        .expect("body was checked to be present before execution");
                    let (outcome, completion) = body.run();
                    guard.set(completion, outcome);
                    let elapsed = CLOCK.with_borrow_mut(|clock| start.elapsed(clock));
                    EXECUTION_TIME_MS.with(|event| event.observe_millis(elapsed));
                    outcome
                },
            );
            this.observer
                .take()
                .expect("observer-bearing tasks consume their observer once")
                .finished(outcome.into());
        } else {
            let start = CLOCK.with_borrow_mut(Clock::now);
            let body = this
                .body
                .take()
                .expect("body was checked to be present before execution");
            let (body_outcome, completion) = body.run();
            guard.set(completion, body_outcome);
            let elapsed = CLOCK.with_borrow_mut(|clock| start.elapsed(clock));
            EXECUTION_TIME_MS.with(|event| event.observe_millis(elapsed));
            outcome = body_outcome;
        }

        guard.mark_finished_hook_done();
        if let Some(hook) = dispatch.task_hook() {
            hook.notify_finished(*this.group_id, *this.priority, B::KIND, outcome);
        }
        drop(this.dispatch.take());
        B::finish(guard.take_completion());
    }

    fn mark_admitted(self: Pin<&mut Self>) {
        *self.project().admitted = true;
    }
}

impl<B: ObservedBody, O: TaskExecutionObserver> TaskAdmissionTracking for ObservedTask<B, O> {
    const TRACK_ADMISSION: bool = true;
}

#[pinned_drop]
impl<B: ObservedBody, O: TaskExecutionObserver> PinnedDrop for ObservedTask<B, O> {
    fn drop(self: Pin<&mut Self>) {
        let suppress_resume = std::thread::panicking();
        let this = self.project();

        if this.pending_terminal.is_none() && this.body.is_none() && this.dispatch.is_none() {
            return;
        }

        if let Some(pending) = this.pending_terminal.take() {
            let dispatch = this.dispatch.as_deref();
            let observer_failure = if O::HAS_OBSERVER {
                this.observer
                    .take()
                    .and_then(|observer| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            observer.finished(pending.outcome.into());
                        }))
                        .err()
                    })
                    .map(PanicFailures::new)
            } else {
                None
            };
            if suppress_resume {
                let hook_failure = pending.finished_hook_pending.then(|| {
                    panic::catch_unwind(AssertUnwindSafe(|| {
                        if let Some(hook) = dispatch.and_then(TaskDispatch::task_hook) {
                            hook.notify_finished(
                                *this.group_id,
                                *this.priority,
                                B::KIND,
                                pending.outcome,
                            );
                        }
                    }))
                    .err()
                });
                let (dispatch_runtime, dispatch_failure) = release_dispatch_catching(this.dispatch);
                let completion_failure = panic::catch_unwind(AssertUnwindSafe(|| {
                    B::finish(pending.completion);
                }))
                .err();
                for failure in [
                    observer_failure,
                    hook_failure.flatten().map(PanicFailures::new),
                    dispatch_failure,
                    completion_failure.map(PanicFailures::new),
                ]
                .into_iter()
                .flatten()
                {
                    drop(failure);
                }
                drop(dispatch_runtime);
                return;
            }

            let (runtime, deferred_callback, publication_failure) =
                if let Some(observer_failure) = observer_failure {
                    let runtime = dispatch
                        .expect("observer completion failure retains dispatch state")
                        .runtime();
                    let observer_publication =
                        reserve_callback_failure(&runtime, Some(observer_failure));
                    let hook_failure = pending.finished_hook_pending.then(|| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            if let Some(hook) = dispatch.and_then(TaskDispatch::task_hook) {
                                hook.notify_finished(
                                    *this.group_id,
                                    *this.priority,
                                    B::KIND,
                                    pending.outcome,
                                );
                            }
                        }))
                        .err()
                        .map(PanicFailures::new)
                    });
                    let hook_failure = hook_failure.flatten();
                    match panic::catch_unwind(AssertUnwindSafe(|| {
                        finish_callback_failure(&runtime, observer_publication, hook_failure)
                    })) {
                        Ok(deferred) => (Some(runtime), deferred, None),
                        Err(payload) => (Some(runtime), None, Some(PanicFailures::new(payload))),
                    }
                } else {
                    let hook_failure = pending.finished_hook_pending.then(|| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            if let Some(hook) = dispatch.and_then(TaskDispatch::task_hook) {
                                hook.notify_finished(
                                    *this.group_id,
                                    *this.priority,
                                    B::KIND,
                                    pending.outcome,
                                );
                            }
                        }))
                        .err()
                        .map(PanicFailures::new)
                    });
                    let hook_failure = hook_failure.flatten();
                    let runtime = hook_failure
                        .as_ref()
                        .and_then(|_| dispatch.map(TaskDispatch::runtime));
                    let publication = runtime.as_deref().map(|runtime| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            publish_callback_failure(runtime, hook_failure)
                        }))
                    });
                    let (deferred, publication_failure) = match publication {
                        Some(Ok(deferred)) => (deferred, None),
                        Some(Err(payload)) => (None, Some(PanicFailures::new(payload))),
                        None => (None, None),
                    };
                    (runtime, deferred, publication_failure)
                };
            let (dispatch_runtime, dispatch_failure) = release_dispatch_catching(this.dispatch);
            let completion_failure = panic::catch_unwind(AssertUnwindSafe(|| {
                B::finish(pending.completion);
            }))
            .err()
            .map(PanicFailures::new);
            let runtime = runtime.or(dispatch_runtime);
            let cleanup_failure = append_cleanup_failure(publication_failure, dispatch_failure);
            finish_cleanup_failures(
                runtime.as_deref(),
                cleanup_failure,
                completion_failure,
                deferred_callback,
                suppress_resume,
            );
        }

        if let Some(body) = this.body.take() {
            if *this.admitted {
                let observer_failure = if O::HAS_OBSERVER {
                    this.observer.take().and_then(|observer| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            observer.finished(TaskObserverEnd::Cancelled);
                        }))
                        .err()
                        .map(PanicFailures::new)
                    })
                } else {
                    None
                };
                let body = PendingAdmittedCancellation::new(
                    this.dispatch
                        .take()
                        .expect("admitted cancellation transfers dispatch state once"),
                    body,
                    *this.group_id,
                    *this.priority,
                );
                body.finish(observer_failure, suppress_resume);
            } else {
                let body = PendingCancellation::<B>::new(body);
                let observer_failure = if O::HAS_OBSERVER {
                    this.observer.take().and_then(|observer| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            observer.finished(TaskObserverEnd::NotAdmitted);
                        }))
                        .err()
                        .map(PanicFailures::new)
                    })
                } else {
                    None
                };
                let callback_failure = combine_callback_failures(None, observer_failure);
                let runtime = callback_failure.as_ref().map(|_| {
                    this.dispatch
                        .as_deref()
                        .expect("callback cleanup retains dispatch state")
                        .runtime()
                });
                let (deferred_callback, publication_failure) =
                    match runtime.as_deref().map(|runtime| {
                        panic::catch_unwind(AssertUnwindSafe(|| {
                            publish_callback_failure(runtime, callback_failure)
                        }))
                    }) {
                        Some(Ok(deferred)) => (deferred, None),
                        Some(Err(payload)) => (None, Some(PanicFailures::new(payload))),
                        None => (None, None),
                    };
                let (dispatch_runtime, dispatch_failure) = release_dispatch_catching(this.dispatch);
                let cancellation_failure = panic::catch_unwind(AssertUnwindSafe(|| body.cancel()))
                    .err()
                    .map(PanicFailures::new);
                let cleanup_failure = append_cleanup_failure(publication_failure, dispatch_failure);
                let runtime = runtime.or(dispatch_runtime);
                finish_cleanup_failures(
                    runtime.as_deref(),
                    cleanup_failure,
                    cancellation_failure,
                    deferred_callback,
                    suppress_resume,
                );
            }
        } else if let Some(dispatch) = this.dispatch.take()
            && let Some(failure) = panic::catch_unwind(AssertUnwindSafe(|| drop(dispatch))).err()
        {
            panic::resume_unwind(failure);
        }
    }
}

/// Wraps a joined task with per-task lifecycle observation.
pub(crate) fn wrap_task_with_hooks<R, F>(
    task: F,
    sender: PooledSender<TaskResult<R>>,
    spawn_time: Instant,
    dispatch: Arc<TaskDispatch>,
    group_id: WorkerGroupId,
    priority: TaskPriority,
) -> impl VicinalTask + TaskAdmissionTracking
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    ObservedTask::<_, NoTaskObserver> {
        body: Some(ObservedJoinedBody { task, sender }),
        spawn_time,
        dispatch: Some(dispatch),
        group_id,
        priority,
        observer: None,
        pending_terminal: None,
        admitted: false,
    }
}

/// Wraps a fire-and-forget task with per-task lifecycle observation.
pub(crate) fn wrap_task_and_forget_with_hooks<F>(
    task: F,
    spawn_time: Instant,
    dispatch: Arc<TaskDispatch>,
    group_id: WorkerGroupId,
    priority: TaskPriority,
) -> impl VicinalTask + TaskAdmissionTracking
where
    F: FnOnce() + Send + 'static,
{
    ObservedTask::<_, NoTaskObserver> {
        body: Some(ObservedFireAndForgetBody { task }),
        spawn_time,
        dispatch: Some(dispatch),
        group_id,
        priority,
        observer: None,
        pending_terminal: None,
        admitted: false,
    }
}

/// Wraps a joined task with a caller-provided observer stored inline in pooled task storage.
pub(crate) fn wrap_task_with_observer<R, F, O>(
    task: F,
    sender: PooledSender<TaskResult<R>>,
    spawn_time: Instant,
    dispatch: Arc<TaskDispatch>,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    observer: O,
) -> impl VicinalTask + TaskAdmissionTracking
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
    O: TaskObserver,
{
    ObservedTask {
        body: Some(ObservedJoinedBody { task, sender }),
        spawn_time,
        dispatch: Some(dispatch),
        group_id,
        priority,
        observer: Some(InlineTaskObserver::new(observer)),
        pending_terminal: None,
        admitted: false,
    }
}

/// Wraps a fire-and-forget task with a caller-provided observer stored inline in pooled storage.
pub(crate) fn wrap_task_and_forget_with_observer<F, O>(
    task: F,
    spawn_time: Instant,
    dispatch: Arc<TaskDispatch>,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    observer: O,
) -> impl VicinalTask + TaskAdmissionTracking
where
    F: FnOnce() + Send + 'static,
    O: TaskObserver,
{
    ObservedTask {
        body: Some(ObservedFireAndForgetBody { task }),
        spawn_time,
        dispatch: Some(dispatch),
        group_id,
        priority,
        observer: Some(InlineTaskObserver::new(observer)),
        pending_terminal: None,
        admitted: false,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::hint::black_box;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

    use events_once::EventLake;
    use futures::FutureExt;
    use futures::executor::block_on;
    use plurality::MultiPool;

    use super::*;
    use crate::hooks::{PoolHooksConfig, TaskEvent, TaskEvents, TaskHookConfig, WorkerEvent};
    use crate::pool_inner::OnDrop;
    use crate::worker_policy::WorkerGroups;

    /// Makes capacity growth observable after live tasks fill an initial chunk.
    const TEST_CHUNK_SIZE: u32 = 2;

    /// Uses a meaningfully different task layout without making the test expensive.
    const LARGE_TASK_WORDS: usize = 8;

    /// The reuse test deliberately exercises unrelated allocation layouts.
    const EXPECTED_LAYOUT_COUNT: usize = 2;

    /// A compact task used to exercise one internal layout pool.
    struct SmallTask(u8);

    impl VicinalTask for SmallTask {
        fn call(self: Pin<&mut Self>) {
            _ = black_box(self.0);
        }
    }

    /// A larger task used to exercise an independent internal layout pool.
    struct LargeTask([u64; LARGE_TASK_WORDS]);

    impl VicinalTask for LargeTask {
        fn call(self: Pin<&mut Self>) {
            _ = black_box(self.0);
        }
    }

    fn alloc_test_task<T: VicinalTask>(pool: &MultiPool, task: T) -> ErasedTaskHandle {
        init_task(pool.alloc_uninit_box(), task)
    }

    #[test]
    fn released_task_slots_are_reused_per_layout() {
        let pool = MultiPool::builder().chunk_size(TEST_CHUNK_SIZE).build();
        let small_held = alloc_test_task(&pool, SmallTask(u8::default()));
        let small_released = alloc_test_task(&pool, SmallTask(u8::default()));
        let large_held = alloc_test_task(&pool, LargeTask([u64::default(); LARGE_TASK_WORDS]));
        let large_released = alloc_test_task(&pool, LargeTask([u64::default(); LARGE_TASK_WORDS]));

        assert_eq!(pool.layouts(), EXPECTED_LAYOUT_COUNT);
        assert_eq!(pool.capacity_of::<SmallTask>(), u64::from(TEST_CHUNK_SIZE));
        assert_eq!(pool.capacity_of::<LargeTask>(), u64::from(TEST_CHUNK_SIZE));

        drop((small_released, large_released));
        let small_replacement = alloc_test_task(&pool, SmallTask(u8::default()));
        let large_replacement =
            alloc_test_task(&pool, LargeTask([u64::default(); LARGE_TASK_WORDS]));

        assert_eq!(pool.capacity_of::<SmallTask>(), u64::from(TEST_CHUNK_SIZE));
        assert_eq!(pool.capacity_of::<LargeTask>(), u64::from(TEST_CHUNK_SIZE));

        drop((small_held, small_replacement, large_held, large_replacement));
        assert!(pool.is_empty());
    }

    #[test]
    fn wrap_task_sends_return_value() {
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<i32>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task(|| 42, sender, spawn_time);
        Box::pin(wrapped).as_mut().call();

        let result = block_on(receiver).unwrap();
        assert_eq!(result.unwrap(), 42);
    }

    #[test]
    fn unexecuted_task_returns_original_body() {
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<String>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);
        let capture = String::from("owned task capture");

        drop(wrap_task(move || capture, sender, spawn_time));

        let error = receiver.now_or_never().unwrap().unwrap().unwrap_err();

        assert!(error.is_cancel());
        assert_eq!(error.into_body().unwrap()(), "owned task capture");
    }

    #[test]
    fn shutdown_keeps_inflight_dispatch_alive_until_task_rejection() {
        struct PanickingHookCapture;

        impl Drop for PanickingHookCapture {
            fn drop(&mut self) {
                panic!("hook capture destructor");
            }
        }

        let capture = PanickingHookCapture;
        let callback: Arc<dyn Fn(TaskEvent<'_>) + Send + Sync> =
            Arc::new(move |_: TaskEvent<'_>| {
                _ = &capture;
            });
        let hook = AssertUnwindSafe(callback);
        let runtime = PoolRuntime::new(
            0,
            "not-admitted-cleanup".to_owned(),
            None,
            PoolHooksConfig {
                task: TaskHookConfig::new(TaskEvents::FINISHED, hook),
                ..PoolHooksConfig::default()
            },
        );
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("not-admitted-cleanup");

        let body_dropped = Arc::new(AtomicBool::new(false));
        let body = OnDrop(Some(Box::new({
            let body_dropped = Arc::clone(&body_dropped);
            move || body_dropped.store(true, Ordering::Release)
        })));
        let task = {
            move || {
                _ = &body;
            }
        };
        let wrapped = wrap_task_and_forget_with_hooks(
            task,
            CLOCK.with_borrow_mut(Clock::now),
            group.retain_task_dispatch(&runtime),
            group.id(),
            TaskPriority::Regular,
        );

        runtime.release_hooks();
        let payload = panic::catch_unwind(AssertUnwindSafe(|| drop(wrapped))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"hook capture destructor")
        );
        assert!(body_dropped.load(Ordering::Acquire));
        assert!(!runtime.is_poisoned());
    }

    #[test]
    fn final_dispatch_destructor_failure_preserves_joined_result() {
        struct PanickingHookCapture;

        impl Drop for PanickingHookCapture {
            fn drop(&mut self) {
                panic!("final dispatch capture destructor");
            }
        }

        let capture = PanickingHookCapture;
        let runtime = PoolRuntime::new(
            0,
            "final-dispatch-drop".to_owned(),
            None,
            PoolHooksConfig {
                task: TaskHookConfig::new(
                    TaskEvents::FINISHED,
                    AssertUnwindSafe(Arc::new(move |_| {
                        _ = &capture;
                    })),
                ),
                ..PoolHooksConfig::default()
            },
        );
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("final-dispatch-drop");
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<i32>>();
        let wrapped = wrap_task_with_hooks(
            || 42,
            sender,
            CLOCK.with_borrow_mut(Clock::now),
            group.retain_task_dispatch(&runtime),
            group.id(),
            TaskPriority::Regular,
        );

        // Releasing group and registry ownership leaves the task as the final TaskDispatch owner.
        runtime.release_hooks();
        let payload = panic::catch_unwind(AssertUnwindSafe(|| {
            Box::pin(wrapped).as_mut().call();
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"final dispatch capture destructor")
        );

        // The computed result remains available before the worker-level owner publishes failure.
        let result = block_on(receiver).unwrap();
        assert_eq!(result.unwrap(), 42);
        assert!(runtime.fail(PanicFailures::new(payload)));
        assert_eq!(
            runtime
                .take_failure()
                .unwrap()
                .primary()
                .downcast_ref::<&str>(),
            Some(&"final dispatch capture destructor")
        );
    }

    #[test]
    fn terminal_callback_failure_survives_separate_capture_destructor_panic() {
        struct TestBody;

        impl ObservedBody for TestBody {
            const KIND: TaskKind = TaskKind::FireAndForget;
            type Completion = Arc<AtomicBool>;

            fn run(self) -> (TaskOutcome, Self::Completion) {
                unreachable!("the fixture prepares terminal state directly");
            }

            fn finish(completion: Self::Completion) {
                completion.store(true, Ordering::Release);
            }

            fn cancel(self) {
                unreachable!("the fixture executes terminal completion");
            }
        }

        struct PanickingHookCapture;

        impl Drop for PanickingHookCapture {
            fn drop(&mut self) {
                panic!("terminal hook capture destructor");
            }
        }

        let capture = PanickingHookCapture;
        let callback: Arc<dyn Fn(TaskEvent<'_>) + Send + Sync> =
            Arc::new(move |_: TaskEvent<'_>| -> () {
                _ = &capture;
                panic!("terminal callback");
            });
        let hook = AssertUnwindSafe(callback);
        let runtime = PoolRuntime::new(
            0,
            "terminal-cleanup".to_owned(),
            None,
            PoolHooksConfig {
                task: TaskHookConfig::new(TaskEvents::FINISHED, hook),
                ..PoolHooksConfig::default()
            },
        );
        let completed = Arc::new(AtomicBool::new(false));
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("terminal-cleanup");
        let task = ObservedTask::<TestBody, NoTaskObserver> {
            body: None,
            spawn_time: CLOCK.with_borrow_mut(Clock::now),
            dispatch: Some(group.retain_task_dispatch(&runtime)),
            group_id: group.id(),
            priority: TaskPriority::Regular,
            observer: None,
            pending_terminal: Some(PendingTerminal::new(
                Arc::clone(&completed),
                TaskOutcome::Returned,
            )),
            admitted: true,
        };

        drop(task);
        let payload =
            panic::catch_unwind(AssertUnwindSafe(|| runtime.release_hooks())).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"terminal hook capture destructor")
        );
        assert!(completed.load(Ordering::Acquire));
        let failure = runtime
            .take_failure()
            .expect("callback panic poisons independently of capture destruction");
        assert_eq!(
            failure.primary().downcast_ref::<&str>(),
            Some(&"terminal callback")
        );
    }

    #[test]
    fn cancellation_releases_final_hook_before_resuming_body_destructor() {
        struct PanickingCancel;

        impl Drop for PanickingCancel {
            fn drop(&mut self) {
                panic!("cancellation body destructor");
            }
        }

        impl ObservedBody for PanickingCancel {
            const KIND: TaskKind = TaskKind::FireAndForget;
            type Completion = ();

            fn run(self) -> (TaskOutcome, Self::Completion) {
                unreachable!("the fixture cancels without execution");
            }

            fn finish(_completion: Self::Completion) {}

            fn cancel(self) {}
        }

        struct PanickingHookCapture;

        impl Drop for PanickingHookCapture {
            fn drop(&mut self) {
                panic!("final hook capture destructor");
            }
        }

        let capture = PanickingHookCapture;
        let cancelled_calls = Arc::new(AtomicUsize::new(0));
        let cancelled_calls_for_hook = Arc::clone(&cancelled_calls);
        let runtime = PoolRuntime::new(
            0,
            "cancellation-release-order".to_owned(),
            None,
            PoolHooksConfig {
                task: TaskHookConfig::new(
                    TaskEvents::CANCELLED,
                    AssertUnwindSafe(Arc::new(move |_| {
                        _ = &capture;
                        cancelled_calls_for_hook.fetch_add(1, Ordering::Release);
                    })),
                ),
                ..PoolHooksConfig::default()
            },
        );
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("cancellation-release-order");
        let cancellation = PendingAdmittedCancellation::new(
            group.retain_task_dispatch(&runtime),
            PanickingCancel,
            group.id(),
            TaskPriority::Regular,
        );

        runtime.release_hooks();
        let payload =
            panic::catch_unwind(AssertUnwindSafe(|| cancellation.finish(None, false))).unwrap_err();

        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"final hook capture destructor")
        );
        assert_eq!(cancelled_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn reentrant_cleanup_failure_is_scoped_to_its_pool() {
        struct CrossPoolDrop(Arc<PoolRuntime>, Arc<AtomicBool>);

        impl Drop for CrossPoolDrop {
            fn drop(&mut self) {
                let deferred = publish_callback_failure(
                    &self.0,
                    Some(PanicFailures::new(Box::new("other pool callback"))),
                );
                self.1.store(deferred.is_none(), Ordering::Release);
            }
        }

        let first = PoolRuntime::new(
            0,
            "first-cleanup".to_owned(),
            None,
            PoolHooksConfig::default(),
        );
        let second = PoolRuntime::new(
            1,
            "second-cleanup".to_owned(),
            None,
            PoolHooksConfig::default(),
        );
        let published = Arc::new(AtomicBool::new(false));

        assert!(
            crate::discard_task_after_failure(
                Some(&first),
                CrossPoolDrop(Arc::clone(&second), Arc::clone(&published)),
            )
            .is_none()
        );
        assert!(published.load(Ordering::Acquire));
        assert!(!first.is_poisoned());
        assert!(second.is_poisoned());
        assert_eq!(
            second
                .take_failure()
                .unwrap()
                .primary()
                .downcast_ref::<&str>(),
            Some(&"other pool callback")
        );
    }

    #[test]
    fn nested_reentry_preserves_outer_pool_cleanup_membership() {
        let first = PoolRuntime::new(
            0,
            "outer-cleanup".to_owned(),
            None,
            PoolHooksConfig::default(),
        );
        let second = PoolRuntime::new(
            1,
            "inner-cleanup".to_owned(),
            None,
            PoolHooksConfig::default(),
        );

        crate::with_task_failure_cleanup(&first, || {
            crate::with_task_failure_cleanup(&second, || {
                let outer = publish_callback_failure(
                    &first,
                    Some(PanicFailures::new(Box::new("outer callback during inner"))),
                );
                let deferred = outer.expect("pool A remains an active cleanup scope");
                assert_eq!(
                    deferred.primary().downcast_ref::<&str>(),
                    Some(&"outer callback during inner")
                );
                assert!(!first.is_poisoned());

                assert!(
                    publish_callback_failure(
                        &second,
                        Some(PanicFailures::new(Box::new("inner pool callback"))),
                    )
                    .is_some()
                );
            });
        });
        assert!(!cleaning_task_after_failure(&first));
        assert!(!cleaning_task_after_failure(&second));
    }

    #[test]
    fn observer_failure_from_deferred_drop_branch_remains_routable() {
        struct EmptyBody;

        impl ObservedBody for EmptyBody {
            const KIND: TaskKind = TaskKind::FireAndForget;
            type Completion = ();

            fn run(self) -> (TaskOutcome, Self::Completion) {
                unreachable!("the fixture reconstructs the post-body drop state");
            }

            fn finish(_completion: Self::Completion) {}

            fn cancel(self) {
                unreachable!("the fixture reconstructs the executed drop state");
            }
        }

        struct PanickingFinishedObserver;

        impl TaskExecutionObserver for PanickingFinishedObserver {
            const HAS_OBSERVER: bool = true;

            fn run_started<R>(&mut self, _worker: WorkerEvent<'_>, _body: impl FnOnce() -> R) -> R {
                unreachable!("the fixture only needs terminal observation");
            }

            fn finished(self, outcome: TaskObserverEnd) {
                assert_eq!(outcome, TaskObserverEnd::Returned);
                panic!("deferred terminal observer");
            }
        }

        let runtime = PoolRuntime::new(
            2,
            "deferred-terminal".to_owned(),
            None,
            PoolHooksConfig::default(),
        );
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("deferred-terminal");
        let task = ObservedTask::<EmptyBody, PanickingFinishedObserver> {
            body: None,
            spawn_time: CLOCK.with_borrow_mut(Clock::now),
            dispatch: Some(group.retain_task_dispatch(&runtime)),
            group_id: group.id(),
            priority: TaskPriority::Regular,
            observer: Some(PanickingFinishedObserver),
            pending_terminal: Some(PendingTerminal::new((), TaskOutcome::Returned)),
            admitted: true,
        };
        assert!(runtime.fail(PanicFailures::new(Box::new("original worker failure"))));

        let cleanup = crate::discard_task_after_failure(Some(&runtime), task)
            .expect("the deferred callback panic reaches the cleanup owner");
        assert_eq!(
            cleanup.primary().downcast_ref::<&str>(),
            Some(&"deferred terminal observer")
        );
        _ = runtime.fail_task_cleanup(cleanup, true);
        assert_eq!(
            extract_panic_message(runtime.take_failure().unwrap().primary()),
            "original worker failure"
        );
    }

    #[test]
    fn cancellation_retains_captures_until_result_is_dropped() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let capture = OnDrop(Some(Box::new({
            let dropped = Arc::clone(&dropped);
            move || {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        })));
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<()>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        drop(wrap_task(move || drop(capture), sender, spawn_time));
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        let error = receiver.now_or_never().unwrap().unwrap().unwrap_err();
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        drop(error);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn dropping_receiver_does_not_cancel_execution() {
        let executed = Arc::new(AtomicBool::new(false));
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<()>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);
        let wrapped = wrap_task(
            {
                let executed = Arc::clone(&executed);
                move || executed.store(true, Ordering::Relaxed)
            },
            sender,
            spawn_time,
        );

        drop(receiver);
        Box::pin(wrapped).as_mut().call();

        assert!(executed.load(Ordering::Relaxed));
    }

    #[test]
    fn wrap_task_captures_panic() {
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<()>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task(
            || {
                panic!("test panic");
            },
            sender,
            spawn_time,
        );
        Box::pin(wrapped).as_mut().call();

        let result = block_on(receiver).unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn wrap_task_captures_panic_with_payload() {
        let lake = EventLake::new();
        let (sender, receiver) = lake.rent::<TaskResult<()>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task(
            || {
                panic!("specific message");
            },
            sender,
            spawn_time,
        );
        Box::pin(wrapped).as_mut().call();

        let result = block_on(receiver).unwrap();
        let panic_payload = result.unwrap_err().into_panic().unwrap();

        // The panic payload should contain our message.
        let message = panic_payload
            .downcast_ref::<&str>()
            .copied()
            .unwrap_or("unknown");
        assert_eq!(message, "specific message");
    }

    #[test]
    fn call_only_executes_once() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let lake = EventLake::new();
        let (sender, _receiver) = lake.rent::<TaskResult<()>>();
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task(
            || {
                COUNTER.fetch_add(1, Ordering::Relaxed);
            },
            sender,
            spawn_time,
        );

        let mut pinned = Box::pin(wrapped);
        pinned.as_mut().call();
        pinned.as_mut().call(); // Second call should be a no-op.

        assert_eq!(COUNTER.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn wrap_task_and_forget_executes() {
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task_and_forget(
            || {
                COUNTER.fetch_add(1, Ordering::Relaxed);
            },
            spawn_time,
        );

        Box::pin(wrapped).as_mut().call();

        assert_eq!(COUNTER.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn wrap_task_and_forget_catches_panic_str() {
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task_and_forget(
            || {
                panic!("test panic str");
            },
            spawn_time,
        );

        // The panic should be caught and logged, not propagated.
        Box::pin(wrapped).as_mut().call();
    }

    #[test]
    fn wrap_task_and_forget_catches_panic_string() {
        let spawn_time = CLOCK.with_borrow_mut(Clock::now);

        let wrapped = wrap_task_and_forget(
            || {
                panic!("{}", "test panic String".to_string());
            },
            spawn_time,
        );

        // The panic should be caught and logged, not propagated.
        Box::pin(wrapped).as_mut().call();
    }
}

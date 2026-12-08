//! Task representation and observation wrappers.

use std::any::Any;
use std::mem::MaybeUninit;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;

use events_once::{EventLake, PooledReceiver, PooledSender};
use fast_time::{Clock, Instant};
use pin_project::{pin_project, pinned_drop};
use plurality::{Box as PoolBox, MultiPool, coerce};
use tracing::error;

use crate::hooks::{
    ErasedTaskObserverHandle, TaskAllocation, TaskCompletion, TaskObserverFactory,
    TaskObserverHook, WorkerEvent,
};
use crate::metrics::{CLOCK, EXECUTION_TIME_MS, SCHEDULING_DELAY_MS};
use crate::{PanicFailures, PoolRuntime, TaskError, discard_panic, extract_panic_message};

thread_local! {
    /// Per-submitting-thread heterogeneous pool for task and observer allocations.
    ///
    /// Eliminates cross-thread allocation contention; handles returned by `MultiPool`
    /// free lock-free from any worker thread and retain pool chunks via atomic refcounting
    /// if the submitting thread exits before its tasks finish.
    static TASK_POOL: MultiPool = MultiPool::new();

    /// Per-submitting-thread heterogeneous pool for joined-task result channels.
    ///
    /// Separating submitting threads avoids contention on the lake's allocation lock. Rented
    /// endpoints retain their plurality storage after this thread exits and the lake is destroyed.
    static RESULT_EVENT_LAKE: EventLake = EventLake::new();
}

pub(crate) const TASK_LOG_TARGET: &str = module_path!();

/// Rents one joined-task result channel from the current thread's reusable event storage.
pub(crate) fn rent_result_channel<T: Send + 'static>() -> (PooledSender<T>, PooledReceiver<T>) {
    RESULT_EVENT_LAKE
        .try_with(EventLake::rent)
        .unwrap_or_else(|_| EventLake::new().rent())
}

/// Runs one allocation operation against the current thread's reusable task storage.
pub(crate) fn with_task_pool<R>(f: impl FnOnce(&MultiPool) -> R) -> R {
    let mut f = Some(f);
    TASK_POOL
        .try_with(|pool| f.take().expect("closure runs once when TLS is available")(pool))
        .unwrap_or_else(|_| {
            f.take()
                .expect("closure runs once on TLS AccessError fallback")(
                &MultiPool::new()
            )
        })
}

/// Allocates reusable uninitialized storage on the submitting thread.
pub(crate) fn alloc_uninit_task_slot<T>() -> UninitTaskHandle<T> {
    with_task_pool(MultiPool::alloc_uninit_box)
}

/// Reports live pooled allocations retained by the current thread's task pool.
#[cfg(test)]
pub(crate) fn current_thread_task_pool_len() -> u64 {
    TASK_POOL.with(MultiPool::len)
}

pub(crate) struct TaskDispatch {
    pool_name: Arc<str>,
    factory: TaskObserverHook,
}

impl TaskDispatch {
    pub(crate) fn new(pool_name: Arc<str>, factory: TaskObserverHook) -> Self {
        Self { pool_name, factory }
    }

    pub(crate) fn pool_name(&self) -> &str {
        &self.pool_name
    }
    pub(crate) fn factory(&self) -> &dyn TaskObserverFactory {
        &*self.factory.0
    }
}

pub(crate) trait VicinalTask: Send + 'static {
    fn call(self: Pin<&mut Self>, worker: WorkerEvent<'_>, runtime: &PoolRuntime);
    fn cancel(self: Pin<&mut Self>, _runtime: &PoolRuntime) {}
    fn mark_admitted(self: Pin<&mut Self>) {}
}

pub(crate) trait TaskAdmissionTracking {
    const TRACK_ADMISSION: bool;
}

pub(crate) type ErasedTaskHandle = PoolBox<dyn VicinalTask>;
pub(crate) type UninitTaskHandle<T> = PoolBox<MaybeUninit<T>>;
pub(crate) type TaskResult<R> = Result<R, TaskError<R>>;

pub(crate) fn init_task<T: VicinalTask>(
    mut handle: UninitTaskHandle<T>,
    task: T,
) -> ErasedTaskHandle {
    {
        let slot = handle.as_pin_mut();
        // SAFETY: This uniquely owned slot is freshly reserved and has not been initialized.
        // Writing T establishes the value before any pinned access observes it.
        let slot = unsafe { Pin::get_unchecked_mut(slot) };
        slot.write(task);
    }
    // SAFETY: The immediately preceding write initialized this exact slot.
    let handle = unsafe { handle.assume_init() };
    PoolBox::unsize(handle, coerce!(dyn VicinalTask))
}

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
    #[cfg_attr(test, mutants::skip)]
    fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {
        let this = self.project();
        if this.task.is_none() {
            return;
        }
        let start = CLOCK.with_borrow_mut(Clock::now);
        let delay = start.saturating_duration_since(*this.spawn_time);
        SCHEDULING_DELAY_MS.with(|event| event.observe_millis(delay));
        let task = this
            .task
            .take()
            .expect("fallible metrics preserve the task until execution");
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
    #[cfg_attr(test, mutants::skip)]
    fn run(mut self) {
        let (task, sender) = self
            .pending
            .take()
            .expect("joined execution consumes one body");
        sender.send(panic::catch_unwind(AssertUnwindSafe(task)).map_err(TaskError::panicked));
    }
}

impl<F, R> Drop for JoinedTask<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    fn drop(&mut self) {
        if let Some((task, sender)) = self.pending.take() {
            cancel_joined_task(task, sender);
        }
    }
}

pub(crate) fn cancel_joined_task<R, F>(task: F, sender: PooledSender<TaskResult<R>>)
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    sender.send(Err(TaskError::cancelled(task)));
}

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

pub(crate) fn wrap_task_and_forget<F>(
    task: F,
    spawn_time: Instant,
) -> impl VicinalTask + TaskAdmissionTracking
where
    F: FnOnce() + Send + 'static,
{
    TaskWrapper::new(
        move || {
            if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(task)) {
                let message = extract_panic_message(&payload);
                error!(message, "fire-and-forget task panicked");
                discard_panic(payload);
            }
        },
        spawn_time,
    )
}

trait ObservedBody: Send + 'static {
    type Completion: Send;
    fn run(self) -> (TaskCompletion, Self::Completion);
    fn finish(completion: Self::Completion);
    fn cancel(self);
}

struct ObservedJoinedBody<F, R: Send + 'static> {
    task: F,
    sender: PooledSender<TaskResult<R>>,
}

impl<F, R> ObservedBody for ObservedJoinedBody<F, R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    type Completion = (PooledSender<TaskResult<R>>, TaskResult<R>);
    fn run(self) -> (TaskCompletion, Self::Completion) {
        let result = panic::catch_unwind(AssertUnwindSafe(self.task)).map_err(TaskError::panicked);
        let completion = if result.is_ok() {
            TaskCompletion::Returned
        } else {
            TaskCompletion::Panicked
        };
        (completion, (self.sender, result))
    }
    fn finish((sender, result): Self::Completion) {
        sender.send(result);
    }
    fn cancel(self) {
        cancel_joined_task(self.task, self.sender);
    }
}

struct ObservedForgetBody<F> {
    task: F,
}

impl<F> ObservedBody for ObservedForgetBody<F>
where
    F: FnOnce() + Send + 'static,
{
    type Completion = Option<Box<dyn Any + Send>>;
    fn run(self) -> (TaskCompletion, Self::Completion) {
        match panic::catch_unwind(AssertUnwindSafe(self.task)) {
            Ok(()) => (TaskCompletion::Returned, None),
            Err(payload) => (TaskCompletion::Panicked, Some(payload)),
        }
    }
    fn finish(completion: Self::Completion) {
        if let Some(payload) = completion {
            let message = extract_panic_message(&payload);
            error!(message, "fire-and-forget task panicked");
            discard_panic(payload);
        }
    }
    fn cancel(self) {
        drop(self.task);
    }
}

struct PendingTerminal<B: ObservedBody> {
    completion: Option<B::Completion>,
    outcome: TaskCompletion,
}

impl<B: ObservedBody> PendingTerminal<B> {
    fn new(completion: B::Completion, outcome: TaskCompletion) -> Self {
        Self {
            completion: Some(completion),
            outcome,
        }
    }
    fn finish(mut self) {
        if let Some(completion) = self.completion.take() {
            B::finish(completion);
        }
    }
}

impl<B: ObservedBody> Drop for PendingTerminal<B> {
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            B::finish(completion);
        }
    }
}

struct PendingCancellation<B: ObservedBody> {
    body: Option<B>,
}

impl<B: ObservedBody> PendingCancellation<B> {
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

#[pin_project(PinnedDrop)]
struct ObservedTask<B: ObservedBody> {
    body: Option<B>,
    spawn_time: Instant,
    observer: Option<ErasedTaskObserverHandle>,
    pending_terminal: Option<PendingTerminal<B>>,
    admitted: bool,
}

impl<B: ObservedBody> VicinalTask for ObservedTask<B> {
    #[cfg_attr(test, mutants::skip)]
    fn call(self: Pin<&mut Self>, worker: WorkerEvent<'_>, runtime: &PoolRuntime) {
        let this = self.project();
        if this.body.is_none() {
            return;
        }
        let mut cleanup = ObservedTaskCleanup::new(
            this.body,
            this.observer,
            this.pending_terminal,
            *this.admitted,
            runtime,
        );
        let start = CLOCK.with_borrow_mut(Clock::now);
        let delay = start.saturating_duration_since(*this.spawn_time);
        SCHEDULING_DELAY_MS.with(|event| event.observe_millis(delay));
        cleanup.run_started(worker, start);
        cleanup.finish_terminal();
        cleanup.disarm();
    }

    fn cancel(self: Pin<&mut Self>, runtime: &PoolRuntime) {
        let this = self.project();
        cancel_observed_task(
            this.body,
            this.observer,
            this.pending_terminal,
            *this.admitted,
            runtime,
        );
    }

    fn mark_admitted(self: Pin<&mut Self>) {
        *self.project().admitted = true;
    }
}

impl<B: ObservedBody> TaskAdmissionTracking for ObservedTask<B> {
    const TRACK_ADMISSION: bool = true;
}

#[pinned_drop]
impl<B: ObservedBody> PinnedDrop for ObservedTask<B> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if let Some(pending) = this.pending_terminal.take() {
            if let Some(observer) = this.observer.as_mut() {
                observer.as_pin_mut().completed(pending.outcome);
            }
            pending.finish();
            drop(this.observer.take());
            return;
        }
        if let Some(body) = this.body.take() {
            let cancellation = PendingCancellation { body: Some(body) };
            if let Some(observer) = this.observer.as_mut() {
                let outcome = if *this.admitted {
                    TaskCompletion::Cancelled
                } else {
                    TaskCompletion::NotAdmitted
                };
                observer.as_pin_mut().completed(outcome);
            }
            cancellation.cancel();
        }
        drop(this.observer.take());
    }
}

/// Preserves observed-task cleanup while an observer callback or guard unwinds.
struct ObservedTaskCleanup<'a, B: ObservedBody> {
    body: &'a mut Option<B>,
    observer: &'a mut Option<ErasedTaskObserverHandle>,
    pending_terminal: &'a mut Option<PendingTerminal<B>>,
    admitted: bool,
    runtime: &'a PoolRuntime,
    armed: bool,
}

impl<'a, B: ObservedBody> ObservedTaskCleanup<'a, B> {
    fn new(
        body: &'a mut Option<B>,
        observer: &'a mut Option<ErasedTaskObserverHandle>,
        pending_terminal: &'a mut Option<PendingTerminal<B>>,
        admitted: bool,
        runtime: &'a PoolRuntime,
    ) -> Self {
        Self {
            body,
            observer,
            pending_terminal,
            admitted,
            runtime,
            armed: true,
        }
    }

    fn run_started(&mut self, worker: WorkerEvent<'_>, start: Instant) {
        let observer = self
            .observer
            .as_mut()
            .expect("observed execution retains an observer");
        observer.as_pin_mut().run_started(worker, &mut || {
            let body = self
                .body
                .take()
                .expect("observed execution consumes one body");
            let (outcome, completion) = body.run();
            *self.pending_terminal = Some(PendingTerminal::new(completion, outcome));
            let elapsed = CLOCK.with_borrow_mut(|clock| start.elapsed(clock));
            EXECUTION_TIME_MS.with(|event| event.observe_millis(elapsed));
        });
    }

    fn finish_terminal(&mut self) {
        let pending = self
            .pending_terminal
            .take()
            .expect("body completion is installed before guard drop");
        complete_observed_task(
            self.observer,
            pending.outcome,
            || pending.finish(),
            self.runtime,
        );
        drop(self.observer.take());
    }

    fn disarm(&mut self) {
        self.armed = false;
        drop(self.observer.take());
    }
}

impl<B: ObservedBody> Drop for ObservedTaskCleanup<'_, B> {
    fn drop(&mut self) {
        if self.armed {
            cancel_observed_task(
                self.body,
                self.observer,
                self.pending_terminal,
                self.admitted,
                self.runtime,
            );
        }
    }
}

fn cancel_observed_task<B: ObservedBody>(
    body: &mut Option<B>,
    observer: &mut Option<ErasedTaskObserverHandle>,
    pending_terminal: &mut Option<PendingTerminal<B>>,
    admitted: bool,
    runtime: &PoolRuntime,
) {
    if let Some(pending) = pending_terminal.take() {
        complete_observed_task(observer, pending.outcome, || pending.finish(), runtime);
    } else if let Some(body) = body.take() {
        let cancellation = PendingCancellation { body: Some(body) };
        let outcome = if admitted {
            TaskCompletion::Cancelled
        } else {
            TaskCompletion::NotAdmitted
        };
        complete_observed_task(observer, outcome, || cancellation.cancel(), runtime);
    }
    drop(observer.take());
}

fn complete_observed_task(
    observer: &mut Option<ErasedTaskObserverHandle>,
    outcome: TaskCompletion,
    finish: impl FnOnce(),
    runtime: &PoolRuntime,
) {
    let reserved = observer.as_mut().and_then(|observer| {
        let failure = panic::catch_unwind(AssertUnwindSafe(|| {
            observer.as_pin_mut().completed(outcome);
        }))
        .err()
        .map(PanicFailures::new)?;
        match runtime.reserve_callback_failure(failure) {
            Ok(reserved) => Some(reserved),
            Err(secondary) => {
                runtime.fail(secondary);
                None
            }
        }
    });
    let finish_failure = panic::catch_unwind(AssertUnwindSafe(finish))
        .err()
        .map(PanicFailures::new);
    if let Some(reserved) = reserved {
        reserved.finish(finish_failure);
    } else if let Some(finish_failure) = finish_failure {
        runtime.fail(finish_failure);
    }
}

pub(crate) struct JoinedReservation<'a, R: Send + 'static, F: FnOnce() -> R + Send + 'static> {
    body: &'a mut Option<F>,
    sender: Option<PooledSender<TaskResult<R>>>,
    spawn_time: Instant,
    slot: Option<UninitTaskHandle<ObservedTask<ObservedJoinedBody<F, R>>>>,
    handle: Option<ErasedTaskHandle>,
}

impl<'a, R, F> JoinedReservation<'a, R, F>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    pub(crate) fn new(
        body: &'a mut Option<F>,
        sender: PooledSender<TaskResult<R>>,
        spawn_time: Instant,
    ) -> Self {
        Self {
            body,
            sender: Some(sender),
            spawn_time,
            slot: None,
            handle: None,
        }
    }
    pub(crate) fn into_handle(mut self) -> ErasedTaskHandle {
        self.handle
            .take()
            .expect("allocation initializes the joined task")
    }
}

impl<R, F> TaskAllocation for JoinedReservation<'_, R, F>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    fn reserve(&mut self, pool: &MultiPool) {
        self.slot = Some(pool.alloc_uninit_box());
    }

    fn initialize(&mut self, observer: ErasedTaskObserverHandle) {
        let task = ObservedTask {
            body: Some(ObservedJoinedBody {
                task: self
                    .body
                    .take()
                    .expect("successful factory invocation releases the body"),
                sender: self
                    .sender
                    .take()
                    .expect("joined reservation owns one sender"),
            }),
            spawn_time: self.spawn_time,
            observer: Some(observer),
            pending_terminal: None,
            admitted: false,
        };
        self.handle = Some(init_task(
            self.slot.take().expect("allocation reserves one task slot"),
            task,
        ));
    }
}

pub(crate) struct ForgetReservation<'a, F: FnOnce() + Send + 'static> {
    body: &'a mut Option<F>,
    spawn_time: Instant,
    slot: Option<UninitTaskHandle<ObservedTask<ObservedForgetBody<F>>>>,
    handle: Option<ErasedTaskHandle>,
}

impl<'a, F: FnOnce() + Send + 'static> ForgetReservation<'a, F> {
    pub(crate) fn new(body: &'a mut Option<F>, spawn_time: Instant) -> Self {
        Self {
            body,
            spawn_time,
            slot: None,
            handle: None,
        }
    }
    pub(crate) fn into_handle(mut self) -> ErasedTaskHandle {
        self.handle
            .take()
            .expect("allocation initializes the fire-and-forget task")
    }
}

impl<F: FnOnce() + Send + 'static> TaskAllocation for ForgetReservation<'_, F> {
    fn reserve(&mut self, pool: &MultiPool) {
        self.slot = Some(pool.alloc_uninit_box());
    }

    fn initialize(&mut self, observer: ErasedTaskObserverHandle) {
        let task = ObservedTask {
            body: Some(ObservedForgetBody {
                task: self
                    .body
                    .take()
                    .expect("successful factory invocation releases the body"),
            }),
            spawn_time: self.spawn_time,
            observer: Some(observer),
            pending_terminal: None,
            admitted: false,
        };
        self.handle = Some(init_task(
            self.slot.take().expect("allocation reserves one task slot"),
            task,
        ));
    }
}

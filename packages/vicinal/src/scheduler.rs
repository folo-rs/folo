//! Scheduler for spawning tasks on the worker pool.

use std::any::type_name;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread;

use events_once::{PooledReceiver, PooledSender};
use tracing::trace;

use crate::hooks::{InlineTaskObserver, TaskKind, TaskObserver, TaskObserverEnd, TaskPriority};
use crate::metrics::CLOCK;
use crate::pool_inner::{AdmissionOutcome, POOL_LOG_TARGET, SubmissionFailure};
use crate::worker_policy::WorkerGroupId;
use crate::{
    ErasedTaskHandle, JoinHandle, NEVER_POISONED, PanicFailures, PoolInner, PoolRuntime,
    TaskAdmissionTracking, TaskDispatch, TaskResult, VicinalTask, WorkerGroupState,
    cancel_joined_task, init_task, wrap_task, wrap_task_and_forget,
    wrap_task_and_forget_with_hooks, wrap_task_and_forget_with_observer, wrap_task_with_hooks,
    wrap_task_with_observer,
};

/// A handle for spawning tasks on a [`Pool`][crate::Pool].
///
/// Submissions that reach [routing][crate::worker_policy::BoundPolicy::select_group] use the
/// [`BoundPolicy`][crate::worker_policy::BoundPolicy] to choose a group before admission.
/// Submissions that observe clean shutdown before routing skip policy selection and do not
/// enter the pool. Selection does not guarantee admission.
/// The built-in policies select a worker group for the submitting processor, its memory region,
/// or the whole system. A shared group's affinity includes its eagerly selected processors and
/// each submitting processor for which the policy selects that group.
/// Tasks execute synchronously and must preserve worker affinity.
///
/// # Cloning
///
/// Schedulers are cheaply cloneable and can be shared across threads. All clones
/// submit work to the same pool.
///
/// # Lifetime
///
/// Scheduler clones do not keep worker threads running after their [`Pool`][crate::Pool]
/// is dropped. Submissions after clean shutdown are cancelled without execution. Joined tasks
/// retain their captures for recovery through
/// [`TaskError::into_body()`][crate::TaskError::into_body]. Fire-and-forget tasks release their
/// captures before returning.
///
/// # Worker failures
///
/// Infrastructure failures, including thread creation, initialization and affinity setup or
/// refresh, are logged and stop the entire pool. Queued joined tasks are cancelled recoverably;
/// queued fire-and-forget tasks release their captures. Executing tasks may finish.
/// The pool becomes permanently poisoned: every subsequent submission panics synchronously,
/// including through retained schedulers after the pool is dropped.
///
/// The failure site emits an error event immediately. If the original panic has not already
/// propagated to its caller, the first submission encountering poisoning resumes it, including
/// during failure cleanup or notification. Later submissions panic with a generic message.
/// This exactly-once claim remains available after the pool owner is dropped. A worker-side
/// failure can therefore occur after the triggering submission returns without changing that
/// call's result. Task panics retain their separate joined/fire-and-forget behavior and do not
/// poison the pool.
///
/// # Example
///
/// ```rust
/// # use std::error::Error;
/// use vicinal::Pool;
/// # use futures::executor::block_on;
///
/// # block_on(async {
/// let pool = Pool::new();
/// let scheduler = pool.scheduler();
///
/// // Spawn from the main thread.
/// let handle1 = scheduler.spawn(|| "hello");
///
/// // Clone and use in another context.
/// let scheduler2 = scheduler.clone();
/// let handle2 = scheduler.spawn(move || scheduler2.spawn(|| "nested"));
///
/// assert_eq!(handle1.await?, "hello");
/// assert_eq!(handle2.await?.await?, "nested");
/// # Ok::<(), Box<dyn Error>>(())
/// # }).unwrap();
/// ```
#[derive(Clone, Debug)]
pub struct Scheduler {
    inner: Arc<PoolInner>,
}

impl Scheduler {
    /// Creates a new scheduler for the given pool.
    pub(crate) fn new(inner: Arc<PoolInner>) -> Self {
        Self { inner }
    }

    /// Starts configuring one task submission.
    ///
    /// The returned builder is consumed by one of its spawn methods. Use
    /// [`TaskBuilder::observe`] to attach caller-provided state to that submission.
    #[must_use]
    #[inline]
    pub fn task(&self) -> TaskBuilder<'_> {
        TaskBuilder { scheduler: self }
    }

    /// Spawns a task near the caller, according to the pool's worker policy.
    ///
    /// The task has normal priority and executes within the policy's permitted processor set.
    ///
    /// Spawned tasks may be executed in any order. Urgent tasks are scheduled
    /// preferentially, without preempting tasks that are already executing.
    ///
    /// # Returns
    ///
    /// A [`JoinHandle`] yielding the task's return value or a [`TaskError`][crate::TaskError].
    /// Task panics are returned as errors, as is cancellation before execution.
    ///
    /// # Panics
    ///
    /// This call panics on [worker failure](Self#worker-failures).
    pub fn spawn<R, F>(&self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.inner
            .submit_result(task, |task| self.spawn_internal(task, false))
    }

    /// Spawns an urgent task near the caller, according to the worker policy.
    ///
    /// Urgent tasks are preferred over regular tasks. Use this for time-sensitive work.
    ///
    /// Spawned tasks may be executed in any order. Urgent tasks are scheduled
    /// preferentially, without preempting tasks that are already executing.
    ///
    /// # Returns
    ///
    /// A [`JoinHandle`] yielding the task's return value or a [`TaskError`][crate::TaskError].
    /// Task panics are returned as errors, as is cancellation before execution.
    ///
    /// # Panics
    ///
    /// This call panics on [worker failure](Self#worker-failures).
    pub fn spawn_urgent<R, F>(&self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.inner
            .submit_result(task, |task| self.spawn_internal(task, true))
    }

    /// Spawns a fire-and-forget task according to the pool's worker policy.
    ///
    /// Unlike [`spawn`](Self::spawn), this method does not return a [`JoinHandle`].
    /// The task's result is discarded, and panics are logged rather than propagated.
    ///
    /// Use this when:
    /// - The task's return value is not needed
    /// - Panic propagation is not required
    /// - Working with trait objects that cannot support generic return types
    ///
    /// # Panics
    ///
    /// This call panics on [worker failure](Self#worker-failures).
    ///
    /// Task panics are logged but are not propagated to the caller.
    pub fn spawn_and_forget<F>(&self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner
            .submit_result(task, |task| self.spawn_internal_and_forget(task, false));
    }

    /// Spawns an urgent fire-and-forget task according to the worker policy.
    ///
    /// This is the fire-and-forget equivalent of [`spawn_urgent`](Self::spawn_urgent).
    /// The task has urgent priority but does not return a [`JoinHandle`].
    ///
    /// Use this for time-sensitive operations where the result is not needed.
    ///
    /// # Panics
    ///
    /// This call panics on [worker failure](Self#worker-failures).
    ///
    /// Task panics are logged but are not propagated to the caller.
    pub fn spawn_urgent_and_forget<F>(&self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner
            .submit_result(task, |task| self.spawn_internal_and_forget(task, true));
    }

    /// Submits a joined task whose observer remains concrete through execution.
    fn spawn_observed<R, F, O>(&self, task: F, observer: O, urgent: bool) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
        O: TaskObserver,
    {
        let prepared = PreparedObservedSubmission::new(task, observer, &self.inner.runtime);
        self.inner.submit_result(prepared, |prepared| {
            self.spawn_observed_internal(prepared, urgent)
        })
    }

    /// Submits a fire-and-forget task whose observer remains concrete through execution.
    fn spawn_observed_and_forget<F, O>(&self, task: F, observer: O, urgent: bool)
    where
        F: FnOnce() + Send + 'static,
        O: TaskObserver,
    {
        let prepared = PreparedObservedSubmission::new(task, observer, &self.inner.runtime);
        self.inner.submit_result(prepared, |prepared| {
            self.spawn_observed_internal_and_forget(prepared, urgent)
        });
    }

    /// Transfers a caller-owned observer only after routing and channel setup complete.
    fn spawn_observed_internal<R, F, O>(
        &self,
        prepared: &mut Option<PreparedObservedSubmission<F, O>>,
        urgent: bool,
    ) -> Result<JoinHandle<R>, SubmissionFailure>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
        O: TaskObserver,
    {
        if self.inner.runtime.is_shutdown() {
            trace!(
                target: POOL_LOG_TARGET,
                pool_id = self.inner.pool_id,
                "abandoned task during shutdown"
            );
            let (sender, receiver) = self.inner.runtime.result_channel_pool.rent();
            prepared
                .take()
                .expect("shutdown rejection consumes one prepared observed submission")
                .reject_joined(sender);
            return Ok(JoinHandle::new(receiver));
        }

        let spawn_time = CLOCK.with_borrow_mut(fast_time::Clock::now);
        let group = self.inner.select_group();
        let state = self.inner.groups.resolve(group);
        let (sender, receiver) = state.result_channel_pool.rent();
        let priority = TaskPriority::from_urgent(urgent);
        let mut observation = PreparedTaskHooks::prepare(
            &self.inner.runtime,
            state,
            group,
            priority,
            TaskKind::Joined,
            true,
        );
        let (task, observer) = prepared
            .take()
            .expect("wrapping consumes a prepared observed submission exactly once")
            .into_parts();
        let task = wrap_task_with_observer(
            task,
            sender,
            spawn_time,
            observation.dispatch_for_task(),
            group,
            priority,
            observer,
        );
        let mut submission = self.submit_joined_task(state, task, receiver, urgent);
        observation.finish(&mut submission, |(_, outcome)| *outcome);
        let (handle, _) = submission?;
        Ok(handle)
    }

    /// Transfers a caller-owned observer only after routing has completed.
    fn spawn_observed_internal_and_forget<F, O>(
        &self,
        prepared: &mut Option<PreparedObservedSubmission<F, O>>,
        urgent: bool,
    ) -> Result<(), SubmissionFailure>
    where
        F: FnOnce() + Send + 'static,
        O: TaskObserver,
    {
        if self.inner.runtime.is_shutdown() {
            trace!(
                target: POOL_LOG_TARGET,
                pool_id = self.inner.pool_id,
                "abandoned task during shutdown"
            );
            prepared
                .take()
                .expect("shutdown rejection consumes one prepared observed submission")
                .reject_fire_and_forget();
            return Ok(());
        }

        let spawn_time = CLOCK.with_borrow_mut(fast_time::Clock::now);
        let group = self.inner.select_group();
        let state = self.inner.groups.resolve(group);
        let priority = TaskPriority::from_urgent(urgent);
        let mut observation = PreparedTaskHooks::prepare(
            &self.inner.runtime,
            state,
            group,
            priority,
            TaskKind::FireAndForget,
            true,
        );
        let (task, observer) = prepared
            .take()
            .expect("wrapping consumes a prepared observed submission exactly once")
            .into_parts();
        let task = wrap_task_and_forget_with_observer(
            task,
            spawn_time,
            observation.dispatch_for_task(),
            group,
            priority,
            observer,
        );
        let mut submission = self.submit_fire_and_forget_task(state, task, urgent);
        observation.finish(&mut submission, |outcome| *outcome);
        _ = submission?;
        Ok(())
    }

    /// Prepares a joined task while retaining its captures across each fallible ownership transfer.
    fn spawn_internal<R, F>(
        &self,
        task: &mut Option<F>,
        urgent: bool,
    ) -> Result<JoinHandle<R>, SubmissionFailure>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        if self.inner.runtime.is_shutdown() {
            trace!(
                target: POOL_LOG_TARGET,
                pool_id = self.inner.pool_id,
                "abandoned task during shutdown"
            );
            // Rent before moving the body so submit can contain capture cleanup if rent panics.
            let (sender, receiver) = self.inner.runtime.result_channel_pool.rent();
            cancel_joined_task(
                task.take()
                    .expect("cancellation consumes the body only after renting its channel"),
                sender,
            );
            return Ok(JoinHandle::new(receiver));
        }

        let spawn_time = CLOCK.with_borrow_mut(fast_time::Clock::now);
        let group = self.inner.select_group();
        let state = self.inner.groups.resolve(group);
        let (sender, receiver) = state.result_channel_pool.rent();

        let priority = TaskPriority::from_urgent(urgent);
        let mut observation = PreparedTaskHooks::prepare(
            &self.inner.runtime,
            state,
            group,
            priority,
            TaskKind::Joined,
            false,
        );

        let mut submission = if observation.needs_wrapper() {
            let wrapped = wrap_task_with_hooks(
                task.take()
                    .expect("submission keeps the task in this Option until first wrapping"),
                sender,
                spawn_time,
                observation.dispatch_for_task(),
                group,
                priority,
            );
            self.submit_joined_task(state, wrapped, receiver, urgent)
        } else {
            let wrapped = wrap_task(
                task.take()
                    .expect("submission keeps the task in this Option until first wrapping"),
                sender,
                spawn_time,
            );
            self.submit_joined_task(state, wrapped, receiver, urgent)
        };

        observation.finish(&mut submission, |(_, outcome)| *outcome);

        let (handle, _) = submission?;
        Ok(handle)
    }

    /// Prepares a task without a result channel, retaining captures across allocation failure.
    // Omitting admission strands every fire-and-forget synchronization fixture because no task
    // can reach the worker that publishes its completion signal.
    #[cfg_attr(test, mutants::skip)]
    fn spawn_internal_and_forget<F>(
        &self,
        task: &mut Option<F>,
        urgent: bool,
    ) -> Result<(), SubmissionFailure>
    where
        F: FnOnce() + Send + 'static,
    {
        if self.inner.runtime.is_shutdown() {
            trace!(
                target: POOL_LOG_TARGET,
                pool_id = self.inner.pool_id,
                "abandoned task during shutdown"
            );
            drop(
                task.take()
                    .expect("shutdown wrapping is the first operation that consumes this task"),
            );
            return Ok(());
        }

        let spawn_time = CLOCK.with_borrow_mut(fast_time::Clock::now);
        let group = self.inner.select_group();
        let state = self.inner.groups.resolve(group);

        let priority = TaskPriority::from_urgent(urgent);
        let mut observation = PreparedTaskHooks::prepare(
            &self.inner.runtime,
            state,
            group,
            priority,
            TaskKind::FireAndForget,
            false,
        );

        let mut submission = if observation.needs_wrapper() {
            let wrapped = wrap_task_and_forget_with_hooks(
                task.take().expect(
                    "fire-and-forget wrapping is the first operation that consumes this task",
                ),
                spawn_time,
                observation.dispatch_for_task(),
                group,
                priority,
            );
            self.submit_fire_and_forget_task(state, wrapped, urgent)
        } else {
            let wrapped = wrap_task_and_forget(
                task.take().expect(
                    "fire-and-forget wrapping is the first operation that consumes this task",
                ),
                spawn_time,
            );
            self.submit_fire_and_forget_task(state, wrapped, urgent)
        };

        observation.finish(&mut submission, |outcome| *outcome);

        _ = submission?;
        Ok(())
    }

    /// Allocates and enqueues a wrapped joined task while retaining its receiver across failure.
    fn submit_joined_task<R, T>(
        &self,
        state: &WorkerGroupState,
        wrapped: T,
        receiver: PooledReceiver<TaskResult<R>>,
        urgent: bool,
    ) -> Result<(JoinHandle<R>, AdmissionOutcome), SubmissionFailure>
    where
        R: Send + 'static,
        T: VicinalTask + TaskAdmissionTracking + 'static,
    {
        // Retain both endpoints outside preparation's unwind: cancellation can move captures
        // into the receiver, whose destruction must also happen behind the cleanup boundary.
        self.inner
            .submit_nested((Some(wrapped), receiver), |submission| {
                let (wrapped, _) = submission.as_mut().expect(
                    "nested submit moves the wrapped task only after this borrow is released",
                );
                let task = allocate_task(state, wrapped);
                // Select one of two shared admission instantiations after allocation, while `T`
                // still exposes its concrete wrapper's admission requirement.
                let outcome = if T::TRACK_ADMISSION {
                    self.inner.enqueue_result::<true>(state, task, urgent)?
                } else {
                    self.inner.enqueue_result::<false>(state, task, urgent)?
                };

                let (_, receiver) = submission
                    .take()
                    .expect("normal admission outcomes transfer the still-owned result receiver");
                Ok((JoinHandle::new(receiver), outcome))
            })
    }

    /// Allocates and enqueues a wrapped fire-and-forget task while retaining it across failure.
    fn submit_fire_and_forget_task<T>(
        &self,
        state: &WorkerGroupState,
        wrapped: T,
        urgent: bool,
    ) -> Result<AdmissionOutcome, SubmissionFailure>
    where
        T: VicinalTask + TaskAdmissionTracking + 'static,
    {
        self.inner.submit_nested(wrapped, |wrapped| {
            let task = allocate_task(state, wrapped);
            if T::TRACK_ADMISSION {
                self.inner.enqueue_result::<true>(state, task, urgent)
            } else {
                self.inner.enqueue_result::<false>(state, task, urgent)
            }
        })
    }
}

/// A one-shot builder for a task submitted through a [`Scheduler`].
///
/// Task observers are attached per submission, so callers can share the same metadata object
/// between the observer and task body without introducing pool-wide generic state.
#[derive(Debug)]
pub struct TaskBuilder<'a> {
    // Shared destination; never makes Scheduler generic over observer state.
    scheduler: &'a Scheduler,
}

impl<'a> TaskBuilder<'a> {
    /// Attaches a caller-constructed observer to this task.
    #[must_use]
    pub fn observe<O: TaskObserver>(self, observer: O) -> ObservedTaskBuilder<'a, O> {
        ObservedTaskBuilder {
            scheduler: self.scheduler,
            observer: Some(observer),
        }
    }

    /// Spawns a task with normal priority and a join handle.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    #[must_use]
    #[inline]
    pub fn spawn<R, F>(self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.scheduler.spawn(task)
    }

    /// Spawns a task with urgent priority and a join handle.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    #[must_use]
    #[inline]
    pub fn spawn_urgent<R, F>(self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.scheduler.spawn_urgent(task)
    }

    /// Spawns a fire-and-forget task with normal priority.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    #[inline]
    pub fn spawn_and_forget<F>(self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.scheduler.spawn_and_forget(task);
    }

    /// Spawns a fire-and-forget task with urgent priority.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    #[inline]
    pub fn spawn_urgent_and_forget<F>(self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.scheduler.spawn_urgent_and_forget(task);
    }
}

/// A one-shot observed task builder that completes abandoned observers as not admitted.
///
/// Dropping this builder without calling a spawn method is treated as a submission that was
/// never admitted. Debug formatting reports whether an observer is present without formatting it.
pub struct ObservedTaskBuilder<'a, O: TaskObserver> {
    scheduler: &'a Scheduler,
    observer: Option<O>,
}

impl<O: TaskObserver> ObservedTaskBuilder<'_, O> {
    /// Transfers the observer before entering the fallible submission boundary.
    fn take_observer(&mut self) -> O {
        self.observer
            .take()
            .expect("one-shot builder transfers its observer exactly once")
    }

    /// Spawns an observed task with normal priority and a join handle.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    #[must_use]
    pub fn spawn<R, F>(mut self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        let observer = self.take_observer();
        self.scheduler.spawn_observed(task, observer, false)
    }

    /// Spawns an observed task with urgent priority and a join handle.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    #[must_use]
    pub fn spawn_urgent<R, F>(mut self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        let observer = self.take_observer();
        self.scheduler.spawn_observed(task, observer, true)
    }

    /// Spawns an observed fire-and-forget task with normal priority.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    pub fn spawn_and_forget<F>(mut self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let observer = self.take_observer();
        self.scheduler
            .spawn_observed_and_forget(task, observer, false);
    }

    /// Spawns an observed fire-and-forget task with urgent priority.
    ///
    /// # Panics
    ///
    /// Panics on [worker failure](Scheduler#worker-failures).
    pub fn spawn_urgent_and_forget<F>(mut self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let observer = self.take_observer();
        self.scheduler
            .spawn_observed_and_forget(task, observer, true);
    }
}

impl<O: TaskObserver> Debug for ObservedTaskBuilder<'_, O> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("scheduler", &self.scheduler)
            .field("has_observer", &self.observer.is_some())
            .finish()
    }
}

impl<O: TaskObserver> Drop for ObservedTaskBuilder<'_, O> {
    fn drop(&mut self) {
        if let Some(observer) = self.observer.take()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                PoolRuntime::run_observation_finished(
                    InlineTaskObserver::new(observer),
                    TaskObserverEnd::NotAdmitted,
                );
            }))
        {
            if thread::panicking() {
                // Preserve the outer unwind while making this failure available to a submission.
                self.scheduler
                    .inner
                    .runtime
                    .fail(PanicFailures::new(payload));
            } else {
                // This caller can receive a first panic, so reserve it before reporting can
                // reenter the pool. A later callback failure cannot replace an existing cause.
                if let Some(failures) = self
                    .scheduler
                    .inner
                    .runtime
                    .fail_for_direct_callback(payload)
                {
                    failures.resume();
                }
            }
        }
    }
}

/// Retains task and observer ownership until routing and setup can transfer both together.
struct PreparedObservedSubmission<F, O: TaskObserver> {
    // Retained until the task can move into pooled storage or cancellation recovery.
    task: Option<F>,
    // Retained until the task wrapper can own it inline or reports `NotAdmitted`.
    observer: Option<O>,
}

impl<F, O: TaskObserver> PreparedObservedSubmission<F, O> {
    fn new(task: F, observer: O, _runtime: &Arc<PoolRuntime>) -> Self {
        Self {
            task: Some(task),
            observer: Some(observer),
        }
    }

    fn into_parts(mut self) -> (F, O) {
        let task = self
            .task
            .take()
            .expect("one-shot submission transfers its task only once");
        let observer = self
            .observer
            .take()
            .expect("one-shot submission transfers its observer only once");
        (task, observer)
    }

    fn reject_joined<R>(mut self, sender: PooledSender<TaskResult<R>>)
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.finish_not_admitted();
        cancel_joined_task(
            self.task
                .take()
                .expect("joined rejection consumes its task once"),
            sender,
        );
    }

    fn reject_fire_and_forget(mut self)
    where
        F: FnOnce() + Send + 'static,
    {
        self.finish_not_admitted();
        drop(
            self.task
                .take()
                .expect("fire-and-forget rejection consumes its task once"),
        );
    }

    fn finish_not_admitted(&mut self) {
        let Some(observer) = self.observer.take() else {
            return;
        };
        PoolRuntime::run_observation_finished(
            InlineTaskObserver::new(observer),
            TaskObserverEnd::NotAdmitted,
        );
    }
}

impl<F, O: TaskObserver> Drop for PreparedObservedSubmission<F, O> {
    fn drop(&mut self) {
        self.finish_not_admitted();
    }
}

/// Allocates and initializes a task without invoking task code under the pool lock.
fn allocate_task<T: VicinalTask>(
    state: &WorkerGroupState,
    task: &mut Option<T>,
) -> ErasedTaskHandle {
    let slot = {
        let pool = state.task_pool.lock().expect(NEVER_POISONED);
        pool.try_alloc_uninit_box()
    };

    let slot = match slot {
        Ok(slot) => slot,
        Err(error) => panic!("task pool allocation failed: {error}"),
    };

    init_task(
        slot,
        task.take()
            .expect("initialization consumes the wrapped task only after allocation succeeds"),
    )
}

/// Per-submission hook state shared by joined and fire-and-forget admission paths.
struct PreparedTaskHooks<'a> {
    runtime: &'a PoolRuntime,
    group: WorkerGroupId,
    priority: TaskPriority,
    kind: TaskKind,
    // Group-local dispatch retained before enqueue so shutdown cannot detach `Admitted`.
    dispatch: Option<Arc<TaskDispatch>>,
    admitted: bool,
    // Worker-side hooks are fixed at pool construction. The selected group owns one snapshot.
    worker_events: bool,
}

impl<'a> PreparedTaskHooks<'a> {
    /// Captures hook state for one submission before enqueueing.
    fn prepare(
        runtime: &'a Arc<PoolRuntime>,
        state: &WorkerGroupState,
        group: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
        caller_observer: bool,
    ) -> Self {
        let admitted = runtime.has_admitted_task_hook();
        // `ADMITTED` is emitted on the submitting thread after admission, so it does not require
        // wrapping the queued task in `ObservedTask`.
        let worker_events = runtime.has_worker_task_hook();
        let dispatch = (admitted || worker_events || caller_observer)
            .then(|| state.retain_task_dispatch(runtime));

        Self {
            runtime,
            group,
            priority,
            kind,
            dispatch,
            admitted,
            worker_events,
        }
    }

    /// Returns whether the task must be wrapped in `ObservedTask`.
    fn needs_wrapper(&self) -> bool {
        self.worker_events
    }

    /// Transfers group-local dispatch to a wrapped task while preserving an admission copy.
    fn dispatch_for_task(&mut self) -> Arc<TaskDispatch> {
        if !self.admitted {
            return self
                .dispatch
                .take()
                .expect("wrapped submissions retain task dispatch");
        }

        let dispatch = self
            .dispatch
            .as_ref()
            .expect("wrapped submissions retain task dispatch");
        Arc::clone(dispatch)
    }

    /// Delivers `TaskEvent::Admitted` according to the submission's admission disposition.
    fn finish<T>(
        mut self,
        result: &mut Result<T, SubmissionFailure>,
        outcome: impl FnOnce(&T) -> AdmissionOutcome,
    ) {
        let was_admitted = match result {
            Ok(value) => outcome(value) == AdmissionOutcome::Admitted,
            Err(failure) => failure.was_admitted(),
        };

        if was_admitted && let Some(dispatch) = self.dispatch.as_ref() {
            let callback = catch_unwind(AssertUnwindSafe(|| {
                dispatch.notify_admitted(self.group, self.priority, self.kind);
            }))
            .err();
            if let Some(payload) = callback {
                match result {
                    Err(_) => SubmissionFailure::discard_panic(payload),
                    Ok(_) => {
                        let failures = self.runtime.fail_for_submission(payload);
                        replace_submission(
                            self.runtime,
                            result,
                            SubmissionFailure::from_failures(failures),
                        );
                    }
                }
            }
            if let Some(payload) = self.release_dispatch() {
                let cleanup = submission_cleanup_failure(payload);
                if result.is_err() {
                    SubmissionFailure::discard_cleanup(Some(cleanup));
                } else {
                    let failures = self.runtime.fail_for_submission(cleanup.into_primary());
                    replace_submission(
                        self.runtime,
                        result,
                        SubmissionFailure::from_failures(failures),
                    );
                }
            }
            return;
        }

        if let Some(payload) = self.release_dispatch() {
            let cleanup = submission_cleanup_failure(payload);
            if result.is_err() {
                SubmissionFailure::discard_cleanup(Some(cleanup));
            } else {
                let failures = self.runtime.fail_for_submission(cleanup.into_primary());
                replace_submission(
                    self.runtime,
                    result,
                    SubmissionFailure::from_failures(failures),
                );
            }
        }
    }

    fn release_dispatch(&mut self) -> Option<Box<dyn std::any::Any + Send>> {
        let dispatch = self.dispatch.take()?;
        catch_unwind(AssertUnwindSafe(|| drop(dispatch))).err()
    }
}

fn submission_cleanup_failure(payload: Box<dyn std::any::Any + Send>) -> PanicFailures {
    let message = crate::extract_panic_message(&payload);
    let mut failures = PanicFailures::new(payload);
    failures.record_diagnostic(|| {
        tracing::error!(
            target: POOL_LOG_TARGET,
            message,
            "submission hook cleanup failed"
        );
    });
    failures
}

fn replace_submission<T>(
    runtime: &PoolRuntime,
    result: &mut Result<T, SubmissionFailure>,
    failure: SubmissionFailure,
) {
    let displaced = std::mem::replace(result, Err(failure));
    if let Ok(displaced) = displaced
        && let Some(cleanup) = crate::discard_task_after_failure(Some(runtime), displaced)
    {
        SubmissionFailure::discard_cleanup(Some(cleanup));
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::any::type_name;
    use std::cell::Cell;
    use std::fmt::{Debug, Formatter, Result as FmtResult};
    use std::marker::PhantomPinned;
    use std::panic::{RefUnwindSafe, UnwindSafe, panic_any};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use std::{panic, thread};

    use events_once::EventPool;
    use futures::FutureExt;
    use futures::executor::block_on;
    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use static_assertions::assert_impl_all;
    use testing::{assert_panics, assert_panics_with, with_watchdog};
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::with_default;
    use tracing::{Event, Metadata, Subscriber};

    use super::PreparedTaskHooks;
    use crate::hooks::{
        PoolHooksConfig, TaskEvent, TaskEvents, TaskHookConfig, TaskKind, TaskObserver,
        TaskObserverEnd, TaskPriority, WorkerEvent,
    };
    use crate::metrics::CLOCK;
    use crate::pool_inner::{
        OnDrop, POOL_LOG_TARGET, PanickingPayload, SubmissionFailure, TestPolicy,
    };
    use crate::worker_policy::{
        BindContext, BindError, BoundPolicy, WorkerGroup, WorkerGroupId, WorkerGroups, WorkerPolicy,
    };
    use crate::{
        ObservedTaskBuilder, PanicFailures, Pool, PoolRuntime, Scheduler, TaskBuilder,
        extract_panic_message,
    };

    /// Carries representative observer state so builder auto traits reflect observer state.
    struct TraitObserver<T> {
        _state: T,
    }

    impl<T: Send + 'static> TaskObserver for TraitObserver<T> {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {}

        fn finished(self, _outcome: TaskObserverEnd) {}
    }

    assert_impl_all!(Scheduler: Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(TaskBuilder<'static>: Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(
        ObservedTaskBuilder<'static, TraitObserver<()>>:
            Debug, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe
    );
    assert_impl_all!(
        ObservedTaskBuilder<'static, TraitObserver<Cell<()>>>:
            Send, Unpin, UnwindSafe
    );
    assert_impl_all!(
        ObservedTaskBuilder<'static, TraitObserver<PhantomPinned>>:
            Send, Sync, UnwindSafe, RefUnwindSafe
    );

    #[test]
    fn shutdown_preserves_observed_submission_dispatch_lifetime() {
        struct ReleaseFlag(Arc<AtomicBool>);

        impl Drop for ReleaseFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        struct RecordingObserver(Arc<Mutex<Vec<TaskObserverEnd>>>);

        impl TaskObserver for RecordingObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {}

            fn finished(self, outcome: TaskObserverEnd) {
                self.0.lock().unwrap().push(outcome);
            }
        }

        with_watchdog(|| {
            let released = Arc::new(AtomicBool::new(false));
            let capture = ReleaseFlag(Arc::clone(&released));
            let outcomes = Arc::new(Mutex::new(Vec::new()));
            let policy = TestPolicy::new(0);
            let pool = Pool::builder()
                .worker_policy(policy.clone())
                .on_task(TaskEvents::FINISHED, move |_| {
                    _ = &capture;
                })
                .build()
                .unwrap();
            let scheduler = pool.scheduler();
            let group = policy.group();
            let (retained_tx, retained_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            group.observe_task_dispatch(move || {
                _ = retained_tx.send(());
                release_rx.lock().unwrap().recv().unwrap();
            });

            let submitter = thread::spawn({
                let outcomes = Arc::clone(&outcomes);
                move || {
                    let handle = scheduler
                        .task()
                        .observe(RecordingObserver(outcomes))
                        .spawn(|| ());
                    assert!(block_on(handle).unwrap_err().is_cancel());
                }
            });

            retained_rx.recv().unwrap();
            drop(pool);
            assert!(
                !released.load(Ordering::Acquire),
                "shutdown must not release a callback retained by an in-flight task"
            );

            release_tx.send(()).unwrap();
            submitter.join().unwrap();
            assert!(released.load(Ordering::Acquire));
            assert_eq!(
                *outcomes.lock().unwrap(),
                vec![TaskObserverEnd::NotAdmitted]
            );
        });
    }

    /// Drops a captured pool when it receives the infrastructure-failure diagnostic.
    struct PoolDroppingSubscriber {
        pool: Mutex<Option<Pool>>,
        dropped: Arc<AtomicUsize>,
    }

    impl Subscriber for PoolDroppingSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() == POOL_LOG_TARGET
                && let Some(pool) = self.pool.lock().unwrap().take()
            {
                drop(pool);
                // The subscriber call is synchronous; this counter only reports that its
                // same-thread reentrant action completed.
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// Publishes a worker failure after the outer submission starts but before nested admission.
    #[derive(Clone)]
    struct PoisonOnSelectionPolicy {
        state: Arc<PoisonOnSelectionState>,
    }

    /// Shares the bound route and controller runtime with the selection policy.
    struct PoisonOnSelectionState {
        group: OnceLock<WorkerGroup>,
        runtime: OnceLock<Arc<PoolRuntime>>,
    }

    impl PoisonOnSelectionPolicy {
        fn new() -> Self {
            Self {
                state: Arc::new(PoisonOnSelectionState {
                    group: OnceLock::new(),
                    runtime: OnceLock::new(),
                }),
            }
        }
    }

    impl Debug for PoisonOnSelectionPolicy {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.debug_struct(type_name::<Self>())
                .field("has_group", &self.state.group.get().is_some())
                .field("has_runtime", &self.state.runtime.get().is_some())
                .finish_non_exhaustive()
        }
    }

    impl WorkerPolicy for PoisonOnSelectionPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            self.state
                .group
                .set(context.groups().add("selection failure"))
                .unwrap();
            Ok(self)
        }
    }

    impl BoundPolicy for PoisonOnSelectionPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            self.state
                .runtime
                .get()
                .unwrap()
                .fail(PanicFailures::new(Box::new(SelectionFailure)));
            self.state.group.get().unwrap().id()
        }
    }

    /// Identifies the worker failure published before nested joined admission.
    #[derive(Debug)]
    struct SelectionFailure;

    /// Publishes a worker failure and a secondary panic from the admission diagnostic.
    struct PoisoningSubscriber {
        runtime: Arc<PoolRuntime>,
        triggered: AtomicBool,
    }

    impl Subscriber for PoisoningSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() == POOL_LOG_TARGET
                && !self.triggered.swap(true, Ordering::AcqRel)
            {
                self.runtime
                    .fail(PanicFailures::new(Box::new(DiagnosticFailure)));
                panic_any(DiagnosticSecondaryFailure);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// Identifies the retained worker failure in the diagnostic race.
    #[derive(Debug)]
    struct DiagnosticFailure;

    /// Identifies the secondary tracing panic from the same submission.
    #[derive(Debug)]
    struct DiagnosticSecondaryFailure;

    fn fake_pool() -> Pool {
        Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(TestPolicy::new(1))
            .build()
            .unwrap()
    }

    fn assert_primary_panic(f: impl FnOnce(), expected: &str) {
        let payload = panic::catch_unwind(panic::AssertUnwindSafe(f)).unwrap_err();
        assert!(!payload.is::<PanickingPayload>());
        assert!(extract_panic_message(&payload).contains(expected));
    }

    #[test]
    fn unused_admitted_hook_cleanup_preserves_claimed_submission_failure() {
        struct PanickingCapture(Arc<AtomicBool>);

        impl Drop for PanickingCapture {
            fn drop(&mut self) {
                assert!(
                    self.0.swap(true, Ordering::Relaxed),
                    "unused admitted hook destructor"
                );
            }
        }

        let capture = PanickingCapture(Arc::new(AtomicBool::new(false)));
        let callback: Arc<dyn Fn(TaskEvent<'_>) + Send + Sync> = Arc::new(move |_| {
            _ = &capture;
        });
        let runtime = PoolRuntime::new(
            0,
            "unused-hook".to_owned(),
            None,
            PoolHooksConfig {
                task: TaskHookConfig::new(TaskEvents::ADMITTED, panic::AssertUnwindSafe(callback)),
                ..PoolHooksConfig::default()
            },
        );
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group = groups.add("unused-hook").id();
        let state = groups.resolve(group);
        let hooks = PreparedTaskHooks::prepare(
            &runtime,
            state,
            group,
            TaskPriority::Regular,
            TaskKind::Joined,
            false,
        );
        runtime.release_hooks();
        let mut result: Result<(), SubmissionFailure> = Err(SubmissionFailure::from_failures(
            Some(PanicFailures::new(Box::new("claimed submission failure"))),
        ));

        hooks.finish(&mut result, |()| {
            unreachable!("a rejected result cannot supply an admission outcome")
        });

        let failure = result.unwrap_err();
        let payload =
            panic::catch_unwind(panic::AssertUnwindSafe(|| failure.resume())).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"claimed submission failure")
        );
    }

    /// Rejected capture cleanup must remain contained even through a retained poisoned scheduler.
    fn assert_poisoned_capture_released(submit: impl FnOnce(&Scheduler, OnDrop)) {
        let pool = fake_pool();
        let scheduler = pool.scheduler();
        pool.inner.stop_admission();
        drop(pool);

        let dropped = Arc::new(AtomicUsize::new(0));
        let capture = OnDrop(Some(Box::new({
            let dropped = Arc::clone(&dropped);
            move || {
                dropped.fetch_add(1, Ordering::Relaxed);
                panic_any(PanickingPayload);
            }
        })));

        assert_primary_panic(|| submit(&scheduler, capture), "worker pool is poisoned");

        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn poisoned_spawn_contains_capture_destruction() {
        assert_poisoned_capture_released(|scheduler, capture| {
            _ = scheduler.spawn(move || drop(capture));
        });
    }

    #[test]
    fn poisoned_urgent_spawn_contains_capture_destruction() {
        assert_poisoned_capture_released(|scheduler, capture| {
            _ = scheduler.spawn_urgent(move || drop(capture));
        });
    }

    #[test]
    fn poisoned_forget_contains_capture_destruction() {
        assert_poisoned_capture_released(|scheduler, capture| {
            scheduler.spawn_and_forget(move || drop(capture));
        });
    }

    #[test]
    fn poisoned_urgent_forget_contains_capture_destruction() {
        assert_poisoned_capture_released(|scheduler, capture| {
            scheduler.spawn_urgent_and_forget(move || drop(capture));
        });
    }

    /// An existing clock borrow forces failure before topology/channel preparation
    /// consumes the task.
    #[test]
    fn preparation_failure_contains_unwrapped_capture() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();
        let capture = OnDrop(Some(Box::new(|| panic_any(PanickingPayload))));

        CLOCK.with_borrow_mut(|_| {
            assert_primary_panic(
                || {
                    _ = scheduler.spawn(move || drop(capture));
                },
                "already borrowed",
            );
        });

        assert!(pool.inner.runtime.is_poisoned());
        assert!(pool.inner.runtime.is_shutdown());
        pool.inner.runtime.wait_for_workers();
        assert_eq!(pool.inner.runtime.active_workers(), 0);
    }

    #[test]
    fn preparation_cleanup_drains_queued_tasks_before_panicking() {
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(TestPolicy::new(0))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let queued = scheduler.spawn(|| 42);
        let capture = OnDrop(Some(Box::new(|| panic_any(PanickingPayload))));

        CLOCK.with_borrow_mut(|_| {
            assert_primary_panic(
                || {
                    _ = scheduler.spawn(move || drop(capture));
                },
                "already borrowed",
            );
        });

        assert!(queued.now_or_never().unwrap().unwrap_err().is_cancel());
        assert!(pool.inner.runtime.is_poisoned());
        assert!(pool.inner.runtime.is_shutdown());
    }

    /// Immediate cancellation does not prepare execution timing and returns the original body.
    #[test]
    fn joined_submissions_after_shutdown_cancel_without_reading_the_clock() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();
        drop(pool);

        // Hold the clock borrow so any attempt to prepare execution timing would panic.
        CLOCK.with_borrow_mut(|_| {
            for (urgent, expected) in [(false, "regular task body"), (true, "urgent task body")] {
                let capture = String::from(expected);
                let task = move || capture;
                let handle = if urgent {
                    scheduler.spawn_urgent(task)
                } else {
                    scheduler.spawn(task)
                };
                let error = handle.now_or_never().unwrap().unwrap_err();
                assert!(error.is_cancel());
                assert_eq!(error.into_body().unwrap()(), expected);
            }
        });
    }

    /// A poisoned allocation lock forces failure after wrapping but before task storage exists.
    #[test]
    fn allocation_failure_contains_wrapped_capture() {
        with_watchdog(|| {
            for joined in [false, true] {
                let pool = fake_pool();
                let scheduler = pool.scheduler();
                let group = pool.inner.select_group();
                let state = pool.inner.groups.resolve(group);

                assert_panics(|| {
                    let _guard = state.task_pool.lock().unwrap();
                    panic!("injected allocator lock failure");
                });

                let capture = OnDrop(Some(Box::new(|| panic_any(PanickingPayload))));
                assert_primary_panic(
                    || {
                        if joined {
                            _ = scheduler.spawn(move || drop(capture));
                        } else {
                            scheduler.spawn_and_forget(move || drop(capture));
                        }
                    },
                    "we never panic while holding this lock",
                );

                assert!(pool.inner.runtime.is_poisoned());
                assert!(pool.inner.runtime.is_shutdown());
                pool.inner.runtime.wait_for_workers();
                assert_eq!(pool.inner.runtime.active_workers(), 0);
            }
        });
    }

    #[test]
    fn failure_diagnostic_can_drop_pool_on_submitting_thread() {
        with_watchdog(|| {
            let pool = fake_pool();
            let scheduler = pool.scheduler();
            let group = pool.inner.select_group();
            let state = pool.inner.groups.resolve(group);

            assert_panics(|| {
                let _guard = state.task_pool.lock().unwrap();
                panic!("injected allocator lock failure");
            });

            let dropped = Arc::new(AtomicUsize::new(0));
            let subscriber = PoolDroppingSubscriber {
                pool: Mutex::new(Some(pool)),
                dropped: Arc::clone(&dropped),
            };

            with_default(subscriber, || {
                assert_panics_with(
                    || {
                        _ = scheduler.spawn(|| 42);
                    },
                    |message| assert!(message.contains("we never panic while holding this lock")),
                );
            });

            assert_eq!(dropped.load(Ordering::Relaxed), 1);
            assert!(scheduler.inner.runtime.is_poisoned());
            scheduler.inner.runtime.wait_for_workers();
            assert_eq!(scheduler.inner.runtime.active_workers(), 0);
        });
    }

    #[test]
    fn joined_rejection_preserves_claimed_failure_across_nested_submission() {
        let policy = PoisonOnSelectionPolicy::new();
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(policy.clone())
            .build()
            .unwrap();
        policy
            .state
            .runtime
            .set(Arc::clone(&pool.inner.runtime))
            .unwrap_or_else(|_| panic!());
        let scheduler = pool.scheduler();
        let dropped = Arc::new(AtomicUsize::new(0));
        let capture = OnDrop(Some(Box::new({
            let dropped = Arc::clone(&dropped);
            move || {
                dropped.fetch_add(1, Ordering::AcqRel);
                panic_any(PanickingPayload);
            }
        })));

        let payload = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            _ = scheduler.spawn(move || drop(capture));
        }))
        .unwrap_err();

        assert!(payload.is::<SelectionFailure>());
        assert_eq!(dropped.load(Ordering::Acquire), 1);
    }

    #[test]
    fn fire_and_forget_diagnostic_claims_concurrent_worker_failure() {
        with_watchdog(|| {
            let pool = fake_pool();
            let scheduler = pool.scheduler();
            let dropped = Arc::new(AtomicUsize::new(0));
            let capture = OnDrop(Some(Box::new({
                let dropped = Arc::clone(&dropped);
                move || {
                    dropped.fetch_add(1, Ordering::AcqRel);
                }
            })));
            let subscriber = PoisoningSubscriber {
                runtime: Arc::clone(&pool.inner.runtime),
                triggered: AtomicBool::new(false),
            };

            let payload = with_default(subscriber, || {
                panic::catch_unwind(panic::AssertUnwindSafe(|| {
                    scheduler.spawn_and_forget(move || drop(capture));
                }))
                .unwrap_err()
            });

            // Admission precedes the diagnostic, so a worker may already own the capture.
            // Pool destruction waits for that worker before we check capture disposal.
            drop(pool);

            assert!(payload.is::<DiagnosticFailure>());
            assert!(!payload.is::<DiagnosticSecondaryFailure>());
            assert_eq!(dropped.load(Ordering::Acquire), 1);
        });
    }

    #[test]
    fn spawn_returns_join_handle() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| 42);
        let result = block_on(handle).unwrap();

        assert_eq!(result, 42);
    }

    #[test]
    fn spawn_urgent_returns_join_handle() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn_urgent(|| "urgent result");
        let result = block_on(handle).unwrap();

        assert_eq!(result, "urgent result");
    }

    #[test]
    fn scheduler_is_cloneable() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();
        let scheduler2 = scheduler.clone();

        let handle1 = scheduler.spawn(|| 1);
        let handle2 = scheduler2.spawn(|| 2);

        assert_eq!(block_on(handle1).unwrap(), 1);
        assert_eq!(block_on(handle2).unwrap(), 2);
    }

    #[test]
    fn observed_builder_debug_does_not_format_observer() {
        struct DebugObserver;

        impl Debug for DebugObserver {
            fn fmt(&self, _: &mut Formatter<'_>) -> FmtResult {
                panic!("observer state must not be formatted");
            }
        }

        impl TaskObserver for DebugObserver {
            type Guard<'a> = ();

            fn started(&mut self, _: WorkerEvent<'_>) {}

            fn finished(self, _: TaskObserverEnd) {}
        }

        let pool = fake_pool();
        let scheduler = pool.scheduler();
        let builder = scheduler.task().observe(DebugObserver);

        _ = format!("{builder:?}");
    }

    #[test]
    fn spawn_captures_panic() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| {
            panic!("test panic");
        });

        assert!(block_on(handle).unwrap_err().is_panic());
    }

    #[test]
    fn spawn_accepts_not_unpin_task() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();

        // Create a !Unpin task by capturing a !Unpin future.
        let not_unpin_future = async {};
        let handle = scheduler.spawn(move || {
            let _unused = not_unpin_future;
            42
        });

        let result = block_on(handle).unwrap();
        assert_eq!(result, 42);
    }

    #[test]
    fn spawn_and_forget_completes() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        let (tx, rx) = event_pool.rent();
        scheduler.spawn_and_forget(move || {
            tx.send(());
        });

        block_on(rx).unwrap();
    }

    #[test]
    fn spawn_urgent_and_forget_completes() {
        let pool = fake_pool();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        let (tx, rx) = event_pool.rent();
        scheduler.spawn_urgent_and_forget(move || {
            tx.send(());
        });

        block_on(rx).unwrap();
    }
}

//! Scheduler for spawning tasks on a worker pool.

use std::mem::size_of;
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::sync::Arc;

use tracing::trace;

use crate::hooks::{TaskAllocation, TaskInfo, TaskPriority};
use crate::metrics::CLOCK;
use crate::pool_inner::{AdmissionOutcome, POOL_LOG_TARGET, SubmissionFailure};
use crate::worker_policy::WorkerGroupId;
use crate::{
    ErasedTaskHandle, ForgetReservation, JoinHandle, JoinedReservation, PoolInner,
    TaskAdmissionTracking, TaskDispatch, TaskResult, VicinalTask, WorkerGroupState,
    cancel_joined_task, discard_task_after_failure, init_task, rent_result_channel, wrap_task,
    wrap_task_and_forget,
};

/// A clonable handle for spawning tasks on a pool.
///
/// Submissions observe the pool's terminal state during admission. Shutdown and poisoning are
/// eventually consistent across workers: after either transition starts, a worker that has not
/// yet observed its group signal can still begin an already-queued task. A submission that
/// observes the terminal state is rejected or cancelled without execution. Dropping the pool waits
/// for participating workers, so no pool-tracked task execution remains after that drop completes.
#[derive(Clone, Debug)]
pub struct Scheduler {
    inner: Arc<PoolInner>,
}

impl Scheduler {
    pub(crate) fn new(inner: Arc<PoolInner>) -> Self {
        Self { inner }
    }

    /// Spawns a task near the caller.
    ///
    /// The task observer receives this method's caller location. Queue admission remains subject
    /// to the eventually consistent shutdown and poisoning contract on [`Scheduler`].
    #[track_caller]
    #[must_use]
    pub fn spawn<R, F>(&self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        let caller = Location::caller();
        let body_size = size_of::<F>();
        self.inner.submit_result(task, |task| {
            self.spawn_internal(task, false, caller, body_size)
        })
    }

    /// Spawns an urgent task near the caller.
    ///
    /// Queue admission remains subject to the eventually consistent shutdown and poisoning
    /// contract on [`Scheduler`].
    #[track_caller]
    #[must_use]
    pub fn spawn_urgent<R, F>(&self, task: F) -> JoinHandle<R>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        let caller = Location::caller();
        let body_size = size_of::<F>();
        self.inner.submit_result(task, |task| {
            self.spawn_internal(task, true, caller, body_size)
        })
    }

    /// Spawns a fire-and-forget task near the caller.
    ///
    /// Queue admission remains subject to the eventually consistent shutdown and poisoning
    /// contract on [`Scheduler`].
    #[track_caller]
    pub fn spawn_and_forget<F>(&self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let caller = Location::caller();
        let body_size = size_of::<F>();
        self.inner.submit_result(task, |task| {
            self.spawn_internal_and_forget(task, false, caller, body_size)
        });
    }

    /// Spawns an urgent fire-and-forget task near the caller.
    ///
    /// Queue admission remains subject to the eventually consistent shutdown and poisoning
    /// contract on [`Scheduler`].
    #[track_caller]
    pub fn spawn_urgent_and_forget<F>(&self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let caller = Location::caller();
        let body_size = size_of::<F>();
        self.inner.submit_result(task, |task| {
            self.spawn_internal_and_forget(task, true, caller, body_size)
        });
    }

    fn spawn_internal<R, F>(
        &self,
        task: &mut Option<F>,
        urgent: bool,
        caller: &'static Location<'static>,
        body_size: usize,
    ) -> Result<JoinHandle<R>, SubmissionFailure>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        if self.inner.runtime.is_shutdown() {
            trace!(target: POOL_LOG_TARGET, pool_id = self.inner.pool_id, "abandoned task during shutdown");
            let (sender, receiver) = rent_result_channel();
            cancel_joined_task(
                task.take()
                    .expect("shutdown cancellation consumes the body"),
                sender,
            );
            return Ok(JoinHandle::new(receiver));
        }

        let spawn_time = CLOCK.with_borrow_mut(fast_time::Clock::now);
        let group = self.inner.select_group();
        if self.inner.runtime.is_poisoned() {
            return Err(self.inner.reject_after_selection(task));
        }
        if self.inner.runtime.is_shutdown() {
            // Shutdown may have started while `select_group` ran; cancel before invoking the
            // task observer factory or allocating task storage.
            trace!(target: POOL_LOG_TARGET, pool_id = self.inner.pool_id, "abandoned task during shutdown");
            let (sender, receiver) = rent_result_channel();
            cancel_joined_task(
                task.take()
                    .expect("shutdown cancellation consumes the body"),
                sender,
            );
            return Ok(JoinHandle::new(receiver));
        }
        let state = self.inner.groups.resolve(group);
        let (sender, receiver) = rent_result_channel();
        let priority = TaskPriority::from_urgent(urgent);

        let submission = if let Some(dispatch) = self.inner.runtime.task_dispatch() {
            let mut reservation = JoinedReservation::new(task, sender, spawn_time);
            reservation = self.create_and_allocate(
                dispatch,
                group,
                priority,
                caller,
                body_size,
                reservation,
            )?;
            self.submit_joined_task(state, reservation.into_handle(), receiver, true, urgent)
        } else {
            let wrapped = wrap_task(
                task.take().expect("ordinary wrapping consumes the body"),
                sender,
                spawn_time,
            );
            self.submit_joined_wrapped(state, wrapped, receiver, urgent)
        }?;

        Ok(submission.0)
    }

    fn spawn_internal_and_forget<F>(
        &self,
        task: &mut Option<F>,
        urgent: bool,
        caller: &'static Location<'static>,
        body_size: usize,
    ) -> Result<(), SubmissionFailure>
    where
        F: FnOnce() + Send + 'static,
    {
        if self.inner.runtime.is_shutdown() {
            trace!(target: POOL_LOG_TARGET, pool_id = self.inner.pool_id, "abandoned task during shutdown");
            drop(
                task.take()
                    .expect("shutdown cancellation consumes the body"),
            );
            return Ok(());
        }

        let spawn_time = CLOCK.with_borrow_mut(fast_time::Clock::now);
        let group = self.inner.select_group();
        if self.inner.runtime.is_poisoned() {
            return Err(self.inner.reject_after_selection(task));
        }
        if self.inner.runtime.is_shutdown() {
            // Shutdown may have started while `select_group` ran; cancel before invoking the
            // task observer factory or allocating task storage.
            trace!(target: POOL_LOG_TARGET, pool_id = self.inner.pool_id, "abandoned task during shutdown");
            drop(
                task.take()
                    .expect("shutdown cancellation consumes the body"),
            );
            return Ok(());
        }
        let state = self.inner.groups.resolve(group);
        let priority = TaskPriority::from_urgent(urgent);

        if let Some(dispatch) = self.inner.runtime.task_dispatch() {
            let reservation = ForgetReservation::new(task, spawn_time);
            let reservation = self.create_and_allocate(
                dispatch,
                group,
                priority,
                caller,
                body_size,
                reservation,
            )?;
            _ = self
                .inner
                .enqueue_result::<true>(state, reservation.into_handle(), urgent)?;
        } else {
            let wrapped = wrap_task_and_forget(
                task.take().expect("ordinary wrapping consumes the body"),
                spawn_time,
            );
            self.submit_fire_and_forget_wrapped(state, wrapped, urgent)?;
        }
        Ok(())
    }

    /// Builds an observed task while retaining failure cleanup ownership through publication.
    fn create_and_allocate<T>(
        &self,
        dispatch: &TaskDispatch,
        group: WorkerGroupId,
        priority: TaskPriority,
        caller: &'static Location<'static>,
        body_size: usize,
        mut reservation: T,
    ) -> Result<T, SubmissionFailure>
    where
        T: TaskAllocation,
    {
        let allocation = catch_unwind(AssertUnwindSafe(|| {
            let info = TaskInfo::new(dispatch.pool_name(), group, priority, caller, body_size);
            dispatch
                .factory()
                .create_and_allocate(info, &mut reservation)
        }));
        if let Err(payload) = allocation {
            // Claim the factory failure before disposing retained dispatch state. Dropping the
            // factory capture can reenter the scheduler and must observe this poison first.
            let failures = self.inner.runtime.fail_for_submission(payload);
            let cleanup = discard_task_after_failure(reservation);
            return Err(SubmissionFailure::new(failures, cleanup));
        }
        let observer = allocation.expect("successful factory invocation retains its observer");
        reservation.initialize(observer);

        Ok(reservation)
    }

    fn submit_joined_task<R>(
        &self,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        receiver: events_once::PooledReceiver<TaskResult<R>>,
        track: bool,
        urgent: bool,
    ) -> Result<(JoinHandle<R>, AdmissionOutcome), SubmissionFailure>
    where
        R: Send + 'static,
    {
        debug_assert!(track);
        self.inner
            .submit_nested((Some(task), receiver), |submission| {
                let (task, _) = submission
                    .as_mut()
                    .expect("nested submission retains joined ownership");
                let task = task
                    .take()
                    .expect("joined admission consumes its task once");
                let outcome = self.inner.enqueue_result::<true>(state, task, urgent)?;
                let (_, receiver) = submission
                    .take()
                    .expect("admission transfers the retained receiver");
                Ok((JoinHandle::new(receiver), outcome))
            })
    }

    fn submit_joined_wrapped<R, T>(
        &self,
        state: &WorkerGroupState,
        wrapped: T,
        receiver: events_once::PooledReceiver<TaskResult<R>>,
        urgent: bool,
    ) -> Result<(JoinHandle<R>, AdmissionOutcome), SubmissionFailure>
    where
        R: Send + 'static,
        T: VicinalTask + TaskAdmissionTracking + 'static,
    {
        self.inner
            .submit_nested((Some(wrapped), receiver), |submission| {
                let (wrapped, _) = submission
                    .as_mut()
                    .expect("nested submission retains ownership");
                let task = allocate_task(wrapped);
                let outcome = if T::TRACK_ADMISSION {
                    self.inner.enqueue_result::<true>(state, task, urgent)?
                } else {
                    self.inner.enqueue_result::<false>(state, task, urgent)?
                };
                let (_, receiver) = submission.take().expect("admission consumes the receiver");
                Ok((JoinHandle::new(receiver), outcome))
            })
    }

    fn submit_fire_and_forget_wrapped<T>(
        &self,
        state: &WorkerGroupState,
        wrapped: T,
        urgent: bool,
    ) -> Result<AdmissionOutcome, SubmissionFailure>
    where
        T: VicinalTask + TaskAdmissionTracking + 'static,
    {
        self.inner.submit_nested(wrapped, |wrapped| {
            let task = allocate_task(wrapped);
            if T::TRACK_ADMISSION {
                self.inner.enqueue_result::<true>(state, task, urgent)
            } else {
                self.inner.enqueue_result::<false>(state, task, urgent)
            }
        })
    }
}

fn allocate_task<T: VicinalTask>(task: &mut Option<T>) -> ErasedTaskHandle {
    let slot = crate::alloc_uninit_task_slot();
    init_task(
        slot,
        task.take()
            .expect("initialization consumes the wrapped task"),
    )
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::Scheduler;

    assert_impl_all!(Scheduler: Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
}

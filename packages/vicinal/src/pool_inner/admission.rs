//! Submission ownership, policy selection and queue admission.

use std::any::Any;
#[cfg(test)]
use std::mem::take;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::thread::JoinHandle as ThreadJoinHandle;

use tracing::trace;

use crate::pool_inner::POOL_LOG_TARGET;
use crate::{ErasedTaskHandle, NEVER_POISONED, PoolInner, PoolRuntime, WorkerGroupState};

/// Outcome of attempting to enqueue a prepared task into a worker group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AdmissionOutcome {
    /// The task was pushed onto the worker group's queue.
    Admitted,
    /// The task was rejected because the pool had already started clean shutdown.
    RejectedByShutdown,
}

/// Carries a claimed infrastructure failure across nested submission boundaries.
///
/// `None` means another boundary already claimed the pool's original failure, so this submission
/// may report only the generic poisoned state.
pub(crate) struct SubmissionFailure {
    /// The first-claim owner, absent after another submission has taken the original panic.
    payload: Option<Box<dyn Any + Send>>,
}

impl SubmissionFailure {
    pub(crate) fn new(payload: Option<Box<dyn Any + Send>>) -> Self {
        Self { payload }
    }

    /// Transfers the owned cause or reports generic poisoning at the public boundary.
    pub(crate) fn resume(self) -> ! {
        if let Some(payload) = self.payload {
            resume_unwind(payload);
        }
        panic!("worker pool is poisoned");
    }
}

/// Cancels and drops a prepared task that was not admitted to a worker group queue.
fn cancel_rejected_task(runtime: &PoolRuntime, task: Option<ErasedTaskHandle>) {
    if let Some(mut task) = task {
        task.as_pin_mut().cancel(runtime);
        drop(task);
    }
}

impl PoolInner {
    /// Rejects ownership captured by a submission when selection exposes a new poison.
    pub(crate) fn reject_after_selection<T>(&self, task: &mut Option<T>) -> SubmissionFailure {
        let task = task
            .take()
            .expect("post-selection rejection consumes submission state once");
        self.reject_poisoned(task)
    }

    /// Holds caller-owned state outside fallible preparation and poisoned rejection.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit<T, R>(&self, task: T, action: impl FnOnce(&mut Option<T>) -> R) -> R {
        self.submit_result(task, |task| Ok(action(task)))
    }

    /// Completes a public submission after resolving ownership across its nested preparation.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit_result<T, R>(
        &self,
        task: T,
        action: impl FnOnce(&mut Option<T>) -> Result<R, SubmissionFailure>,
    ) -> R {
        match self.submit_nested(task, action) {
            Ok(result) => result,
            Err(failure) => failure.resume(),
        }
    }

    /// Retains a nested preparation failure until its public submission boundary.
    ///
    /// A nested joined submission may still own its receiver after another boundary claimed the
    /// original cause. Returning the claim explicitly prevents a later boundary from replacing
    /// that panic based on which task state the boundary still owns.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit_nested<T, R>(
        &self,
        task: T,
        action: impl FnOnce(&mut Option<T>) -> Result<R, SubmissionFailure>,
    ) -> Result<R, SubmissionFailure> {
        if self.runtime.is_poisoned() {
            return Err(self.reject_poisoned(task));
        }

        let mut task = Some(task);
        let result = catch_unwind(AssertUnwindSafe(|| action(&mut task)));

        match result {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(failure)) => {
                drop(task);
                Err(failure)
            }
            Err(payload) => {
                let payload = self.runtime.fail_for_submission(payload);
                drop(task);
                Err(SubmissionFailure::new(payload))
            }
        }
    }

    /// Rejects admission after the original failure has already been published.
    fn reject_poisoned<T>(&self, task: T) -> SubmissionFailure {
        let payload = self.runtime.take_failure();
        drop(task);
        SubmissionFailure::new(payload)
    }

    /// Admits a prepared task directly to policy-selected group storage.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn enqueue(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
    ) {
        match self.enqueue_result::<false>(state, task, urgent) {
            Ok(_) => {}
            Err(failure) => failure.resume(),
        }
    }

    /// Admits a task while retaining any claimed failure for an enclosing submission.
    ///
    /// Enqueues a prepared task into `state`, returning whether it was admitted or rejected by
    /// clean shutdown.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn enqueue_result<const TRACK_ADMISSION: bool>(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
    ) -> Result<AdmissionOutcome, SubmissionFailure> {
        let mut task = Some(task);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let shard_index = state.producer_shard();
            let shard = state.shard(shard_index);
            let mut queues = shard.queues.lock().expect(NEVER_POISONED);

            if self.runtime.is_poisoned() {
                drop(queues);
                panic!("worker pool is poisoned");
            }
            // SeqCst observes shutdown before the queue insertion decision and orders the
            // subsequent poison recheck with terminal publication.
            if queues.closed
                || self.runtime.is_shutdown()
                || state.shutdown_flag().load(Ordering::SeqCst)
            {
                drop(queues);
                assert!(!self.runtime.is_poisoned(), "worker pool is poisoned");
                return AdmissionOutcome::RejectedByShutdown;
            }

            let mut prepared = task
                .take()
                .expect("the queue branch is the only consumer of this prepared task");
            // The const branch removes the virtual no-op entirely from the ordinary task path.
            // Observed tasks need this under the queue lock so their drop can distinguish an
            // admitted-then-cancelled task from one rejected before admission.
            if TRACK_ADMISSION {
                prepared.as_pin_mut().mark_admitted();
            }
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
            target.push_back(prepared);
            queues.admitted_tasks = admitted_tasks;
            // Release stores publish only while the shard mutex protects their queue transition.
            if urgent {
                shard
                    .urgent_len
                    .store(queues.urgent.len(), Ordering::Release);
            } else {
                shard
                    .regular_len
                    .store(queues.regular.len(), Ordering::Release);
            }
            shard
                .admitted_tasks
                .store(admitted_tasks, Ordering::Release);
            if was_empty {
                let bit = 1_u64 << shard_index;
                // SeqCst participates in the empty-queue transition's parking handshake.
                if urgent {
                    state.urgent_non_empty().fetch_or(bit, Ordering::SeqCst);
                } else {
                    state.regular_non_empty().fetch_or(bit, Ordering::SeqCst);
                }
            }
            drop(queues);

            state.notify_after_enqueue(shard_index);
            #[cfg(test)]
            if let Some(after_admission) = state.after_admission.get() {
                after_admission();
            }
            AdmissionOutcome::Admitted
        }));

        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(payload) => {
                let payload = self.runtime.fail_for_submission(payload);
                cancel_rejected_task(&self.runtime, task.take());
                return Err(SubmissionFailure::new(payload));
            }
        };

        let diagnostic = match outcome {
            AdmissionOutcome::Admitted => catch_unwind(AssertUnwindSafe(|| {
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = self.pool_id,
                    description = %state.description,
                    urgent,
                    "spawned task"
                );
            })),
            AdmissionOutcome::RejectedByShutdown => catch_unwind(AssertUnwindSafe(|| {
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = self.pool_id,
                    description = %state.description,
                    "abandoned task during shutdown"
                );
            })),
        };

        if let Err(payload) = diagnostic {
            // Publish poison before disposing of a rejected task. A policy description can panic
            // while tracing; if cleanup also panics, it naturally overrides the original failure.
            let payload = self.runtime.fail_for_submission(payload);
            cancel_rejected_task(&self.runtime, task.take());
            return Err(SubmissionFailure::new(payload));
        }
        if outcome == AdmissionOutcome::RejectedByShutdown {
            let cancellation = catch_unwind(AssertUnwindSafe(|| {
                cancel_rejected_task(&self.runtime, task.take());
            }));
            if let Err(payload) = cancellation {
                let payload = self.runtime.fail_for_submission(payload);
                return Err(SubmissionFailure::new(payload));
            }
        }
        Ok(outcome)
    }

    /// Adapts controlled worker startup into the production admission path for race fixtures.
    #[cfg(test)]
    pub(crate) fn enqueue_with(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
        start: impl FnOnce(&mut Vec<ThreadJoinHandle<()>>),
    ) {
        let mut task = Some(task);
        if self.runtime.is_shutdown() {
            self.enqueue(
                state,
                task.take()
                    .expect("shutdown admission takes the still-owned task exactly once"),
                urgent,
            );
            return;
        }

        let mut started = Vec::new();
        let result = catch_unwind(AssertUnwindSafe(|| start(&mut started)));
        self.worker_handles
            .lock()
            .expect(NEVER_POISONED)
            .append(&mut started);
        // Shutdown may drain the fixture handles before the injected callback returns its
        // newly started handle. Publish then join any late handles to close that ownership gap.
        if self.runtime.is_shutdown() {
            let handles = take(&mut *self.worker_handles.lock().expect(NEVER_POISONED));
            for handle in handles {
                _ = handle.join();
            }
        }
        if let Err(payload) = result {
            let failures = self.runtime.fail_for_submission(payload);
            drop(
                task.take()
                    .expect("startup failure occurs before the task can leave its Option"),
            );
            SubmissionFailure::new(failures).resume();
        }

        self.enqueue(
            state,
            task.take()
                .expect("successful startup is the first branch that consumes this task"),
            urgent,
        );
    }
}

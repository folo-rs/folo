//! Submission ownership, policy selection and queue admission.

use std::any::Any;
#[cfg(test)]
use std::mem::take;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
#[cfg(test)]
use std::thread::JoinHandle as ThreadJoinHandle;

use event_listener::IntoNotification;
use tracing::trace;

use crate::hooks::{TaskHookPanic, TaskObserverPanic};
use crate::pool_inner::POOL_LOG_TARGET;
use crate::{
    ErasedTaskHandle, NEVER_POISONED, PanicFailures, PoolInner, WorkerGroupState,
    discard_task_after_failure,
};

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
    failures: Option<PanicFailures>,
    /// Whether the task was already inserted into the worker group queue before the failure
    /// occurred (for example, when post-admission diagnostic tracing panicked).
    admitted: bool,
}

impl SubmissionFailure {
    pub(crate) fn from_failures(failures: Option<PanicFailures>) -> Self {
        Self {
            failures,
            admitted: false,
        }
    }

    fn new(failures: Option<PanicFailures>, cleanup: Option<PanicFailures>) -> Self {
        let mut failure = Self {
            failures,
            admitted: false,
        };
        failure.append(cleanup);
        failure
    }

    /// Records whether the task had already been admitted before this failure was raised.
    fn admitted(mut self, admitted: bool) -> Self {
        self.admitted = admitted;
        self
    }

    /// Returns whether the task was inserted into the worker queue before this failure occurred.
    pub(crate) fn was_admitted(&self) -> bool {
        self.admitted
    }

    /// Retains cleanup failures behind an already-claimed primary panic.
    // Immediate disposal still contains cleanup panics and preserves the claimed primary.
    // The public contract does not promise the relative release order of secondary payloads.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn append(&mut self, cleanup: Option<PanicFailures>) {
        if let Some(cleanup) = cleanup {
            if is_hook_failure(cleanup.primary()) {
                let payload = unwrap_hook_payload(cleanup.into_primary());
                let cleanup = PanicFailures::new(payload);
                self.failures = Some(match self.failures.take() {
                    Some(earlier) => cleanup.promote_before(earlier),
                    None => cleanup,
                });
                return;
            }

            if let Some(failures) = &mut self.failures {
                failures.append(cleanup);
            } else {
                drop(cleanup);
            }
        }
    }

    /// Promotes an observer or hook panic over the failure the submission already owns.
    pub(crate) fn promote_panic(&mut self, payload: Box<dyn Any + Send>) {
        let cleanup = PanicFailures::new(payload);
        self.failures = Some(match self.failures.take() {
            Some(earlier) => cleanup.promote_before(earlier),
            None => cleanup,
        });
    }

    /// Transfers the owned cause or reports generic poisoning at the public boundary.
    pub(crate) fn resume(self) -> ! {
        if let Some(failures) = self.failures {
            if is_hook_failure(failures.primary()) {
                let payload = unwrap_hook_payload(failures.into_primary());
                std::panic::resume_unwind(payload);
            }

            failures.resume();
        }
        panic!("worker pool is poisoned");
    }
}

fn is_hook_failure(payload: &Box<dyn Any + Send>) -> bool {
    payload.is::<TaskObserverPanic>() || payload.is::<TaskHookPanic>()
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

impl PoolInner {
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
            Ok(result) => match result {
                Ok(result) => Ok(result),
                Err(mut failure) => {
                    failure.append(
                        task.and_then(|task| discard_task_after_failure(Some(&self.runtime), task)),
                    );
                    Err(failure)
                }
            },
            Err(payload) => {
                let failures = self.runtime.fail_for_submission(payload);
                let cleanup =
                    task.and_then(|task| discard_task_after_failure(Some(&self.runtime), task));
                Err(SubmissionFailure::new(failures, cleanup))
            }
        }
    }

    /// Rejects admission after the original failure has already been published.
    fn reject_poisoned<T>(&self, task: T) -> SubmissionFailure {
        let failures = self.runtime.take_failure();
        let cleanup = discard_task_after_failure(Some(&self.runtime), task);
        SubmissionFailure::new(failures, cleanup)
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
        let queue = if urgent {
            &state.urgent_queue
        } else {
            &state.regular_queue
        };
        let mut task = Some(task);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut queue = queue.lock().expect(NEVER_POISONED);

            if self.runtime.is_poisoned() {
                drop(queue);
                panic!("worker pool is poisoned");
            }
            if self.runtime.is_shutdown() {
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
            queue.push_back(prepared);
            // Keep the queue locked until the observation is published so a worker cannot
            // finish an admitted task before inspection can record the admission.
            state.record_task_admitted();
            drop(queue);
            state.wake_event.notify(1.additional());
            #[cfg(test)]
            if let Some(after_admission) = state.after_admission.get() {
                after_admission();
            }
            AdmissionOutcome::Admitted
        }));

        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(payload) => {
                let failures = self.runtime.fail_for_submission(payload);
                let cleanup = task
                    .take()
                    .and_then(|task| discard_task_after_failure(Some(&self.runtime), task));
                return Err(SubmissionFailure::new(failures, cleanup));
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
            // while tracing, and the task's destructor may independently panic during rejection.
            let failures = self.runtime.fail_for_submission(payload);
            let cleanup = task
                .take()
                .and_then(|task| discard_task_after_failure(Some(&self.runtime), task));
            let was_admitted = outcome == AdmissionOutcome::Admitted;
            return Err(SubmissionFailure::new(failures, cleanup).admitted(was_admitted));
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
            let cleanup = discard_task_after_failure(
                Some(&self.runtime),
                task.take()
                    .expect("startup failure occurs before the task can leave its Option"),
            );
            SubmissionFailure::new(failures, cleanup).resume();
        }

        self.enqueue(
            state,
            task.take()
                .expect("successful startup is the first branch that consumes this task"),
            urgent,
        );
    }
}

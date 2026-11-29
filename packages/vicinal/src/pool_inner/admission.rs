//! Submission ownership, policy selection and queue admission.

#[cfg(test)]
use std::mem::take;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
#[cfg(test)]
use std::ptr::eq as ptr_eq;
use std::sync::Arc;
#[cfg(test)]
use std::thread::JoinHandle as ThreadJoinHandle;

use event_listener::IntoNotification;
use tracing::trace;

#[cfg(test)]
use crate::SubmissionTarget;
use crate::pool_inner::POOL_LOG_TARGET;
use crate::{
    ErasedTaskHandle, NEVER_POISONED, PoolInner, WorkerGroupState, discard_task_after_failure,
};

impl PoolInner {
    /// Holds caller-owned state outside fallible preparation and poisoned rejection.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit<T, R>(&self, task: T, action: impl FnOnce(&mut Option<T>) -> R) -> R {
        if self.runtime.is_poisoned() {
            self.reject_poisoned(task);
        }

        let mut task = Some(task);
        let result = catch_unwind(AssertUnwindSafe(|| action(&mut task)));

        match result {
            Ok(result) => result,
            Err(payload) => {
                // Inner submission boundaries already claimed a first cause and retained no
                // caller-owned state. Let that exact payload continue through outer boundaries.
                if self.runtime.is_poisoned() && task.is_none() {
                    resume_unwind(payload);
                }

                let failures = self.runtime.fail_for_submission(payload);
                let cleanup = task.and_then(discard_task_after_failure);
                Self::poison(failures, cleanup);
            }
        }
    }

    /// Rejects admission after the original failure has already been published.
    fn reject_poisoned<T>(&self, task: T) -> ! {
        let mut failures = self.runtime.take_failure();
        let cleanup = discard_task_after_failure(task);
        if let Some(retained) = &mut failures {
            if let Some(cleanup) = cleanup {
                retained.append(cleanup);
            }
        } else {
            drop(cleanup);
        }

        if let Some(failures) = failures {
            failures.resume();
        }
        panic!("worker pool is poisoned");
    }

    /// Admits a prepared task directly to policy-selected group storage.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn enqueue(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
    ) {
        let queue = if urgent {
            &state.urgent_queue
        } else {
            &state.regular_queue
        };
        let mut task = Some(task);
        let admitted = catch_unwind(AssertUnwindSafe(|| {
            let mut queue = queue.lock().expect(NEVER_POISONED);

            if self.runtime.is_poisoned() {
                drop(queue);
                panic!("worker pool is poisoned");
            }
            if self.runtime.is_shutdown() {
                return ControlFlow::Break(());
            }

            queue.push_back(
                task.take()
                    .expect("the queue branch is the only consumer of this prepared task"),
            );
            ControlFlow::Continue(())
        }));

        let admitted = match admitted {
            Ok(admitted) => admitted,
            Err(payload) => {
                let failures = self.runtime.fail_for_submission(payload);
                let cleanup = task.take().and_then(discard_task_after_failure);
                Self::poison(failures, cleanup);
            }
        };

        match admitted {
            ControlFlow::Continue(()) => {
                state.record_task_spawned();
                state.wake_event.notify(1.additional());
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = self.pool_id,
                    description = %state.description,
                    urgent,
                    "spawned task"
                );
            }
            ControlFlow::Break(()) => {
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = self.pool_id,
                    description = %state.description,
                    "abandoned task during shutdown"
                );
            }
        }
    }

    /// Adapts controlled worker startup into the production admission path for race fixtures.
    #[cfg(test)]
    pub(crate) fn enqueue_with(
        self: &Arc<Self>,
        target: SubmissionTarget,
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
                task.take()
                    .expect("startup failure occurs before the task can leave its Option"),
            );
            Self::poison(failures, cleanup);
        }

        let selected = self.groups.group_id(target.group);
        let selected = self.groups.resolve(selected);
        assert!(ptr_eq(state, selected));
        self.enqueue(
            state,
            task.take()
                .expect("successful startup is the first branch that consumes this task"),
            urgent,
        );
    }
}

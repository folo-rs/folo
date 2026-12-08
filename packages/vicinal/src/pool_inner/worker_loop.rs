//! Worker-side policy updates and wake coordination around individual task execution.

use std::ops::ControlFlow;
use std::sync::atomic::Ordering;

use event_listener::{Listener, listener};
use tracing::trace;

use crate::hooks::WorkerEvent;
use crate::pool_inner::POOL_LOG_TARGET;
use crate::pool_runtime::ReservedCallbackFailure;
use crate::worker_core::WorkerTaskFailure;
use crate::{
    IterationResult, NEVER_POISONED, PanicFailures, PoolRuntime, WorkerCore, WorkerGroupState,
    metrics,
};

/// Keeps worker failure publication pending until the task's remaining cleanup has completed.
enum ExecutionPublication<'a> {
    Reserved(ReservedCallbackFailure<'a>),
    Secondary(PanicFailures),
}

/// Publishes pending worker metrics during normal return or unwinding.
struct WorkerMetricsExitPush {
    has_unpushed_metrics: bool,
}

impl Drop for WorkerMetricsExitPush {
    fn drop(&mut self) {
        if self.has_unpushed_metrics {
            metrics::push_worker_metrics();
        }
    }
}

/// Runs one worker through policy updates, task dispatch and wake/lost-notification handling.
///
/// Returns whether leaving this loop is cleanup of the pool's primary failure.
///
/// Ref: docs/implementation/worker-lifecycle.md, "Affinity and failure coordination".
// A stripped or nonblocking worker loop can strand accepted work indefinitely.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn worker_loop_with(
    runtime: &PoolRuntime,
    state: &WorkerGroupState,
    group_id: crate::worker_policy::WorkerGroupId,
    worker_index: u32,
    mut revision: usize,
    update: &mut Option<Box<dyn FnMut() + Send>>,
) -> bool {
    let mut metrics_exit_push = WorkerMetricsExitPush {
        has_unpushed_metrics: false,
    };
    let pool_id = runtime.pool_id();
    let core = WorkerCore::new(&state.queues, &state.shutdown_flag);
    loop {
        if refresh_update(state, &mut revision, update).is_break() {
            break;
        }

        let outcome = core.run_one_iteration_with_worker(
            Some(runtime),
            WorkerEvent::new(runtime.pool_name(), group_id),
            || refresh_update(state, &mut revision, update).is_continue(),
            |failures| match runtime.reserve_callback_failure(failures) {
                Ok(reservation) => (ExecutionPublication::Reserved(reservation), true),
                Err(failures) => (ExecutionPublication::Secondary(failures), false),
            },
        );
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(WorkerTaskFailure::Execution(publication, cleanup)) => {
                metrics_exit_push.has_unpushed_metrics = true;
                match publication {
                    ExecutionPublication::Reserved(reservation) => {
                        reservation.finish(cleanup);
                        return true;
                    }
                    ExecutionPublication::Secondary(failures) => {
                        if let Some(cleanup) = cleanup {
                            runtime.fail_task_cleanup(cleanup);
                        }
                        runtime.fail(failures);
                        return false;
                    }
                }
            }
            Err(WorkerTaskFailure::Cancellation {
                cleanup,
                handling_selected_failure,
            }) => {
                return runtime.fail_task_cleanup(cleanup) || handling_selected_failure;
            }
        };

        match outcome {
            IterationResult::ExecutedUrgent | IterationResult::ExecutedRegular => {
                metrics_exit_push.has_unpushed_metrics = true;
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id,
                    description = %state.description,
                    worker_index,
                    "executed task"
                );
            }
            IterationResult::Shutdown => break,
            IterationResult::WaitingForWork => {
                if metrics_exit_push.has_unpushed_metrics {
                    metrics::push_worker_metrics();
                    metrics_exit_push.has_unpushed_metrics = false;
                }

                listener!(state.wake_event => listener);

                // A change between the worker core's empty observation and listener
                // registration cannot notify this listener. Recheck every possible change
                // after registration; only an unchanged state is allowed to sleep.
                if !state.queues.lock().expect(NEVER_POISONED).is_empty()
                    || state.shutdown_flag.load(Ordering::Acquire)
                    || state.update_revision.load(Ordering::Acquire) != revision
                {
                    continue;
                }

                #[cfg(test)]
                if let Some(before_wait) = state.before_wait.get() {
                    before_wait(worker_index, revision);
                }

                listener.wait();
            }
        }
    }
    runtime.stopped_for_failure()
}

/// Applies a pending policy update and advances this worker's local cursor.
///
/// The worker captures the request before invoking policy code. A request published during the
/// callback therefore remains newer than the captured cursor and runs at the next boundary.
/// Checks only the group-local shutdown flag so the worker hot loop never touches mutable
/// pool-wide state.
#[cfg_attr(test, mutants::skip)]
fn refresh_update(
    state: &WorkerGroupState,
    revision: &mut usize,
    update: &mut Option<Box<dyn FnMut() + Send>>,
) -> ControlFlow<()> {
    loop {
        if state.shutdown_flag.load(Ordering::Acquire) {
            return ControlFlow::Break(());
        }

        let latest = state.update_revision.load(Ordering::Acquire);
        if latest == *revision {
            return ControlFlow::Continue(());
        }

        if let Some(update) = update.as_deref_mut() {
            update();
        }
        *revision = latest;
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{ErasedTaskHandle, VicinalTask, init_task};

    /// Observes whether the final pending update ran before this dequeued task started.
    struct ObserveUpdate {
        applied: Arc<AtomicUsize>,
        observed: Arc<AtomicUsize>,
    }

    impl VicinalTask for ObserveUpdate {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>) {
            self.observed
                .store(self.applied.load(Ordering::Acquire), Ordering::Release);
        }
    }

    #[test]
    fn update_published_during_post_dequeue_callback_precedes_task() {
        let state = Arc::new(WorkerGroupState::new("updates", false));
        let applied = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(AtomicUsize::new(0));
        let slot = crate::alloc_uninit_task_slot();
        let task: ErasedTaskHandle = init_task(
            slot,
            ObserveUpdate {
                applied: Arc::clone(&applied),
                observed: Arc::clone(&observed),
            },
        );
        state.queues.lock().unwrap().push(task, false);
        state.update_revision.store(1, Ordering::Release);

        let mut revision = 0;
        let mut calls = 0_u8;
        let mut update: Option<Box<dyn FnMut() + Send>> = Some(Box::new({
            let state = Arc::clone(&state);
            let applied = Arc::clone(&applied);
            move || {
                calls = calls
                    .checked_add(1)
                    .expect("the test publishes only one nested update");
                if calls == 1 {
                    state.update_revision.fetch_add(1, Ordering::Release);
                }
                applied.store(calls.into(), Ordering::Release);
            }
        }));
        let core = WorkerCore::new(&state.queues, &state.shutdown_flag);
        let runtime = PoolRuntime::new(
            0,
            "updates".to_string(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );

        let outcome = core
            .run_one_iteration_with(
                Some(&runtime),
                || {
                    assert!(refresh_update(&state, &mut revision, &mut update).is_continue());
                    true
                },
                |_| -> (bool, bool) { panic!("the test task has no infrastructure failure") },
            )
            .unwrap();

        assert_eq!(outcome, IterationResult::ExecutedRegular);
        assert_eq!(observed.load(Ordering::Acquire), 2);
    }

    #[test]
    fn shutdown_while_new_update_is_pending_abandons_dequeued_task() {
        let state = Arc::new(WorkerGroupState::new("shutdown-update", false));
        let runtime = PoolRuntime::new(
            0,
            "shutdown-update".to_string(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        runtime.register_group(&state);
        let applied = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let slot = crate::alloc_uninit_task_slot();
        state.queues.lock().unwrap().push(
            init_task(
                slot,
                ObserveUpdate {
                    applied: Arc::clone(&applied),
                    observed: Arc::clone(&observed),
                },
            ),
            false,
        );
        state.update_revision.store(1, Ordering::Release);

        let mut revision = 0;
        let mut update: Option<Box<dyn FnMut() + Send>> = Some(Box::new({
            let state = Arc::clone(&state);
            let runtime = Arc::clone(&runtime);
            let calls = Arc::clone(&calls);
            move || {
                calls.fetch_add(1, Ordering::Release);
                state.update_revision.fetch_add(1, Ordering::Release);
                runtime.stop_workers();
            }
        }));
        let core = WorkerCore::new(&state.queues, &state.shutdown_flag);

        let outcome = core
            .run_one_iteration_with(
                Some(&runtime),
                || refresh_update(&state, &mut revision, &mut update).is_continue(),
                |_| -> (bool, bool) { panic!("clean shutdown must not poison this test runtime") },
            )
            .unwrap();

        assert_eq!(outcome, IterationResult::Shutdown);
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(observed.load(Ordering::Acquire), 0);
        assert!(runtime.is_shutdown());
    }
}

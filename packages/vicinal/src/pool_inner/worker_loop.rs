//! Worker-side policy updates and wake coordination around individual task execution.

use std::sync::atomic::Ordering;

use event_listener::{Listener, listener};
use tracing::trace;

use crate::pool_inner::POOL_LOG_TARGET;
use crate::{IterationResult, NEVER_POISONED, PoolRuntime, WorkerCore, WorkerGroupState};

/// Runs one worker through policy updates, task dispatch and wake/lost-notification handling.
///
/// Ref: docs/implementation.md, "Affinity and failure coordination".
// A stripped or nonblocking worker loop can strand accepted work indefinitely.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn worker_loop_with(
    runtime: &PoolRuntime,
    state: &WorkerGroupState,
    worker_index: u32,
    mut revision: usize,
    mut update: Option<Box<dyn FnMut() + Send>>,
) {
    let core = WorkerCore::new(
        &state.urgent_queue,
        &state.regular_queue,
        &state.shutdown_flag,
    );
    loop {
        if runtime.is_shutdown() {
            break;
        }

        refresh_update(state, &mut revision, &mut update);

        let outcome = core.run_one_iteration_with(
            || {
                if runtime.is_shutdown() {
                    return false;
                }

                refresh_update(state, &mut revision, &mut update);

                !runtime.is_shutdown()
            },
            |failures| runtime.fail(failures),
        );
        let Ok(outcome) = outcome else {
            break;
        };

        match outcome {
            IterationResult::ExecutedUrgent | IterationResult::ExecutedRegular => {
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = runtime.pool_id(),
                    label = state.label.as_ref(),
                    worker_index,
                    "executed task"
                );
            }
            IterationResult::Shutdown => break,
            IterationResult::WaitingForWork => {
                listener!(state.wake_event => listener);

                // A change between the worker core's empty observation and listener
                // registration cannot notify this listener. Recheck every possible change
                // after registration; only an unchanged state is allowed to sleep.
                if !state.urgent_queue.lock().expect(NEVER_POISONED).is_empty()
                    || !state.regular_queue.lock().expect(NEVER_POISONED).is_empty()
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
}

/// Applies a pending policy update and advances this worker's local cursor.
///
/// The worker captures the request before invoking policy code. A request published during the
/// callback therefore remains newer than the captured cursor and runs at the next boundary.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn refresh_update(
    state: &WorkerGroupState,
    revision: &mut usize,
    update: &mut Option<Box<dyn FnMut() + Send>>,
) {
    let latest = state.update_revision.load(Ordering::Acquire);
    if latest == *revision {
        return;
    }

    if let Some(update) = update.as_deref_mut() {
        update();
    }
    *revision = latest;
}

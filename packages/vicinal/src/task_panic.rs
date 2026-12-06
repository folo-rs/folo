//! Panic payload ownership and bounded disposal during task and pool cleanup.

use std::any::Any;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::forget;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use tracing::error;

use crate::hooks::{TaskHookPanic, TaskObserverPanic};
use crate::{PoolRuntime, TASK_LOG_TARGET};

// Ordinary payload chains require at most a few attempts. This finite budget prevents a
// deliberately recursive destructor from turning terminal cleanup into an unbounded panic loop.
const PANIC_DISPOSAL_ATTEMPTS: usize = 8;

thread_local! {
    static CLEANING_TASK_AFTER_FAILURE: TaskFailureCleanupThreadState =
        const { TaskFailureCleanupThreadState::new() };
    // This non-destructible token remains addressable after destructible thread-local state starts
    // dropping. A nonzero-sized value gives every thread a distinct address for fallback scopes.
    static FAILURE_CLEANUP_THREAD_TOKEN: u8 = const { 0 };
}

pub(crate) fn cleaning_task_after_failure(runtime: &PoolRuntime) -> bool {
    let thread_token = failure_cleanup_thread_token();
    let thread_local = CLEANING_TASK_AFTER_FAILURE.try_with(|state| {
        state
            .scopes
            .borrow()
            .iter()
            .any(|active| std::ptr::eq(*active, runtime))
    });
    thread_local.unwrap_or_else(|_| runtime.failure_cleanup_scope_in_fallback(thread_token))
}

/// Returns the stable address of this thread's non-destructible cleanup token.
fn failure_cleanup_thread_token() -> usize {
    FAILURE_CLEANUP_THREAD_TOKEN.with(|token| std::ptr::from_ref(token) as usize)
}

/// Owns active cleanup scopes while the thread-local key remains available.
struct TaskFailureCleanupThreadState {
    scopes: RefCell<Vec<*const PoolRuntime>>,
    #[cfg(test)]
    teardown: RefCell<Option<Box<dyn FnOnce()>>>,
}

impl TaskFailureCleanupThreadState {
    const fn new() -> Self {
        Self {
            scopes: RefCell::new(Vec::new()),
            #[cfg(test)]
            teardown: RefCell::new(None),
        }
    }
}

#[cfg(test)]
impl Drop for TaskFailureCleanupThreadState {
    fn drop(&mut self) {
        if let Some(teardown) = self.teardown.get_mut().take() {
            teardown();
        }
    }
}

#[derive(Clone, Copy)]
enum TaskFailureCleanupStorage {
    ThreadLocal,
    RuntimeFallback,
}

/// Restores one nested cleanup scope without invoking user code while changing membership.
struct TaskFailureCleanupRestore<'a> {
    runtime: &'a PoolRuntime,
    thread_token: usize,
    storage: TaskFailureCleanupStorage,
}

impl Drop for TaskFailureCleanupRestore<'_> {
    fn drop(&mut self) {
        match self.storage {
            TaskFailureCleanupStorage::ThreadLocal => {
                CLEANING_TASK_AFTER_FAILURE
                    .try_with(|state| {
                        state
                            .scopes
                            .borrow_mut()
                            .pop()
                            .expect("each cleanup scope guard removes the scope it pushed");
                    })
                    .expect("a thread-local cleanup guard outlives its scope");
            }
            TaskFailureCleanupStorage::RuntimeFallback => {
                self.runtime.leave_failure_cleanup_scope(self.thread_token);
            }
        }
    }
}

pub(crate) fn with_task_failure_cleanup<T>(runtime: &PoolRuntime, action: impl FnOnce() -> T) -> T {
    let thread_token = failure_cleanup_thread_token();
    // Borrowed storage and every synchronization lock end before cleanup-owned destructors run.
    let storage = match CLEANING_TASK_AFTER_FAILURE.try_with(|state| {
        state.scopes.borrow_mut().push(runtime);
    }) {
        Ok(()) => TaskFailureCleanupStorage::ThreadLocal,
        Err(_) => {
            runtime.enter_failure_cleanup_scope(thread_token);
            TaskFailureCleanupStorage::RuntimeFallback
        }
    };
    let restore = TaskFailureCleanupRestore {
        runtime,
        thread_token,
        storage,
    };
    let result = action();
    drop(restore);
    result
}

/// Retains the first infrastructure panic through terminal cleanup and reporting.
///
/// Later failures remain secondary diagnostics. They never replace the original cause or
/// interrupt cleanup while their payloads are being destroyed.
#[derive(Debug)]
pub(crate) struct PanicFailures {
    primary: Option<Box<dyn Any + Send>>,
    secondary: Vec<Box<dyn Any + Send>>,
}

impl PanicFailures {
    pub(crate) fn new(payload: Box<dyn Any + Send>) -> Self {
        Self {
            primary: Some(payload),
            secondary: Vec::new(),
        }
    }

    pub(crate) fn primary(&self) -> &Box<dyn Any + Send> {
        self.primary
            .as_ref()
            .expect("a failure owner keeps its primary payload until extraction")
    }

    /// Appends later failures without running any payload destructors.
    pub(crate) fn append(&mut self, mut later: Self) {
        self.secondary.extend(later.primary.take());
        self.secondary.append(&mut later.secondary);
    }

    /// Makes a failure raised during cleanup primary over the failure it handled.
    pub(crate) fn promote_before(mut self, mut earlier: Self) -> Self {
        self.secondary.extend(earlier.primary.take());
        self.secondary.append(&mut earlier.secondary);
        self
    }

    /// Moves the original panic out without dropping the remaining owned failures.
    pub(crate) fn take_primary(&mut self) -> Box<dyn Any + Send> {
        self.primary
            .take()
            .expect("a failure owner keeps its primary payload until extraction")
    }

    /// Reconstructs ownership around an already-extracted primary and retained secondaries.
    pub(crate) fn with_primary(mut self, primary: Box<dyn Any + Send>) -> Self {
        self.primary = Some(primary);
        self
    }

    /// Lets diagnostics fail independently of the remaining cleanup work.
    pub(crate) fn record_diagnostic(&mut self, diagnostic: impl FnOnce()) {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(diagnostic)) {
            self.secondary.push(payload);
        }
    }

    /// Releases secondary payloads while transferring the original panic to its observer.
    pub(crate) fn into_primary(self) -> Box<dyn Any + Send> {
        let mut this = self;
        this.primary
            .take()
            .expect("the original failure remains owned until extraction")
    }

    /// Propagates the original cause after cleanup.
    pub(crate) fn resume(self) -> ! {
        resume_unwind(self.into_primary());
    }

    fn discard_payloads(&mut self) {
        if let Some(payload) = self.primary.take() {
            discard_panic_safely(payload);
        }
        for payload in self.secondary.drain(..) {
            discard_panic_safely(payload);
        }
    }
}

impl Drop for PanicFailures {
    fn drop(&mut self) {
        self.discard_payloads();
    }
}

/// Owns a task-panic payload without exposing it to infrastructure-failure cleanup.
///
/// Either endpoint of the task result channel may be dropped without inspecting the panic.
/// `TaskPanic` keeps responsibility for that payload in one place: extracting the payload transfers
/// it to the caller, while ordinary destruction routes it through the protected panic-disposal
/// boundary. A task panic therefore does not poison the pool merely because the caller discards it.
#[derive(Debug)]
pub(crate) struct TaskPanic {
    payload: Option<Box<dyn Any + Send>>,
}

impl TaskPanic {
    pub(crate) fn new(payload: Box<dyn Any + Send>) -> Self {
        Self {
            payload: Some(payload),
        }
    }

    pub(crate) fn into_payload(mut self) -> Box<dyn Any + Send> {
        self.payload
            .take()
            .expect("the consuming method takes ownership before Drop can access the payload")
    }
}

impl Drop for TaskPanic {
    // The tracing integration target observes the diagnostic emitted on this path. A no-op here
    // still drops the payload field, so library-only mutation tests cannot distinguish the
    // diagnostic path from ordinary field destruction without installing a competing subscriber.
    #[cfg_attr(test, mutants::skip)]
    fn drop(&mut self) {
        if let Some(payload) = self.payload.take() {
            discard_panic(payload);
        }
    }
}

/// Extracts a human-readable message from the usual `&str` and `String` panic payloads.
pub(crate) fn extract_panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(failure) = payload.downcast_ref::<TaskObserverPanic>() {
        extract_panic_message(failure.payload())
    } else if let Some(failure) = payload.downcast_ref::<TaskHookPanic>() {
        extract_panic_message(failure.payload())
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Drops a captured panic without allowing its destructor or diagnostics to unwind.
// The tracing integration target asserts the diagnostic emitted on this path. A no-op still drops
// the argument, so library-only mutation tests cannot distinguish reporting from ordinary
// argument destruction without installing a competing subscriber.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn discard_panic(payload: Box<dyn Any + Send>) {
    if let Err(replacement) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        let mut failures = PanicFailures::new(replacement);
        failures.record_diagnostic(|| {
            error!(
                target: TASK_LOG_TARGET,
                "panic payload destruction failed"
            );
        });
        failures.resume();
    }
}

/// Drops an infrastructure payload without allowing secondary destruction to escape the owner.
pub(crate) fn discard_panic_safely(payload: Box<dyn Any + Send>) {
    let mut current = Some(payload);
    let mut pending = VecDeque::new();

    for _ in 0..PANIC_DISPOSAL_ATTEMPTS {
        let Some(payload) = current.take().or_else(|| pending.pop_front()) else {
            return;
        };
        let replacement = catch_unwind(AssertUnwindSafe(|| drop(payload))).err();
        let Some(replacement) = replacement else {
            continue;
        };

        let message = extract_panic_message(&replacement);
        pending.push_back(replacement);
        if let Err(diagnostic) = catch_unwind(AssertUnwindSafe(|| {
            error!(
                target: TASK_LOG_TARGET,
                message,
                "panic payload destruction failed"
            );
        })) {
            pending.push_back(diagnostic);
        }
    }

    if let Some(payload) = current {
        forget(payload);
    }
    for payload in pending {
        // The payload crossed the exceptional-disposal budget. Forgetting this terminal
        // remainder prevents another destructor from escaping or recursively extending cleanup.
        forget(payload);
    }
}

/// Drops task state after a failure and returns any incidental cleanup panic.
// None would leave a destructor panic without a cleanup failure that the owning boundary must
// propagate, stranding failure-handling fixtures that wait for that propagation.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn discard_task_after_failure<T>(
    runtime: Option<&PoolRuntime>,
    task: T,
) -> Option<PanicFailures> {
    let payload = if let Some(runtime) = runtime {
        with_task_failure_cleanup(runtime, || {
            catch_unwind(AssertUnwindSafe(|| drop(task))).err()
        })
    } else {
        catch_unwind(AssertUnwindSafe(|| drop(task))).err()
    };
    let payload = payload?;
    let message = extract_panic_message(&payload);
    let mut failures = PanicFailures::new(payload);
    failures.record_diagnostic(|| {
        error!(
            target: TASK_LOG_TARGET,
            message,
            "task cleanup failed while handling an infrastructure failure"
        );
    });
    Some(failures)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::any::Any;
    use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use std::thread;

    use super::*;
    use crate::Pool;

    #[test]
    fn extract_panic_message_handles_str_ref() {
        let payload: Box<dyn Any + Send> = Box::new("panic message");
        let message = extract_panic_message(&payload);

        assert_eq!(message, "panic message");
    }

    #[test]
    fn extract_panic_message_handles_string() {
        let payload: Box<dyn Any + Send> = Box::new("owned panic".to_string());
        let message = extract_panic_message(&payload);

        assert_eq!(message, "owned panic");
    }

    #[test]
    fn extract_panic_message_handles_unknown_type() {
        let payload: Box<dyn Any + Send> = Box::new(42_i32);
        let message = extract_panic_message(&payload);

        assert_eq!(message, "unknown panic payload");
    }

    #[test]
    fn extract_panic_message_unwraps_callback_markers() {
        let observer: Box<dyn Any + Send> =
            Box::new(TaskObserverPanic::new(Box::new("observer marker cause")));
        let hook: Box<dyn Any + Send> = Box::new(TaskHookPanic::new(Box::new("hook marker cause")));

        assert_eq!(extract_panic_message(&observer), "observer marker cause");
        assert_eq!(extract_panic_message(&hook), "hook marker cause");
    }

    #[test]
    fn diagnostic_callback_runs_and_its_panic_stays_secondary() {
        let callback_ran = Arc::new(AtomicBool::new(false));
        let mut failures = PanicFailures::new(Box::new("original"));
        failures.record_diagnostic({
            let callback_ran = Arc::clone(&callback_ran);
            move || callback_ran.store(true, Ordering::Relaxed)
        });
        failures.record_diagnostic(|| panic_any("diagnostic"));

        assert!(callback_ran.load(Ordering::Relaxed));
        let primary = failures.into_primary();
        assert_eq!(
            primary
                .downcast::<&'static str>()
                .expect("the original failure remains the primary payload"),
            Box::new("original")
        );
    }

    #[test]
    fn recursive_payload_disposal_is_bounded() {
        // The terminal payload is deliberately forgotten. A zero-sized payload exercises
        // that path without leaking a fixture allocation or reference-counted counter.
        // The counter belongs to this test alone; no cross-thread publication is involved.
        static DROPS: AtomicUsize = AtomicUsize::new(0);

        /// Replaces itself indefinitely, so returning proves that disposal is bounded.
        struct RecursivePayload;

        impl Drop for RecursivePayload {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
                panic_any(Self);
            }
        }

        testing::with_watchdog(|| {
            DROPS.store(0, Ordering::Relaxed);
            discard_panic_safely(Box::new(RecursivePayload));

            // The attempt count is tuning, not an API promise.
            assert_ne!(DROPS.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn finite_payload_chain_releases_its_captures() {
        /// Counts destruction of each payload in an ordinary terminating panic chain.
        struct Payload {
            remaining: usize,
            drops: Arc<AtomicUsize>,
        }

        impl Drop for Payload {
            fn drop(&mut self) {
                // All destruction and observation occur on this test's thread.
                self.drops.fetch_add(1, Ordering::Relaxed);
                if self.remaining != 0 {
                    panic_any(Self {
                        remaining: self.remaining - 1,
                        drops: Arc::clone(&self.drops),
                    });
                }
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        discard_panic_safely(Box::new(Payload {
            // One replacement exercises cleanup of both the original and caught payload.
            remaining: 1,
            drops: Arc::clone(&drops),
        }));

        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert_eq!(Arc::strong_count(&drops), 1);
    }

    #[test]
    fn tls_teardown_submission_delivers_original_failure_with_cleanup_scope() {
        #[derive(Debug, Eq, PartialEq)]
        enum TeardownOutcome {
            OriginalFailure,
            DifferentFailure,
            NoPanic,
        }

        /// Checks cleanup membership while re-entering the same poisoned pool.
        struct ReentrantCapture {
            runtime: Arc<PoolRuntime>,
            scheduler: crate::Scheduler,
            observed: Arc<AtomicBool>,
        }

        impl Drop for ReentrantCapture {
            fn drop(&mut self) {
                self.observed.store(
                    cleaning_task_after_failure(&self.runtime),
                    Ordering::Release,
                );
                // The nested submission encounters generic poisoning. Cleanup containment must
                // keep that incidental panic secondary to the outer submission's original cause.
                _ = catch_unwind(AssertUnwindSafe(|| {
                    self.scheduler.spawn_and_forget(|| ());
                }));
            }
        }

        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let runtime = Arc::clone(&pool.inner.runtime);
        assert!(runtime.fail(PanicFailures::new(Box::new(
            "original TLS teardown failure"
        ))));
        let observed = Arc::new(AtomicBool::new(false));
        let (outcome_sender, outcome_receiver) = channel();
        let teardown = thread::spawn({
            let runtime = Arc::clone(&runtime);
            let observed = Arc::clone(&observed);
            move || {
                CLEANING_TASK_AFTER_FAILURE
                    .try_with(|state| {
                        *state.teardown.borrow_mut() = Some(Box::new(move || {
                            let result = catch_unwind(AssertUnwindSafe(|| {
                                scheduler.spawn_and_forget({
                                    let capture = ReentrantCapture {
                                        runtime,
                                        scheduler: scheduler.clone(),
                                        observed,
                                    };
                                    move || drop(capture)
                                });
                            }));
                            let outcome = match result {
                                Ok(()) => TeardownOutcome::NoPanic,
                                Err(payload)
                                    if payload.downcast_ref::<&str>()
                                        == Some(&"original TLS teardown failure") =>
                                {
                                    TeardownOutcome::OriginalFailure
                                }
                                Err(_) => TeardownOutcome::DifferentFailure,
                            };
                            // A disconnected receiver must not turn TLS teardown into a second
                            // panic and abort the process.
                            _ = outcome_sender.send(outcome);
                        }));
                    })
                    .expect("the teardown fixture initializes the cleanup thread-local key");
            }
        });

        teardown.join().unwrap();
        assert_eq!(
            outcome_receiver.recv().unwrap(),
            TeardownOutcome::OriginalFailure
        );
        assert!(observed.load(Ordering::Acquire));
    }

    #[test]
    fn nested_a_b_a_cleanup_preserves_each_pool_membership() {
        let first = PoolRuntime::new(
            0,
            "outer-cleanup".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let second = PoolRuntime::new(
            1,
            "inner-cleanup".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );

        with_task_failure_cleanup(&first, || {
            with_task_failure_cleanup(&second, || {
                with_task_failure_cleanup(&first, || {
                    assert!(cleaning_task_after_failure(&first));
                    assert!(cleaning_task_after_failure(&second));
                });
                assert!(cleaning_task_after_failure(&first));
                assert!(cleaning_task_after_failure(&second));
            });
            assert!(cleaning_task_after_failure(&first));
            assert!(!cleaning_task_after_failure(&second));
        });
        assert!(!cleaning_task_after_failure(&first));
        assert!(!cleaning_task_after_failure(&second));
    }
}

//! Panic payload ownership and bounded disposal during task and pool cleanup.

use std::any::Any;
use std::mem::replace;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use tracing::error;

use crate::TASK_LOG_TARGET;

/// Defers panic-payload destruction until the boundary finishes its recovery work.
///
/// Failure handling can itself panic, for example while dropping task captures or formatting
/// diagnostics. Those new failures must supersede the earlier failure, but dropping the captured
/// payloads can also panic. Keeping every payload alive lets the boundary first stop admission,
/// drain queues and wait for participating workers. Only then does it release superseded payloads
/// and resume the latest failure. This prevents destructor panics from interrupting terminal-state
/// cleanup while preserving each caught panic until its destruction is safe.
#[derive(Debug)]
pub(crate) struct PanicFailures {
    earlier: Vec<Box<dyn Any + Send>>,
    latest: Box<dyn Any + Send>,
}

impl PanicFailures {
    pub(crate) fn new(payload: Box<dyn Any + Send>) -> Self {
        Self {
            earlier: Vec::new(),
            latest: payload,
        }
    }

    pub(crate) fn latest(&self) -> &Box<dyn Any + Send> {
        &self.latest
    }

    /// Appends later failures without running any payload destructors.
    pub(crate) fn append(&mut self, mut later: Self) {
        self.push(later.latest);
        self.earlier.append(&mut later.earlier);
    }

    /// Records failure at a boundary where cleanup may also succeed.
    pub(crate) fn accumulate(target: &mut Option<Self>, failures: Self) {
        if let Some(retained) = target {
            retained.append(failures);
        } else {
            *target = Some(failures);
        }
    }

    /// Lets diagnostics fail independently of the remaining cleanup work.
    pub(crate) fn record_diagnostic(&mut self, diagnostic: impl FnOnce()) {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(diagnostic)) {
            self.push(payload);
        }
    }

    /// Releases superseded payloads once the owning boundary has completed cleanup.
    pub(crate) fn into_latest(self) -> Box<dyn Any + Send> {
        for payload in self.earlier {
            drop(payload);
        }
        self.latest
    }

    /// Propagates after cleanup, allowing a payload destructor panic to take precedence.
    pub(crate) fn resume(self) -> ! {
        resume_unwind(self.into_latest());
    }

    fn push(&mut self, payload: Box<dyn Any + Send>) {
        self.earlier.push(replace(&mut self.latest, payload));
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
    fn drop(&mut self) {
        if let Some(payload) = self.payload.take() {
            discard_panic(payload);
        }
    }
}

/// Extracts a human-readable message from the usual `&str` and `String` panic payloads.
pub(crate) fn extract_panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Drops a captured panic and re-raises a destructor panic after reporting it.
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

/// Drops task state after a failure and returns any incidental cleanup panic.
// None would leave a destructor panic without a cleanup failure that the owning boundary must
// propagate, stranding failure-handling fixtures that wait for that propagation.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn discard_task_after_failure<T>(task: T) -> Option<PanicFailures> {
    let payload = catch_unwind(AssertUnwindSafe(|| drop(task))).err()?;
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::with_default;
    use tracing::{Event, Metadata, Subscriber};

    use super::*;

    /// Records whether disposal reached the tracing boundary before reraising a destructor panic.
    struct RecordingSubscriber {
        observed: Arc<AtomicBool>,
    }

    impl Subscriber for RecordingSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, _event: &Event<'_>) {
            self.observed.store(true, Ordering::Relaxed);
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// Makes ordinary payload destruction fail so tests can observe the protected disposal path.
    #[derive(Debug)]
    struct PanickingPayload;

    impl Drop for PanickingPayload {
        fn drop(&mut self) {
            panic_any("payload destructor");
        }
    }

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
    fn diagnostic_callback_runs_and_its_panic_becomes_primary() {
        let callback_ran = Arc::new(AtomicBool::new(false));
        let mut failures = PanicFailures::new(Box::new("original"));
        failures.record_diagnostic({
            let callback_ran = Arc::clone(&callback_ran);
            move || callback_ran.store(true, Ordering::Relaxed)
        });
        failures.record_diagnostic(|| panic_any("diagnostic"));

        assert!(callback_ran.load(Ordering::Relaxed));
        let latest = failures.into_latest();
        assert_eq!(
            latest
                .downcast::<&'static str>()
                .expect("the diagnostic callback supplies a string payload"),
            Box::new("diagnostic")
        );
    }

    #[test]
    fn payload_destruction_failure_is_reported_and_reraised() {
        let observed = Arc::new(AtomicBool::new(false));
        let subscriber = RecordingSubscriber {
            observed: Arc::clone(&observed),
        };

        let payload = with_default(subscriber, || {
            catch_unwind(AssertUnwindSafe(|| {
                drop(TaskPanic::new(Box::new(PanickingPayload)));
            }))
            .expect_err("the destructor panic remains observable to the caller")
        });

        assert_eq!(
            payload
                .downcast_ref::<&'static str>()
                .expect("the destructor payload is a string"),
            &"payload destructor"
        );
        assert!(
            observed.load(Ordering::Relaxed),
            "payload disposal reports the failure before reraising it"
        );
    }
}

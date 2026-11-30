//! Pool-wide infrastructure failure and user-task panic isolation.

use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::mem::forget;
use std::panic::{self, panic_any};
use std::sync::{Arc, mpsc};

use futures::executor::block_on;
use testing::{assert_panics, assert_panics_with, with_watchdog};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::with_default;
use tracing::{Event, Metadata, Subscriber};

use super::helpers::{NoopTask, OnDrop, PanickingPayload, TestPolicy, hardware, probe};
use crate::{PanicFailures, Pool, init_task};

/// Formats recorded values so tests exercise policy-supplied descriptions in diagnostics.
struct FormattingSubscriber;

impl Subscriber for FormattingSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        event.record(&mut FormattingVisitor);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Invokes `Debug` on every event field to model an output subscriber.
struct FormattingVisitor;

impl Visit for FormattingVisitor {
    fn record_debug(&mut self, _field: &Field, value: &dyn Debug) {
        _ = format!("{value:?}");
    }
}

/// Submission failures stop admission, whereas caught user-task panics leave it operational.
#[test]
fn submission_infrastructure_failure_poisons_pool_but_task_panics_do_not() {
    with_watchdog(|| {
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        assert!(
            block_on(scheduler.spawn(|| panic!("task panic")))
                .unwrap_err()
                .is_panic()
        );
        scheduler.spawn_and_forget(|| panic!("fire-and-forget task panic"));
        block_on(scheduler.spawn(|| {})).unwrap();
        assert!(!pool.inner.runtime.is_poisoned());

        scheduler.spawn_and_forget(|| {
            panic_any(OnDrop(Some(Box::new(|| {
                panic!("destructor failure");
            }))))
        });
        pool.inner.runtime.wait_for_workers();
        assert!(pool.inner.runtime.is_poisoned());
        assert_panics_with(
            || {
                _ = scheduler.spawn(|| {});
            },
            |message| assert!(message.contains("destructor failure")),
        );
        drop(pool);

        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(0))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        // This is the common boundary for topology, result-channel and task-slot failures.
        assert_panics(|| {
            pool.inner
                .submit((), |_| panic!("injected infrastructure failure"))
        });
        assert!(pool.inner.runtime.is_poisoned());
        assert!(pool.inner.runtime.is_shutdown());
        assert_panics(|| scheduler.spawn(|| {}));
    });
}

/// A rejected admission must not claim a failure that a worker already published.
#[test]
fn poisoned_enqueue_preserves_existing_runtime_failure() {
    /// Identifies the worker-published payload that a rejected admission must preserve.
    struct OriginalFailure;

    let policy = TestPolicy::new(0);
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(policy.clone())
        .build()
        .unwrap();
    let group = policy.group();
    let state = group.state();
    pool.inner
        .runtime
        .fail(PanicFailures::new(Box::new(OriginalFailure)));
    let slot = state.task_pool.lock().unwrap().alloc_uninit_box();

    let payload = panic::catch_unwind(panic::AssertUnwindSafe(|| {
        pool.inner.enqueue(state, init_task(slot, NoopTask), false);
    }))
    .unwrap_err();

    assert!(payload.is::<OriginalFailure>());
    assert!(pool.inner.runtime.is_poisoned());
}

/// A shutdown diagnostic publishes poison before rejected task cleanup can panic.
#[test]
fn shutdown_description_failure_poisons_before_task_cleanup() {
    /// Identifies the policy formatter panic retained as the infrastructure failure.
    struct DescriptionFailure;

    /// Identifies the independent panic from dropping the rejected task.
    struct TaskCleanupFailure;

    /// Panics whenever an enabled tracing subscriber renders the description.
    struct PanickingDescription;

    impl Display for PanickingDescription {
        fn fmt(&self, _f: &mut Formatter<'_>) -> FmtResult {
            panic_any(DescriptionFailure);
        }
    }

    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(TestPolicy::new(0))
        .build()
        .unwrap();
    let group = pool.inner.groups.add(PanickingDescription);
    let state = group.state();
    let runtime = Arc::clone(&pool.inner.runtime);
    let (poisoned, cleanup_state) = mpsc::channel();
    pool.inner.runtime.stop_workers();

    let task = probe(state, {
        move || {
            poisoned.send(runtime.is_poisoned()).unwrap();
            panic_any(TaskCleanupFailure);
        }
    });
    let payload = with_default(FormattingSubscriber, || {
        panic::catch_unwind(panic::AssertUnwindSafe(|| {
            pool.inner.enqueue(state, task, false);
        }))
        .unwrap_err()
    });

    assert!(payload.is::<DescriptionFailure>());
    assert!(cleanup_state.recv().unwrap());
    assert!(pool.inner.runtime.is_poisoned());
}

/// Ordinary disconnected task panics do not poison the pool.
#[test]
fn disconnected_joined_panic_does_not_poison_pool() {
    with_watchdog(|| {
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let (release, wait) = mpsc::channel();

        let abandoned = scheduler.spawn(move || {
            wait.recv().unwrap();
            panic_any("ordinary task panic");
        });

        drop(abandoned);
        release.send(()).unwrap();
        block_on(scheduler.spawn(|| {})).unwrap();

        assert!(!pool.inner.runtime.is_poisoned());
    });
}

/// A panicking payload destructor propagates when the receiver drops the result.
#[test]
fn unobserved_joined_panic_reports_payload_destructor_panic() {
    with_watchdog(|| {
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        let completed = scheduler.spawn(|| panic_any(PanickingPayload));
        block_on(scheduler.spawn(|| {})).unwrap();

        let payload = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(completed))).unwrap_err();
        assert!(payload.is::<()>());
        forget(payload);
        assert!(!pool.inner.runtime.is_poisoned());
    });
}

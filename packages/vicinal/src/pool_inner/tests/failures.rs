//! Pool-wide infrastructure failure and user-task panic isolation.

use std::mem::forget;
use std::panic;
use std::sync::mpsc;

use futures::executor::block_on;
use testing::{assert_panics, assert_panics_with, with_watchdog};

use super::helpers::{NoopTask, OnDrop, PanickingPayload, TestPolicy, hardware};
use crate::{PanicFailures, Pool, init_task};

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
            panic::panic_any(OnDrop(Some(Box::new(|| {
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
            panic::panic_any("ordinary task panic");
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

        let completed = scheduler.spawn(|| panic::panic_any(PanickingPayload));
        block_on(scheduler.spawn(|| {})).unwrap();

        let payload = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(completed))).unwrap_err();
        assert!(payload.is::<()>());
        forget(payload);
        assert!(!pool.inner.runtime.is_poisoned());
    });
}

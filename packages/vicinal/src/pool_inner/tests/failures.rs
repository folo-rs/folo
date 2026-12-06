//! Pool-wide infrastructure failure and user-task panic isolation.

use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::mem::forget;
use std::panic::{self, panic_any};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use futures::executor::block_on;
use testing::{assert_panics, assert_panics_with, with_watchdog};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::with_default;
use tracing::{Event, Metadata, Subscriber};

use super::helpers::{NoopTask, OnDrop, PanickingPayload, TestPolicy, hardware, probe};
use crate::hooks::{LifecycleEvent, TaskEvents, TaskObserver, TaskObserverEnd, WorkerEvent};
use crate::{PanicFailures, Pool, init_task};

#[test]
fn finished_hook_of_running_task_does_not_replace_independent_failure() {
    with_watchdog(|| {
        let policy = TestPolicy::new(0);
        let (finished, observed) = mpsc::channel();
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(policy.clone())
            .on_task(TaskEvents::FINISHED, move |_| {
                finished.send(()).unwrap();
                panic!("finished hook");
            })
            .build()
            .unwrap();
        let runtime = Arc::clone(&pool.inner.runtime);
        let scheduler = pool.scheduler();
        scheduler.spawn_and_forget(move || {
            // The task is already running when a separate boundary closes admission. Its
            // normal Finished event is not part of cleanup of that failure.
            runtime.fail(PanicFailures::new(Box::new("independent failure")));
        });
        policy.group().add_worker().run();
        let panic = panic::catch_unwind(|| scheduler.spawn_and_forget(|| ())).unwrap_err();
        observed.try_recv().unwrap();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"independent failure"));
    });
}

#[test]
fn observer_cancelling_dequeued_task_supersedes_its_start_failure() {
    struct FailingCancellation;

    impl TaskObserver for FailingCancellation {
        type Guard<'a> = ();

        fn started(&mut self, _: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskObserverEnd) {
            assert_eq!(outcome, TaskObserverEnd::Cancelled);
            panic!("cancellation observer");
        }
    }

    with_watchdog(|| {
        let policy = TestPolicy::new(0);
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(policy.clone())
            .on_task(TaskEvents::STARTED, |_| panic!("start failure"))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let runtime = Arc::clone(&pool.inner.runtime);
        scheduler
            .task()
            .observe(FailingCancellation)
            .spawn_and_forget(move || {
                // Missing the start failure must not leave the manual worker parked.
                runtime.stop_workers();
            });
        policy.group().add_worker().run();
        let panic = panic::catch_unwind(|| scheduler.spawn_and_forget(|| ())).unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"cancellation observer"));
    });
}

#[test]
fn worker_leaving_supersedes_the_ready_failure_it_cleans_up() {
    with_watchdog(|| {
        let policy = TestPolicy::new(0);
        let poisoned = AtomicBool::new(false);
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(policy.clone())
            .on_lifecycle(move |event| match event {
                LifecycleEvent::WorkerReady(_) => panic!("ready failure"),
                LifecycleEvent::PoolPoisoned(_) => poisoned.store(true, Ordering::Relaxed),
                LifecycleEvent::WorkerLeaving(_) => {
                    // Both events run on this worker. A leaving panic must not pass this
                    // test by becoming the first failure in the absence of the ready panic.
                    assert!(poisoned.load(Ordering::Relaxed));
                    panic!("leaving failure");
                }
                _ => {}
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let runtime = Arc::clone(&pool.inner.runtime);
        scheduler.spawn_and_forget(move || runtime.stop_workers());
        policy.group().add_worker().run();
        let panic = panic::catch_unwind(|| scheduler.spawn_and_forget(|| ())).unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"leaving failure"));
    });
}

#[test]
fn worker_leaving_follows_the_reason_the_worker_was_stopped() {
    with_watchdog(|| {
        for clean_stop_first in [false, true] {
            let policy = TestPolicy::new(0);
            let (leaving, observed) = mpsc::channel();
            let pool = Pool::builder()
                .hardware(hardware())
                .worker_policy(policy.clone())
                .on_lifecycle(move |event| {
                    if matches!(event, LifecycleEvent::WorkerLeaving(_)) {
                        leaving.send(()).unwrap();
                        panic!("leaving failure");
                    }
                })
                .build()
                .unwrap();
            let scheduler = pool.scheduler();
            let runtime = Arc::clone(&pool.inner.runtime);
            scheduler.spawn_and_forget(move || {
                // Both cases are poisoned when WorkerLeaving runs. Only a stop actually
                // requested by failure publication makes the callback cleanup of that cause.
                if clean_stop_first {
                    runtime.stop_workers();
                }
                runtime.fail(PanicFailures::new(Box::new("original failure")));
            });
            policy.group().add_worker().run();
            let panic = panic::catch_unwind(|| scheduler.spawn_and_forget(|| ())).unwrap_err();
            observed.try_recv().unwrap();
            let expected = if clean_stop_first {
                "original failure"
            } else {
                "leaving failure"
            };
            assert_eq!(panic.downcast_ref::<&str>(), Some(&expected));
        }
    });
}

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

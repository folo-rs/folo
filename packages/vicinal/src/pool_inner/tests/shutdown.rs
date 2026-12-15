//! Clean shutdown, retained schedulers and resource-release boundaries.

use std::cell::Cell;
use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Wake};
use std::thread::spawn;

use futures::FutureExt;
use futures::executor::block_on;
use new_zealand::nz;
use testing::{assert_panics, with_watchdog};

use super::helpers::{
    NoopTask, OnDrop, TestPolicy, assert_retained_scheduler, hardware, pin, probe,
    regional_hardware,
};
use crate::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};
use crate::{BuiltInWorkerPolicy, JoinHandle, Pool, Scheduler, ShardScanCursor};

/// Records whether submissions after shutdown reach custom policy selection.
#[derive(Debug)]
struct RecordingPolicy {
    // This counter only observes synchronous selection; it publishes no other state.
    selected: Arc<AtomicUsize>,
}

impl WorkerPolicy for RecordingPolicy {
    fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        Ok(self)
    }
}

impl BoundPolicy for RecordingPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.selected.fetch_add(1, Ordering::Relaxed);
        panic!("shutdown must prevent policy selection")
    }
}

/// A ready group without workers keeps both priority queues deterministic until shutdown.
#[test]
fn shutdown_preserves_joined_bodies_after_schedulers_are_dropped() {
    let policy = TestPolicy::new(0);
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(policy)
        .build()
        .unwrap();

    let scheduler = pool.scheduler();
    let dropped = Arc::new(AtomicUsize::new(0));
    let task = || {
        let capture = OnDrop(Some(Box::new({
            let dropped = Arc::clone(&dropped);
            move || {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        })));

        // Neither captured state nor the output needs Sync, Clone or Unpin.
        let value = Cell::new(String::from("recoverable"));
        let future = async {};
        move || {
            drop((capture, future));
            value
        }
    };

    let ordinary = scheduler.spawn(task());
    let urgent = scheduler.spawn_urgent(task());
    drop(scheduler);
    drop(pool);
    assert_eq!(dropped.load(Ordering::Relaxed), 0);

    for handle in [ordinary, urgent] {
        let error = handle.now_or_never().unwrap().err().unwrap();
        assert!(error.is_cancel());
        assert!(!error.is_panic());
        assert_eq!(error.into_body().unwrap()().into_inner(), "recoverable");
    }

    assert_eq!(dropped.load(Ordering::Relaxed), 2);
}

/// Completion callbacks run outside pool locks for execution and cancellation alike.
#[test]
fn completion_waker_can_drop_handles_and_submit() {
    /// Re-enters admission while disposing of the completed result and another pending handle.
    struct OnWake {
        handles: Mutex<Vec<JoinHandle<()>>>,
        scheduler: Scheduler,
        woke: AtomicUsize,
    }

    impl Wake for OnWake {
        fn wake(self: Arc<Self>) {
            self.handles.lock().unwrap().clear();
            self.scheduler.spawn_and_forget(|| {});
            self.woke.fetch_add(1, Ordering::Relaxed);
        }
    }

    for cancel in [false, true] {
        let policy = TestPolicy::new(0);
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(policy.clone())
            .build()
            .unwrap();
        let group = policy.group();
        let state = group.state();

        let scheduler = pool.scheduler();
        let mut handle = scheduler.spawn(|| {});
        let sibling = scheduler.spawn(|| {});
        let callback = Arc::new(OnWake {
            handles: Mutex::new(Vec::new()),
            scheduler,
            woke: AtomicUsize::new(0),
        });

        let waker = Arc::clone(&callback).into();
        assert!(
            Pin::new(&mut handle)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        callback.handles.lock().unwrap().extend([handle, sibling]);

        if cancel {
            drop(pool);
        } else {
            let mut cursor = ShardScanCursor::new(0);
            let mut task = state.pop(&mut cursor).expect("the task remains queued").0;
            task.as_pin_mut().call(
                crate::hooks::WorkerEvent::new("test", group.id()),
                &pool.inner.runtime,
            );
            drop(task);
            drop(pool);
        }

        assert_eq!(callback.woke.load(Ordering::Relaxed), 1);
        assert!(callback.handles.lock().unwrap().is_empty());
    }
}

/// Late registry initialization cannot escape the shutdown transition's startup gate.
#[test]
fn shutdown_before_lazy_state_creation_starts_no_workers() {
    let selected = Arc::new(AtomicUsize::new(0));
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(RecordingPolicy {
            selected: Arc::clone(&selected),
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    let inner = Arc::clone(&pool.inner);
    drop(pool);

    let error = scheduler.spawn(|| {}).now_or_never().unwrap().unwrap_err();
    assert!(error.is_cancel());
    assert_eq!(selected.load(Ordering::Relaxed), 0);
    assert_eq!(inner.runtime.active_workers(), 0);
}

/// Holds an allocated task across shutdown; its destructor probes every relevant lock.
#[test]
fn shutdown_racing_enqueue_drops_outside_locks() {
    let policy = TestPolicy::new(0);
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(policy.clone())
        .build()
        .unwrap();
    let inner = Arc::clone(&pool.inner);
    let group = policy.group();
    let state = group.state();
    let dropped = Arc::new(AtomicUsize::new(0));
    let task = probe({
        let inner = Arc::clone(&inner);
        let dropped = Arc::clone(&dropped);
        let group = group.clone();
        move || {
            let state = group.state();
            assert!(state.try_lock_all_shards());
            drop(crate::alloc_uninit_task_slot::<NoopTask>());
            drop(inner.worker_handles.try_lock().unwrap());
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    });

    drop(pool);
    inner.enqueue(state, task, false);

    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    assert!(state.test_queue_is_empty());
}

/// An urgent capture's destructor failure must not prevent normal-queue resource release.
#[test]
fn shutdown_drains_both_queues_despite_a_destructor_panic() {
    let policy = TestPolicy::new(0);
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(policy.clone())
        .build()
        .unwrap();
    let group = policy.group();
    let state = group.state();
    let drop_order = Arc::new(Mutex::new(Vec::new()));
    state.test_push(
        0,
        probe({
            let drop_order = Arc::clone(&drop_order);
            move || {
                drop_order.lock().unwrap().push("urgent");
                panic!("injected urgent destructor failure");
            }
        }),
        true,
    );
    let dropped = Arc::new(AtomicUsize::new(0));
    state.test_push(
        1,
        probe({
            let dropped = Arc::clone(&dropped);
            let drop_order = Arc::clone(&drop_order);
            move || {
                drop_order.lock().unwrap().push("regular");
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        }),
        false,
    );

    drop(pool);

    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    assert!(state.test_queue_is_empty());
    assert_eq!(*drop_order.lock().unwrap(), ["urgent", "regular"]);
}

/// Secondary cleanup panics do not replace the first failure retained for schedulers.
#[test]
fn shutdown_retains_the_first_cleanup_failure() {
    /// Marks the first retained cleanup payload.
    struct FirstFailure;

    /// Marks a later cleanup payload that must not overwrite the first.
    struct SecondFailure;

    let policy = TestPolicy::new(0);
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(policy.clone())
        .build()
        .unwrap();
    let group = policy.group();
    let state = group.state();
    let inner = Arc::clone(&pool.inner);
    let scheduler = pool.scheduler();
    let before = crate::current_thread_task_pool_len();

    // Sharing a shard makes shard-local FIFO determine which destructor panic comes first.
    state.test_push(0, probe(|| panic::panic_any(FirstFailure)), true);
    state.test_push(0, probe(|| panic::panic_any(SecondFailure)), true);

    let dropped = Arc::new(AtomicUsize::new(0));
    state.test_push(
        0,
        probe({
            let dropped = Arc::clone(&dropped);
            move || {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        }),
        false,
    );

    drop(pool);

    let payload = panic::catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert!(payload.is::<FirstFailure>());
    _ = panic::catch_unwind(AssertUnwindSafe(|| drop(payload)));
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    assert_eq!(crate::current_thread_task_pool_len(), before);
    assert!(inner.runtime.is_poisoned());
}

/// Pool destruction waits for workers and leaves the original payload for a later submission.
#[test]
fn shutdown_waits_for_workers_and_retains_the_original_failure() {
    /// Releases the running task even if payload disposal incorrectly precedes the wait.
    #[derive(Debug, Eq, PartialEq)]
    enum ShutdownEvent {
        WaitingForWorker,
        DisposingPayload { active_workers: usize },
    }

    /// Distinguishes the payload destructor panic from the retained primary panic.
    struct PayloadDropFailure;

    with_watchdog(|| {
        let policy = TestPolicy::new(0);
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(policy.clone())
            .build()
            .unwrap();
        let inner = Arc::clone(&pool.inner);
        let scheduler = pool.scheduler();
        let worker = policy.group().add_worker();
        let worker = spawn(move || worker.run());
        let (entered, arrival) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let running = pool.scheduler().spawn(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap();
        });
        arrival.recv().unwrap();

        let (event, events) = mpsc::channel();
        inner
            .runtime
            .before_worker_wait
            .set(Box::new({
                let event = event.clone();
                let notified = AtomicBool::new(false);
                move || {
                    if !notified.swap(true, Ordering::Relaxed) {
                        _ = event.send(ShutdownEvent::WaitingForWorker);
                    }
                }
            }))
            .unwrap_or_else(|_| panic!("the shutdown wait observer has not been installed"));
        let runtime = Arc::downgrade(&inner.runtime);
        inner.runtime.fail(Box::new(OnDrop(Some(Box::new(move || {
            let active_workers = runtime.upgrade().unwrap().active_workers();
            event
                .send(ShutdownEvent::DisposingPayload { active_workers })
                .unwrap();
            panic::panic_any(PayloadDropFailure);
        })))));
        inner.runtime.fail(Box::new("retained primary panic"));

        let shutdown = spawn(move || drop(pool));
        let first = events.recv().unwrap();
        release.send(()).unwrap();
        shutdown.join().unwrap();
        worker.join().unwrap();

        assert_eq!(first, ShutdownEvent::WaitingForWorker);
        block_on(running).unwrap();
        let payload = panic::catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        let disposal = panic::catch_unwind(AssertUnwindSafe(|| drop(payload))).unwrap_err();
        assert!(disposal.is::<PayloadDropFailure>());
        assert_eq!(
            events.try_recv().unwrap(),
            ShutdownEvent::DisposingPayload { active_workers: 0 }
        );
    });
}

/// A queued destructor re-enters admission and releases the running task during clean shutdown.
#[test]
fn retained_scheduler_releases_forgotten_captures_and_cancels_handles() {
    with_watchdog(|| {
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        let (entered, arrivals) = mpsc::channel();
        let (release, wait) = mpsc::channel();

        let running = scheduler.spawn(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap();
        });
        arrivals.recv().unwrap();

        let dropped = Arc::new(AtomicUsize::new(0));
        let capture = OnDrop(Some(Box::new({
            let scheduler = scheduler.clone();
            let dropped = Arc::clone(&dropped);
            move || {
                // Reentrant admission must not deadlock or retain another task.
                let reentrant = scheduler.spawn(|| panic!());
                assert!(reentrant.now_or_never().unwrap().unwrap_err().is_cancel());
                dropped.fetch_add(1, Ordering::Relaxed);
                release.send(()).unwrap();
            }
        })));
        scheduler.spawn_and_forget(move || drop(capture));
        let abandoned = scheduler.spawn(|| panic!("must be cancelled"));
        let urgent = scheduler.spawn_urgent(|| panic!("must be abandoned"));

        drop(pool);
        block_on(running).unwrap();

        assert!(abandoned.now_or_never().unwrap().unwrap_err().is_cancel());
        assert!(urgent.now_or_never().unwrap().unwrap_err().is_cancel());
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_retained_scheduler(&scheduler);
    });
}

/// Retaining a scheduler must preserve failure precedence after the pool owner is destroyed.
#[test]
fn poisoned_pool_rejects_submissions_even_after_drop() {
    let pool = Pool::builder()
        .hardware(hardware())
        .worker_policy(TestPolicy::new(0))
        .build()
        .unwrap();
    let scheduler = pool.scheduler();

    assert_panics(|| {
        pool.inner
            .submit((), |_| panic!("injected infrastructure failure"));
    });

    drop(pool);
    assert_panics(|| scheduler.spawn(|| {}));
    assert_panics(|| scheduler.spawn_urgent(|| {}));
    assert_panics(|| scheduler.spawn_and_forget(|| {}));
    assert_panics(|| scheduler.spawn_urgent_and_forget(|| {}));
}

/// A rejected group registration must not poison the terminal registry mutex.
#[test]
fn post_failure_group_registration_does_not_poison_cleanup() {
    let pool = Pool::builder().hardware(hardware()).build().unwrap();
    let inner = Arc::clone(&pool.inner);
    inner.stop_admission();

    assert_panics(|| {
        _ = inner.groups.add("");
    });
    drop(pool);

    assert_eq!(inner.runtime.active_workers(), 0);
}

/// Clean shutdown cannot add system members, retain new work or restart the shared group.
#[test]
fn system_post_shutdown_submissions_do_not_expand_or_restart() {
    with_watchdog(|| {
        let hardware = hardware();
        pin(&hardware, 0);
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(BuiltInWorkerPolicy::per_system(nz!(1)))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        block_on(scheduler.spawn(|| {})).unwrap();

        let inner = Arc::clone(&pool.inner);
        drop(pool);

        pin(&hardware, 3);
        assert_retained_scheduler(&scheduler);

        let state = inner.groups.sole_state();
        assert!(state.test_queue_is_empty());
        assert_eq!(inner.runtime.active_workers(), 0);
        assert_eq!(inner.groups.len(), 1);
    });
}

/// Rejected submitters cannot expand an existing mask or initialize another region.
#[test]
fn post_shutdown_submissions_do_not_expand_or_activate() {
    let hardware = regional_hardware();
    pin(&hardware, 0);
    let pool = Pool::builder()
        .hardware(hardware.clone())
        .worker_policy(BuiltInWorkerPolicy::per_memory_region(nz!(1)))
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    block_on(scheduler.spawn(|| {})).unwrap();

    let inner = Arc::clone(&pool.inner);
    drop(pool);

    for processor in [1, 8] {
        pin(&hardware, processor);
        let task = scheduler.spawn(|| panic!("abandoned work must not execute"));
        assert!(task.now_or_never().unwrap().unwrap_err().is_cancel());
    }

    assert_eq!(inner.groups.len(), 1);
    assert_eq!(inner.runtime.active_workers(), 0);
}

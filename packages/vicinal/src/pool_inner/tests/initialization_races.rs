//! Controlled initializer failures and shutdown at worker-registration boundaries.

use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::spawn;

use futures::executor::block_on;
use many_cpus::ProcessorSet;
use new_zealand::nz;
use testing::{assert_panics, with_watchdog};

use super::helpers::{NoopTask, OnDrop, TestPolicy, hardware, pin};
use crate::{BuiltInWorkerPolicy, Pool, init_task};

/// Initializer failure cannot lose a sibling's handle while startup still owns registration.
#[test]
fn initialization_failure_during_sibling_startup_joins_every_worker() {
    /// Identifies the original worker-initializer failure across either race outcome.
    struct InitializationFailure;

    // A sibling remains to be registered when the first initializer fails.
    const WORKERS: u32 = 2;

    with_watchdog(|| {
        for policy in [
            BuiltInWorkerPolicy::per_processor(nz!(WORKERS)),
            BuiltInWorkerPolicy::per_memory_region(nz!(WORKERS)),
        ] {
            let hardware = hardware();
            let target = policy.submission_target(&hardware);
            let initialized = Arc::new(AtomicUsize::new(0));
            let (failed, failure) = channel();
            let pool = Pool::builder()
                .hardware(hardware)
                .worker_policy(policy)
                .thread_init({
                    let initialized = Arc::clone(&initialized);
                    move || {
                        if initialized.fetch_add(1, Ordering::Relaxed) == 0 {
                            let _unwinding = OnDrop(Some(Box::new({
                                let failed = failed.clone();
                                move || failed.send(()).unwrap()
                            })));
                            panic_any(InitializationFailure);
                        }
                    }
                })
                .build()
                .unwrap();

            let inner = Arc::clone(&pool.inner);
            let scheduler = pool.scheduler();
            let group = inner.groups.add_synthetic("sibling startup fixture");
            let state = group.state();
            let before = crate::current_thread_task_pool_len();
            let slot = crate::alloc_uninit_task_slot();
            let mut spawned = 0_u32;

            // Admission may observe the concurrent failure or finish before poisoning is published.
            let submission = catch_unwind(AssertUnwindSafe(|| {
                inner.enqueue_with(state, init_task(slot, NoopTask), false, |handles| {
                    inner.start_workers(
                        &group,
                        target,
                        nz!(WORKERS),
                        handles,
                        |builder, entry| {
                            spawned = spawned.checked_add(1).unwrap();
                            if spawned == WORKERS {
                                // The earlier callback must unwind before its sibling is created.
                                failure.recv().unwrap();
                            }
                            builder.spawn(entry)
                        },
                        ProcessorSet::pin_current_thread_to,
                    );
                });
            }));

            assert_eq!(spawned, WORKERS);
            inner.runtime.wait_for_workers();
            let worker_count = inner.runtime.active_workers();
            assert_eq!(worker_count, 0);

            // Either startup observes the failure or reaches readiness just before publication.
            // Pool destruction contains infrastructure failures in both legal race outcomes.
            drop(pool);
            match submission {
                Err(payload) => assert!(payload.is::<InitializationFailure>()),
                Ok(()) => {
                    let payload =
                        catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| {}))).unwrap_err();
                    assert!(payload.is::<InitializationFailure>());
                }
            }
            let initialized = initialized.load(Ordering::Relaxed);
            assert!((1..=WORKERS as usize).contains(&initialized));
            assert_eq!(inner.runtime.active_workers(), 0);
            assert_eq!(crate::current_thread_task_pool_len(), before);
            assert!(inner.runtime.is_poisoned());
            assert_panics(|| scheduler.spawn(|| {}));
        }
    });
}

/// Pool destruction must not finish between a caught failure and participation release.
#[test]
fn shutdown_waits_for_failure_publication_to_finish() {
    /// Identifies the initializer panic shared by the race's synchronization assertions.
    struct InitializationFailure;

    with_watchdog(|| {
        let hardware = hardware();
        pin(&hardware, 0);
        let policy = TestPolicy::new(0);
        let (initializer_entered, initializer_arrival) = channel();
        let (release_initializer, wait_for_release) = channel();
        let pool = Pool::builder()
            .hardware(hardware)
            .worker_policy(policy.clone())
            .thread_init({
                let initializer_entered = initializer_entered;
                let wait_for_release = Mutex::new(wait_for_release);
                move || {
                    initializer_entered.send(()).unwrap();
                    wait_for_release.lock().unwrap().recv().unwrap();
                    panic_any(InitializationFailure);
                }
            })
            .build()
            .unwrap();
        let inner = Arc::clone(&pool.inner);
        let group = policy.group();
        let state = group.state();

        let (failure_entered, failure_arrival) = channel();
        let (release_failure, wait_for_failure_release) = channel();
        let wait_for_failure_release = Mutex::new(wait_for_failure_release);
        assert!(
            state
                .before_failure_exit
                .set(Box::new(move || {
                    failure_entered.send(()).unwrap();
                    wait_for_failure_release.lock().unwrap().recv().unwrap();
                }))
                .is_ok()
        );

        let reservation = group.add_worker();
        let count_before_run = group.worker_count();
        let worker = spawn(move || reservation.run());
        initializer_arrival.recv().unwrap();
        let count_during_initialization = group.worker_count();

        let scheduler = pool.scheduler();
        let pending = scheduler.spawn(|| ());
        release_initializer.send(()).unwrap();
        failure_arrival.recv().unwrap();

        assert!(inner.runtime.is_poisoned());
        assert_eq!(inner.runtime.active_workers(), 1);

        let (shutdown_waiting, shutdown_wait) = channel();
        let notified_shutdown_wait = AtomicBool::new(false);
        assert!(
            inner
                .runtime
                .before_worker_wait
                .set(Box::new(move || {
                    // The swap elects one notifier; the channels order wait entry and shutdown.
                    if !notified_shutdown_wait.swap(true, Ordering::Relaxed) {
                        shutdown_waiting.send(()).unwrap();
                    }
                }))
                .is_ok()
        );
        let (shutdown_done, shutdown_completion) = channel();
        let shutdown = spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| drop(pool)));
            shutdown_done.send(()).unwrap();
            result
        });
        shutdown_wait.recv().unwrap();
        assert_eq!(shutdown_completion.try_recv(), Err(TryRecvError::Empty));

        release_failure.send(()).unwrap();
        shutdown.join().unwrap().unwrap();
        worker.join().unwrap();
        assert_eq!(count_before_run, 0);
        assert_eq!(count_during_initialization, 1);
        assert_panics(|| block_on(pending).unwrap());
        assert_eq!(inner.runtime.active_workers(), 0);
    });
}

/// Fire-and-forget capture cleanup releases initialization while joined work is cancelled.
#[test]
fn shutdown_waits_for_initialization_and_cancels_queued_work() {
    with_watchdog(|| {
        let finished = Arc::new(AtomicBool::new(false));
        let (entered, arrival) = channel();
        let (release, wait) = channel();
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .thread_init({
                let finished = Arc::clone(&finished);
                let wait = Mutex::new(wait);
                move || {
                    entered.send(()).unwrap();
                    wait.lock().unwrap().recv().unwrap();
                    finished.store(true, Ordering::Release);
                }
            })
            .build()
            .unwrap();

        let inner = Arc::clone(&pool.inner);
        let capture = OnDrop(Some(Box::new(move || release.send(()).unwrap())));
        let scheduler = pool.scheduler();
        scheduler.spawn_and_forget(move || drop(capture));
        let task = scheduler
            .spawn(|| panic!("queued work must not execute before initialization finishes"));

        arrival.recv().unwrap();
        drop(pool);

        assert!(finished.load(Ordering::Acquire));
        assert_eq!(inner.runtime.active_workers(), 0);
        assert!(!inner.runtime.is_poisoned());
        assert!(block_on(task).unwrap_err().is_cancel());
    });
}

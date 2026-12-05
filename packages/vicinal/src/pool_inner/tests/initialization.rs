//! Initialization ordering, thread-local state and failure behavior on simulated hardware.

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex, OnceLock, mpsc};
use std::{iter, thread};

use futures::executor::block_on;
use new_zealand::nz;
use testing::{assert_panics, with_watchdog};

use super::helpers::{TestPolicy, affinity, hardware, pin};
use crate::{BuiltInWorkerPolicy, PolicyKind, Pool, Scheduler};

thread_local! {
    static INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

/// Processor-local workers initialize once, including idle siblings.
#[test]
fn processor_initialization_is_lazy_and_once_per_worker() {
    assert_lazy_initialization(PolicyKind::Processor);
}

/// Regional membership expansion reuses initialized workers rather than starting new ones.
#[test]
fn regional_initialization_is_lazy_and_once_per_worker() {
    assert_lazy_initialization(PolicyKind::MemoryRegion);
}

/// System membership expansion across regions retains each worker's initialized state.
#[test]
fn system_initialization_is_lazy_and_once_per_worker() {
    assert_lazy_initialization(PolicyKind::System);
}

/// Shares the callback contract assertions while keeping each policy within the Miri budget.
fn assert_lazy_initialization(kind: PolicyKind) {
    // Multiple workers expose missing initialization of otherwise idle siblings.
    const WORKERS: u32 = 2;

    with_watchdog(move || {
        let hardware = hardware();
        let policy = match kind {
            PolicyKind::Processor => BuiltInWorkerPolicy::per_processor(nz!(WORKERS)),
            PolicyKind::MemoryRegion => BuiltInWorkerPolicy::per_memory_region(nz!(WORKERS)),
            PolicyKind::System => BuiltInWorkerPolicy::per_system(nz!(WORKERS)),
        };
        let (initialized, observations) = mpsc::channel();
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(policy)
            .thread_init(|| panic!("replaced initializer"))
            .thread_init({
                let hardware = hardware.clone();
                move || {
                    assert!(!INITIALIZED.replace(true));
                    initialized
                        .send((thread::current().id(), affinity(&hardware)))
                        .unwrap();
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        assert_eq!(pool.inspect_groups().count(), 0);
        assert_eq!(
            observations.try_recv().unwrap_err(),
            mpsc::TryRecvError::Empty
        );

        // The shared region grows before work reaches a separate region.
        for processor in [0, 1, 3] {
            pin(&hardware, processor);
            let groups_before = pool.inner.groups.len();
            assert!(block_on(scheduler.spawn(|| INITIALIZED.get())).unwrap());

            let added_groups = pool
                .inner
                .groups
                .iter()
                .skip(groups_before)
                .collect::<Vec<_>>();
            match added_groups.as_slice() {
                [] => {}
                [group] => {
                    // Lazy submission does not wait for startup. This test deliberately waits
                    // only after creation so every worker initialized for the captured initial
                    // mask is observed before expansion reaches this route.
                    group.wait_for_initialized_workers(nz!(WORKERS as usize));
                }
                _ => panic!(),
            }

            assert!(block_on(scheduler.spawn_urgent(|| INITIALIZED.get())).unwrap());
            let (result, received) = mpsc::channel();
            scheduler.spawn_and_forget({
                let result = result.clone();
                move || result.send(INITIALIZED.get()).unwrap()
            });
            scheduler.spawn_urgent_and_forget(move || {
                result.send(INITIALIZED.get()).unwrap();
            });
            assert!(received.recv().unwrap());
            assert!(received.recv().unwrap());
        }
        assert!(!INITIALIZED.get());

        // Joining terminates workers after every route has completed its initializer count.
        drop(pool);

        let mut threads = HashSet::new();
        let mut masks = Vec::new();
        for (id, mask) in observations.try_iter() {
            assert!(threads.insert(id));
            masks.push(mask);
        }

        let initial_processors = match kind {
            PolicyKind::Processor => vec![0, 1, 3],
            PolicyKind::MemoryRegion => vec![0, 3],
            PolicyKind::System => vec![0],
        };
        let expected: Vec<_> = initial_processors
            .into_iter()
            .flat_map(|processor| iter::repeat_n(BTreeSet::from([processor]), WORKERS as usize))
            .collect();
        masks.sort();
        assert_eq!(masks, expected);
    });
}

/// Submission proceeds while all initializers are blocked, but queued work remains untouched.
#[test]
fn initialization_is_concurrent_and_submission_does_not_wait() {
    // Sibling workers must both reach initialization before the caller releases them.
    const WORKERS: u32 = 2;

    with_watchdog(|| {
        let release = Arc::new(Barrier::new(WORKERS as usize + 1));
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(WORKERS as usize))
            .thread_init({
                let release = Arc::clone(&release);
                move || {
                    release.wait();
                    INITIALIZED.set(true);
                }
            })
            .build()
            .unwrap();

        let task = pool.scheduler().spawn(|| assert!(INITIALIZED.get()));
        let sample = pool.inspect_groups().next();

        // Samples retain their values. Release the initializers before checking the
        // observation so a broken metric cannot strand them during pool destruction.
        release.wait();
        block_on(task).unwrap();

        let sample = sample.unwrap();
        assert_eq!(sample.regular_queue_len(), 1);
        assert_eq!(sample.admitted_tasks(), 1);
    });
}

/// Admission becomes observable before the submitting call resumes from queue publication.
#[test]
fn admission_is_observable_after_worker_completion_before_submission_returns() {
    use std::sync::mpsc::TryRecvError;

    with_watchdog(|| {
        let policy = TestPolicy::new(1);
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(policy.clone())
            .build()
            .unwrap();
        let group = policy.group();
        let state = group.state();
        let (admission_paused, admission_pause) = mpsc::channel();
        let (resume_admission, admission_release) = mpsc::channel();
        let admission_release = Mutex::new(admission_release);
        assert!(
            state
                .after_admission
                .set(Box::new(move || {
                    admission_paused.send(()).unwrap();
                    admission_release.lock().unwrap().recv().unwrap();
                }))
                .is_ok()
        );

        let scheduler = pool.scheduler();
        let (task_finished, task_completion) = mpsc::channel();
        let (submission_finished, submission_completion) = mpsc::channel();
        let submitter = thread::spawn(move || {
            scheduler.spawn_and_forget(move || task_finished.send(()).unwrap());
            submission_finished.send(()).unwrap();
        });

        admission_pause.recv().unwrap();
        task_completion.recv().unwrap();
        let submission_state = submission_completion.try_recv();
        let sample = pool.inspect_groups().next();

        // Preserve the paused observations, but finish coordination before any assertion
        // can unwind while the submitter still owns the admission callback.
        resume_admission.send(()).unwrap();
        submission_completion.recv().unwrap();
        submitter.join().unwrap();

        assert_eq!(submission_state.unwrap_err(), TryRecvError::Empty);
        let sample = sample.unwrap();
        assert_eq!(sample.regular_queue_len(), 0);
        assert_eq!(sample.urgent_queue_len(), 0);
        assert_eq!(sample.admitted_tasks(), 1);
    });
}

/// A shared worker applies expansion published while its initializer is blocked.
#[test]
fn shared_worker_refreshes_affinity_expanded_during_initialization() {
    with_watchdog(|| {
        let hardware = hardware();
        pin(&hardware, 0);
        let (entered, initializer_arrival) = mpsc::channel();
        let (release, wait_for_release) = mpsc::channel();
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(BuiltInWorkerPolicy::per_memory_region(nz!(1)))
            .thread_init({
                let wait_for_release = Mutex::new(wait_for_release);
                move || {
                    entered.send(()).unwrap();
                    wait_for_release.lock().unwrap().recv().unwrap();
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        let first = scheduler.spawn({
            let hardware = hardware.clone();
            move || affinity(&hardware)
        });
        initializer_arrival.recv().unwrap();

        pin(&hardware, 1);
        let second = scheduler.spawn({
            let hardware = hardware;
            move || affinity(&hardware)
        });
        release.send(()).unwrap();

        let expected = BTreeSet::from([0, 1]);
        assert_eq!(block_on(first).unwrap(), expected);
        assert_eq!(block_on(second).unwrap(), expected);
    });
}

/// A worker initializer can submit work to its own group before initialization finishes.
#[test]
fn initializer_can_submit_to_its_pool() {
    with_watchdog(|| {
        let scheduler = Arc::new(OnceLock::<Scheduler>::new());
        let (result, received) = mpsc::channel();
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .thread_init({
                // A weak capture avoids retaining a scheduler through its own pool.
                let scheduler = Arc::downgrade(&scheduler);
                // This single worker transfers the only sender to its task, so missing
                // submission disconnects the controller instead of retaining a silent sender.
                let result = Mutex::new(Some(result));
                move || {
                    INITIALIZED.set(true);
                    let scheduler = scheduler.upgrade().unwrap();
                    let result = result.lock().unwrap().take().unwrap();
                    scheduler
                        .get()
                        .unwrap()
                        .spawn_and_forget(move || result.send(INITIALIZED.get()).unwrap());
                }
            })
            .build()
            .unwrap();

        scheduler.set(pool.scheduler()).unwrap();
        assert!(block_on(scheduler.get().unwrap().spawn(|| INITIALIZED.get())).unwrap());
        assert!(received.recv().unwrap());
    });
}

/// A callback failure cancels accepted work and permanently poisons every submission path.
#[test]
fn initialization_panic_stops_the_pool() {
    with_watchdog(|| {
        let (release, wait) = mpsc::channel();
        let pool = Pool::builder()
            .hardware(hardware())
            .worker_policy(TestPolicy::new(1))
            .thread_init({
                let wait = Mutex::new(wait);
                move || {
                    wait.lock().unwrap().recv().unwrap();
                    panic!("injected initialization failure");
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        let executed = Arc::new(AtomicBool::new(false));
        let task = scheduler.spawn({
            let executed = Arc::clone(&executed);
            move || executed.store(true, Ordering::Relaxed)
        });

        release.send(()).unwrap();
        assert!(block_on(task).unwrap_err().is_cancel());
        assert!(!executed.load(Ordering::Relaxed));
        assert!(pool.inner.runtime.is_poisoned());

        drop(pool);
        assert_panics(|| scheduler.spawn(|| {}));
        assert_panics(|| scheduler.spawn_urgent(|| {}));
        assert_panics(|| scheduler.spawn_and_forget(|| {}));
        assert_panics(|| scheduler.spawn_urgent_and_forget(|| {}));
    });
}

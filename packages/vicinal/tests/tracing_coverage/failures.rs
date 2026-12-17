//! Failure diagnostics reached through results, captures and retained schedulers.

use std::fmt::{Display, Formatter, Result as FmtResult};
use std::sync::mpsc;

use many_cpus::SystemHardware;
use many_cpus::fake::HardwareBuilder;
use new_zealand::nz;
use testing::{TracingCapture, assert_panics, assert_panics_with};
use vicinal::Pool;
use vicinal::hooks::{TaskCompletion, TaskObserver, WorkerEvent};
use vicinal::policies::WorkersPerProcessor;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

use crate::fixtures::{PanicOnDrop, pool};

/// A disconnected result's destructor fails outside the user-task unwind boundary.
pub(crate) fn worker_failure(capture: &TracingCapture) {
    let first_entry = capture.snapshot().len();
    let pool = pool(WorkersPerProcessor::new(nz!(1)), "worker-failure");
    let scheduler = pool.scheduler();
    let (started, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let result = scheduler.spawn(move || {
        started.send(()).unwrap();
        wait.recv().unwrap();
        PanicOnDrop("result disposal canary")
    });
    entered.recv().unwrap();
    drop(result);
    release.send(()).unwrap();
    drop(pool);

    assert_panics_with(
        || {
            _ = scheduler.spawn(|| ());
        },
        |message| assert!(message.contains("result disposal canary")),
    );

    let snapshot = capture.snapshot();
    let entries = snapshot.get(first_entry..).unwrap();
    assert!(entries.iter().any(|entry| {
        entry.contains("infrastructure failed")
            && entry.contains("result disposal canary")
            && entry.contains("pool_id=")
    }));
}

/// The first infrastructure diagnostic retains the hook panic's string cause.
pub(crate) fn wrapped_hook_cleanup(capture: &TracingCapture) {
    let first_entry = capture.snapshot().len();
    let pool = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(WorkersPerProcessor::new(nz!(1)))
        .on_task(|_| -> PanicObserver { panic!("wrapped hook cause") })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();

    assert_panics(|| {
        _ = scheduler.spawn(|| ());
    });
    drop(pool);

    let snapshot = capture.snapshot();
    let entries = snapshot.get(first_entry..).unwrap();
    assert!(entries.iter().any(|entry| {
        entry.contains("infrastructure failed")
            && entry.contains("wrapped hook cause")
            && entry.contains("pool_id=")
    }));
}

/// The fire-and-forget completion path formats and records task panic diagnostics.
pub(crate) fn observed_fire_and_forget_panic(capture: &TracingCapture) {
    let first_entry = capture.snapshot().len();
    let pool = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(WorkersPerProcessor::new(nz!(1)))
        .on_task(|_| PanicObserver)
        .build()
        .unwrap();
    let (started, receiver) = mpsc::channel();
    pool.scheduler().spawn_and_forget(move || {
        started.send(()).unwrap();
        panic!("observed forget panic canary");
    });
    // Shutdown may cancel queued work, so wait until the panic body has started.
    receiver.recv().unwrap();
    drop(pool);

    let snapshot = capture.snapshot();
    let entries = snapshot.get(first_entry..).unwrap();
    assert!(
        entries.iter().any(|entry| {
            entry.contains("ERROR")
                && entry.contains("fire-and-forget task panicked")
                && entry.contains("observed forget panic canary")
        }),
        "missing fire-and-forget panic diagnostic in {entries:#?}"
    );
}

/// Verifies that last-owner user-state destruction logs instead of unwinding.
pub(crate) fn owner_destruction(capture: &TracingCapture) {
    struct DroppingDescription;

    impl Display for DroppingDescription {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.write_str("description")
        }
    }

    impl Drop for DroppingDescription {
        fn drop(&mut self) {
            panic!("group description destruction canary");
        }
    }

    #[derive(Debug)]
    struct DroppingPolicy;

    impl WorkerPolicy for DroppingPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            _ = context.groups().add(DroppingDescription);
            Ok(self)
        }
    }

    impl BoundPolicy for DroppingPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            unreachable!("the destruction fixture has no submissions")
        }
    }

    impl Drop for DroppingPolicy {
        fn drop(&mut self) {
            panic!("bound policy destruction canary");
        }
    }

    struct DroppingInitializer;

    impl Drop for DroppingInitializer {
        fn drop(&mut self) {
            panic!("initializer destruction canary");
        }
    }

    let initializer = DroppingInitializer;
    let pool = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(DroppingPolicy)
        .thread_init(move || {
            _ = &initializer;
        })
        .build()
        .unwrap();

    drop(pool);

    let snapshot = capture.snapshot();
    assert!(snapshot.iter().any(|entry| {
        entry.contains("infrastructure failed") && entry.contains("initializer destruction canary")
    }));
    assert!(snapshot.iter().any(|entry| {
        entry.contains("secondary worker pool infrastructure failure")
            && entry.contains("bound policy destruction canary")
    }));
    assert!(snapshot.iter().any(|entry| {
        entry.contains("worker group description destruction failed")
            && entry.contains("group description destruction canary")
            && entry.contains("vicinal::pool_inner::inner:")
    }));
}

struct PanicObserver;

impl TaskObserver for PanicObserver {
    type Guard<'a> = ();
    fn started(&mut self, _worker: WorkerEvent<'_>) {}
    fn completed(self, _completion: TaskCompletion) {}
}

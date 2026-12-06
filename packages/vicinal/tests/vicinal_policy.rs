#![expect(
    missing_docs,
    reason = "This is a test file, documentation is not required."
)]

use std::error::Error;
use std::io::Error as IoError;
use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::spawn;

use futures::executor::block_on;
use many_cpus::SystemHardware;
use many_cpus::fake::HardwareBuilder;
use new_zealand::nz;
use ohno::ErrorExt;
use testing::{assert_panics_with, with_watchdog};
use vicinal::Pool;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroup, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

testing::init_tracing!();

/// Lazily creates one route on first public selection to test custom policy startup.
#[derive(Debug)]
struct LazySingleGroupPolicy {
    group: OnceLock<WorkerGroupId>,
}

impl WorkerPolicy for LazySingleGroupPolicy {
    fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        Ok(self)
    }
}

impl BoundPolicy for LazySingleGroupPolicy {
    fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
        *self.group.get_or_init(|| {
            let group = groups.add("");
            _ = spawn({
                let worker = group.add_worker();
                move || worker.run()
            });
            group.id()
        })
    }
}

/// Publishes a policy-owned value through the public worker update callback.
#[derive(Debug)]
struct UpdatingPolicy {
    group: Arc<OnceLock<WorkerGroup>>,
    desired: Arc<AtomicUsize>,
    applied: Arc<AtomicUsize>,
    invocations: Arc<AtomicUsize>,
    entered: Sender<()>,
    release: Arc<Mutex<Receiver<()>>>,
    refreshed: Sender<()>,
}

impl WorkerPolicy for UpdatingPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("updating");
        self.group
            .set(group.clone())
            .unwrap_or_else(|_| panic!("the test policy binds its group once"));
        let worker = group.add_worker().on_update({
            let desired = Arc::clone(&self.desired);
            let applied = Arc::clone(&self.applied);
            let invocations = Arc::clone(&self.invocations);
            let entered = self.entered;
            let release = Arc::clone(&self.release);
            let refreshed = self.refreshed;
            let mut invocation = 0_u8;
            move || {
                invocations.fetch_add(1, Ordering::Release);
                if invocation == 1 {
                    entered.send(()).unwrap();
                    release.lock().unwrap().recv().unwrap();
                }
                applied.store(desired.load(Ordering::Acquire), Ordering::Release);
                if invocation == 2 {
                    refreshed.send(()).unwrap();
                }
                invocation = invocation
                    .checked_add(1)
                    .expect("the test schedules only a handful of worker updates");
            }
        });
        _ = spawn(move || worker.run());
        Ok(BoundFixedGroupPolicy { group: group.id() })
    }
}

/// Routes every submission to one fixed group.
#[derive(Debug)]
struct BoundFixedGroupPolicy {
    group: WorkerGroupId,
}

impl BoundPolicy for BoundFixedGroupPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.group
    }
}

/// Distinguishes the original worker failure from rejection and secondary cleanup panics.
struct OriginalInfrastructureFailure;

/// Makes its rejected task capture fail while a scheduler claims a retained pool failure.
struct RejectedCapture;

impl Drop for RejectedCapture {
    fn drop(&mut self) {
        panic!("secondary rejection cleanup failed");
    }
}

/// Distinguishes a late uninvoked worker update's destructor panic.
struct LateUpdateFailure;

/// Retains a group so a reservation can enter `Worker::run` after clean shutdown.
struct LateUpdateCapture;

impl Drop for LateUpdateCapture {
    fn drop(&mut self) {
        panic_any(LateUpdateFailure);
    }
}

/// Exposes a bound group without starting any workers.
#[derive(Debug)]
struct ObservedGroupPolicy {
    group: Arc<OnceLock<WorkerGroup>>,
}

impl WorkerPolicy for ObservedGroupPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("late-worker");
        self.group.set(group.clone()).unwrap();
        Ok(BoundFixedGroupPolicy { group: group.id() })
    }
}

/// Allows a test to poison a worker after construction without creating a private runtime hook.
#[derive(Debug)]
struct UpdateFailurePolicy {
    group: Arc<OnceLock<WorkerGroup>>,
    trigger: Arc<AtomicBool>,
    failing: Sender<()>,
}

impl WorkerPolicy for UpdateFailurePolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("failure");
        self.group.set(group.clone()).unwrap();
        let worker = group.add_worker().on_update({
            let trigger = Arc::clone(&self.trigger);
            let failing = self.failing;
            move || {
                if trigger.swap(false, Ordering::AcqRel) {
                    failing.send(()).unwrap();
                    panic_any(OriginalInfrastructureFailure);
                }
            }
        });
        _ = spawn(move || worker.run());
        Ok(BoundFixedGroupPolicy { group: group.id() })
    }
}

/// Starts two idle workers that report every invocation of their policy update callback.
#[derive(Debug)]
struct BroadcastUpdatePolicy {
    group: Arc<OnceLock<WorkerGroup>>,
    updated: Sender<()>,
}

impl WorkerPolicy for BroadcastUpdatePolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("broadcast-update");
        self.group.set(group.clone()).unwrap();
        for _ in 0..2 {
            let worker = group.add_worker().on_update({
                let updated = self.updated.clone();
                move || updated.send(()).unwrap()
            });
            _ = spawn(move || worker.run());
        }
        Ok(BoundFixedGroupPolicy { group: group.id() })
    }
}

/// Starts a worker lazily and blocks its first policy update before allowing it to fail.
#[derive(Debug)]
struct GatedSetupPolicy {
    group: Arc<OnceLock<WorkerGroup>>,
    entered: Sender<()>,
    release: Arc<Mutex<Receiver<()>>>,
}

impl WorkerPolicy for GatedSetupPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("gated-setup");
        self.group.set(group.clone()).unwrap();
        Ok(BoundGatedSetupPolicy {
            group,
            started: OnceLock::new(),
            entered: self.entered,
            release: self.release,
        })
    }
}

/// Starts its lazy worker without waiting while that worker completes gated setup.
#[derive(Debug)]
struct BoundGatedSetupPolicy {
    group: WorkerGroup,
    started: OnceLock<()>,
    entered: Sender<()>,
    release: Arc<Mutex<Receiver<()>>>,
}

impl BoundPolicy for BoundGatedSetupPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.started.get_or_init(|| {
            let worker = self.group.add_worker().on_update({
                let entered = self.entered.clone();
                let release = Arc::clone(&self.release);
                move || {
                    entered.send(()).unwrap();
                    release.lock().unwrap().recv().unwrap();
                    panic!("injected worker setup failure");
                }
            });
            _ = spawn(move || worker.run());
        });
        self.group.id()
    }
}

/// Reports an ordinary policy-specific binding failure after the worker enters initialization.
#[derive(Debug)]
struct FailingBindingPolicy {
    initializer: Receiver<()>,
    exited: Sender<()>,
}

impl WorkerPolicy for FailingBindingPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let worker = context.groups().add("").add_worker();
        _ = spawn(move || {
            worker.run();
            self.exited.send(()).unwrap();
        });
        self.initializer.recv().unwrap();

        Err::<NeverBound, _>(BindError::new(IoError::other(
            "injected policy binding failure",
        )))
    }
}

/// A policy that returns a binding error cannot produce a route.
#[derive(Debug)]
enum NeverBound {}

impl BoundPolicy for NeverBound {
    #[expect(
        clippy::uninhabited_references,
        reason = "The binding fixture only returns Err, so no reference can reach this match."
    )]
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        match *self {}
    }
}

#[test]
fn empty_description_custom_policy_still_routes_and_runs_worker() {
    with_watchdog(|| {
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(LazySingleGroupPolicy {
                group: OnceLock::new(),
            })
            .build()
            .unwrap();

        assert_eq!(block_on(pool.scheduler().spawn(|| 42)).unwrap(), 42);
    });
}

#[test]
fn binding_failure_retains_policy_error_and_worker_exits() {
    with_watchdog(|| {
        let (initializer_entered, initializer_arrival) = channel();
        let (exited, worker_exited) = channel();
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));

        let error = Pool::builder()
            .hardware(hardware)
            .worker_policy(FailingBindingPolicy {
                initializer: initializer_arrival,
                exited,
            })
            .thread_init(move || initializer_entered.send(()).unwrap())
            .build()
            .unwrap_err();
        worker_exited.recv().unwrap();
        let cause = error.source().unwrap().downcast_ref::<BindError>().unwrap();
        assert!(cause.find_source::<IoError>().is_some());
        _ = error.to_string();
        _ = cause.to_string();
    });
}

#[test]
fn foreign_eager_hardware_returns_build_error() {
    let pool_hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let eager_hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));

    let result = Pool::builder()
        .hardware(pool_hardware)
        .eager(eager_hardware.all_processors())
        .build();

    _ = result.unwrap_err();
}

#[test]
fn worker_updates_run_before_initialization_and_after_coalesced_requests() {
    with_watchdog(|| {
        let group = Arc::new(OnceLock::new());
        let desired = Arc::new(AtomicUsize::new(0));
        let applied = Arc::new(AtomicUsize::new(0));
        let invocations = Arc::new(AtomicUsize::new(0));
        let (entered, update_entered) = channel();
        let (release, update_release) = channel();
        let (refreshed, update_refreshed) = channel();
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(UpdatingPolicy {
                group: Arc::clone(&group),
                desired: Arc::clone(&desired),
                applied: Arc::clone(&applied),
                invocations: Arc::clone(&invocations),
                entered,
                release: Arc::new(Mutex::new(update_release)),
                refreshed,
            })
            .thread_init({
                let applied = Arc::clone(&applied);
                let invocations = Arc::clone(&invocations);
                move || {
                    assert_eq!(invocations.load(Ordering::Acquire), 1);
                    assert_eq!(applied.load(Ordering::Acquire), 0);
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        desired.store(1, Ordering::Release);
        group.get().unwrap().enqueue_update();
        update_entered.recv().unwrap();

        desired.store(2, Ordering::Release);
        group.get().unwrap().enqueue_update();
        release.send(()).unwrap();
        update_refreshed.recv().unwrap();

        assert_eq!(block_on(scheduler.spawn(|| ())).unwrap(), ());
        assert_eq!(invocations.load(Ordering::Acquire), 3);
        assert_eq!(applied.load(Ordering::Acquire), 2);
    });
}

#[test]
fn group_update_reaches_every_idle_worker() {
    with_watchdog(|| {
        let group = Arc::new(OnceLock::new());
        let (updated, updates) = channel();
        let _pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(BroadcastUpdatePolicy {
                group: Arc::clone(&group),
                updated,
            })
            .build()
            .unwrap();

        updates.recv().unwrap();
        updates.recv().unwrap();
        group.get().unwrap().enqueue_update();
        updates.recv().unwrap();
        updates.recv().unwrap();
        assert!(updates.try_recv().is_err());
    });
}

#[test]
fn every_spawn_variant_claims_original_failure_once_after_pool_drop() {
    with_watchdog(|| {
        for variant in 0..4 {
            let group = Arc::new(OnceLock::new());
            let trigger = Arc::new(AtomicBool::new(false));
            let (failing, failure_started) = channel();
            let pool = Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(UpdateFailurePolicy {
                    group: Arc::clone(&group),
                    trigger: Arc::clone(&trigger),
                    failing,
                })
                .build()
                .unwrap();
            let scheduler = pool.scheduler();

            trigger.store(true, Ordering::Release);
            group.get().unwrap().enqueue_update();
            failure_started.recv().unwrap();
            drop(pool);

            let payload = catch_unwind(AssertUnwindSafe(|| match variant {
                0 => {
                    let capture = RejectedCapture;
                    _ = scheduler.spawn(move || drop(capture));
                }
                1 => {
                    let capture = RejectedCapture;
                    _ = scheduler.spawn_urgent(move || drop(capture));
                }
                2 => {
                    let capture = RejectedCapture;
                    scheduler.spawn_and_forget(move || drop(capture));
                }
                3 => {
                    let capture = RejectedCapture;
                    scheduler.spawn_urgent_and_forget(move || drop(capture));
                }
                _ => unreachable!(),
            }))
            .unwrap_err();
            assert!(payload.is::<OriginalInfrastructureFailure>());

            assert_panics_with(
                || {
                    _ = scheduler.spawn(|| ());
                },
                |message| assert!(message.contains("worker pool is poisoned")),
            );
            assert_panics_with(
                || {
                    _ = scheduler.spawn_urgent(|| ());
                },
                |message| assert!(message.contains("worker pool is poisoned")),
            );
            assert_panics_with(
                || scheduler.spawn_and_forget(|| ()),
                |message| assert!(message.contains("worker pool is poisoned")),
            );
            assert_panics_with(
                || scheduler.spawn_urgent_and_forget(|| ()),
                |message| assert!(message.contains("worker pool is poisoned")),
            );
        }
    });
}

#[test]
fn lazy_setup_failure_happens_after_queue_admission() {
    with_watchdog(|| {
        let group = Arc::new(OnceLock::new());
        let (entered, setup_entered) = channel();
        let (release, setup_release) = channel();
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(GatedSetupPolicy {
                group: Arc::clone(&group),
                entered,
                release: Arc::new(Mutex::new(setup_release)),
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        let task = scheduler.spawn(|| panic!("queued task must not execute"));
        setup_entered.recv().unwrap();
        assert_eq!(
            group.get().unwrap().queue_len(),
            1,
            "submission returns only after the task enters the queue"
        );

        release.send(()).unwrap();
        let error = block_on(task).unwrap_err();
        assert!(error.is_cancel());
        assert!(!error.is_panic());

        // Cancellation can wake the task before the worker finishes publishing its failure.
        // Shutdown waits for that worker, making the original cause available to the scheduler.
        drop(pool);
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str)),
            Some("injected worker setup failure")
        );
    });
}

#[test]
fn late_worker_run_contains_uninvoked_update_destruction() {
    let group = Arc::new(OnceLock::new());
    let pool = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(ObservedGroupPolicy {
            group: Arc::clone(&group),
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    let group = group.get().unwrap().clone();
    let invoked = Arc::new(AtomicBool::new(false));
    drop(pool);

    let worker = group.add_worker().on_update({
        let capture = LateUpdateCapture;
        let invoked = Arc::clone(&invoked);
        move || {
            _ = &capture;
            invoked.store(true, Ordering::Release);
        }
    });
    catch_unwind(AssertUnwindSafe(|| worker.run())).unwrap();
    assert!(!invoked.load(Ordering::Acquire));

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert!(payload.is::<LateUpdateFailure>());
}

::testing::set_allocator!();

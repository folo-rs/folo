use std::io::Error as IoError;
use std::panic::{AssertUnwindSafe, catch_unwind, panic_any, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, spawn};

use many_cpus::SystemHardware;
use many_cpus::fake::HardwareBuilder;
use new_zealand::nz;
use ohno::ErrorExt;
use testing::with_watchdog;

use crate::hooks::LifecycleEvent;
use crate::worker_policy::{
    BindContext, BindError, BoundPolicy, Worker, WorkerGroup, WorkerGroupId, WorkerGroups,
    WorkerPolicy,
};
use crate::{BuiltInWorkerPolicy, EagerProcessorHardwareMismatch, Pool};

/// Distinguishes a panic from `bind()` from ordinary test synchronization signals.
struct BindingFailure;
/// Distinguishes a policy destructor panic from the binding error returned first.
struct PolicyDropFailure;

/// Reports an ordinary binding error, optionally superseded by a policy destructor panic.
#[derive(Debug)]
struct FailingBindingPolicy {
    worker: Option<BindingWorker>,
    dropped: Option<Sender<()>>,
}

impl WorkerPolicy for FailingBindingPolicy {
    fn bind(mut self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        if let Some(worker) = self.worker.take() {
            worker.start(context.groups().add(""));
        }

        // Run the fixture's destructor before allocating the error so a panic cannot strand it
        // in the return place.
        drop(self);
        Err::<NeverBound, _>(BindError::new(IoError::other("injected binding failure")))
    }
}

/// Keeps a registered worker participating until the controller releases cleanup.
#[derive(Debug)]
struct BindingWorker {
    started: Sender<(WorkerGroup, JoinHandle<()>)>,
    build_events: Sender<BuildEvent>,
    release: Receiver<()>,
    updates: Arc<AtomicUsize>,
}

impl BindingWorker {
    fn start(self, group: WorkerGroup) {
        let (waiting, progress) = channel();
        group.observe_worker_binding_wait(waiting.clone());
        group.observe_worker_wait(self.build_events, BuildEvent::Waiting);
        let cleanup = BindingWorkerCleanup {
            release: self.release,
            waiting: waiting.clone(),
        };
        let worker = group.add_worker().on_update(move || {
            _ = &cleanup;
            _ = waiting.send(());
            self.updates.fetch_add(1, Ordering::Relaxed);
        });
        self.started
            .send((group, spawn(move || worker.run())))
            .unwrap();
        progress.recv().unwrap();
    }
}

/// Keeps worker participation active while its unused callback is destroyed.
struct BindingWorkerCleanup {
    release: Receiver<()>,
    waiting: Sender<()>,
}

impl Drop for BindingWorkerCleanup {
    fn drop(&mut self) {
        _ = self.waiting.send(());
        _ = self.release.recv();
    }
}

impl Drop for FailingBindingPolicy {
    fn drop(&mut self) {
        if let Some(dropped) = &self.dropped {
            dropped.send(()).unwrap();
            panic_any(PolicyDropFailure);
        }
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

/// Orders entry to the participation wait against completion of construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BuildEvent {
    Waiting,
    Returned,
}

/// Panics if cleanup drops the worker initializer's capture.
struct PanickingInitializerDrop {
    dropped: Sender<()>,
}

impl Drop for PanickingInitializerDrop {
    fn drop(&mut self) {
        self.dropped.send(()).unwrap();
        panic_any(PolicyDropFailure);
    }
}

/// Panics while dropping the bound policy after a worker failure.
#[derive(Debug)]
struct PanickingBoundDropPolicy {
    dropped: Sender<()>,
}

impl WorkerPolicy for PanickingBoundDropPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let worker = context.groups().add("").add_worker();
        _ = spawn(move || worker.run());
        Ok(self)
    }
}

impl BoundPolicy for PanickingBoundDropPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        unreachable!("construction rejects the worker failure")
    }
}

impl Drop for PanickingBoundDropPolicy {
    fn drop(&mut self) {
        self.dropped.send(()).unwrap();
        panic_any(PolicyDropFailure);
    }
}

/// Stops a started worker and records binding failure for cleanup-boundary tests.
#[derive(Debug)]
struct StartupFailurePolicy {
    worker_observer: Arc<Mutex<Option<WorkerGroup>>>,
}

impl WorkerPolicy for StartupFailurePolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("");
        *self.worker_observer.lock().unwrap() = Some(group.clone());
        let (waiting, ready) = channel();
        group.observe_worker_binding_wait(waiting.clone());
        let worker = group.add_worker().on_update({
            let waiting = waiting.clone();
            move || {
                _ = waiting.send(());
            }
        });
        _ = spawn(move || {
            worker.run();
            _ = waiting.send(());
        });
        ready.recv().unwrap();
        panic_any(BindingFailure);
        #[allow(
            unreachable_code,
            reason = "panic_any proves the failure path while this gives the opaque return a concrete type"
        )]
        Ok(self)
    }
}

impl BoundPolicy for StartupFailurePolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        unreachable!("construction must reject the binding failure")
    }
}

/// Starts a worker whose initializer fails after binding.
#[derive(Debug)]
struct ReturningFailurePolicy;

impl WorkerPolicy for ReturningFailurePolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("");
        let worker = group.add_worker();
        _ = spawn(move || worker.run());
        Ok(self)
    }
}

impl BoundPolicy for ReturningFailurePolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        unreachable!("construction must reject the recorded worker failure")
    }
}

/// Reserves multiple custom workers during binding for builder-owned readiness tracking.
#[derive(Debug)]
struct EagerCustomPolicy;

impl WorkerPolicy for EagerCustomPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("");
        for _ in 0..2 {
            _ = spawn({
                let worker = group.add_worker();
                move || worker.run()
            });
        }
        Ok(BoundCustomPolicy { group: group.id() })
    }
}

/// Retains the route independently of how the test resolves its binding reservations.
#[derive(Debug)]
struct BoundCustomPolicy {
    group: WorkerGroupId,
}

impl BoundPolicy for BoundCustomPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.group
    }
}

/// Records whether binding can abandon a worker that will never run.
#[derive(Debug)]
struct DroppedWorkerPolicy {
    reserved: Sender<Worker>,
    waiting: Sender<()>,
}

impl WorkerPolicy for DroppedWorkerPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("");
        group.observe_binding_wait(self.waiting);
        self.reserved.send(group.add_worker()).unwrap();
        Ok(BoundCustomPolicy { group: group.id() })
    }
}

/// Retains a built-in eager group for observing construction failure cleanup.
#[derive(Debug)]
struct ObservedEagerPolicy {
    inner: BuiltInWorkerPolicy,
    observer: Arc<Mutex<Option<WorkerGroup>>>,
}

impl WorkerPolicy for ObservedEagerPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let inner = self.inner.bind(context)?;
        *self.observer.lock().unwrap() = context.groups().iter().next();
        Ok(ObservedBoundPolicy {
            inner: Box::new(inner),
        })
    }
}

#[derive(Debug)]
struct ObservedBoundPolicy {
    inner: Box<dyn BoundPolicy>,
}

impl BoundPolicy for ObservedBoundPolicy {
    fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
        self.inner.select_group(groups)
    }
}

#[test]
fn policy_binding_failure_stops_started_workers() {
    with_watchdog(|| {
        let observer = Arc::new(Mutex::new(None));
        let initialized = Arc::new(AtomicUsize::new(0));
        let payload = catch_unwind(AssertUnwindSafe(|| {
            Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(StartupFailurePolicy {
                    worker_observer: Arc::clone(&observer),
                })
                .thread_init({
                    let initialized = Arc::clone(&initialized);
                    move || {
                        initialized.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .build()
        }))
        .unwrap_err();

        assert!(payload.is::<BindingFailure>());
        let group = observer
            .lock()
            .unwrap()
            .take()
            .expect("binding retained the created group for observation");
        assert_eq!(group.worker_count(), 0);
        assert_eq!(initialized.load(Ordering::Relaxed), 0);
    });
}

#[test]
fn policy_drop_failure_waits_for_binding_workers() {
    assert_failed_binding_waits_for_workers(true);
}

#[test]
fn ordinary_binding_error_waits_for_binding_workers() {
    assert_failed_binding_waits_for_workers(false);
}

/// Keeps one registered worker in participation until construction reaches its cleanup wait.
fn assert_failed_binding_waits_for_workers(panic_on_drop: bool) {
    with_watchdog(move || {
        let (release_worker, worker_release) = channel();
        let (events, build_events) = channel();
        let (started, worker_observer) = channel();
        let (dropped, policy_dropped) = channel();
        let updates = Arc::new(AtomicUsize::new(0));
        let worker_updates = Arc::clone(&updates);
        let construction = spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                Pool::builder()
                    .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                        nz!(1),
                        nz!(1),
                    )))
                    .worker_policy(FailingBindingPolicy {
                        worker: Some(BindingWorker {
                            started,
                            build_events: events.clone(),
                            release: worker_release,
                            updates: worker_updates,
                        }),
                        dropped: panic_on_drop.then_some(dropped),
                    })
                    .build()
            }));
            events.send(BuildEvent::Returned).unwrap();
            result.map(|result| result.map(drop))
        });

        // A return before the wait is a failing outcome, not a reason to leave a worker gated.
        let first = build_events.recv();
        let released = release_worker.send(());
        let construction = construction.join();
        let (group, worker) = worker_observer.recv().unwrap();
        let worker = worker.join();

        assert_eq!(first, Ok(BuildEvent::Waiting));
        released.unwrap();
        let outcome = construction.unwrap();
        worker.unwrap();
        assert_eq!(group.worker_count(), 0);
        assert_eq!(updates.load(Ordering::Relaxed), 0);
        if panic_on_drop {
            policy_dropped.recv().unwrap();
            assert!(outcome.unwrap_err().is::<PolicyDropFailure>());
        } else {
            let error = outcome.unwrap().unwrap_err();
            assert!(error.find_source::<BindError>().is_some());
            assert!(error.find_source::<IoError>().is_some());
        }
    });
}

#[test]
fn eager_rejection_prioritizes_unbound_policy_drop_panic() {
    let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let foreign = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let (dropped, policy_dropped) = channel();

    let builder = Pool::builder()
        .hardware(hardware)
        .eager(foreign.all_processors())
        .worker_policy(FailingBindingPolicy {
            worker: None,
            dropped: Some(dropped),
        });

    let payload = catch_unwind(AssertUnwindSafe(|| builder.build())).unwrap_err();
    policy_dropped.recv().unwrap();
    assert!(payload.is::<PolicyDropFailure>());
}

#[test]
fn eager_rejection_prioritizes_initializer_drop_panic() {
    let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let foreign = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let (dropped, initializer_dropped) = channel();
    let marker = PanickingInitializerDrop { dropped };

    let builder = Pool::builder()
        .hardware(hardware)
        .eager(foreign.all_processors())
        .thread_init(move || {
            _ = &marker;
        });

    let payload = catch_unwind(AssertUnwindSafe(|| builder.build())).unwrap_err();
    initializer_dropped.recv().unwrap();
    assert!(payload.is::<PolicyDropFailure>());
}

#[test]
fn binding_error_reports_initializer_cleanup_panic() {
    struct BindingInitializerDrop {
        dropped: Sender<()>,
    }

    impl Drop for BindingInitializerDrop {
        fn drop(&mut self) {
            self.dropped.send(()).unwrap();
            panic_any("initializer cleanup canary");
        }
    }

    let (dropped, initializer_dropped) = channel();
    let marker = BindingInitializerDrop { dropped };
    let payload = catch_unwind(AssertUnwindSafe(|| {
        Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(FailingBindingPolicy {
                worker: None,
                dropped: None,
            })
            .thread_init(move || {
                _ = &marker;
            })
            .build()
    }))
    .unwrap_err();

    initializer_dropped.recv().unwrap();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"initializer cleanup canary")
    );
}

#[test]
fn failed_binding_hook_destructor_poisons_surviving_group() {
    #[derive(Debug)]
    struct GroupRetainingFailure {
        group: Arc<Mutex<Option<WorkerGroup>>>,
    }

    impl WorkerPolicy for GroupRetainingFailure {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            *self.group.lock().unwrap() = Some(context.groups().add(""));
            Err::<NeverBound, _>(BindError::new(IoError::other("injected binding failure")))
        }
    }

    struct PanickingHookCapture;

    impl Drop for PanickingHookCapture {
        fn drop(&mut self) {
            panic!("failed binding hook destructor");
        }
    }

    let group = Arc::new(Mutex::new(None));
    let capture = PanickingHookCapture;
    let payload = catch_unwind(AssertUnwindSafe(|| {
        _ = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(GroupRetainingFailure {
                group: Arc::clone(&group),
            })
            .on_lifecycle(move |_| {
                _ = &capture;
            })
            .build();
    }))
    .unwrap_err();

    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"failed binding hook destructor")
    );
    assert!(group.lock().unwrap().as_ref().unwrap().pool_is_poisoned());
}

#[test]
fn worker_failure_survives_bound_policy_drop_panic() {
    let (dropped, policy_dropped) = channel();
    let builder = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(PanickingBoundDropPolicy { dropped })
        .thread_init(|| panic_any("worker initializer canary"));

    let payload = catch_unwind(AssertUnwindSafe(|| builder.build())).unwrap_err();
    policy_dropped.recv().unwrap();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"worker initializer canary")
    );
}

#[test]
fn worker_failure_survives_initializer_drop_panic() {
    let (dropped, initializer_dropped) = channel();
    let marker = PanickingInitializerDrop { dropped };
    let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let eager = hardware.all_processors();
    // A surviving group handle must not delay the failed builder's initializer cleanup.
    let observer = Arc::new(Mutex::new(None));
    let builder = Pool::builder()
        .hardware(hardware)
        .eager(eager)
        .worker_policy(ObservedEagerPolicy {
            inner: BuiltInWorkerPolicy::per_processor(nz!(1)),
            observer: Arc::clone(&observer),
        })
        .thread_init(move || {
            _ = &marker;
            panic_any("worker initializer canary");
        });

    let payload = catch_unwind(AssertUnwindSafe(|| builder.build())).unwrap_err();
    initializer_dropped.recv().unwrap();
    drop(observer);
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"worker initializer canary")
    );
}

#[test]
fn construction_rejects_initializer_failure_after_binding() {
    /// Distinguishes the worker initializer panic from construction or cleanup failures.
    struct InitializationFailure;

    with_watchdog(|| {
        let payload = catch_unwind(AssertUnwindSafe(|| {
            Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(ReturningFailurePolicy)
                .thread_init(|| panic_any(InitializationFailure))
                .build()
        }))
        .unwrap_err();

        assert!(payload.is::<InitializationFailure>());
    });
}

#[test]
fn eager_partial_initializer_failure_leaves_no_participating_workers() {
    /// Distinguishes the eager worker initializer panic from construction coordination.
    struct InitializationFailure;

    with_watchdog(|| {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(2), nz!(1)));
        let processors = hardware.all_processors();
        let initialized = Arc::new(AtomicUsize::new(0));
        let observer = Arc::new(Mutex::new(None));
        let (first_entered, first_entry) = channel();
        let (release_first, wait_for_release) = channel();
        let (first_completed, first_completion) = channel();
        let first_entry = Mutex::new(first_entry);
        let wait_for_release = Mutex::new(wait_for_release);
        let payload = catch_unwind(AssertUnwindSafe(|| {
            Pool::builder()
                .hardware(hardware)
                .eager(processors)
                .worker_policy(ObservedEagerPolicy {
                    inner: BuiltInWorkerPolicy::per_system(nz!(2)),
                    observer: Arc::clone(&observer),
                })
                .thread_init({
                    let initialized = Arc::clone(&initialized);
                    // This counter only assigns roles; channels and cleanup coordinate the workers.
                    move || match initialized.fetch_add(1, Ordering::Relaxed) {
                        0 => {
                            first_entered.send(()).unwrap();
                            wait_for_release.lock().unwrap().recv().unwrap();
                            first_completed.send(()).unwrap();
                        }
                        1 => {
                            first_entry.lock().unwrap().recv().unwrap();
                            release_first.send(()).unwrap();
                            panic_any(InitializationFailure);
                        }
                        _ => unreachable!("the eager fixture starts exactly two workers"),
                    }
                })
                .build()
        }))
        .unwrap_err();

        assert!(payload.is::<InitializationFailure>());
        first_completion.recv().unwrap();
        assert_eq!(initialized.load(Ordering::Relaxed), 2);
        let group = observer.lock().unwrap().take().unwrap();
        assert_eq!(group.worker_count(), 0);
    });
}

/// A custom policy receives eager selections only after pool-level provenance validation.
#[test]
fn builder_rejects_foreign_eager_hardware_before_policy_binding() {
    let first = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let foreign = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
    let observer = Arc::new(Mutex::new(None));

    let error = Pool::builder()
        .hardware(first)
        .eager(foreign.all_processors())
        .worker_policy(StartupFailurePolicy {
            worker_observer: Arc::clone(&observer),
        })
        .build()
        .unwrap_err();
    assert!(
        error
            .find_source::<EagerProcessorHardwareMismatch>()
            .is_some()
    );
    // Equal processor counts make hardware identity the only mismatch. The observer proves
    // construction rejected that mismatch before entering the policy's failing bind call.
    assert!(observer.lock().unwrap().is_none());
}

#[test]
fn builder_waits_for_every_custom_binding_worker() {
    with_watchdog(|| {
        let initialized = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(EagerCustomPolicy)
            .thread_init({
                let initialized = Arc::clone(&initialized);
                // The reservation mutex and condition variable provide the handoff. This
                // counter only observes completed initializers.
                move || {
                    initialized.fetch_add(1, Ordering::Relaxed);
                }
            })
            .build()
            .unwrap();

        assert_eq!(initialized.load(Ordering::Relaxed), 2);
        drop(pool);
    });
}

/// Holds binding open while a reserved worker reaches the lifecycle barrier.
#[derive(Debug)]
struct GatedBindingPolicy {
    worker_waiting: Sender<()>,
    release_binding: Receiver<()>,
    updates: Sender<()>,
    builder_waiting: Sender<()>,
    worker: Sender<JoinHandle<()>>,
}

impl WorkerPolicy for GatedBindingPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("");
        group.observe_worker_binding_wait(self.worker_waiting.clone());
        group.observe_binding_wait(self.builder_waiting);
        let waiting = self.worker_waiting;
        let returned = waiting.clone();
        let worker = group.add_worker().on_update(move || {
            _ = waiting.send(());
            _ = self.updates.send(());
        });
        self.worker
            .send(spawn(move || {
                let result = catch_unwind(|| worker.run());
                _ = returned.send(());
                if let Err(payload) = result {
                    resume_unwind(payload);
                }
            }))
            .unwrap();
        _ = self.release_binding.recv();
        Ok(BoundCustomPolicy { group: group.id() })
    }
}

#[test]
fn binding_defers_worker_setup_and_build_waits_for_initialization() {
    with_watchdog(|| {
        let (worker_waiting, worker_at_barrier) = channel();
        let (release_binding, binding_release) = channel();
        let (updates, update_events) = channel();
        let (builder_waiting, builder_at_wait) = channel();
        let (workers, worker) = channel();
        let (events, progress) = channel();
        let (release_initializer, initializer_release) = channel();
        let (built, build_completion) = channel();
        let initializer_release = Mutex::new(initializer_release);
        let builder = spawn(move || {
            let finished = builder_waiting.clone();
            let initialized = events.clone();
            let worker_finished = worker_waiting.clone();
            let result = catch_unwind(AssertUnwindSafe(|| {
                Pool::builder()
                    .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                        nz!(1),
                        nz!(1),
                    )))
                    .worker_policy(GatedBindingPolicy {
                        worker_waiting,
                        release_binding: binding_release,
                        updates,
                        builder_waiting,
                        worker: workers,
                    })
                    .thread_init(move || {
                        _ = initialized.send(true);
                        _ = initializer_release.lock().unwrap().recv();
                    })
                    .build()
            }));
            // Each blocking observation also sees unexpected construction completion or panic.
            _ = worker_finished.send(());
            _ = finished.send(());
            _ = built.send(());
            _ = events.send(false);
            result
        });

        worker_at_barrier.recv().unwrap();
        let update_before_binding = update_events.try_recv();
        let event_before_binding = progress.try_recv();
        _ = release_binding.send(());
        builder_at_wait.recv().unwrap();
        let event = event_before_binding
            .as_ref()
            .copied()
            .or_else(|_| progress.recv());
        let update = update_events.try_recv();
        let completed_before_initializer = build_completion.try_recv().is_ok();
        _ = release_initializer.send(());
        let result = builder.join();
        let result = result.map(|result| {
            result.map(|result| {
                result.map(|pool| {
                    drop(pool);
                })
            })
        });
        let worker = worker.recv().map(JoinHandle::join);

        result.unwrap().unwrap().unwrap();
        worker.unwrap().unwrap();
        assert_eq!(update_before_binding, Err(TryRecvError::Empty));
        assert_eq!(event_before_binding, Err(TryRecvError::Empty));
        update.unwrap();
        assert_eq!(event, Ok(true));
        assert!(!completed_before_initializer);
    });
}

/// Poisons the runtime after a binding worker has entered the barrier.
#[derive(Debug)]
struct GroupAddedFailurePolicy {
    worker: Sender<JoinHandle<()>>,
    updates: Arc<AtomicUsize>,
}

impl WorkerPolicy for GroupAddedFailurePolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("first");
        let (waiting, arrived) = channel();
        group.observe_worker_binding_wait(waiting.clone());
        let returned = waiting.clone();
        let updates = self.updates;
        let worker = group.add_worker().on_update(move || {
            _ = waiting.send(());
            updates.fetch_add(1, Ordering::Relaxed);
        });
        self.worker
            .send(spawn(move || {
                let result = catch_unwind(|| worker.run());
                _ = returned.send(());
                if let Err(payload) = result {
                    resume_unwind(payload);
                }
            }))
            .unwrap();
        arrived.recv().unwrap();
        _ = context.groups().add("second");
        Ok(BoundCustomPolicy { group: group.id() })
    }
}

#[test]
fn group_added_failure_during_binding_stops_waiting_workers() {
    with_watchdog(|| {
        let groups = Arc::new(AtomicUsize::new(0));
        let initialized = Arc::new(AtomicUsize::new(0));
        let updates = Arc::new(AtomicUsize::new(0));
        let (worker, handle) = channel();
        let result = catch_unwind(AssertUnwindSafe(|| {
            Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(GroupAddedFailurePolicy {
                    worker,
                    updates: Arc::clone(&updates),
                })
                .on_lifecycle({
                    let groups = Arc::clone(&groups);
                    move |event| {
                        if matches!(event, LifecycleEvent::GroupAdded(_))
                            && groups.fetch_add(1, Ordering::Relaxed) == 1
                        {
                            panic!("group added canary");
                        }
                    }
                })
                .thread_init({
                    let initialized = Arc::clone(&initialized);
                    move || {
                        initialized.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .build()
        }));
        // An unexpected successful build must shut down its worker before the join.
        let result = result.map(|built| built.map(drop));
        let worker = handle.recv().map(JoinHandle::join);
        let payload = result.unwrap_err();
        worker.unwrap().unwrap();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"group added canary"));
        assert_eq!(initialized.load(Ordering::Relaxed), 0);
        assert_eq!(updates.load(Ordering::Relaxed), 0);
    });
}

#[test]
fn dropping_a_binding_worker_cancels_its_readiness_target() {
    with_watchdog(|| {
        let (reserved, reservation) = channel();
        let (waiting, wait) = channel();
        let (finished, completion) = channel();
        let builder = spawn(move || {
            let returned = waiting.clone();
            let result = catch_unwind(|| {
                Pool::builder()
                    .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                        nz!(1),
                        nz!(1),
                    )))
                    .worker_policy(DroppedWorkerPolicy { reserved, waiting })
                    .build()
            });
            // Construction may incorrectly finish without entering its wait. Release the
            // controller so cancellation can expose the missing readiness count.
            finished.send(()).unwrap();
            _ = returned.send(());
            result.unwrap()
        });

        let worker = reservation.recv().unwrap();
        wait.recv().unwrap();
        // Construction must still await this worker until we cancel its reservation.
        let finished_early = completion.try_recv().is_ok();
        drop(worker);
        drop(builder.join().unwrap().unwrap());

        assert!(!finished_early);
    });
}

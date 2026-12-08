//! Pool-level task observer integration coverage.

use std::future::Future;
use std::hint::black_box;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use futures::executor::block_on;
use many_cpus::SystemHardware;
use new_zealand::nz;
use testing::{assert_panics_with, with_watchdog};
use vicinal::hooks::{LifecycleEvent, TaskCompletion, TaskObserver, WorkerEvent};
use vicinal::policies::WorkersPerSystem;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};
use vicinal::{JoinHandle, Pool, Scheduler};

testing::init_tracing!();

struct RecordingObserver {
    completions: Arc<Mutex<Vec<TaskCompletion>>>,
    trace: Arc<Mutex<Vec<&'static str>>>,
}

impl TaskObserver for RecordingObserver {
    type Guard<'a> = RecordingGuard<'a>;

    fn started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_> {
        black_box(worker);
        self.trace.lock().unwrap().push("started");
        RecordingGuard { trace: &self.trace }
    }

    fn completed(self, completion: TaskCompletion) {
        self.trace.lock().unwrap().push("completed");
        self.completions.lock().unwrap().push(completion);
    }
}

struct RecordingGuard<'a> {
    trace: &'a Arc<Mutex<Vec<&'static str>>>,
}

impl Drop for RecordingGuard<'_> {
    fn drop(&mut self) {
        self.trace.lock().unwrap().push("guard_drop");
    }
}

#[test]
fn pool_observer_brackets_success_and_panic() {
    with_watchdog(|| {
        for panics in [false, true] {
            let completions = Arc::new(Mutex::new(Vec::new()));
            let trace = Arc::new(Mutex::new(Vec::new()));
            let pool = Pool::builder()
                .worker_policy(WorkersPerSystem::new(nz!(1)))
                .on_task({
                    let completions = Arc::clone(&completions);
                    let trace = Arc::clone(&trace);
                    move |_| RecordingObserver {
                        completions: Arc::clone(&completions),
                        trace: Arc::clone(&trace),
                    }
                })
                .build()
                .unwrap();

            let handle = pool.scheduler().spawn({
                let trace = Arc::clone(&trace);
                move || {
                    trace.lock().unwrap().push("body");
                    assert!(!panics, "body panic");
                    7
                }
            });
            let result = block_on(handle);
            if panics {
                assert!(result.unwrap_err().is_panic());
            } else {
                assert_eq!(result.unwrap(), 7);
            }
            drop(pool);
            assert_eq!(
                completions.lock().unwrap().as_slice(),
                if panics {
                    &[TaskCompletion::Panicked]
                } else {
                    &[TaskCompletion::Returned]
                }
            );
            assert_eq!(
                *trace.lock().unwrap(),
                ["started", "body", "guard_drop", "completed"]
            );
        }
    });
}

#[test]
fn task_info_reports_caller_and_body_size() {
    with_watchdog(|| {
        struct Capture;
        impl TaskObserver for Capture {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, _: TaskCompletion) {}
        }

        let captured = Arc::new(Mutex::new(None));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1)))
            .on_task({
                let captured = Arc::clone(&captured);
                move |info| {
                    *captured.lock().unwrap() = Some((info.caller_location(), info.body_size()));
                    Capture
                }
            })
            .build()
            .unwrap();

        let direct_location = Location::caller();
        let direct = pool.scheduler().spawn(|| 41);
        assert_eq!(block_on(direct).unwrap(), 41);
        let (location, body_size) = captured.lock().unwrap().unwrap();
        assert_eq!(location.file(), direct_location.file());
        assert_eq!(
            location.line(),
            direct_location.line().checked_add(1).unwrap()
        );
        assert_eq!(body_size, 0);

        let (handle, expected) = submit(&pool, 42);
        assert_eq!(block_on(handle).unwrap(), 42);
        let (location, body_size) = captured.lock().unwrap().unwrap();
        assert_eq!(location.file(), expected.file());
        assert_eq!(location.line(), expected.line());
        assert_eq!(body_size, size_of::<u64>());
        drop(pool);
    });
}

#[track_caller]
fn submit(pool: &Pool, value: u64) -> (JoinHandle<u64>, &'static Location<'static>) {
    let location = Location::caller();
    (pool.scheduler().spawn(move || value), location)
}

#[test]
fn factory_runs_on_submitter_and_option_none_stays_hooked() {
    with_watchdog(|| {
        struct Noop;
        impl TaskObserver for Noop {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, _: TaskCompletion) {}
        }

        let submitter_thread = std::thread::current().id();
        let calls = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1)))
            .on_task({
                let calls = Arc::clone(&calls);
                move |_| -> Option<Noop> {
                    assert_eq!(std::thread::current().id(), submitter_thread);
                    calls.fetch_add(1, Ordering::Relaxed);
                    None
                }
            })
            .build()
            .unwrap();
        block_on(pool.scheduler().spawn(|| 1)).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn factory_failure_precedes_submission_body_cleanup() {
    struct Observer;
    impl TaskObserver for Observer {
        type Guard<'a> = ();
        fn started(&mut self, _: WorkerEvent<'_>) {}
        fn completed(self, _: TaskCompletion) {}
    }

    struct BodyCapture {
        scheduler: Arc<Mutex<Option<Scheduler>>>,
    }

    impl Drop for BodyCapture {
        fn drop(&mut self) {
            let scheduler = {
                let scheduler = self.scheduler.lock().unwrap();
                scheduler
                    .clone()
                    .expect("scheduler is installed before factory dispatch is released")
            };
            scheduler.spawn_and_forget(|| ());
            panic!("body destruction panic");
        }
    }

    with_watchdog(|| {
        for joined in [false, true] {
            let scheduler = Arc::new(Mutex::new(None));
            let built = Pool::builder()
                .worker_policy(WorkersPerSystem::new(nz!(1)))
                .on_task(|_| -> Observer { panic!("original factory panic") })
                .build()
                .unwrap();
            *scheduler.lock().unwrap() = Some(built.scheduler());

            assert_panics_with(
                || {
                    let scheduler = {
                        let scheduler = scheduler.lock().unwrap();
                        scheduler.clone().unwrap()
                    };
                    let body_capture = BodyCapture {
                        scheduler: Arc::new(Mutex::new(Some(scheduler.clone()))),
                    };
                    if joined {
                        drop(scheduler.spawn(move || {
                            _ = &body_capture;
                        }));
                    } else {
                        scheduler.spawn_and_forget(move || {
                            _ = &body_capture;
                        });
                    }
                },
                |message| assert!(message.contains("original factory panic")),
            );

            let scheduler = {
                let scheduler = scheduler.lock().unwrap();
                scheduler.clone().unwrap()
            };
            assert_panics_with(
                || scheduler.spawn_and_forget(|| ()),
                |message| assert!(message.contains("worker pool is poisoned")),
            );
        }
    });
}

#[test]
fn pooled_allocations_survive_submitter_thread_exit() {
    struct Observer(Arc<Mutex<Vec<TaskCompletion>>>);
    impl TaskObserver for Observer {
        type Guard<'a> = ();
        fn started(&mut self, _: WorkerEvent<'_>) {}
        fn completed(self, completion: TaskCompletion) {
            self.0.lock().unwrap().push(completion);
        }
    }

    with_watchdog(|| {
        for hooked in [false, true] {
            let (release, wait) = mpsc::sync_channel(0);
            let wait = Mutex::new(wait);
            let completions = Arc::new(Mutex::new(Vec::new()));
            let mut builder = Pool::builder().worker_policy(WorkersPerSystem::new(nz!(1)));
            if hooked {
                builder = builder.on_task({
                    let completions = Arc::clone(&completions);
                    move |_| Observer(Arc::clone(&completions))
                });
            }
            let pool = builder
                .thread_init(move || {
                    wait.lock().unwrap().recv().unwrap();
                })
                .build()
                .unwrap();

            let submitter = std::thread::spawn({
                let scheduler = pool.scheduler();
                move || scheduler.spawn(|| 17)
            });
            let handle = submitter.join().unwrap();
            release.send(()).unwrap();

            assert_eq!(block_on(handle).unwrap(), 17);
            drop(pool);
            if hooked {
                assert_eq!(
                    completions.lock().unwrap().as_slice(),
                    &[TaskCompletion::Returned]
                );
            } else {
                assert!(completions.lock().unwrap().is_empty());
            }
        }
    });
}

#[test]
fn observer_factory_can_reentrantly_submit_on_same_thread() {
    struct Observer(Arc<AtomicUsize>);
    impl TaskObserver for Observer {
        type Guard<'a> = ();
        fn started(&mut self, _: WorkerEvent<'_>) {}
        fn completed(self, completion: TaskCompletion) {
            assert_eq!(completion, TaskCompletion::Returned);
            self.0.fetch_add(1, Ordering::Release);
        }
    }

    with_watchdog(|| {
        let scheduler: Arc<Mutex<Option<Scheduler>>> = Arc::new(Mutex::new(None));
        let submitted = Arc::new(AtomicBool::new(false));
        let bodies = Arc::new(AtomicUsize::new(0));
        let completions = Arc::new(AtomicUsize::new(0));
        let (nested_done_tx, nested_done_rx) = mpsc::channel();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1)))
            .on_task({
                let scheduler = Arc::clone(&scheduler);
                let submitted = Arc::clone(&submitted);
                let bodies = Arc::clone(&bodies);
                let completions = Arc::clone(&completions);
                move |_| {
                    if !submitted.swap(true, Ordering::AcqRel) {
                        scheduler
                            .lock()
                            .unwrap()
                            .clone()
                            .expect("scheduler is installed before submission")
                            .spawn_and_forget({
                                let bodies = Arc::clone(&bodies);
                                let nested_done_tx = nested_done_tx.clone();
                                move || {
                                    bodies.fetch_add(1, Ordering::Release);
                                    nested_done_tx.send(()).unwrap();
                                }
                            });
                    }
                    Observer(Arc::clone(&completions))
                }
            })
            .build()
            .unwrap();
        *scheduler.lock().unwrap() = Some(pool.scheduler());

        block_on(pool.scheduler().spawn({
            let bodies = Arc::clone(&bodies);
            move || {
                bodies.fetch_add(1, Ordering::Release);
            }
        }))
        .unwrap();
        nested_done_rx.recv().unwrap();
        drop(pool);

        assert_eq!(bodies.load(Ordering::Acquire), 2);
        assert_eq!(completions.load(Ordering::Acquire), 2);
    });
}

#[test]
fn guard_drop_panic_delivers_terminal_observation_and_result() {
    with_watchdog(|| {
        struct PanickingGuard;
        impl Drop for PanickingGuard {
            fn drop(&mut self) {
                panic!("guard drop panic");
            }
        }
        struct Observer(Arc<AtomicBool>);
        impl TaskObserver for Observer {
            type Guard<'a> = PanickingGuard;
            fn started(&mut self, _: WorkerEvent<'_>) -> Self::Guard<'_> {
                PanickingGuard
            }
            fn completed(self, _: TaskCompletion) {
                self.0.store(true, Ordering::Release);
            }
        }

        let completed = Arc::new(AtomicBool::new(false));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1)))
            .on_task({
                let completed = Arc::clone(&completed);
                move |_| Observer(Arc::clone(&completed))
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        assert_eq!(block_on(scheduler.spawn(|| 9)).unwrap(), 9);
        drop(pool);
        assert!(completed.load(Ordering::Acquire));
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| {
                assert!(message.contains("guard drop panic"));
            },
        );
    });
}

#[test]
fn retained_scheduler_cancels_without_invoking_factory_and_preserves_body() {
    with_watchdog(|| {
        struct Observer;
        impl TaskObserver for Observer {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {
                panic!("stopped submission must not start");
            }
            fn completed(self, _: TaskCompletion) {
                panic!("stopped submission must not create an observer");
            }
        }

        let factory_calls = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1)))
            .on_task({
                let factory_calls = Arc::clone(&factory_calls);
                move |_| {
                    factory_calls.fetch_add(1, Ordering::Relaxed);
                    Observer
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        drop(pool);
        let body = Arc::new(AtomicBool::new(false));
        let handle = scheduler.spawn({
            let body = Arc::clone(&body);
            move || {
                body.store(true, Ordering::Release);
            }
        });
        let body_recovered = block_on(handle)
            .unwrap_err()
            .into_body()
            .expect("clean shutdown preserves the original body");
        assert!(!body.load(Ordering::Acquire));
        assert_eq!(factory_calls.load(Ordering::Relaxed), 0);
        body_recovered();
        assert!(body.load(Ordering::Acquire));
    });
}

#[test]
fn submission_racing_shutdown_completes_not_admitted_observer() {
    with_watchdog(|| {
        run_not_admitted_shutdown_race(false);
    });
}

#[test]
fn panicking_not_admitted_observer_preserves_cancel_and_poisons_pool() {
    with_watchdog(|| {
        run_not_admitted_shutdown_race(true);
    });
}

fn run_not_admitted_shutdown_race(panic_on_completion: bool) {
    struct Observer {
        started: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
        panic_on_completion: bool,
    }

    impl TaskObserver for Observer {
        type Guard<'a> = ();

        fn started(&mut self, _: WorkerEvent<'_>) -> Self::Guard<'_> {
            self.started.fetch_add(1, Ordering::Release);
        }

        fn completed(self, completion: TaskCompletion) {
            assert_eq!(completion, TaskCompletion::NotAdmitted);
            self.completed.fetch_add(1, Ordering::Release);
            assert!(!self.panic_on_completion, "not-admitted observer panic");
        }
    }

    let started = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let body_ran = Arc::new(AtomicBool::new(false));
    let (factory_entered_tx, factory_entered_rx) = mpsc::channel();
    let (release_factory_tx, release_factory_rx) = mpsc::channel();
    let release_factory_rx = Mutex::new(release_factory_rx);
    let pool = Pool::builder()
        .worker_policy(WorkersPerSystem::new(nz!(1)))
        .on_task({
            let started = Arc::clone(&started);
            let completed = Arc::clone(&completed);
            move |_| {
                factory_entered_tx.send(()).unwrap();
                release_factory_rx.lock().unwrap().recv().unwrap();
                Observer {
                    started: Arc::clone(&started),
                    completed: Arc::clone(&completed),
                    panic_on_completion,
                }
            }
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    let submitter = std::thread::spawn({
        let scheduler = scheduler.clone();
        let body_ran = Arc::clone(&body_ran);
        move || scheduler.spawn(move || body_ran.store(true, Ordering::Release))
    });

    factory_entered_rx.recv().unwrap();
    let stopper = std::thread::spawn(move || drop(pool));
    stopper.join().unwrap();
    release_factory_tx.send(()).unwrap();
    let handle = submitter.join().unwrap();

    let error = block_on(handle).unwrap_err();
    assert!(error.is_cancel());
    assert_eq!(started.load(Ordering::Acquire), 0);
    assert_eq!(completed.load(Ordering::Acquire), 1);
    assert!(!body_ran.load(Ordering::Acquire));

    if panic_on_completion {
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| assert!(message.contains("not-admitted observer panic")),
        );
    } else {
        assert!(block_on(scheduler.spawn(|| ())).unwrap_err().is_cancel());
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RecordedLifecycle {
    GroupAdded(WorkerGroupId),
    WorkerJoined(WorkerGroupId),
    WorkerLeft(WorkerGroupId),
    PoolPoisoned,
    PoolStopped,
}

fn record_lifecycle(events: &Mutex<Vec<RecordedLifecycle>>, event: LifecycleEvent<'_>) {
    let event = match event {
        LifecycleEvent::GroupAdded(event) => RecordedLifecycle::GroupAdded(event.group_id()),
        LifecycleEvent::WorkerJoined(event) => RecordedLifecycle::WorkerJoined(event.group_id()),
        LifecycleEvent::WorkerLeft(event) => RecordedLifecycle::WorkerLeft(event.group_id()),
        LifecycleEvent::PoolPoisoned(_) => RecordedLifecycle::PoolPoisoned,
        LifecycleEvent::PoolStopped(_) => RecordedLifecycle::PoolStopped,
        event => panic!("unexpected lifecycle event: {event:?}"),
    };
    events.lock().unwrap().push(event);
}

#[test]
fn lifecycle_ordering_survives_pool_task_observer_redesign() {
    with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let initialized = Arc::new(AtomicBool::new(false));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(SystemHardware::current().processors())
            .thread_init({
                let initialized = Arc::clone(&initialized);
                move || initialized.store(true, Ordering::Release)
            })
            .on_lifecycle({
                let events = Arc::clone(&events);
                let initialized = Arc::clone(&initialized);
                move |event| {
                    if matches!(event, LifecycleEvent::WorkerJoined(_)) {
                        assert!(initialized.load(Ordering::Acquire));
                    }
                    record_lifecycle(&events, event);
                }
            })
            .build()
            .unwrap();

        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [
                RecordedLifecycle::GroupAdded(_),
                RecordedLifecycle::WorkerJoined(_)
            ]
        ));
        block_on(pool.scheduler().spawn(|| ())).unwrap();
        drop(pool);
        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [
                RecordedLifecycle::GroupAdded(_),
                RecordedLifecycle::WorkerJoined(_),
                RecordedLifecycle::WorkerLeft(_),
                RecordedLifecycle::PoolStopped
            ]
        ));
    });
}

#[test]
fn lifecycle_callback_released_after_stop_with_live_scheduler() {
    with_watchdog(|| {
        struct Capture(Arc<AtomicBool>);
        impl Drop for Capture {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let released = Arc::new(AtomicBool::new(false));
        let capture = Capture(Arc::clone(&released));
        let pool = Pool::builder()
            .on_lifecycle(move |_| {
                _ = &capture;
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        drop(pool);
        assert!(released.load(Ordering::Acquire));
        assert!(block_on(scheduler.spawn(|| ())).is_err());
    });
}

#[test]
fn lifecycle_poison_precedes_shutdown_after_thread_init_panic() {
    with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let result = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(SystemHardware::current().processors())
            .thread_init(|| panic!("thread init panic"))
            .on_lifecycle({
                let events = Arc::clone(&events);
                move |event| record_lifecycle(&events, event)
            })
            .build();
        _ = result.unwrap_err();

        let events = events.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, RecordedLifecycle::PoolPoisoned))
                .count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            RecordedLifecycle::WorkerJoined(_)
                | RecordedLifecycle::WorkerLeft(_)
                | RecordedLifecycle::PoolStopped
        )));
    });
}

#[test]
fn pool_stopped_panic_remains_claimable_after_hook_release() {
    with_watchdog(|| {
        struct Capture(Arc<AtomicBool>);
        impl Drop for Capture {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let released = Arc::new(AtomicBool::new(false));
        let capture = Capture(Arc::clone(&released));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_lifecycle(move |event| {
                _ = &capture;
                if matches!(event, LifecycleEvent::PoolStopped(_)) {
                    panic!("pool stopped panic");
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        drop(pool);

        assert!(released.load(Ordering::Acquire));
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| assert!(message.contains("pool stopped panic")),
        );
    });
}

#[derive(Debug)]
struct TwoGroupPolicy {
    ids: Arc<Mutex<Vec<WorkerGroupId>>>,
}

impl WorkerPolicy for TwoGroupPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let first = context.groups().add("first").id();
        let second = context.groups().add("second").id();
        self.ids.lock().unwrap().extend([first, second]);
        Ok(FixedRoute(first))
    }
}

#[derive(Debug)]
struct FixedRoute(WorkerGroupId);

impl BoundPolicy for FixedRoute {
    fn select_group(&self, _: &WorkerGroups) -> WorkerGroupId {
        self.0
    }
}

#[test]
fn group_identity_remains_stable_and_distinct() {
    with_watchdog(|| {
        let ids = Arc::new(Mutex::new(Vec::new()));
        let _pool = Pool::builder()
            .worker_policy(TwoGroupPolicy {
                ids: Arc::clone(&ids),
            })
            .build()
            .unwrap();
        let ids = ids.lock().unwrap();
        let [first, second] = ids.as_slice() else {
            panic!("the policy creates both groups");
        };
        assert_ne!(first.to_string(), "");
        assert_eq!(first.to_string(), first.to_string());
        assert_ne!(first, second);
    });
}

#[derive(Debug)]
struct NoWorkerPolicy;

impl WorkerPolicy for NoWorkerPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        Ok(FixedRoute(context.groups().add("idle").id()))
    }
}

#[test]
fn cancelled_observer_failure_is_published_before_joined_waker() {
    with_watchdog(|| {
        struct Waker {
            scheduler: Scheduler,
            observed: Arc<Mutex<Option<&'static str>>>,
        }

        impl std::task::Wake for Waker {
            fn wake(self: Arc<Self>) {
                let payload =
                    catch_unwind(AssertUnwindSafe(|| self.scheduler.spawn_and_forget(|| ())))
                        .unwrap_err();
                *self.observed.lock().unwrap() = payload.downcast_ref::<&str>().copied();
            }
        }

        struct Observer;
        impl TaskObserver for Observer {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, completion: TaskCompletion) {
                assert_eq!(completion, TaskCompletion::Cancelled);
                panic!("cancelled observer panic");
            }
        }

        let observed = Arc::new(Mutex::new(None));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(|_| Observer)
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let mut handle = scheduler.spawn(|| ());
        let waker = std::task::Waker::from(Arc::new(Waker {
            scheduler: scheduler.clone(),
            observed: Arc::clone(&observed),
        }));
        assert!(
            Future::poll(
                std::pin::Pin::new(&mut handle),
                &mut std::task::Context::from_waker(&waker),
            )
            .is_pending()
        );
        drop(pool);

        assert!(block_on(handle).unwrap_err().is_cancel());
        assert_eq!(*observed.lock().unwrap(), Some("cancelled observer panic"));
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
    });
}

#[test]
fn queued_cancelled_observer_delivers_joined_result_before_draining_next_task() {
    with_watchdog(|| {
        struct Observer {
            panic_on_cancel: bool,
            callback_entered: Option<mpsc::Sender<()>>,
        }

        impl TaskObserver for Observer {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, completion: TaskCompletion) {
                if self.panic_on_cancel && completion == TaskCompletion::Cancelled {
                    self.callback_entered.unwrap().send(()).unwrap();
                    panic!("queued cancellation observer panic");
                }
            }
        }

        struct ObserveCancellation {
            handle: Option<JoinHandle<()>>,
            observed: Arc<AtomicBool>,
        }

        impl Drop for ObserveCancellation {
            fn drop(&mut self) {
                let result = block_on(self.handle.take().unwrap());
                assert!(result.unwrap_err().is_cancel());
                // The release store publishes completion of the destructor's cancellation check.
                self.observed.store(true, Ordering::Release);
            }
        }

        let created = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(AtomicBool::new(false));
        let (callback_entered_tx, callback_entered_rx) = mpsc::channel();
        let (gate_started_tx, gate_started_rx) = mpsc::channel();
        let (release_gate_tx, release_gate_rx) = mpsc::channel();
        let release_gate_rx = Mutex::new(release_gate_rx);
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1)))
            .on_task({
                let created = Arc::clone(&created);
                move |_| {
                    let index = created.fetch_add(1, Ordering::Relaxed);
                    Observer {
                        panic_on_cancel: index == 1,
                        callback_entered: (index == 1).then(|| callback_entered_tx.clone()),
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        scheduler.spawn_and_forget(move || {
            gate_started_tx.send(()).unwrap();
            release_gate_rx.lock().unwrap().recv().unwrap();
        });
        gate_started_rx.recv().unwrap();

        let handle1 = scheduler.spawn(|| ());
        scheduler.spawn_and_forget({
            let observed = Arc::clone(&observed);
            let capture = ObserveCancellation {
                handle: Some(handle1),
                observed,
            };
            move || drop(capture)
        });

        let stopper = std::thread::spawn(move || drop(pool));
        callback_entered_rx.recv().unwrap();
        release_gate_tx.send(()).unwrap();
        stopper.join().unwrap();

        // The acquire load observes the completed cancellation check above.
        assert!(observed.load(Ordering::Acquire));
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| assert!(message.contains("queued cancellation observer panic")),
        );
    });
}

#[test]
fn panicking_cancelled_observer_does_not_replace_existing_failure() {
    with_watchdog(|| {
        #[derive(Clone, Copy)]
        enum Observer {
            First,
            Second,
        }

        impl TaskObserver for Observer {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, completion: TaskCompletion) {
                match self {
                    Self::First => {
                        assert_eq!(completion, TaskCompletion::Returned);
                        panic!("first observer panic");
                    }
                    Self::Second => {
                        assert_eq!(completion, TaskCompletion::Cancelled);
                        panic!("secondary cancellation observer panic");
                    }
                }
            }
        }

        let created = Arc::new(AtomicUsize::new(0));
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_task({
                let created = Arc::clone(&created);
                move |_| {
                    if created.fetch_add(1, Ordering::Relaxed) == 0 {
                        Observer::First
                    } else {
                        Observer::Second
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let first = scheduler.spawn(move || {
            wait.lock().unwrap().recv().unwrap();
            1
        });
        let second = scheduler.spawn(|| 2);
        release.send(()).unwrap();
        assert_eq!(block_on(first).unwrap(), 1);
        drop(pool);
        assert!(block_on(second).unwrap_err().is_cancel());
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| assert!(message.contains("first observer panic")),
        );
    });
}

#[test]
fn returned_observer_failure_precedes_synchronous_waker_reentry() {
    with_watchdog(|| {
        struct WakeReentry {
            scheduler: Scheduler,
            observed: Arc<Mutex<Option<&'static str>>>,
            entered: Arc<Mutex<Option<mpsc::Sender<()>>>>,
        }

        impl std::task::Wake for WakeReentry {
            fn wake(self: Arc<Self>) {
                let entered = self.entered.lock().unwrap().take().unwrap();
                let payload =
                    catch_unwind(AssertUnwindSafe(|| self.scheduler.spawn_and_forget(|| ())))
                        .unwrap_err();
                *self.observed.lock().unwrap() = payload.downcast_ref::<&str>().copied();
                entered.send(()).unwrap();
            }
        }

        struct Observer;
        impl TaskObserver for Observer {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, completion: TaskCompletion) {
                assert_eq!(completion, TaskCompletion::Returned);
                panic!("returned observer panic");
            }
        }

        let observed = Arc::new(Mutex::new(None));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_task(|_| Observer)
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let (release, wait) = mpsc::channel();
        let mut handle = scheduler.spawn(move || {
            wait.recv().unwrap();
            17
        });
        let (entered, wait_entered) = mpsc::channel();
        let entered = Arc::new(Mutex::new(Some(entered)));
        let waker = std::task::Waker::from(Arc::new(WakeReentry {
            scheduler: scheduler.clone(),
            observed: Arc::clone(&observed),
            entered,
        }));
        assert!(
            Future::poll(
                std::pin::Pin::new(&mut handle),
                &mut std::task::Context::from_waker(&waker),
            )
            .is_pending()
        );
        release.send(()).unwrap();
        wait_entered.recv().unwrap();

        assert_eq!(block_on(handle).unwrap(), 17);
        assert_eq!(*observed.lock().unwrap(), Some("returned observer panic"));
        drop(pool);
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| assert!(message.contains("worker pool is poisoned")),
        );
    });
}

#[test]
fn started_panic_poisons_pool_before_completed_and_preserves_first_cause() {
    with_watchdog(|| {
        struct Observer {
            scheduler_slot: Arc<Mutex<Option<Scheduler>>>,
            observed_cause: Arc<Mutex<Option<&'static str>>>,
            completed_called: Arc<AtomicBool>,
        }

        impl TaskObserver for Observer {
            type Guard<'a> = ();

            fn started(&mut self, _: WorkerEvent<'_>) {
                panic!("started panic");
            }

            fn completed(self, completion: TaskCompletion) {
                assert_eq!(completion, TaskCompletion::Cancelled);
                self.completed_called.store(true, Ordering::SeqCst);
                let scheduler = self
                    .scheduler_slot
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("scheduler stored before task submission");
                // Pool poisoning must already be published before terminal cleanup runs,
                // carrying the original `started` panic as the first cause.
                let payload = catch_unwind(AssertUnwindSafe(|| {
                    scheduler.spawn_and_forget(|| ());
                }))
                .unwrap_err();
                *self.observed_cause.lock().unwrap() = payload.downcast_ref::<&str>().copied();
                panic!("completed panic");
            }
        }

        let scheduler_slot: Arc<Mutex<Option<Scheduler>>> = Arc::new(Mutex::new(None));
        let observed_cause: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
        let completed_called = Arc::new(AtomicBool::new(false));

        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_task({
                let scheduler_slot = Arc::clone(&scheduler_slot);
                let observed_cause = Arc::clone(&observed_cause);
                let completed_called = Arc::clone(&completed_called);
                move |_| Observer {
                    scheduler_slot: Arc::clone(&scheduler_slot),
                    observed_cause: Arc::clone(&observed_cause),
                    completed_called: Arc::clone(&completed_called),
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        *scheduler_slot.lock().unwrap() = Some(scheduler.clone());

        let handle = scheduler.spawn(|| 42_u32);
        let err = block_on(handle).unwrap_err();
        assert!(err.is_cancel());
        assert!(completed_called.load(Ordering::SeqCst));
        assert_eq!(*observed_cause.lock().unwrap(), Some("started panic"));

        // The first cause was already observed by the reentrant submission; subsequent use
        // observes the generic poisoned-pool error rather than the secondary `completed` panic.
        drop(pool);
        assert_panics_with(
            || scheduler.spawn(|| ()),
            |message| assert!(message.contains("worker pool is poisoned")),
        );
    });
}

#[test]
fn shutdown_during_group_selection_skips_task_factory() {
    with_watchdog(|| {
        #[derive(Debug)]
        struct BlockingSelectPolicy {
            entered: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<Option<mpsc::Receiver<()>>>,
            group: Mutex<Option<WorkerGroupId>>,
        }

        impl WorkerPolicy for BlockingSelectPolicy {
            fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                let group = context.groups().add("blocking");
                *self.group.lock().unwrap() = Some(group.id());
                Ok(self)
            }
        }

        impl BoundPolicy for BlockingSelectPolicy {
            fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    entered.send(()).unwrap();
                }
                if let Some(release) = self.release.lock().unwrap().take() {
                    release.recv().unwrap();
                }
                self.group.lock().unwrap().unwrap()
            }
        }

        struct NoopObserver;
        impl TaskObserver for NoopObserver {
            type Guard<'a> = ();
            fn started(&mut self, _: WorkerEvent<'_>) {}
            fn completed(self, _: TaskCompletion) {}
        }

        // Verify both joined (`spawn`) and fire-and-forget (`spawn_and_forget`) paths.
        for fire_and_forget in [false, true] {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let factory_calls = Arc::new(AtomicUsize::new(0));
            let policy = BlockingSelectPolicy {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(Some(release_rx)),
                group: Mutex::new(None),
            };
            let pool = Pool::builder()
                .worker_policy(policy)
                .on_task({
                    let factory_calls = Arc::clone(&factory_calls);
                    move |_| {
                        factory_calls.fetch_add(1, Ordering::SeqCst);
                        NoopObserver
                    }
                })
                .build()
                .unwrap();
            let scheduler = pool.scheduler();
            let submitter = std::thread::spawn(move || {
                if fire_and_forget {
                    scheduler.spawn_and_forget(|| ());
                } else {
                    let handle = scheduler.spawn(|| 7_u32);
                    let err = block_on(handle).unwrap_err();
                    assert!(err.is_cancel());
                }
            });

            entered_rx.recv().unwrap();
            drop(pool);
            release_tx.send(()).unwrap();
            submitter.join().unwrap();

            assert_eq!(factory_calls.load(Ordering::SeqCst), 0);
        }
    });
}

::testing::set_allocator!();

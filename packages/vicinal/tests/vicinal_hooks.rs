#![expect(
    missing_docs,
    reason = "This is an integration test of the public lifecycle hooks API."
)]

use std::any::{Any, type_name};
use std::cell::Cell;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::task::{Context, Wake, Waker};
use std::thread::{self, ThreadId};

use futures::executor::block_on;
use many_cpus::SystemHardware;
use many_cpus::fake::HardwareBuilder;
use new_zealand::nz;
use tracing::Span;
use tracing::span::Entered;
use vicinal::hooks::{
    LifecycleEvent, TaskCompletion, TaskEvent, TaskEvents, TaskObserver, TaskOutcome, TaskPriority,
    WorkerEvent,
};
use vicinal::policies::WorkersPerSystem;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroup, WorkerGroupId, WorkerGroups, WorkerPolicy,
};
use vicinal::{Pool, Scheduler};

testing::init_tracing!();

/// Records lifecycle event kinds in arrival order for contract assertions.
#[derive(Clone, Debug, Eq, PartialEq)]
enum RecordedLifecycle {
    GroupAdded {
        pool_name: String,
        group_id: WorkerGroupId,
    },
    WorkerJoined {
        pool_name: String,
        group_id: WorkerGroupId,
    },
    WorkerLeft {
        pool_name: String,
        group_id: WorkerGroupId,
    },
    PoolPoisoned {
        pool_name: String,
    },
    PoolStopped {
        pool_name: String,
    },
}

/// Appends a snapshot of `event` into `log` so tests can assert lifecycle ordering after the call.
fn record_lifecycle(log: &Arc<Mutex<Vec<RecordedLifecycle>>>, event: LifecycleEvent<'_>) {
    let entry = match event {
        LifecycleEvent::GroupAdded(e) => RecordedLifecycle::GroupAdded {
            pool_name: e.pool_name().to_owned(),
            group_id: e.group_id(),
        },
        LifecycleEvent::WorkerJoined(e) => RecordedLifecycle::WorkerJoined {
            pool_name: e.pool_name().to_owned(),
            group_id: e.group_id(),
        },
        LifecycleEvent::WorkerLeft(e) => RecordedLifecycle::WorkerLeft {
            pool_name: e.pool_name().to_owned(),
            group_id: e.group_id(),
        },
        LifecycleEvent::PoolPoisoned(e) => RecordedLifecycle::PoolPoisoned {
            pool_name: e.pool_name().to_owned(),
        },
        LifecycleEvent::PoolStopped(e) => RecordedLifecycle::PoolStopped {
            pool_name: e.pool_name().to_owned(),
        },
        other => panic!("unexpected lifecycle event: {other:?}"),
    };
    log.lock().unwrap().push(entry);
}

#[test]
fn worker_group_id_display_is_distinct_and_deterministic() {
    struct TwoGroupPolicy {
        ids: Arc<Mutex<Vec<WorkerGroupId>>>,
    }

    impl Debug for TwoGroupPolicy {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.debug_struct(type_name::<Self>()).finish_non_exhaustive()
        }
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
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            self.0
        }
    }

    let ids = Arc::new(Mutex::new(Vec::new()));
    let _pool = Pool::builder()
        .worker_policy(TwoGroupPolicy {
            ids: Arc::clone(&ids),
        })
        .build()
        .unwrap();

    let [first, second] = ids.lock().unwrap().as_slice().try_into().unwrap();

    let first_display = first.to_string();
    let second_display = second.to_string();

    assert_ne!(first_display, "");
    assert_eq!(first_display, first.to_string());
    assert_ne!(first_display, second_display);
}

#[test]
fn lifecycle_hook_observes_eager_group_worker_and_shutdown_order() {
    testing::with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let init_ran = Arc::new(AtomicBool::new(false));
        let init_seen_at_ready = Arc::new(AtomicBool::new(false));

        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .name("lifecycle-order")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .thread_init({
                let init_ran = Arc::clone(&init_ran);
                move || {
                    // `WorkerJoined` runs on the same worker thread after `thread_init`; Release pairs
                    // with the Acquire load below.
                    init_ran.store(true, Ordering::Release);
                }
            })
            .on_lifecycle({
                let events = Arc::clone(&events);
                let init_ran = Arc::clone(&init_ran);
                let init_seen_at_ready = Arc::clone(&init_seen_at_ready);
                move |event| {
                    if matches!(event, LifecycleEvent::WorkerJoined(_)) {
                        // Publish the worker-thread observation before eager `build()` unblocks.
                        init_seen_at_ready
                            .store(init_ran.load(Ordering::Acquire), Ordering::Release);
                    }
                    record_lifecycle(&events, event);
                }
            })
            .build()
            .unwrap();

        // Eager build waits for binding-reserved workers, so GroupAdded and WorkerJoined have
        // already fired before `build()` returns.
        assert!(init_seen_at_ready.load(Ordering::Acquire));
        {
            let recorded = events.lock().unwrap();
            let [first, second] = recorded.as_slice() else {
                panic!("expected 2 events after build, got {recorded:?}");
            };
            let RecordedLifecycle::GroupAdded {
                pool_name: group_pool,
                group_id,
            } = first
            else {
                panic!("expected GroupAdded first, got {first:?}");
            };
            assert_eq!(group_pool, "lifecycle-order");
            assert_eq!(
                second,
                &RecordedLifecycle::WorkerJoined {
                    pool_name: "lifecycle-order".to_owned(),
                    group_id: *group_id,
                }
            );
        }

        let scheduler = pool.scheduler();
        let result = block_on(scheduler.spawn(|| 7)).unwrap();
        assert_eq!(result, 7);

        drop(pool);

        let recorded = events.lock().unwrap();
        let [first, _, third, fourth] = recorded.as_slice() else {
            panic!("expected 4 events after shutdown, got {recorded:?}");
        };
        let RecordedLifecycle::GroupAdded { group_id, .. } = *first else {
            unreachable!();
        };
        assert_eq!(
            *third,
            RecordedLifecycle::WorkerLeft {
                pool_name: "lifecycle-order".to_owned(),
                group_id,
            }
        );
        assert_eq!(
            *fourth,
            RecordedLifecycle::PoolStopped {
                pool_name: "lifecycle-order".to_owned(),
            }
        );
    });
}

#[test]
fn lifecycle_hook_emits_pool_poisoned_and_skips_worker_events_when_thread_init_panics() {
    testing::with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let build_result = Pool::builder()
            .name("init-panic")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .thread_init(|| panic!("boom in thread_init"))
            .on_lifecycle({
                let events = Arc::clone(&events);
                move |event| record_lifecycle(&events, event)
            })
            .build();

        _ = build_result.unwrap_err();

        let recorded = events.lock().unwrap();
        // GroupAdded happened during binding, then thread_init panicked before WorkerJoined.
        // PoolPoisoned must fire once; WorkerJoined, WorkerLeft, and PoolStopped must not.
        assert_eq!(
            recorded
                .iter()
                .filter(|e| matches!(e, RecordedLifecycle::PoolPoisoned { .. }))
                .count(),
            1
        );
        assert!(!recorded.iter().any(|e| matches!(
            e,
            RecordedLifecycle::WorkerJoined { .. }
                | RecordedLifecycle::WorkerLeft { .. }
                | RecordedLifecycle::PoolStopped { .. }
        )));
    });
}

#[test]
fn lifecycle_hook_callback_panic_fails_construction() {
    testing::with_watchdog(|| {
        let calls = Arc::new(AtomicUsize::new(0));
        let processors = SystemHardware::current().processors();
        let result = Pool::builder()
            .name("hook-panic")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_lifecycle({
                let calls = Arc::clone(&calls);
                move |_event| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    panic!("hook blew up");
                }
            })
            .build();

        _ = result.unwrap_err();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    });
}

#[test]
fn worker_left_runs_after_group_departure_and_poisons_on_panic() {
    testing::with_watchdog(|| {
        #[derive(Debug)]
        struct ObservableWorkerPolicy {
            group: Arc<Mutex<Option<WorkerGroup>>>,
        }

        impl WorkerPolicy for ObservableWorkerPolicy {
            fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                let group = context.groups().add("observable");
                let worker = group.add_worker();
                *self.group.lock().unwrap() = Some(group.clone());
                _ = thread::spawn(move || worker.run());
                Ok(NoWorkerBound(group.id()))
            }
        }

        let group = Arc::new(Mutex::new(None));
        let worker_count_at_left = Arc::new(AtomicUsize::new(usize::MAX));
        let pool = Pool::builder()
            .worker_policy(ObservableWorkerPolicy {
                group: Arc::clone(&group),
            })
            .on_lifecycle({
                let group = Arc::clone(&group);
                let worker_count_at_left = Arc::clone(&worker_count_at_left);
                move |event| {
                    if matches!(event, LifecycleEvent::WorkerLeft(_)) {
                        let count = group
                            .lock()
                            .unwrap()
                            .as_ref()
                            .expect("binding publishes the group before the worker starts")
                            .worker_count();
                        worker_count_at_left.store(count, Ordering::Release);
                        panic!("worker left callback panic");
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        drop(pool);
        assert_eq!(worker_count_at_left.load(Ordering::Acquire), 0);

        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"worker left callback panic")
        );
    });
}

#[test]
fn pool_stopped_panic_poisons_after_releasing_hooks() {
    testing::with_watchdog(|| {
        struct ReleaseFlag(Arc<AtomicBool>);

        impl Drop for ReleaseFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let released = Arc::new(AtomicBool::new(false));
        let capture = ReleaseFlag(Arc::clone(&released));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_lifecycle(move |event| {
                let _keep = &capture;
                if matches!(event, LifecycleEvent::PoolStopped(_)) {
                    panic!("pool stopped callback panic");
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        drop(pool);

        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"pool stopped callback panic")
        );
        assert!(released.load(Ordering::Acquire));
    });
}

#[test]
fn pool_stopped_panic_poisons_during_outer_unwind() {
    struct DropPool {
        pool: Option<Pool>,
    }

    impl Drop for DropPool {
        fn drop(&mut self) {
            drop(self.pool.take());
        }
    }

    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .on_lifecycle(|event| {
            if matches!(event, LifecycleEvent::PoolStopped(_)) {
                panic!("pool stopped during outer unwind");
            }
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();

    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _cleanup = DropPool { pool: Some(pool) };
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"pool stopped during outer unwind")
    );
}

#[test]
fn reentrant_pool_poisoned_panic_does_not_interrupt_shutdown_cleanup() {
    testing::with_watchdog(|| {
        struct PanickingCancellationObserver;

        impl TaskObserver for PanickingCancellationObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {}

            fn finished(self, outcome: TaskCompletion) {
                assert_eq!(outcome, TaskCompletion::Cancelled);
                panic!("queued observer cleanup panic");
            }
        }

        struct PanickingAbandonedObserver;

        impl TaskObserver for PanickingAbandonedObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {}

            fn finished(self, outcome: TaskCompletion) {
                assert_eq!(outcome, TaskCompletion::NotAdmitted);
                panic!("later observer panic");
            }
        }

        let scheduler_slot: Arc<Mutex<Option<Scheduler>>> = Arc::new(Mutex::new(None));
        let stopped = Arc::new(AtomicUsize::new(0));
        let secondary_finished = Arc::new(AtomicBool::new(false));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_lifecycle({
                let scheduler_slot = Arc::clone(&scheduler_slot);
                let stopped = Arc::clone(&stopped);
                let secondary_finished = Arc::clone(&secondary_finished);
                move |event| match event {
                    LifecycleEvent::PoolPoisoned(_) => {
                        let scheduler = scheduler_slot
                            .lock()
                            .unwrap()
                            .as_ref()
                            .expect("the fixture installs a scheduler before shutdown")
                            .clone();
                        drop(scheduler.task().observe(PanickingAbandonedObserver));
                        secondary_finished.store(true, Ordering::Release);
                        let reentrant = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ())));
                        assert_eq!(
                            reentrant.unwrap_err().downcast_ref::<&str>(),
                            Some(&"queued observer cleanup panic")
                        );
                        panic!("pool poisoned callback panic");
                    }
                    LifecycleEvent::PoolStopped(_) => {
                        stopped.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        *scheduler_slot.lock().unwrap() = Some(scheduler.clone());
        _ = scheduler
            .task()
            .observe(PanickingCancellationObserver)
            .spawn(|| ());

        drop(pool);

        assert_eq!(stopped.load(Ordering::Relaxed), 1);
        assert!(secondary_finished.load(Ordering::Acquire));
        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
    });
}

#[test]
fn lifecycle_hook_callback_is_released_on_stop_even_with_live_scheduler() {
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(Arc::clone(&dropped));

    let pool = Pool::builder()
        .name("release-check")
        .on_lifecycle(move |_event| {
            let _keep = &flag;
        })
        .build()
        .unwrap();

    let scheduler = pool.scheduler();
    assert!(!dropped.load(Ordering::Acquire));

    drop(pool);
    assert!(dropped.load(Ordering::Acquire));

    drop(scheduler);
}

#[test]
fn lifecycle_hook_last_setter_wins() {
    let first_calls = Arc::new(AtomicUsize::new(0));
    let second_calls = Arc::new(AtomicUsize::new(0));
    let first = Arc::clone(&first_calls);
    let second = Arc::clone(&second_calls);

    let pool = Pool::builder()
        .on_lifecycle(move |_| {
            first.fetch_add(1, Ordering::Relaxed);
        })
        .on_lifecycle(move |_| {
            second.fetch_add(1, Ordering::Relaxed);
        })
        .build()
        .unwrap();
    drop(pool);

    // Pool drop waits for the selected lifecycle callback. The relaxed load observes its count
    // after that boundary; it is not itself a synchronization point.
    assert_eq!(first_calls.load(Ordering::Relaxed), 0);
    assert!(second_calls.load(Ordering::Relaxed) >= 1);
}

/// Policy with one group and no workers so queued tasks deterministically cancel on shutdown.
#[derive(Debug)]
struct NoWorkerPolicy;

impl WorkerPolicy for NoWorkerPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("idle").id();
        Ok(NoWorkerBound(group))
    }
}

#[derive(Debug)]
struct NoWorkerBound(WorkerGroupId);

impl BoundPolicy for NoWorkerBound {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RecordedTask {
    Admitted {
        priority: TaskPriority,
    },
    Started {
        priority: TaskPriority,
    },
    Completed {
        priority: TaskPriority,
        outcome: TaskOutcome,
    },
    Cancelled {
        priority: TaskPriority,
    },
}

/// Appends a snapshot of `event` into `log` so tests can assert task transitions outside callbacks.
fn record_task(log: &Arc<Mutex<Vec<RecordedTask>>>, event: TaskEvent<'_>) {
    let entry = match event {
        TaskEvent::Admitted { task } => RecordedTask::Admitted {
            priority: task.priority(),
        },
        TaskEvent::Started { task, .. } => RecordedTask::Started {
            priority: task.priority(),
        },
        TaskEvent::Completed { task, outcome, .. } => RecordedTask::Completed {
            priority: task.priority(),
            outcome,
        },
        TaskEvent::Cancelled { task } => RecordedTask::Cancelled {
            priority: task.priority(),
        },
        other => panic!("unexpected task event: {other:?}"),
    };
    log.lock().unwrap().push(entry);
}

#[test]
fn task_hook_observes_joined_and_fire_and_forget_outcomes() {
    testing::with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .name("task-outcomes")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::ALL, {
                let events = Arc::clone(&events);
                move |event| record_task(&events, event)
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();

        assert_eq!(block_on(scheduler.spawn(|| 10)).unwrap(), 10);
        assert!(
            block_on(scheduler.spawn_urgent(|| -> i32 { panic!("task panic") }))
                .unwrap_err()
                .is_panic()
        );

        let (done_tx, done_rx) = mpsc::channel();
        scheduler.spawn_and_forget(move || {
            done_tx.send(()).unwrap();
        });
        done_rx.recv().unwrap();

        let (panic_done_tx, panic_done_rx) = mpsc::channel();
        scheduler.spawn_urgent_and_forget(move || {
            panic_done_tx.send(()).unwrap();
            panic!("fire and forget panic");
        });
        panic_done_rx.recv().unwrap();

        // Drop pool so the worker finishes reporting the last fire-and-forget task before inspection.
        drop(pool);

        let recorded = events.lock().unwrap();
        assert!(recorded.contains(&RecordedTask::Completed {
            priority: TaskPriority::Regular,
            outcome: TaskOutcome::Returned,
        }));
        assert!(recorded.contains(&RecordedTask::Completed {
            priority: TaskPriority::Urgent,
            outcome: TaskOutcome::Panicked,
        }));
        assert!(recorded.contains(&RecordedTask::Completed {
            priority: TaskPriority::Regular,
            outcome: TaskOutcome::Returned,
        }));
        assert!(recorded.contains(&RecordedTask::Completed {
            priority: TaskPriority::Urgent,
            outcome: TaskOutcome::Panicked,
        }));
        assert_eq!(
            recorded
                .iter()
                .filter(|e| matches!(e, RecordedTask::Admitted { .. }))
                .count(),
            4
        );
        assert_eq!(
            recorded
                .iter()
                .filter(|e| matches!(e, RecordedTask::Started { .. }))
                .count(),
            4
        );
    });
}

#[test]
fn task_hook_emits_cancelled_for_admitted_tasks_drained_at_shutdown() {
    testing::with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(TaskEvents::ALL, {
                let events = Arc::clone(&events);
                move |event| record_task(&events, event)
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        let handle = scheduler.spawn(|| 99);
        scheduler.spawn_urgent_and_forget(|| {});

        drop(pool);

        // JoinHandle observes Cancelled after the Cancelled task hook has already run.
        assert!(block_on(handle).unwrap_err().is_cancel());

        let recorded = events.lock().unwrap();
        assert!(recorded.contains(&RecordedTask::Cancelled {
            priority: TaskPriority::Regular,
        }));
        assert!(recorded.contains(&RecordedTask::Cancelled {
            priority: TaskPriority::Urgent,
        }));
        assert!(!recorded.iter().any(|e| matches!(
            e,
            RecordedTask::Started { .. } | RecordedTask::Completed { .. }
        )));
    });
}

#[test]
fn cancelled_task_hook_panic_is_exposed_after_shutdown_drain() {
    testing::with_watchdog(|| {
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(TaskEvents::CANCELLED, |_| {
                panic!("cancelled task hook panic");
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let handle = scheduler.spawn(|| ());
        drop(pool);
        assert!(block_on(handle).unwrap_err().is_cancel());

        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"cancelled task hook panic")
        );
    });
}

#[test]
fn queued_fire_and_forget_capture_panic_poisons_during_outer_unwind() {
    struct PanickingCapture;

    impl Drop for PanickingCapture {
        fn drop(&mut self) {
            panic!("queued capture during outer unwind");
        }
    }

    struct DropPool {
        pool: Option<Pool>,
    }

    impl Drop for DropPool {
        fn drop(&mut self) {
            drop(self.pool.take());
        }
    }

    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    let capture = PanickingCapture;
    scheduler.spawn_and_forget(move || {
        _ = &capture;
    });

    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _cleanup = DropPool { pool: Some(pool) };
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"queued capture during outer unwind")
    );
}

#[test]
fn hook_enabled_fire_and_forget_cleanup_poisons_during_outer_unwind() {
    struct PanickingCapture;

    impl Drop for PanickingCapture {
        fn drop(&mut self) {
            panic!("queued fire-and-forget capture");
        }
    }

    struct DropPool {
        pool: Option<Pool>,
    }

    impl Drop for DropPool {
        fn drop(&mut self) {
            drop(self.pool.take());
        }
    }

    let capture = PanickingCapture;
    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .on_task(TaskEvents::CANCELLED, |_| {})
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    scheduler.spawn_and_forget(move || {
        _ = &capture;
    });

    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _cleanup = DropPool { pool: Some(pool) };
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"queued fire-and-forget capture")
    );
}

#[test]
fn cancelled_task_hook_panic_poisons_during_outer_unwind() {
    struct DropPool {
        pool: Option<Pool>,
    }

    impl Drop for DropPool {
        fn drop(&mut self) {
            drop(self.pool.take());
        }
    }

    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .on_task(TaskEvents::CANCELLED, |_| {
            panic!("task hook during outer unwind");
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    scheduler.spawn_and_forget(|| ());

    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _cleanup = DropPool { pool: Some(pool) };
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"task hook during outer unwind")
    );
}

#[test]
fn task_hook_respects_event_filter_and_none_clears_hook() {
    testing::with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));

        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::COMPLETED, {
                let events = Arc::clone(&events);
                move |event| record_task(&events, event)
            })
            .build()
            .unwrap();

        assert_eq!(block_on(pool.scheduler().spawn(|| 1)).unwrap(), 1);
        drop(pool);

        assert_eq!(
            *events.lock().unwrap(),
            vec![RecordedTask::Completed {
                priority: TaskPriority::Regular,
                outcome: TaskOutcome::Returned,
            }]
        );

        // TaskEvents::NONE replaces and disables any previous task hook.
        let disabled_calls = Arc::new(AtomicUsize::new(0));
        let pool2 = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_task(TaskEvents::ALL, {
                let disabled_calls = Arc::clone(&disabled_calls);
                move |_| {
                    disabled_calls.fetch_add(1, Ordering::Relaxed);
                }
            })
            .on_task(TaskEvents::NONE, |_| {})
            .build()
            .unwrap();

        assert_eq!(block_on(pool2.scheduler().spawn(|| 2)).unwrap(), 2);
        drop(pool2);

        // Task completion and pool drop provide the boundary after which no disabled hook can run.
        assert_eq!(disabled_calls.load(Ordering::Relaxed), 0);
    });
}

#[test]
fn task_hook_callback_panic_poisons_submission() {
    testing::with_watchdog(|| {
        let events = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::ADMITTED, {
                let events = Arc::clone(&events);
                move |event| {
                    let label = match event {
                        TaskEvent::Admitted { .. } => "admitted",
                        TaskEvent::Started { .. } => "started",
                        TaskEvent::Completed { .. } => "finished",
                        TaskEvent::Cancelled { .. } => "cancelled",
                        _ => "other",
                    };
                    events.lock().unwrap().push(label);
                    panic!("task hook exploded");
                }
            })
            .build()
            .unwrap();

        let payload = catch_unwind(AssertUnwindSafe(|| {
            pool.scheduler().spawn_and_forget(|| {});
        }))
        .unwrap_err();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"task hook exploded"));
        assert!(pool.is_poisoned());
        drop(pool);

        assert_eq!(*events.lock().unwrap(), ["admitted"]);
    });
}

#[test]
fn cancelled_observer_and_task_hook_panics_finish_normal_cleanup() {
    struct PanickingObserver {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::Cancelled);
            self.calls.lock().unwrap().push("observer");
            panic!("cancelled observer panic");
        }
    }

    testing::with_watchdog(|| {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(TaskEvents::CANCELLED, {
                let calls = Arc::clone(&calls);
                move |_| {
                    calls.lock().unwrap().push("hook");
                    panic!("cancelled hook panic");
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let handle = scheduler
            .task()
            .observe(PanickingObserver {
                calls: Arc::clone(&calls),
            })
            .spawn(|| ());

        drop(pool);

        assert!(block_on(handle).unwrap_err().is_cancel());
        assert_eq!(*calls.lock().unwrap(), ["observer", "hook"]);
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"cancelled observer panic")
        );
    });
}

#[test]
fn finished_observer_and_task_hook_panics_finish_normal_cleanup() {
    struct PanickingObserver {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::Returned);
            self.calls.lock().unwrap().push("observer");
            panic!("finished observer panic");
        }
    }

    testing::with_watchdog(|| {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::COMPLETED, {
                let calls = Arc::clone(&calls);
                move |_| {
                    calls.lock().unwrap().push("hook");
                    panic!("finished hook panic");
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let handle = scheduler
            .task()
            .observe(PanickingObserver {
                calls: Arc::clone(&calls),
            })
            .spawn(|| 7);

        assert_eq!(block_on(handle).unwrap(), 7);
        assert_eq!(*calls.lock().unwrap(), ["observer", "hook"]);
        drop(pool);
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"finished observer panic")
        );
    });
}

#[test]
fn observer_panic_closes_admission_before_finished_hook_reentry() {
    struct PanickingObserver;

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::Returned);
            panic!("finished observer panic");
        }
    }

    testing::with_watchdog(|| {
        let scheduler_slot = Arc::new(Mutex::new(None::<Scheduler>));
        let hook_ran = Arc::new(AtomicBool::new(false));
        let reentrant_payload = Arc::new(Mutex::new(None::<&'static str>));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::COMPLETED, {
                let scheduler_slot = Arc::clone(&scheduler_slot);
                let hook_ran = Arc::clone(&hook_ran);
                let reentrant_payload = Arc::clone(&reentrant_payload);
                move |_| {
                    hook_ran.store(true, Ordering::Release);
                    let scheduler = scheduler_slot
                        .lock()
                        .unwrap()
                        .as_ref()
                        .expect("the test installs the scheduler before submitting the task")
                        .clone();
                    let payload =
                        catch_unwind(AssertUnwindSafe(|| scheduler.spawn_and_forget(|| {})))
                            .unwrap_err();
                    *reentrant_payload.lock().unwrap() = payload.downcast_ref::<&str>().copied();
                    panic!("finished hook panic");
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        scheduler_slot.lock().unwrap().replace(scheduler.clone());
        let handle = scheduler.task().observe(PanickingObserver).spawn(|| 7);

        assert_eq!(block_on(handle).unwrap(), 7);
        assert!(hook_ran.load(Ordering::Acquire));
        assert_eq!(
            *reentrant_payload.lock().unwrap(),
            Some("finished observer panic")
        );
        drop(pool);

        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
    });
}

#[test]
fn observer_panic_stops_workers_before_blocked_finished_hook_returns() {
    struct PanickingObserver {
        finishing: Arc<AtomicBool>,
    }

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::Returned);
            self.finishing.store(true, Ordering::Release);
            panic!("finished observer panic");
        }
    }

    testing::with_watchdog(|| {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let (first_started, first_start) = mpsc::channel();
        let (release_first, wait_for_first) = mpsc::channel();
        let (second_started, second_start) = mpsc::channel();
        let (release_second, wait_for_second) = mpsc::channel();
        let (hook_entered, hook_arrival) = mpsc::channel();
        let (release_hook, wait_for_hook) = mpsc::channel();
        let (worker_left, worker_departure) = mpsc::channel();
        let wait_for_hook = Arc::new(Mutex::new(wait_for_hook));
        let finishing = Arc::new(AtomicBool::new(false));
        let hook_blocked = Arc::new(AtomicBool::new(false));
        let queued_ran = Arc::new(AtomicBool::new(false));
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(WorkersPerSystem::new(nz!(2_u32)))
            .eager(hardware.processors())
            .on_lifecycle({
                move |event| {
                    if matches!(event, LifecycleEvent::WorkerLeft(_)) {
                        _ = worker_left.send(());
                    }
                }
            })
            .on_task(TaskEvents::COMPLETED, {
                let finishing = Arc::clone(&finishing);
                let hook_blocked = Arc::clone(&hook_blocked);
                let wait_for_hook = Arc::clone(&wait_for_hook);
                move |_| {
                    if finishing.load(Ordering::Acquire)
                        && !hook_blocked.swap(true, Ordering::AcqRel)
                    {
                        hook_entered.send(()).unwrap();
                        wait_for_hook.lock().unwrap().recv().unwrap();
                        panic!("finished hook panic");
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        scheduler.spawn_and_forget({
            move || {
                first_started.send(()).unwrap();
                wait_for_first.recv().unwrap();
            }
        });
        first_start.recv().unwrap();
        scheduler.spawn_and_forget({
            move || {
                second_started.send(()).unwrap();
                wait_for_second.recv().unwrap();
            }
        });
        second_start.recv().unwrap();

        let finishing_task = scheduler
            .task()
            .observe(PanickingObserver {
                finishing: Arc::clone(&finishing),
            })
            .spawn(|| 7);
        let queued = scheduler.spawn({
            let queued_ran = Arc::clone(&queued_ran);
            move || {
                queued_ran.store(true, Ordering::Release);
            }
        });

        release_first.send(()).unwrap();
        hook_arrival.recv().unwrap();

        release_second.send(()).unwrap();
        worker_departure.recv().unwrap();
        assert!(!queued_ran.load(Ordering::Acquire));

        release_hook.send(()).unwrap();
        assert_eq!(block_on(finishing_task).unwrap(), 7);
        assert!(block_on(queued).unwrap_err().is_cancel());
        assert!(!queued_ran.load(Ordering::Acquire));
        drop(pool);
    });
}

#[test]
fn terminal_callback_failure_precedes_synchronous_result_waker_reentry() {
    struct ReentrantWake {
        scheduler: Scheduler,
        submitted: AtomicBool,
        rejected: AtomicBool,
        outer: Mutex<Option<Waker>>,
        payload: Mutex<Option<&'static str>>,
    }

    impl Wake for ReentrantWake {
        fn wake(self: Arc<Self>) {
            self.submitted.store(true, Ordering::Release);
            let rejected = catch_unwind(AssertUnwindSafe(|| {
                self.scheduler.spawn_and_forget(|| {});
            }))
            .unwrap_err();
            self.rejected.store(true, Ordering::Release);
            *self.payload.lock().unwrap() = rejected.downcast_ref::<&'static str>().copied();
            if let Some(outer) = self.outer.lock().unwrap().take() {
                outer.wake();
            }
        }
    }

    for observer_panics in [true, false] {
        struct CompletedObserver {
            panic: bool,
        }

        impl TaskObserver for CompletedObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {}

            fn finished(self, outcome: TaskCompletion) {
                assert_eq!(outcome, TaskCompletion::Returned);
                assert!(!self.panic, "terminal observer panic");
            }
        }

        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_task(TaskEvents::COMPLETED, move |_| {
                assert!(observer_panics, "terminal hook panic");
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let mut handle = scheduler
            .task()
            .observe(CompletedObserver {
                panic: observer_panics,
            })
            .spawn(|| 13);
        let wake = Arc::new(ReentrantWake {
            scheduler: scheduler.clone(),
            submitted: AtomicBool::new(false),
            rejected: AtomicBool::new(false),
            outer: Mutex::new(None),
            payload: Mutex::new(None),
        });
        let waker = Waker::from(Arc::clone(&wake));

        let result = block_on(std::future::poll_fn(|cx| {
            wake.outer.lock().unwrap().replace(cx.waker().clone());
            Pin::new(&mut handle).poll(&mut Context::from_waker(&waker))
        }));
        assert_eq!(result.unwrap(), 13);
        assert!(wake.submitted.load(Ordering::Acquire));
        assert!(wake.rejected.load(Ordering::Acquire));
        let expected = if observer_panics {
            "terminal observer panic"
        } else {
            "terminal hook panic"
        };
        assert_eq!(*wake.payload.lock().unwrap(), Some(expected));
        drop(pool);

        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
    }
}

#[test]
fn pooled_lifecycle_capture_panic_preserves_claimed_submission_failure() {
    struct PanickingLifecycleCapture(Arc<AtomicUsize>);

    impl Drop for PanickingLifecycleCapture {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
            panic!("reserved lifecycle capture destructor");
        }
    }

    let pool_slot = Arc::new(Mutex::new(None));
    let capture_drops = Arc::new(AtomicUsize::new(0));
    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .on_lifecycle({
            let pool_slot = Arc::clone(&pool_slot);
            let capture = PanickingLifecycleCapture(Arc::clone(&capture_drops));
            move |event| {
                _ = &capture;
                if matches!(event, LifecycleEvent::PoolPoisoned(_)) {
                    drop(pool_slot.lock().unwrap().take());
                }
            }
        })
        .on_task(TaskEvents::ADMITTED, |_| panic!("admitted callback cause"))
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    pool_slot.lock().unwrap().replace(pool);

    let payload = catch_unwind(AssertUnwindSafe(|| {
        scheduler.spawn(|| 17);
    }))
    .unwrap_err();

    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"admitted callback cause")
    );
    assert_eq!(capture_drops.load(Ordering::Relaxed), 1);
}

#[test]
fn admitted_callback_failure_is_published_before_final_capture_release() {
    struct ReentrantCaptureDrop {
        scheduler: Arc<Mutex<Option<Scheduler>>>,
        attempted: Arc<AtomicBool>,
        payload: Arc<Mutex<Option<Box<dyn Any + Send>>>>,
    }

    impl Drop for ReentrantCaptureDrop {
        fn drop(&mut self) {
            let scheduler = self.scheduler.lock().unwrap().clone().unwrap();
            self.attempted.store(true, Ordering::Relaxed);
            let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).err();
            *self.payload.lock().unwrap() = payload;
        }
    }

    let pool_slot = Arc::new(Mutex::new(None));
    let scheduler_slot = Arc::new(Mutex::new(None));
    let attempted = Arc::new(AtomicBool::new(false));
    let nested_payload = Arc::new(Mutex::new(None));
    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .on_task(TaskEvents::ADMITTED, {
            let pool_slot = Arc::clone(&pool_slot);
            let capture = ReentrantCaptureDrop {
                scheduler: Arc::clone(&scheduler_slot),
                attempted: Arc::clone(&attempted),
                payload: Arc::clone(&nested_payload),
            };
            move |event| {
                _ = &capture;
                if matches!(event, TaskEvent::Admitted { .. }) {
                    drop(pool_slot.lock().unwrap().take());
                    panic!("admitted callback failure");
                }
            }
        })
        .build()
        .unwrap();
    *scheduler_slot.lock().unwrap() = Some(pool.scheduler());
    pool_slot.lock().unwrap().replace(pool);
    let scheduler = scheduler_slot.lock().unwrap().clone().unwrap();

    let payload =
        catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).expect_err("callback panics");

    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"admitted callback failure")
    );
    assert!(attempted.load(Ordering::Relaxed));
    assert_eq!(
        nested_payload
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .downcast_ref::<&str>(),
        Some(&"worker pool is poisoned")
    );
}

#[test]
fn admitted_callback_failure_survives_displaced_joined_result_cleanup() {
    struct PanickingCapture;

    impl Drop for PanickingCapture {
        fn drop(&mut self) {
            panic!("displaced result cleanup");
        }
    }

    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .on_task(TaskEvents::ADMITTED, |_| {
            panic!("admitted callback failure")
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();

    let payload = catch_unwind(AssertUnwindSafe(|| {
        scheduler.spawn(move || drop(PanickingCapture));
    }))
    .unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"admitted callback failure")
    );
    drop(pool);
}

#[test]
fn task_observer_propagates_context_and_brackets_with_on_task() {
    testing::with_watchdog(|| {
        thread_local! {
            static ACTIVE_CORRELATION: Cell<u64> = const { Cell::new(0) };
        }

        struct ContextObserver {
            correlation: Arc<NonZeroU64>,
            trace: Arc<Mutex<Vec<&'static str>>>,
        }

        impl TaskObserver for ContextObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {
                self.trace.lock().unwrap().push("observer_started");
                ACTIVE_CORRELATION.set(self.correlation.get());
            }

            fn finished(self, outcome: TaskCompletion) {
                ACTIVE_CORRELATION.set(0);
                let label = match outcome {
                    TaskCompletion::Returned => "observer_finished_returned",
                    TaskCompletion::Panicked => "observer_finished_panicked",
                    TaskCompletion::Cancelled => "observer_finished_cancelled",
                    TaskCompletion::NotAdmitted => "observer_finished_not_admitted",
                    other => unreachable!("unexpected TaskCompletion variant: {other:?}"),
                };
                self.trace.lock().unwrap().push(label);
            }
        }

        let trace = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::STARTED | TaskEvents::COMPLETED, {
                let trace = Arc::clone(&trace);
                move |event| match event {
                    TaskEvent::Started { .. } => {
                        trace.lock().unwrap().push("on_task_started");
                    }
                    TaskEvent::Completed { .. } => {
                        trace.lock().unwrap().push("on_task_completed");
                    }
                    _ => {}
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();

        // Ordinary submission with no caller-provided observer.
        ACTIVE_CORRELATION.set(0);
        let observed_unsampled = block_on(scheduler.spawn(|| ACTIVE_CORRELATION.get())).unwrap();
        assert_eq!(observed_unsampled, 0);

        trace.lock().unwrap().clear();

        // Sampled task: context propagates to worker and bracketing is LIFO.
        ACTIVE_CORRELATION.set(77);
        let correlation = Arc::new(NonZeroU64::new(77).unwrap());
        let observed_sampled = block_on(
            scheduler
                .task()
                .observe(ContextObserver {
                    correlation: Arc::clone(&correlation),
                    trace: Arc::clone(&trace),
                })
                .spawn({
                    let trace = Arc::clone(&trace);
                    move || {
                        trace.lock().unwrap().push("body");
                        assert_eq!(correlation.get(), ACTIVE_CORRELATION.get());
                        correlation.get()
                    }
                }),
        )
        .unwrap();
        ACTIVE_CORRELATION.set(0);

        assert_eq!(observed_sampled, 77);
        assert_eq!(
            *trace.lock().unwrap(),
            vec![
                "on_task_started",
                "observer_started",
                "body",
                "observer_finished_returned",
                "on_task_completed",
            ]
        );
    });
}

struct OutcomeObserver {
    outcomes: Arc<Mutex<Vec<TaskCompletion>>>,
}

impl TaskObserver for OutcomeObserver {
    type Guard<'a> = ();

    fn started(&mut self, _worker: WorkerEvent<'_>) {}

    fn finished(self, outcome: TaskCompletion) {
        self.outcomes.lock().unwrap().push(outcome);
    }
}

#[test]
fn task_observer_reports_panicked_outcome() {
    testing::with_watchdog(|| {
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .build()
            .unwrap();
        assert!(
            block_on(
                pool.scheduler()
                    .task()
                    .observe(OutcomeObserver {
                        outcomes: Arc::clone(&outcomes),
                    })
                    .spawn(|| -> () { panic!("body panic") })
            )
            .unwrap_err()
            .is_panic()
        );
        assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::Panicked]);
        drop(pool);
    });
}

#[test]
fn task_observer_reports_cancelled_outcome() {
    testing::with_watchdog(|| {
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .build()
            .unwrap();
        let handle = pool
            .scheduler()
            .task()
            .observe(OutcomeObserver {
                outcomes: Arc::clone(&outcomes),
            })
            .spawn(|| 1);
        drop(pool);
        let error = block_on(handle).unwrap_err();
        assert!(error.is_cancel());
        assert_eq!(error.into_body().unwrap()(), 1);
        assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::Cancelled]);
    });
}

#[test]
fn cancelled_observer_panic_is_exposed_after_shutdown_drain() {
    testing::with_watchdog(|| {
        struct PanickingCancellationObserver;

        impl TaskObserver for PanickingCancellationObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {}

            fn finished(self, outcome: TaskCompletion) {
                assert_eq!(outcome, TaskCompletion::Cancelled);
                panic!("cancelled observer panic");
            }
        }

        let cancelled_calls = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(TaskEvents::CANCELLED, {
                let cancelled_calls = Arc::clone(&cancelled_calls);
                move |_| {
                    cancelled_calls.fetch_add(1, Ordering::Relaxed);
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let handle = scheduler
            .task()
            .observe(PanickingCancellationObserver)
            .spawn(|| ());
        drop(pool);
        assert!(block_on(handle).unwrap_err().is_cancel());

        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"cancelled observer panic")
        );
        assert_eq!(cancelled_calls.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn task_observer_reports_not_admitted_outcome() {
    testing::with_watchdog(|| {
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        drop(pool);
        let handle = scheduler
            .task()
            .observe(OutcomeObserver {
                outcomes: Arc::clone(&outcomes),
            })
            .spawn(|| 5);

        assert!(block_on(handle).unwrap_err().is_cancel());
        assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::NotAdmitted]);
    });
}

#[test]
fn abandoned_task_builder_reports_not_admitted_once() {
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .build()
        .unwrap();

    drop(pool.scheduler().task().observe(OutcomeObserver {
        outcomes: Arc::clone(&outcomes),
    }));

    assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::NotAdmitted]);
    assert!(!pool.is_poisoned());
}

#[test]
fn abandoned_task_builder_reports_callback_and_incidental_destructor_panics() {
    struct CompletedPanicObserver {
        calls: Arc<AtomicUsize>,
    }

    impl TaskObserver for CompletedPanicObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::NotAdmitted);
            self.calls.fetch_add(1, Ordering::Relaxed);
            panic!("observer callback panic");
        }
    }

    struct DestructorPanicObserver {
        calls: Arc<AtomicUsize>,
    }

    impl TaskObserver for DestructorPanicObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::NotAdmitted);
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Drop for DestructorPanicObserver {
        fn drop(&mut self) {
            panic!("observer destructor panic");
        }
    }

    let callback_calls = Arc::new(AtomicUsize::new(0));
    let destructor_calls = Arc::new(AtomicUsize::new(0));
    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .build()
        .unwrap();

    let payload = catch_unwind(AssertUnwindSafe(|| {
        drop(pool.scheduler().task().observe(CompletedPanicObserver {
            calls: Arc::clone(&callback_calls),
        }));
    }))
    .unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"observer callback panic")
    );
    let payload = catch_unwind(AssertUnwindSafe(|| pool.scheduler().spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"worker pool is poisoned")
    );

    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .build()
        .unwrap();
    let payload = catch_unwind(AssertUnwindSafe(|| {
        drop(pool.scheduler().task().observe(DestructorPanicObserver {
            calls: Arc::clone(&destructor_calls),
        }));
    }))
    .unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"observer destructor panic")
    );

    assert_eq!(callback_calls.load(Ordering::Relaxed), 1);
    assert_eq!(destructor_calls.load(Ordering::Relaxed), 1);
    assert!(pool.is_poisoned());
}

#[test]
fn abandoned_task_builder_claims_callback_panic_before_reentrant_notification() {
    struct PanickingObserver;

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::NotAdmitted);
            panic!("observer callback panic");
        }
    }

    testing::with_watchdog(|| {
        let scheduler_slot = Arc::new(Mutex::new(None::<Scheduler>));
        let reentrant_payload = Arc::new(Mutex::new(None::<Box<dyn Any + Send>>));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_lifecycle({
                let scheduler_slot = Arc::clone(&scheduler_slot);
                let reentrant_payload = Arc::clone(&reentrant_payload);
                move |event| {
                    if matches!(event, LifecycleEvent::PoolPoisoned(_)) {
                        let scheduler = scheduler_slot.lock().unwrap().as_ref().unwrap().clone();
                        let payload =
                            catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
                        *reentrant_payload.lock().unwrap() = Some(payload);
                        panic!("poison notification panic");
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        *scheduler_slot.lock().unwrap() = Some(scheduler.clone());

        let payload = catch_unwind(AssertUnwindSafe(|| {
            drop(scheduler.task().observe(PanickingObserver));
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"observer callback panic")
        );
        assert_eq!(
            reentrant_payload
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
    });
}

#[test]
fn abandoned_task_builder_callback_does_not_replace_an_earlier_failure() {
    struct DroppedFailure(Arc<AtomicUsize>);

    impl Drop for DroppedFailure {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct PanickingObserver {
        drops: Arc<AtomicUsize>,
    }

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::NotAdmitted);
            panic_any(DroppedFailure(Arc::clone(&self.drops)));
        }
    }

    for outer_unwind in [false, true] {
        let drops = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(TaskEvents::CANCELLED, |_| panic!("earlier cancellation"))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        scheduler.spawn_and_forget(|| ());
        drop(pool);

        let result = catch_unwind(AssertUnwindSafe(|| {
            let builder = scheduler.task().observe(PanickingObserver {
                drops: Arc::clone(&drops),
            });
            assert!(!outer_unwind, "outer unwind");
            drop(builder);
        }));
        if outer_unwind {
            assert_eq!(
                result.unwrap_err().downcast_ref::<&str>(),
                Some(&"outer unwind")
            );
        } else {
            result.unwrap();
        }
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"earlier cancellation")
        );
    }
}

#[test]
fn abandoned_task_builder_callback_poisons_during_outer_unwind() {
    struct PanickingObserver;

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::NotAdmitted);
            panic!("abandoned observer during outer unwind");
        }
    }

    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .build()
        .unwrap();
    let scheduler = pool.scheduler();

    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _builder = scheduler.task().observe(PanickingObserver);
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));

    drop(pool);
    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"abandoned observer during outer unwind")
    );
    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"worker pool is poisoned")
    );
}

#[test]
fn shutdown_between_routing_and_admission_reports_only_not_admitted() {
    struct RoutingGatePolicy {
        entered: mpsc::Sender<()>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
    }

    impl Debug for RoutingGatePolicy {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.debug_struct("RoutingGatePolicy").finish_non_exhaustive()
        }
    }

    impl WorkerPolicy for RoutingGatePolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(RoutingGate {
                group: context.groups().add("routing-gate").id(),
                entered: self.entered,
                release: self.release,
            })
        }
    }

    struct RoutingGate {
        group: WorkerGroupId,
        entered: mpsc::Sender<()>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
    }

    impl Debug for RoutingGate {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.debug_struct("RoutingGate").finish_non_exhaustive()
        }
    }

    impl BoundPolicy for RoutingGate {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            self.group
        }
    }

    testing::with_watchdog(|| {
        let (routing_entered_tx, routing_entered_rx) = mpsc::channel();
        let (routing_release_tx, routing_release_rx) = mpsc::channel();
        let (stopped_entered_tx, stopped_entered_rx) = mpsc::channel();
        let (stopped_release_tx, stopped_release_rx) = mpsc::channel();
        let stopped_release_rx = Mutex::new(Some(stopped_release_rx));
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let task_events = Arc::new(Mutex::new(Vec::new()));
        let pool = Pool::builder()
            .worker_policy(RoutingGatePolicy {
                entered: routing_entered_tx,
                release: Arc::new(Mutex::new(routing_release_rx)),
            })
            .on_lifecycle(move |event| {
                if matches!(event, LifecycleEvent::PoolStopped(_)) {
                    stopped_entered_tx.send(()).unwrap();
                    let release = stopped_release_rx.lock().unwrap().take().unwrap();
                    release.recv().unwrap();
                }
            })
            .on_task(TaskEvents::CANCELLED, {
                let task_events = Arc::clone(&task_events);
                move |event| record_task(&task_events, event)
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let submitter = thread::spawn({
            let outcomes = Arc::clone(&outcomes);
            move || {
                scheduler
                    .task()
                    .observe(OutcomeObserver { outcomes })
                    .spawn(|| String::from("recoverable body"))
            }
        });

        routing_entered_rx.recv().unwrap();
        let shutdown = thread::spawn(move || drop(pool));
        stopped_entered_rx.recv().unwrap();

        // Shutdown has reached PoolStopped while the callback keeps pool drop open. Submission
        // remains paused in routing, so resuming it here makes admission reject after shutdown.
        routing_release_tx.send(()).unwrap();
        let submission = submitter.join();
        stopped_release_tx.send(()).unwrap();
        let shutdown_result = shutdown.join();

        let handle = submission.unwrap();
        shutdown_result.unwrap();
        let error = block_on(handle).unwrap_err();
        assert!(error.is_cancel());
        assert_eq!(error.into_body().unwrap()(), "recoverable body");
        assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::NotAdmitted]);
        assert!(task_events.lock().unwrap().is_empty());
    });
}

#[test]
fn task_builder_covers_unobserved_and_all_observed_submission_variants() {
    testing::with_watchdog(|| {
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        assert_eq!(block_on(scheduler.task().spawn(|| 1)).unwrap(), 1);
        assert_eq!(block_on(scheduler.task().spawn_urgent(|| 2)).unwrap(), 2);
        let (regular_tx, regular_rx) = mpsc::channel();
        scheduler.task().spawn_and_forget(move || {
            regular_tx.send(()).unwrap();
        });
        let (urgent_tx, urgent_rx) = mpsc::channel();
        scheduler.task().spawn_urgent_and_forget(move || {
            urgent_tx.send(()).unwrap();
        });
        regular_rx.recv().unwrap();
        urgent_rx.recv().unwrap();

        assert_eq!(
            block_on(
                scheduler
                    .task()
                    .observe(OutcomeObserver {
                        outcomes: Arc::clone(&outcomes),
                    })
                    .spawn(|| 3)
            )
            .unwrap(),
            3
        );
        assert_eq!(
            block_on(
                scheduler
                    .task()
                    .observe(OutcomeObserver {
                        outcomes: Arc::clone(&outcomes),
                    })
                    .spawn_urgent(|| 4)
            )
            .unwrap(),
            4
        );

        let (regular_tx, regular_rx) = mpsc::channel();
        scheduler
            .task()
            .observe(OutcomeObserver {
                outcomes: Arc::clone(&outcomes),
            })
            .spawn_and_forget(move || {
                regular_tx.send(()).unwrap();
            });
        let (urgent_tx, urgent_rx) = mpsc::channel();
        scheduler
            .task()
            .observe(OutcomeObserver {
                outcomes: Arc::clone(&outcomes),
            })
            .spawn_urgent_and_forget(move || {
                urgent_tx.send(()).unwrap();
            });
        regular_rx.recv().unwrap();
        urgent_rx.recv().unwrap();
        drop(pool);

        assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::Returned; 4]);
    });
}

#[test]
fn routing_failure_notifies_observer_after_claiming_primary_poison() {
    struct PrimaryFailure;

    #[derive(Debug)]
    struct FailingRoute;

    impl WorkerPolicy for FailingRoute {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(self)
        }
    }

    impl BoundPolicy for FailingRoute {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            panic_any(PrimaryFailure);
        }
    }

    struct ReentrantObserver {
        scheduler: Arc<OnceLock<Scheduler>>,
        outcomes: Arc<Mutex<Vec<TaskCompletion>>>,
        reentered: Arc<AtomicBool>,
    }

    impl TaskObserver for ReentrantObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            self.outcomes.lock().unwrap().push(outcome);
            let scheduler = self.scheduler.get().unwrap();
            let rejected = catch_unwind(AssertUnwindSafe(|| {
                _ = scheduler.spawn(|| ());
            }));
            assert!(rejected.is_err());
            self.reentered.store(true, Ordering::Release);
        }
    }

    let pool = Pool::builder().worker_policy(FailingRoute).build().unwrap();
    let scheduler = Arc::new(OnceLock::new());
    scheduler.set(pool.scheduler()).unwrap();
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let reentered = Arc::new(AtomicBool::new(false));

    let payload = catch_unwind(AssertUnwindSafe(|| {
        _ = scheduler
            .get()
            .unwrap()
            .task()
            .observe(ReentrantObserver {
                scheduler: Arc::clone(&scheduler),
                outcomes: Arc::clone(&outcomes),
                reentered: Arc::clone(&reentered),
            })
            .spawn(|| ());
    }))
    .unwrap_err();

    assert!(payload.is::<PrimaryFailure>());
    assert!(reentered.load(Ordering::Acquire));

    let rejected = catch_unwind(AssertUnwindSafe(|| {
        _ = scheduler
            .get()
            .unwrap()
            .task()
            .observe(OutcomeObserver {
                outcomes: Arc::clone(&outcomes),
            })
            .spawn(|| ());
    }));
    assert!(rejected.is_err());
    assert_eq!(
        *outcomes.lock().unwrap(),
        vec![TaskCompletion::NotAdmitted, TaskCompletion::NotAdmitted]
    );
    drop(pool);
}

#[test]
fn reentrant_submission_from_group_added_on_lazy_policy_does_not_deadlock() {
    testing::with_watchdog(|| {
        let scheduler_slot: Arc<OnceLock<Scheduler>> = Arc::new(OnceLock::new());
        let (reentrant_tx, reentrant_rx) = mpsc::channel();
        let events = Arc::new(Mutex::new(Vec::new()));

        let pool = Pool::builder()
            .name("reentrant-group-added")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_lifecycle({
                let scheduler_slot = Arc::clone(&scheduler_slot);
                let reentrant_tx = Mutex::new(Some(reentrant_tx));
                let events = Arc::clone(&events);
                move |event| {
                    record_lifecycle(&events, event);
                    if matches!(event, LifecycleEvent::GroupAdded(_))
                        && let Some(scheduler) = scheduler_slot.get()
                    {
                        let tx = reentrant_tx.lock().unwrap().take();
                        if let Some(tx) = tx {
                            scheduler.spawn_and_forget(move || {
                                tx.send(()).unwrap();
                            });
                        }
                    }
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        scheduler_slot.set(scheduler.clone()).unwrap();

        assert_eq!(block_on(scheduler.spawn(|| 42)).unwrap(), 42);
        // Wait for the reentrant fire-and-forget task before shutting down the pool.
        reentrant_rx.recv().unwrap();
        drop(pool);

        let recorded = events.lock().unwrap();
        let group_idx = recorded
            .iter()
            .position(|e| matches!(e, RecordedLifecycle::GroupAdded { .. }))
            .unwrap();
        let ready_idx = recorded
            .iter()
            .position(|e| matches!(e, RecordedLifecycle::WorkerJoined { .. }))
            .unwrap();
        assert!(group_idx < ready_idx);
    });
}

#[test]
fn custom_lazy_policy_reentrant_submission_from_group_added_does_not_deadlock() {
    testing::with_watchdog(|| {
        #[derive(Debug)]
        struct CustomLazyPolicy;
        #[derive(Debug)]
        struct BoundCustomLazyPolicy {
            group: OnceLock<WorkerGroupId>,
        }

        impl WorkerPolicy for CustomLazyPolicy {
            fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                Ok(BoundCustomLazyPolicy {
                    group: OnceLock::new(),
                })
            }
        }

        impl BoundPolicy for BoundCustomLazyPolicy {
            fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
                *self.group.get_or_init(|| {
                    let group = groups.add("custom-lazy");
                    let worker = group.add_worker();
                    thread::spawn(move || worker.run());
                    group.id()
                })
            }
        }

        let scheduler_slot: Arc<Mutex<Option<Scheduler>>> = Arc::new(Mutex::new(None));
        let (reentrant_tx, reentrant_rx) = mpsc::channel();

        let pool = Pool::builder()
            .name("custom-lazy-reentrant")
            .worker_policy(CustomLazyPolicy)
            .on_lifecycle({
                let scheduler_slot = Arc::clone(&scheduler_slot);
                move |event| {
                    let scheduler = if matches!(event, LifecycleEvent::GroupAdded(_)) {
                        scheduler_slot.lock().unwrap().as_ref().cloned()
                    } else {
                        None
                    };
                    if let Some(scheduler) = scheduler {
                        scheduler.spawn_and_forget({
                            let reentrant_tx = reentrant_tx.clone();
                            move || {
                                reentrant_tx.send(()).unwrap();
                            }
                        });
                    }
                }
            })
            .build()
            .unwrap();

        *scheduler_slot.lock().unwrap() = Some(pool.scheduler());
        assert_eq!(block_on(pool.scheduler().spawn(|| 42)).unwrap(), 42);
        reentrant_rx.recv().unwrap();
        drop(pool);
    });
}

#[test]
fn panicking_thread_init_drop_on_shutdown_emits_pool_poisoned_before_pool_stopped() {
    struct PanickingInitDrop;
    impl Drop for PanickingInitDrop {
        fn drop(&mut self) {
            panic!("thread_init capture drop panic");
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let capture = PanickingInitDrop;
    let pool = Pool::builder()
        .name("init-drop-shutdown")
        .worker_policy(NoWorkerPolicy)
        .thread_init(move || {
            let _keep = &capture;
        })
        .on_lifecycle({
            let events = Arc::clone(&events);
            move |event| record_lifecycle(&events, event)
        })
        .build()
        .unwrap();

    let scheduler = pool.scheduler();
    drop(pool);

    let recorded = events.lock().unwrap();
    let poisoned_idx = recorded
        .iter()
        .position(|event| matches!(event, RecordedLifecycle::PoolPoisoned { .. }))
        .unwrap();
    let stopped_idx = recorded
        .iter()
        .position(|event| matches!(event, RecordedLifecycle::PoolStopped { .. }))
        .unwrap();
    assert!(poisoned_idx < stopped_idx);
    drop(recorded);

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"thread_init capture drop panic")
    );
}

#[test]
fn initializer_destructor_poisons_during_outer_unwind() {
    struct PanickingInitDrop;

    impl Drop for PanickingInitDrop {
        fn drop(&mut self) {
            panic!("initializer during outer unwind");
        }
    }

    struct DropPool {
        pool: Option<Pool>,
    }

    impl Drop for DropPool {
        fn drop(&mut self) {
            drop(self.pool.take());
        }
    }

    let capture = PanickingInitDrop;
    let pool = Pool::builder()
        .worker_policy(NoWorkerPolicy)
        .thread_init(move || {
            _ = &capture;
        })
        .build()
        .unwrap();
    let scheduler = pool.scheduler();

    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _cleanup = DropPool { pool: Some(pool) };
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));

    let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"initializer during outer unwind")
    );
}

#[test]
fn policy_destructor_remains_contained_during_outer_unwind() {
    #[derive(Debug)]
    struct PanickingPolicy;

    impl WorkerPolicy for PanickingPolicy {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(self)
        }
    }

    impl BoundPolicy for PanickingPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            unreachable!("the fixture never submits work")
        }
    }

    impl Drop for PanickingPolicy {
        fn drop(&mut self) {
            panic!("policy during outer unwind");
        }
    }

    struct DropPool {
        pool: Option<Pool>,
    }

    impl Drop for DropPool {
        fn drop(&mut self) {
            drop(self.pool.take());
        }
    }

    let pool = Pool::builder()
        .worker_policy(PanickingPolicy)
        .build()
        .unwrap();
    let outer = catch_unwind(AssertUnwindSafe(|| {
        let _cleanup = DropPool { pool: Some(pool) };
        panic!("outer unwind");
    }))
    .unwrap_err();
    assert_eq!(outer.downcast_ref::<&str>(), Some(&"outer unwind"));
}

#[test]
fn failed_binding_releases_hooks_after_panicking_thread_init_drop() {
    #[derive(Debug)]
    struct FailingPolicy;

    impl WorkerPolicy for FailingPolicy {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Err::<NoWorkerBound, _>(BindError::new("binding failed"))
        }
    }

    struct PanickingInitDrop;
    impl Drop for PanickingInitDrop {
        fn drop(&mut self) {
            panic!("thread_init drop panic on failed build");
        }
    }

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let hook_dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(Arc::clone(&hook_dropped));
    let capture = PanickingInitDrop;

    let build_result = Pool::builder()
        .worker_policy(FailingPolicy)
        .thread_init(move || {
            let _keep = &capture;
        })
        .on_lifecycle(move |_| {
            let _keep = &flag;
        })
        .build();

    _ = build_result.unwrap_err();
    assert!(hook_dropped.load(Ordering::Acquire));
}

#[test]
fn failed_binding_propagates_hook_destructor_panic() {
    #[derive(Debug)]
    struct FailingPolicy;

    impl WorkerPolicy for FailingPolicy {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Err::<NoWorkerBound, _>(BindError::new("binding failed"))
        }
    }

    struct PanickingHookDrop;

    impl Drop for PanickingHookDrop {
        fn drop(&mut self) {
            panic!("failed binding hook destructor panic");
        }
    }

    let capture = PanickingHookDrop;
    let payload = catch_unwind(AssertUnwindSafe(|| {
        _ = Pool::builder()
            .worker_policy(FailingPolicy)
            .on_lifecycle(move |_| {
                _ = &capture;
            })
            .build();
    }))
    .unwrap_err();
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"failed binding hook destructor panic")
    );
}

#[test]
fn fire_and_forget_panicking_payload_drop_still_runs_terminal_hooks() {
    testing::with_watchdog(|| {
        struct PanickingPayloadDrop;
        impl Drop for PanickingPayloadDrop {
            fn drop(&mut self) {
                panic!("payload drop panic");
            }
        }

        let observer_outcomes = Arc::new(Mutex::new(Vec::new()));
        let task_events = Arc::new(Mutex::new(Vec::new()));

        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .name("faf-payload-drop")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::COMPLETED, {
                let task_events = Arc::clone(&task_events);
                move |event| record_task(&task_events, event)
            })
            .build()
            .unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        pool.scheduler()
            .task()
            .observe(OutcomeObserver {
                outcomes: Arc::clone(&observer_outcomes),
            })
            .spawn_and_forget(move || {
                started_tx.send(()).unwrap();
                panic_any(PanickingPayloadDrop);
            });
        // Wait until the worker pops and starts the task so `drop(pool)` cannot
        // drain it as `Cancelled` before it runs.
        started_rx.recv().unwrap();
        drop(pool);

        assert_eq!(
            *observer_outcomes.lock().unwrap(),
            vec![TaskCompletion::Panicked]
        );
        assert_eq!(
            *task_events.lock().unwrap(),
            vec![RecordedTask::Completed {
                priority: TaskPriority::Regular,
                outcome: TaskOutcome::Panicked,
            }]
        );
    });
}

#[test]
fn panicking_hook_drop_on_release_propagates_and_poisons_pool() {
    testing::with_watchdog(|| {
        struct PanickingHookDrop;
        impl Drop for PanickingHookDrop {
            fn drop(&mut self) {
                panic!("hook capture drop panic");
            }
        }

        let capture = PanickingHookDrop;
        let pool = Pool::builder()
            .name("hook-drop-release")
            .worker_policy(NoWorkerPolicy)
            .on_lifecycle(move |_| {
                let _keep = &capture;
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        let payload = catch_unwind(AssertUnwindSafe(|| drop(pool))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"hook capture drop panic")
        );
        catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| 1))).unwrap_err();
    });
}

#[test]
fn panicking_task_hook_drop_on_release_propagates_and_poisons_pool() {
    testing::with_watchdog(|| {
        struct PanickingHookDrop;

        impl Drop for PanickingHookDrop {
            fn drop(&mut self) {
                panic!("task hook capture drop panic");
            }
        }

        let capture = PanickingHookDrop;
        let pool = Pool::builder()
            .worker_policy(NoWorkerPolicy)
            .on_task(TaskEvents::ADMITTED, move |_| {
                _ = &capture;
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        let payload = catch_unwind(AssertUnwindSafe(|| drop(pool))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"task hook capture drop panic")
        );
        catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    });
}

#[test]
fn group_owned_task_hook_drop_on_release_propagates_and_poisons_pool() {
    testing::with_watchdog(|| {
        struct PanickingHookDrop;

        impl Drop for PanickingHookDrop {
            fn drop(&mut self) {
                panic!("group task hook capture drop panic");
            }
        }

        let capture = PanickingHookDrop;
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .on_task(TaskEvents::COMPLETED, move |_| {
                _ = &capture;
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        block_on(scheduler.spawn(|| ())).unwrap();

        let payload = catch_unwind(AssertUnwindSafe(|| drop(pool))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"group task hook capture drop panic")
        );
        catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
    });
}

#[test]
fn task_observer_started_and_finished_panics_poison_pool() {
    testing::with_watchdog(|| {
        struct PanickingObserver {
            started_calls: Arc<AtomicUsize>,
            finished_calls: Arc<AtomicUsize>,
        }

        impl TaskObserver for PanickingObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {
                self.started_calls.fetch_add(1, Ordering::Relaxed);
                panic!("observer started panic");
            }

            fn finished(self, _outcome: TaskCompletion) {
                self.finished_calls.fetch_add(1, Ordering::Relaxed);
                panic!("observer finished panic");
            }
        }

        let started_calls = Arc::new(AtomicUsize::new(0));
        let finished_calls = Arc::new(AtomicUsize::new(0));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .build()
            .unwrap();

        let result = block_on(
            pool.scheduler()
                .task()
                .observe(PanickingObserver {
                    started_calls: Arc::clone(&started_calls),
                    finished_calls: Arc::clone(&finished_calls),
                })
                .spawn(|| 88),
        );
        assert!(result.unwrap_err().is_cancel());
        let scheduler = pool.scheduler();
        drop(pool);
        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"observer started panic")
        );
        assert_eq!(started_calls.load(Ordering::Relaxed), 1);
        assert_eq!(finished_calls.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn task_observer_destructor_panic_follows_worker_failure_boundary() {
    testing::with_watchdog(|| {
        struct PanickingDropObserver {
            drop_calls: Arc<AtomicUsize>,
        }

        impl TaskObserver for PanickingDropObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {}

            fn finished(self, _outcome: TaskCompletion) {}
        }

        impl Drop for PanickingDropObserver {
            fn drop(&mut self) {
                self.drop_calls.fetch_add(1, Ordering::Relaxed);
                panic!("observer destructor panic");
            }
        }

        let drop_calls = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        assert_eq!(
            block_on(
                pool.scheduler()
                    .task()
                    .observe(PanickingDropObserver {
                        drop_calls: Arc::clone(&drop_calls),
                    })
                    .spawn(|| 91)
            )
            .unwrap(),
            91
        );
        drop(pool);
        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"observer destructor panic")
        );
        assert_eq!(drop_calls.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn task_observer_finished_panic_poisons_after_result_delivery() {
    testing::with_watchdog(|| {
        struct ResultWaker {
            scheduler: Scheduler,
            events: Arc<Mutex<Vec<&'static str>>>,
            rejected: Arc<AtomicBool>,
            outer: Mutex<Option<Waker>>,
        }

        impl Wake for ResultWaker {
            fn wake(self: Arc<Self>) {
                self.events.lock().unwrap().push("result");
                if catch_unwind(AssertUnwindSafe(|| self.scheduler.spawn(|| ()))).is_err() {
                    self.rejected.store(true, Ordering::Release);
                }
                if let Some(outer) = self.outer.lock().unwrap().take() {
                    outer.wake();
                }
            }
        }

        struct CompletedPanicObserver;

        impl TaskObserver for CompletedPanicObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) {}

            fn finished(self, outcome: TaskCompletion) {
                assert_eq!(outcome, TaskCompletion::Returned);
                panic!("observer finished panic");
            }
        }

        let processors = SystemHardware::current().processors();
        let finished_calls = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let hook_rejected = Arc::new(AtomicBool::new(false));
        let result_rejected = Arc::new(AtomicBool::new(false));
        let scheduler_slot = Arc::new(Mutex::new(None::<Scheduler>));
        let (poisoned, poison_arrival) = mpsc::channel();
        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_lifecycle({
                let events = Arc::clone(&events);
                move |event| {
                    if matches!(event, LifecycleEvent::PoolPoisoned(_)) {
                        events.lock().unwrap().push("poisoned");
                        poisoned.send(()).unwrap();
                    }
                }
            })
            .on_task(TaskEvents::COMPLETED, {
                let finished_calls = Arc::clone(&finished_calls);
                let events = Arc::clone(&events);
                let hook_rejected = Arc::clone(&hook_rejected);
                let scheduler_slot = Arc::clone(&scheduler_slot);
                move |_| {
                    finished_calls.fetch_add(1, Ordering::Relaxed);
                    events.lock().unwrap().push("finished");
                    let scheduler = scheduler_slot.lock().unwrap().as_ref().unwrap().clone();
                    if catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).is_err() {
                        hook_rejected.store(true, Ordering::Release);
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        scheduler_slot.lock().unwrap().replace(scheduler.clone());
        let (release_tx, release_rx) = mpsc::channel();
        let mut handle = scheduler
            .task()
            .observe(CompletedPanicObserver)
            .spawn(move || {
                release_rx.recv().unwrap();
                93
            });
        let wake = Arc::new(ResultWaker {
            scheduler: scheduler.clone(),
            events: Arc::clone(&events),
            rejected: Arc::clone(&result_rejected),
            outer: Mutex::new(None),
        });
        let waker = Waker::from(Arc::clone(&wake));

        // Register `ResultWaker` before releasing the task so completion always runs the
        // synchronous wake path rather than racing with an immediate `Poll::Ready`.
        assert!(
            Pin::new(&mut handle)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        release_tx.send(()).unwrap();

        let result = block_on(std::future::poll_fn(|cx| {
            wake.outer.lock().unwrap().replace(cx.waker().clone());
            Pin::new(&mut handle).poll(&mut Context::from_waker(&waker))
        }));
        assert_eq!(result.unwrap(), 93);
        poison_arrival.recv().unwrap();
        assert_eq!(*events.lock().unwrap(), ["finished", "result", "poisoned"]);
        assert!(hook_rejected.load(Ordering::Acquire));
        assert!(result_rejected.load(Ordering::Acquire));
        drop(pool);

        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert!(matches!(
            payload.downcast_ref::<&str>(),
            Some(&"observer finished panic" | &"worker pool is poisoned")
        ));
        assert_eq!(finished_calls.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn task_observer_holds_non_send_borrowing_guard_across_execution() {
    testing::with_watchdog(|| {
        struct LocalGuard<'a> {
            trace: &'a Mutex<Vec<&'static str>>,
            worker_tid: ThreadId,
            _span_guard: Entered<'a>,
            _not_send: PhantomData<Rc<()>>,
        }

        impl Drop for LocalGuard<'_> {
            fn drop(&mut self) {
                assert_eq!(thread::current().id(), self.worker_tid);
                self.trace.lock().unwrap().push("guard_drop");
            }
        }

        struct BorrowingSpanObserver {
            trace: Arc<Mutex<Vec<&'static str>>>,
            span: Span,
        }

        impl TaskObserver for BorrowingSpanObserver {
            type Guard<'a> = LocalGuard<'a>;

            fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {
                self.trace.lock().unwrap().push("started");
                LocalGuard {
                    trace: &self.trace,
                    worker_tid: thread::current().id(),
                    _span_guard: self.span.enter(),
                    _not_send: PhantomData,
                }
            }

            fn finished(self, outcome: TaskCompletion) {
                assert_eq!(outcome, TaskCompletion::Returned);
                self.trace.lock().unwrap().push("finished");
            }
        }

        let trace = Arc::new(Mutex::new(Vec::new()));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .name("non-send-guard")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .build()
            .unwrap();
        let observer = BorrowingSpanObserver {
            trace: Arc::clone(&trace),
            span: tracing::info_span!("observed_task"),
        };
        let result = block_on(pool.scheduler().task().observe(observer).spawn({
            let trace = Arc::clone(&trace);
            move || {
                trace.lock().unwrap().push("body");
                123
            }
        }))
        .unwrap();
        assert_eq!(result, 123);
        drop(pool);

        assert_eq!(
            *trace.lock().unwrap(),
            vec!["started", "body", "guard_drop", "finished"]
        );
    });
}

#[test]
fn task_observer_panicking_guard_drop_poisons_after_terminal_delivery() {
    testing::with_watchdog(|| {
        struct PanickingLocalGuard {
            drop_calls: Arc<AtomicUsize>,
            _not_send: PhantomData<Rc<()>>,
        }

        impl Drop for PanickingLocalGuard {
            fn drop(&mut self) {
                self.drop_calls.fetch_add(1, Ordering::Relaxed);
                panic!("guard drop panic");
            }
        }

        struct PanickingGuardObserver {
            outcomes: Arc<Mutex<Vec<TaskCompletion>>>,
            drop_calls: Arc<AtomicUsize>,
        }

        impl TaskObserver for PanickingGuardObserver {
            type Guard<'a> = PanickingLocalGuard;

            fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {
                PanickingLocalGuard {
                    drop_calls: Arc::clone(&self.drop_calls),
                    _not_send: PhantomData,
                }
            }

            fn finished(self, outcome: TaskCompletion) {
                self.outcomes.lock().unwrap().push(outcome);
            }
        }

        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let drop_calls = Arc::new(AtomicUsize::new(0));
        let finished_calls = Arc::new(AtomicUsize::new(0));
        let processors = SystemHardware::current().processors();
        let pool = Pool::builder()
            .name("panicking-guard-drop")
            .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
            .eager(processors)
            .on_task(TaskEvents::COMPLETED, {
                let finished_calls = Arc::clone(&finished_calls);
                move |_| {
                    finished_calls.fetch_add(1, Ordering::Relaxed);
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        assert_eq!(
            block_on(
                pool.scheduler()
                    .task()
                    .observe(PanickingGuardObserver {
                        outcomes: Arc::clone(&outcomes),
                        drop_calls: Arc::clone(&drop_calls),
                    })
                    .spawn(|| 7)
            )
            .unwrap(),
            7
        );
        drop(pool);
        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"guard drop panic"));
        assert_eq!(*outcomes.lock().unwrap(), vec![TaskCompletion::Returned]);
        assert_eq!(drop_calls.load(Ordering::Relaxed), 1);
        assert_eq!(finished_calls.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn group_added_failure_precedes_reentrant_capture_failure() {
    #[derive(Debug)]
    struct LazyGroupPolicy;

    impl WorkerPolicy for LazyGroupPolicy {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(self)
        }
    }

    impl BoundPolicy for LazyGroupPolicy {
        fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
            groups.add("lazy-group").id()
        }
    }

    struct GroupFailure;
    struct ObserverFailure;
    struct CaptureFailure;
    struct PanickingObserver(Arc<AtomicBool>);

    impl TaskObserver for PanickingObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, _outcome: TaskCompletion) {
            self.0.store(true, Ordering::Relaxed);
            panic_any(ObserverFailure);
        }
    }

    struct ReentrantCapture {
        scheduler: Arc<Mutex<Option<Scheduler>>>,
        attempted: Arc<AtomicBool>,
        observer_called: Arc<AtomicBool>,
    }

    impl Drop for ReentrantCapture {
        fn drop(&mut self) {
            self.attempted.store(true, Ordering::Relaxed);
            let scheduler = self.scheduler.lock().unwrap().clone().unwrap();
            _ = catch_unwind(AssertUnwindSafe(|| {
                drop(
                    scheduler
                        .task()
                        .observe(PanickingObserver(Arc::clone(&self.observer_called))),
                );
            }));
            panic_any(CaptureFailure);
        }
    }

    testing::with_watchdog(|| {
        let pool_slot = Arc::new(Mutex::new(None::<Pool>));
        let scheduler_slot = Arc::new(Mutex::new(None::<Scheduler>));
        let attempted = Arc::new(AtomicBool::new(false));
        let observer_called = Arc::new(AtomicBool::new(false));
        let pool = Pool::builder()
            .worker_policy(LazyGroupPolicy)
            .on_lifecycle({
                let pool_slot = Arc::clone(&pool_slot);
                let capture = ReentrantCapture {
                    scheduler: Arc::clone(&scheduler_slot),
                    attempted: Arc::clone(&attempted),
                    observer_called: Arc::clone(&observer_called),
                };
                move |event| {
                    _ = &capture;
                    if matches!(event, LifecycleEvent::GroupAdded(_)) {
                        drop(pool_slot.lock().unwrap().take());
                        panic_any(GroupFailure);
                    }
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        *scheduler_slot.lock().unwrap() = Some(scheduler.clone());
        *pool_slot.lock().unwrap() = Some(pool);

        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert!(attempted.load(Ordering::Relaxed));
        assert!(observer_called.load(Ordering::Relaxed));
        assert!(payload.is::<GroupFailure>());
        let later = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert_eq!(
            later.downcast_ref::<&str>(),
            Some(&"worker pool is poisoned")
        );
    });
}

#[test]
fn group_added_dropping_pool_does_not_deadlock_starting_worker() {
    testing::with_watchdog(|| {
        #[derive(Debug)]
        struct LazySpawnPolicy {
            group: OnceLock<WorkerGroupId>,
        }

        impl WorkerPolicy for LazySpawnPolicy {
            fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                Ok(self)
            }
        }

        impl BoundPolicy for LazySpawnPolicy {
            fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
                *self.group.get_or_init(|| {
                    let group = groups.add("lazy-drop-group");
                    let worker = group.add_worker();
                    thread::spawn(move || worker.run());
                    group.id()
                })
            }
        }

        let pool_slot: Arc<Mutex<Option<Pool>>> = Arc::new(Mutex::new(None));
        let group_added_ran = Arc::new(AtomicBool::new(false));
        let worker_joined_ran = Arc::new(AtomicBool::new(false));

        let pool = Pool::builder()
            .name("group-added-drops-pool")
            .worker_policy(LazySpawnPolicy {
                group: OnceLock::new(),
            })
            .on_lifecycle({
                let pool_slot = Arc::clone(&pool_slot);
                let group_added_ran = Arc::clone(&group_added_ran);
                let worker_joined_ran = Arc::clone(&worker_joined_ran);
                move |event| match event {
                    LifecycleEvent::GroupAdded(_) => {
                        group_added_ran.store(true, Ordering::Relaxed);
                        // Dropping the pool from inside `GroupAdded` must let shutdown complete
                        // without deadlocking.
                        drop(pool_slot.lock().unwrap().take());
                    }
                    LifecycleEvent::WorkerJoined(_) => {
                        worker_joined_ran.store(true, Ordering::Relaxed);
                    }
                    _ => {}
                }
            })
            .build()
            .unwrap();

        let scheduler = pool.scheduler();
        *pool_slot.lock().unwrap() = Some(pool);

        // Submitting triggers `select_group`, which adds the group and starts the worker; the
        // deferred `GroupAdded` callback then drops the pool cleanly.
        let _handle = scheduler.spawn(|| 1);

        assert!(group_added_ran.load(Ordering::Relaxed));
        assert!(!worker_joined_ran.load(Ordering::Relaxed));
    });
}

#[test]
fn group_added_panic_poisoned_before_worker_wakes() {
    testing::with_watchdog(|| {
        #[derive(Debug)]
        struct AddPanickingGroupPolicy {
            worker: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
        }

        impl WorkerPolicy for AddPanickingGroupPolicy {
            fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                Ok(self)
            }
        }

        impl BoundPolicy for AddPanickingGroupPolicy {
            fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
                let group = groups.add("group-added-panic");
                let worker = group.add_worker();
                *self.worker.lock().unwrap() = Some(thread::spawn(move || worker.run()));
                group.id()
            }
        }

        let worker = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicUsize::new(0));
        let pool = Pool::builder()
            .worker_policy(AddPanickingGroupPolicy {
                worker: Arc::clone(&worker),
            })
            .on_lifecycle({
                let ready = Arc::clone(&ready);
                move |event| match event {
                    LifecycleEvent::GroupAdded(_) => panic!("group added callback panic"),
                    LifecycleEvent::WorkerJoined(_) => {
                        ready.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        let payload = catch_unwind(AssertUnwindSafe(|| {
            scheduler.spawn(|| ());
        }))
        .unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"group added callback panic")
        );
        worker
            .lock()
            .unwrap()
            .take()
            .expect("selection starts its worker")
            .join()
            .unwrap();
        assert_eq!(ready.load(Ordering::Relaxed), 0);
        assert!(pool.is_poisoned());
    });
}

#[test]
fn select_group_panic_after_group_add_does_not_invoke_group_added() {
    testing::with_watchdog(|| {
        use std::thread::{self, JoinHandle};

        #[derive(Debug)]
        struct AddThenPanicPolicy {
            worker_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
        }

        impl WorkerPolicy for AddThenPanicPolicy {
            fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                Ok(self)
            }
        }

        impl BoundPolicy for AddThenPanicPolicy {
            fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
                let group = groups.add("aborted-group");
                let worker = group.add_worker();
                *self.worker_handle.lock().unwrap() = Some(thread::spawn(move || worker.run()));
                panic!("select_group boom after add");
            }
        }

        let worker_handle = Arc::new(Mutex::new(None));
        let group_added_count = Arc::new(AtomicUsize::new(0));
        let worker_joined_count = Arc::new(AtomicUsize::new(0));
        let worker_left_count = Arc::new(AtomicUsize::new(0));
        let poisoned_count = Arc::new(AtomicUsize::new(0));

        let pool = Pool::builder()
            .name("select-group-panic")
            .worker_policy(AddThenPanicPolicy {
                worker_handle: Arc::clone(&worker_handle),
            })
            .on_lifecycle({
                let group_added_count = Arc::clone(&group_added_count);
                let worker_joined_count = Arc::clone(&worker_joined_count);
                let worker_left_count = Arc::clone(&worker_left_count);
                let poisoned_count = Arc::clone(&poisoned_count);
                move |event| match event {
                    LifecycleEvent::GroupAdded(_) => {
                        group_added_count.fetch_add(1, Ordering::Relaxed);
                    }
                    LifecycleEvent::WorkerJoined(_) => {
                        worker_joined_count.fetch_add(1, Ordering::Relaxed);
                    }
                    LifecycleEvent::WorkerLeft(_) => {
                        worker_left_count.fetch_add(1, Ordering::Relaxed);
                    }
                    LifecycleEvent::PoolPoisoned(_) => {
                        poisoned_count.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            })
            .build()
            .unwrap();

        let panic_result = catch_unwind(AssertUnwindSafe(|| {
            drop(pool.scheduler().spawn(|| 1));
        }));
        assert!(panic_result.is_err());
        assert!(pool.is_poisoned());
        // Join the worker so teardown is complete before checking that the unannounced group
        // emitted no worker lifecycle events.
        worker_handle
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .join()
            .unwrap();
        drop(pool);

        assert_eq!(group_added_count.load(Ordering::Relaxed), 0);
        assert_eq!(worker_joined_count.load(Ordering::Relaxed), 0);
        assert_eq!(worker_left_count.load(Ordering::Relaxed), 0);
        assert_eq!(poisoned_count.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn post_admission_trace_panic_delivers_admitted_and_cancelled_without_workers() {
    use std::fmt::Display;

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    struct PanickingDescription;

    impl Display for PanickingDescription {
        fn fmt(&self, _f: &mut Formatter<'_>) -> FmtResult {
            panic!("description display boom");
        }
    }

    #[derive(Debug)]
    struct WorkerFreePanickingDescriptionPolicy {
        group: OnceLock<WorkerGroupId>,
    }

    impl WorkerPolicy for WorkerFreePanickingDescriptionPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            let group = context.groups().add(PanickingDescription);
            self.group.set(group.id()).unwrap();
            Ok(self)
        }
    }

    impl BoundPolicy for WorkerFreePanickingDescriptionPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            *self.group.get().unwrap()
        }
    }

    struct FormattingVisitor;

    impl Visit for FormattingVisitor {
        fn record_debug(&mut self, _field: &Field, value: &dyn Debug) {
            drop(format!("{value:?}"));
        }
    }

    struct FormattingSubscriber;

    struct PanickingCancellationObserver;

    impl TaskObserver for PanickingCancellationObserver {
        type Guard<'a> = ();

        fn started(&mut self, _worker: WorkerEvent<'_>) {}

        fn finished(self, outcome: TaskCompletion) {
            assert_eq!(outcome, TaskCompletion::Cancelled);
            panic!("cancellation observer panic");
        }
    }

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

    let admitted_count = Arc::new(AtomicUsize::new(0));
    let cancelled_count = Arc::new(AtomicUsize::new(0));

    let pool = Pool::builder()
        .name("post-admission-trace-panic")
        .worker_policy(WorkerFreePanickingDescriptionPolicy {
            group: OnceLock::new(),
        })
        .on_task(TaskEvents::ADMITTED | TaskEvents::CANCELLED, {
            let admitted_count = Arc::clone(&admitted_count);
            let cancelled_count = Arc::clone(&cancelled_count);
            move |event| match event {
                TaskEvent::Admitted { .. } => {
                    admitted_count.fetch_add(1, Ordering::Relaxed);
                }
                TaskEvent::Cancelled { .. } => {
                    cancelled_count.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        })
        .build()
        .unwrap();

    let panic_result = tracing::subscriber::with_default(FormattingSubscriber, || {
        catch_unwind(AssertUnwindSafe(|| {
            drop(
                pool.scheduler()
                    .task()
                    .observe(PanickingCancellationObserver)
                    .spawn(|| 42),
            );
        }))
    });
    assert_eq!(
        panic_result.unwrap_err().downcast_ref::<&str>(),
        Some(&"description display boom")
    );
    assert!(pool.is_poisoned());
    drop(pool);

    assert_eq!(admitted_count.load(Ordering::Relaxed), 1);
    assert_eq!(cancelled_count.load(Ordering::Relaxed), 1);
}

#[test]
fn nested_eager_pool_construction_in_select_group_does_not_deadlock() {
    testing::with_watchdog(|| {
        #[derive(Debug)]
        struct NestedEagerPoolPolicy {
            inner_group_added: Arc<AtomicUsize>,
        }

        #[derive(Debug)]
        struct BoundNestedEagerPoolPolicy {
            group: OnceLock<WorkerGroupId>,
            inner_pool: OnceLock<Pool>,
            inner_group_added: Arc<AtomicUsize>,
        }

        impl WorkerPolicy for NestedEagerPoolPolicy {
            fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                Ok(BoundNestedEagerPoolPolicy {
                    group: OnceLock::new(),
                    inner_pool: OnceLock::new(),
                    inner_group_added: self.inner_group_added,
                })
            }
        }

        impl BoundPolicy for BoundNestedEagerPoolPolicy {
            fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
                *self.group.get_or_init(|| {
                    // Building an unrelated eager, hook-enabled pool inside `select_group` must
                    // notify its own `GroupAdded` immediately rather than deferring into the outer
                    // pool's frame (which would deadlock eager worker-readiness waiting).
                    let processors = SystemHardware::current().processors();
                    let inner_group_added = Arc::clone(&self.inner_group_added);
                    let inner = Pool::builder()
                        .name("nested-inner")
                        .worker_policy(WorkersPerSystem::new(nz!(1_u32)))
                        .eager(processors)
                        .on_lifecycle(move |event| {
                            if let LifecycleEvent::GroupAdded(_) = event {
                                inner_group_added.fetch_add(1, Ordering::Relaxed);
                            }
                        })
                        .build()
                        .unwrap();
                    // Eager build must have already delivered the inner pool's `GroupAdded` while
                    // the outer `select_group` deferral frame is still active.
                    assert_eq!(self.inner_group_added.load(Ordering::Relaxed), 1);
                    assert_eq!(block_on(inner.scheduler().spawn(|| 7)).unwrap(), 7);
                    self.inner_pool.set(inner).unwrap();

                    let group = groups.add("outer-lazy");
                    let worker = group.add_worker();
                    thread::spawn(move || worker.run());
                    group.id()
                })
            }
        }

        let outer_group_added = Arc::new(AtomicUsize::new(0));
        let inner_group_added = Arc::new(AtomicUsize::new(0));

        let pool = Pool::builder()
            .name("nested-outer")
            .worker_policy(NestedEagerPoolPolicy {
                inner_group_added: Arc::clone(&inner_group_added),
            })
            .on_lifecycle({
                let outer_group_added = Arc::clone(&outer_group_added);
                move |event| {
                    if let LifecycleEvent::GroupAdded(_) = event {
                        outer_group_added.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .build()
            .unwrap();

        assert_eq!(block_on(pool.scheduler().spawn(|| 42)).unwrap(), 42);
        drop(pool);

        assert_eq!(outer_group_added.load(Ordering::Relaxed), 1);
        assert!(inner_group_added.load(Ordering::Relaxed) >= 1);
    });
}

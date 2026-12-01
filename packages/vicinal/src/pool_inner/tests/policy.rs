use std::collections::BTreeSet;
use std::num::NonZero;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread::spawn;

use futures::executor::block_on;
use many_cpus::fake::HardwareBuilder;
use many_cpus::{ProcessorSet, SystemHardware};
use new_zealand::nz;
use testing::with_watchdog;

use super::helpers::{affinity, pin, regional_hardware};
use crate::policies::{WorkersPerMemoryRegion, WorkersPerSystem};
use crate::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroup, WorkerGroupId, WorkerGroups, WorkerPolicy,
};
use crate::{BuiltInWorkerPolicy, GroupId, Pool, Scheduler};

/// Prepares two workerless groups and publishes their identities for routing assertions.
#[derive(Debug)]
struct SingleGroupPolicy {
    groups: Arc<OnceLock<[WorkerGroupId; 2]>>,
}

impl WorkerPolicy for SingleGroupPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let first = context.groups().add("first").id();
        let second = context.groups().add("second").id();
        self.groups
            .set([first, second])
            .unwrap_or_else(|_| panic!("the fixture binds one pair of group IDs"));
        Ok(BoundSingleGroupPolicy { group: second })
    }
}

/// Routes using the ID obtained while binding.
#[derive(Debug)]
struct BoundSingleGroupPolicy {
    group: WorkerGroupId,
}

impl BoundPolicy for BoundSingleGroupPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.group
    }
}

/// Models a startup tracing subscriber that submits through the route still being created.
#[derive(Debug)]
struct ReentrantStartupPolicy {
    scheduler: Arc<Mutex<Option<Scheduler>>>,
    reentrant_completed: Sender<()>,
}

impl WorkerPolicy for ReentrantStartupPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("");
        assert!(
            group
                .state()
                .before_startup_trace
                .set(Box::new({
                    let scheduler = self.scheduler;
                    let reentrant_completed = self.reentrant_completed;
                    move || {
                        let scheduler = scheduler
                            .lock()
                            .unwrap()
                            .clone()
                            .expect("the scheduler is installed before lazy startup");
                        scheduler.spawn_and_forget({
                            let reentrant_completed = reentrant_completed.clone();
                            move || {
                                reentrant_completed.send(()).unwrap();
                            }
                        });
                    }
                }))
                .is_ok()
        );
        Ok(BoundReentrantStartupPolicy {
            group,
            affinity: Arc::new(context.hardware().processors()),
            started: OnceLock::new(),
        })
    }
}

/// Defers the first startup so the test can install a scheduler after construction.
#[derive(Debug)]
struct BoundReentrantStartupPolicy {
    group: WorkerGroup,
    affinity: Arc<ProcessorSet>,
    started: OnceLock<WorkerGroupId>,
}

impl BoundPolicy for BoundReentrantStartupPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        *self.started.get_or_init(|| {
            self.group
                .start_workers(GroupId::Processor(0), &self.affinity, nz!(1_u32));
            self.group.id()
        })
    }
}

#[test]
fn custom_policy_routes_tasks_using_a_cached_group_id() {
    let groups = Arc::new(OnceLock::new());
    let pool = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(SingleGroupPolicy {
            groups: Arc::clone(&groups),
        })
        .build()
        .unwrap();
    let [first_id, second_id] = *groups.get().unwrap();

    pool.scheduler().spawn_and_forget(|| {});

    let samples = pool.inspect().groups().collect::<Vec<_>>();
    assert_eq!(samples.len(), 2);
    let first = samples
        .iter()
        .find(|sample| sample.id() == first_id)
        .expect("the unselected group remains inspectable");
    let second = samples
        .iter()
        .find(|sample| sample.id() == second_id)
        .expect("the cached route remains inspectable");
    assert_eq!(first.worker_count(), 0);
    assert_eq!(first.admitted_tasks(), 0);
    assert_eq!(first.regular_queue_len(), 0);
    assert_eq!(first.urgent_queue_len(), 0);
    assert_eq!(second.worker_count(), 0);
    assert_eq!(second.admitted_tasks(), 1);
    assert_eq!(second.regular_queue_len(), 1);
    assert_eq!(second.urgent_queue_len(), 0);
}

#[test]
fn startup_trace_can_submit_through_participating_route() {
    with_watchdog(|| {
        let scheduler = Arc::new(Mutex::new(None));
        let (reentrant_completed, reentrant_completion) = channel();
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(ReentrantStartupPolicy {
                scheduler: Arc::clone(&scheduler),
                reentrant_completed,
            })
            .build()
            .unwrap();
        let pool_scheduler = pool.scheduler();
        *scheduler.lock().unwrap() = Some(pool_scheduler.clone());

        assert_eq!(block_on(pool_scheduler.spawn(|| 42)).unwrap(), 42);
        reentrant_completion.recv().unwrap();
        *scheduler.lock().unwrap() = None;
    });
}

#[test]
fn last_built_in_policy_setter_wins() {
    with_watchdog(|| {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(2), nz!(1)));
        let pool = Pool::builder()
            .hardware(hardware)
            .worker_policy(WorkersPerSystem::new(NonZero::new(3).unwrap()))
            .worker_policy(WorkersPerMemoryRegion::new(nz!(1)))
            .build()
            .unwrap();

        assert_eq!(block_on(pool.scheduler().spawn(|| 7)).unwrap(), 7);
        let groups = pool.inspect().groups().collect::<Vec<_>>();
        assert_eq!(groups.len(), 1);
        let [group] = groups.as_slice() else {
            panic!("the selected policy creates one group")
        };
        assert_eq!(group.worker_count(), 1);
    });
}

#[test]
fn cloning_empty_group_keeps_identity_and_adds_no_workers() {
    let pool = Pool::builder()
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .build()
        .unwrap();
    let group = pool.inner.groups.add("");
    let id = group.id();
    let cloned = group.clone();

    assert_eq!(id, group.id());
    assert_eq!(cloned.worker_count(), 0);
}

#[test]
fn concurrent_regional_additions_preserve_all_submitting_processors() {
    assert_concurrent_additions(BuiltInWorkerPolicy::per_memory_region(nz!(1)), [1, 2]);
}

#[test]
fn concurrent_system_additions_preserve_all_submitting_processors() {
    assert_concurrent_additions(BuiltInWorkerPolicy::per_system(nz!(1)), [1, 8]);
}

fn assert_concurrent_additions(policy: BuiltInWorkerPolicy, processors: [u32; 2]) {
    with_watchdog(move || {
        let hardware = regional_hardware();
        pin(&hardware, 0);
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(policy)
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let (entered, arrivals) = channel();
        let (release, wait) = channel();
        let running = scheduler.spawn({
            let hardware = hardware.clone();
            move || {
                entered.send(affinity(&hardware)).unwrap();
                wait.recv().unwrap();
                affinity(&hardware)
            }
        });
        assert_eq!(arrivals.recv().unwrap(), BTreeSet::from([0]));

        let start = Arc::new(Barrier::new(3));
        let submitters = processors.map(|processor| {
            spawn({
                let start = Arc::clone(&start);
                let scheduler = scheduler.clone();
                let hardware = hardware.clone();
                move || {
                    pin(&hardware, processor);
                    start.wait();
                    scheduler.spawn(move || affinity(&hardware))
                }
            })
        });
        start.wait();
        let pending = submitters.map(|submitter| submitter.join().unwrap());

        let groups = pool.inspect().groups().collect::<Vec<_>>();
        assert_eq!(groups.len(), 1);
        let [group] = groups.as_slice() else {
            panic!("concurrent shared selection creates one group")
        };
        assert_eq!(group.worker_count(), 1);
        release.send(()).unwrap();
        assert_eq!(block_on(running).unwrap(), BTreeSet::from([0]));

        let expected = BTreeSet::from([0, processors[0], processors[1]]);
        for task in pending {
            assert_eq!(block_on(task).unwrap(), expected);
        }
    });
}

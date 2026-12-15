//! Borrowed snapshots of pool and worker-group observations.

use std::any::type_name;
#[cfg(test)]
use std::fmt::Error as FmtError;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::iter::FusedIterator;

use crate::worker_policy::{WorkerGroupId, WorkerGroups};
use crate::{PoolInner, WorkerGroupState};

/// Captures the current group membership and streams a fresh sample for each group.
pub(crate) fn inspect_groups(
    inner: &PoolInner,
) -> impl DoubleEndedIterator<Item = GroupSample<'_>> + ExactSizeIterator + FusedIterator {
    let groups = &inner.groups;
    groups
        .capture_ids()
        .into_iter()
        .map(move |id| GroupSample::capture(groups, id))
}

/// An immutable observation of one captured worker group.
///
/// Numeric values remain fixed after creation. Under concurrent activity, `regular_queue_len`,
/// `urgent_queue_len`, and `admitted_tasks` are approximate and may each combine observations from
/// different instants, while `worker_count` is a separate observation. The policy owns the
/// description and may change its rendered value independently. Formatting through
/// [`Self::description`] reads the policy description when the caller invokes [`Display`].
pub struct GroupSample<'a> {
    id: WorkerGroupId,
    /// Registry-owned state used to format the policy description while the pool remains alive.
    state: &'a WorkerGroupState,
    worker_count: usize,
    regular_queue_len: usize,
    urgent_queue_len: usize,
    admitted_tasks: u64,
}

impl<'a> GroupSample<'a> {
    fn capture(groups: &'a WorkerGroups, id: WorkerGroupId) -> Self {
        let state = groups.resolve(id);
        let worker_count = state.worker_count();
        let (regular_queue_len, urgent_queue_len, admitted_tasks) = state.queue_observations();

        Self {
            id,
            state,
            worker_count,
            regular_queue_len,
            urgent_queue_len,
            admitted_tasks,
        }
    }

    /// Returns the pool-bound identity of this group.
    #[must_use]
    #[inline]
    pub fn id(&self) -> WorkerGroupId {
        self.id
    }

    /// Returns a borrowed formatter for the group's current description.
    ///
    /// Vicinal invokes the policy formatter only when the caller formats the returned value,
    /// outside pool locks. The returned formatter borrows from the pool rather than this sample,
    /// so it may outlive the sample while the pool remains alive.
    #[must_use]
    #[inline]
    pub fn description(&self) -> impl Display + use<'a> {
        &self.state.description
    }

    /// Returns the participating-worker observation captured in this sample.
    ///
    /// Participation begins when a worker enters
    /// [`Worker::run`][crate::worker_policy::Worker::run], includes its initialization, and
    /// excludes reservations whose workers have not entered that method.
    #[must_use]
    #[inline]
    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// Returns the regular queue-depth observation captured in this sample.
    #[must_use]
    #[inline]
    pub fn regular_queue_len(&self) -> usize {
        self.regular_queue_len
    }

    /// Returns the urgent queue-depth observation captured in this sample.
    #[must_use]
    #[inline]
    pub fn urgent_queue_len(&self) -> usize {
        self.urgent_queue_len
    }

    /// Returns the cumulative number of tasks admitted to this group.
    ///
    /// Admission means successful insertion into either queue. The count includes tasks that are
    /// no longer queued and does not imply execution or completion.
    #[must_use]
    #[inline]
    pub fn admitted_tasks(&self) -> u64 {
        self.admitted_tasks
    }
}

impl Debug for GroupSample<'_> {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("id", &self.id)
            .field("workers", &self.worker_count)
            .field("regular_queue_len", &self.regular_queue_len)
            .field("urgent_queue_len", &self.urgent_queue_len)
            .field("admitted_tasks", &self.admitted_tasks)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::collections::HashSet;
    use std::fmt::{Display, Write as _};
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::pin::Pin;
    use std::sync::{Arc, Barrier, Mutex, OnceLock};

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;
    use crate::hooks::WorkerEvent;
    use crate::worker_policy::{BindContext, BindError, BoundPolicy, WorkerPolicy};
    use crate::{Pool, PoolRuntime, VicinalTask, alloc_uninit_task_slot, init_task};

    assert_impl_all!(
        GroupSample<'static>: Send,
        Sync,
        Unpin,
        UnwindSafe,
        RefUnwindSafe
    );
    assert_not_impl_any!(GroupSample<'static>: Copy);

    /// Creates an observable group without starting a worker.
    #[derive(Clone, Debug)]
    struct NoWorkerPolicy {
        groups: Arc<OnceLock<WorkerGroups>>,
        route: Arc<OnceLock<WorkerGroupId>>,
    }

    impl WorkerPolicy for NoWorkerPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            let groups = context.groups().clone();
            let group = groups.add("first");
            self.route
                .set(group.id())
                .unwrap_or_else(|_| panic!("the fixture binds one route"));
            self.groups
                .set(groups)
                .unwrap_or_else(|_| panic!("the fixture binds one registry"));
            Ok(FixedRoutePolicy { route: group.id() })
        }
    }

    /// Retains the bound route used by deterministic admission tests.
    #[derive(Debug)]
    struct FixedRoutePolicy {
        route: WorkerGroupId,
    }

    impl BoundPolicy for FixedRoutePolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            self.route
        }
    }

    /// Supplies an inert task for direct multi-shard observations.
    struct NoopTask;

    impl VicinalTask for NoopTask {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {}
    }

    /// Renders current policy state while retaining no preformatted diagnostic text.
    #[derive(Clone, Debug)]
    struct DynamicDescription(Arc<Mutex<String>>);

    impl Display for DynamicDescription {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.write_str(&self.0.lock().unwrap())
        }
    }

    /// Publishes identity and descriptions without involving worker execution.
    #[derive(Clone)]
    struct DescriptionPolicy {
        text: Arc<Mutex<String>>,
        ids: Arc<OnceLock<Vec<WorkerGroupId>>>,
    }

    impl Debug for DescriptionPolicy {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.debug_struct(type_name::<Self>())
                .field("registered_groups", &self.ids.get().map(Vec::len))
                .finish_non_exhaustive()
        }
    }

    impl WorkerPolicy for DescriptionPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            let ids = [
                context
                    .groups()
                    .add(DynamicDescription(Arc::clone(&self.text)))
                    .id(),
                context.groups().add("").id(),
                context.groups().add("duplicate").id(),
                context.groups().add("duplicate").id(),
            ];
            self.ids
                .set(ids.to_vec())
                .unwrap_or_else(|_| panic!("the fixture binds group identities once"));
            Ok(FixedRoutePolicy { route: ids[0] })
        }
    }

    #[test]
    fn inspect_groups_captures_membership_and_samples_fresh_metrics() {
        let groups = Arc::new(OnceLock::new());
        let route = Arc::new(OnceLock::new());
        let pool = Pool::builder()
            .name("inspectable")
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy {
                groups: Arc::clone(&groups),
                route: Arc::clone(&route),
            })
            .build()
            .unwrap();
        let initial = pool.inspect_groups().next().unwrap();
        let deferred = pool.inspect_groups();
        let original_id = *route.get().unwrap();

        assert_eq!(pool.name(), "inspectable");
        assert!(!pool.is_poisoned());
        assert_eq!(initial.id(), original_id);
        assert_eq!(initial.worker_count(), 0);
        assert_eq!(initial.regular_queue_len(), 0);
        assert_eq!(initial.urgent_queue_len(), 0);
        assert_eq!(initial.admitted_tasks(), 0);

        let late = groups.get().unwrap().add("late");
        pool.scheduler().spawn_and_forget(|| ());
        pool.scheduler().spawn_urgent_and_forget(|| ());

        let refreshed = deferred.collect::<Vec<_>>();
        assert_eq!(refreshed.len(), 1);
        let refreshed = refreshed
            .iter()
            .find(|sample| sample.id() == original_id)
            .expect("the captured group remains in the deferred iterator");
        assert_eq!(refreshed.id(), initial.id());
        assert_eq!(refreshed.worker_count(), 0);
        assert_eq!(refreshed.regular_queue_len(), 1);
        assert_eq!(refreshed.urgent_queue_len(), 1);
        assert_eq!(refreshed.admitted_tasks(), 2);
        assert_eq!(initial.regular_queue_len(), 0);
        assert_eq!(initial.urgent_queue_len(), 0);
        assert_eq!(initial.admitted_tasks(), 0);

        let current = pool.inspect_groups().collect::<Vec<_>>();
        assert_eq!(current.len(), 2);
        assert_eq!(
            current.iter().map(GroupSample::id).collect::<HashSet<_>>(),
            HashSet::from([original_id, late.id()])
        );
    }

    /// Uses a worker-free policy to keep the backlog stable, while direct seeding guarantees
    /// coverage of multiple shards and both priority classes.
    #[test]
    fn inspection_and_queue_len_sum_multiple_shards() {
        let groups = Arc::new(OnceLock::new());
        let route = Arc::new(OnceLock::new());
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy {
                groups: Arc::clone(&groups),
                route: Arc::clone(&route),
            })
            .build()
            .unwrap();
        let group = pool.inner.groups.iter().next().unwrap();
        let state = group.state();
        state.test_push(0, init_task(alloc_uninit_task_slot(), NoopTask), false);
        state.test_push(17, init_task(alloc_uninit_task_slot(), NoopTask), true);
        state.test_push(31, init_task(alloc_uninit_task_slot(), NoopTask), false);

        let sample = pool.inspect_groups().next().unwrap();

        assert_eq!(group.queue_len(), 3);
        assert_eq!(sample.regular_queue_len(), 2);
        assert_eq!(sample.urgent_queue_len(), 1);
        assert_eq!(sample.admitted_tasks(), 3);
    }

    #[test]
    fn descriptions_render_dynamically_without_replacing_identity() {
        let text = Arc::new(Mutex::new("before".to_string()));
        let ids = Arc::new(OnceLock::new());
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(DescriptionPolicy {
                text: Arc::clone(&text),
                ids: Arc::clone(&ids),
            })
            .build()
            .unwrap();
        let first_pass = pool.inspect_groups().collect::<Vec<_>>();
        let expected_ids = ids.get().unwrap();

        assert_eq!(first_pass.len(), expected_ids.len());
        assert_eq!(
            first_pass
                .iter()
                .map(GroupSample::id)
                .collect::<HashSet<_>>(),
            expected_ids.iter().copied().collect()
        );
        let [dynamic_id, empty_id, duplicate_one_id, duplicate_two_id] = expected_ids.as_slice()
        else {
            panic!("the description fixture registers every planned group")
        };
        let dynamic = first_pass
            .iter()
            .find(|sample| sample.id() == *dynamic_id)
            .expect("the fixture contains the dynamic-description group");
        let empty = first_pass
            .iter()
            .find(|sample| sample.id() == *empty_id)
            .expect("the fixture contains the empty-description group");
        let duplicate_one = first_pass
            .iter()
            .find(|sample| sample.id() == *duplicate_one_id)
            .expect("the fixture contains the first duplicate-description group");
        let duplicate_two = first_pass
            .iter()
            .find(|sample| sample.id() == *duplicate_two_id)
            .expect("the fixture contains the second duplicate-description group");
        assert_eq!(format!("{}", dynamic.description()), "before");
        assert_eq!(format!("{}", empty.description()), "");
        assert_eq!(format!("{}", duplicate_one.description()), "duplicate");
        assert_eq!(format!("{}", duplicate_two.description()), "duplicate");
        assert_ne!(duplicate_one.id(), duplicate_two.id());

        *text.lock().unwrap() = "after".to_string();
        assert_eq!(format!("{}", dynamic.description()), "after");
    }

    #[test]
    fn inspection_does_not_consume_poisoned_pool_failure() {
        /// Distinguishes the retained infrastructure failure from generic poisoning.
        struct OriginalFailure;

        let groups = Arc::new(OnceLock::new());
        let route = Arc::new(OnceLock::new());
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy { groups, route })
            .build()
            .unwrap();
        assert!(!pool.is_poisoned());
        pool.inner.runtime.fail(Box::new(OriginalFailure));

        assert!(pool.is_poisoned());
        assert!(
            pool.inner
                .runtime
                .take_failure()
                .unwrap()
                .is::<OriginalFailure>()
        );
    }

    #[test]
    fn description_formatting_does_not_hold_queue_guards() {
        let groups = Arc::new(OnceLock::new());
        let route = Arc::new(OnceLock::new());
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy {
                groups: Arc::clone(&groups),
                route: Arc::clone(&route),
            })
            .build()
            .unwrap();
        let sample = pool.inspect_groups().next().unwrap();
        let mut output = LockProbe {
            groups: groups.get().unwrap(),
            id: sample.id(),
            output: String::new(),
        };

        write!(&mut output, "{}", sample.description()).unwrap();

        assert_eq!(output.output, "first");
    }

    #[test]
    fn concurrent_admissions_are_counted_exactly() {
        const PRODUCER_COUNT: usize = 4;
        const TASKS_PER_PRODUCER: usize = 8;

        testing::with_watchdog(|| {
            let groups = Arc::new(OnceLock::new());
            let route = Arc::new(OnceLock::new());
            let pool = Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(NoWorkerPolicy { groups, route })
                .build()
                .unwrap();
            let scheduler = pool.scheduler();
            let barrier = Arc::new(Barrier::new(PRODUCER_COUNT + 1));
            let mut all_groups_observed = true;

            std::thread::scope(|scope| {
                for producer in 0..PRODUCER_COUNT {
                    scope.spawn({
                        let scheduler = scheduler.clone();
                        let barrier = Arc::clone(&barrier);
                        move || {
                            for _ in 0..TASKS_PER_PRODUCER {
                                barrier.wait();
                                if producer % 2 == 0 {
                                    scheduler.spawn_and_forget(|| ());
                                } else {
                                    scheduler.spawn_urgent_and_forget(|| ());
                                }
                                barrier.wait();
                            }
                        }
                    });
                }

                for _ in 0..TASKS_PER_PRODUCER {
                    barrier.wait();
                    // Finish every rendezvous before asserting, so missing observations
                    // cannot strand producers at a later barrier.
                    all_groups_observed &= pool.inspect_groups().next().is_some();
                    barrier.wait();
                }
            });

            assert!(all_groups_observed);
            let sample = pool.inspect_groups().next().unwrap();
            assert_eq!(
                sample.admitted_tasks(),
                PRODUCER_COUNT
                    .checked_mul(TASKS_PER_PRODUCER)
                    .expect("small fixture count fits usize") as u64
            );
        });
    }

    /// Probes queue-lock availability whenever a description writes formatted text.
    struct LockProbe<'a> {
        groups: &'a WorkerGroups,
        id: WorkerGroupId,
        output: String,
    }

    impl std::fmt::Write for LockProbe<'_> {
        fn write_str(&mut self, s: &str) -> FmtResult {
            let state = self.groups.resolve(self.id);
            if !state.try_lock_all_shards() {
                return Err(FmtError);
            }

            self.output.push_str(s);
            Ok(())
        }
    }

    /// Verifies inferred unwind contracts on the public methods' opaque return values.
    fn assert_unwind_safe<T: UnwindSafe + RefUnwindSafe>(_: T) {}

    #[test]
    fn opaque_inspection_values_are_unwind_safe() {
        let groups = Arc::new(OnceLock::new());
        let route = Arc::new(OnceLock::new());
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .worker_policy(NoWorkerPolicy { groups, route })
            .build()
            .unwrap();

        assert_unwind_safe(pool.inspect_groups());
        let sample = pool.inspect_groups().next().unwrap();
        assert_unwind_safe(sample.description());
    }
}

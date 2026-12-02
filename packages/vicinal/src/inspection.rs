//! Borrowed snapshots of pool and worker-group observations.

use std::any::type_name;
#[cfg(test)]
use std::fmt::Error as FmtError;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::iter::FusedIterator;

use crate::worker_policy::{WorkerGroupId, WorkerGroups};
use crate::{NEVER_POISONED, PoolInner, WorkerGroupState};

/// A captured view of one pool's identity, state and worker-group membership.
///
/// Membership and pool properties remain fixed for the lifetime of this value. Each
/// [`Self::groups`] pass revisits that membership and samples fresh metrics. The inspection does
/// not expose worker-management handles or permission to change the pool.
pub struct PoolInspection<'a> {
    id: u64,
    name: &'a str,
    poisoned: bool,
    /// Registry that owns the captured group state and remains borrowed by every sample.
    groups: &'a WorkerGroups,
    /// Fixed membership copied while the registry was locked during inspection capture.
    group_ids: Vec<WorkerGroupId>,
}

impl<'a> PoolInspection<'a> {
    pub(crate) fn new(inner: &'a PoolInner) -> Self {
        Self {
            id: inner.pool_id,
            name: inner.runtime.pool_name(),
            poisoned: inner.runtime.is_poisoned(),
            groups: &inner.groups,
            group_ids: inner.groups.capture_ids(),
        }
    }

    /// Returns the pool identifier included in tracing events.
    #[must_use]
    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the pool name captured when this inspection was created.
    ///
    /// The returned value remains borrowed from the pool after this inspection is dropped.
    #[must_use]
    #[inline]
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// Returns whether this pool was poisoned when inspection started.
    ///
    /// This is an observation only. Inspecting a poisoned pool does not claim or report its
    /// original infrastructure failure.
    #[must_use]
    #[inline]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Streams a fresh metric sample for each captured worker group.
    ///
    /// Groups added after [`Pool::inspect`][crate::Pool::inspect] are not included. Repeated
    /// passes cover the same captured group IDs, while each yielded sample contains current
    /// numeric observations. The samples borrow pool-owned state, so callers may retain them
    /// after dropping this inspection while the pool remains alive.
    ///
    /// Metrics within one sample are observed independently. Concurrent activity may make the
    /// values represent different instants rather than one atomic snapshot.
    pub fn groups(
        &self,
    ) -> impl DoubleEndedIterator<Item = GroupSample<'a>> + ExactSizeIterator + FusedIterator + '_
    {
        let groups = self.groups;
        self.group_ids
            .iter()
            .map(move |id| GroupSample::capture(groups, *id))
    }
}

impl Debug for PoolInspection<'_> {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("id", &self.id)
            .field("name", &self.name)
            .field("poisoned", &self.poisoned)
            .field("groups", &self.group_ids.len())
            .finish_non_exhaustive()
    }
}

/// An immutable observation of one captured worker group.
///
/// Numeric values remain fixed after creation, but the fields are sampled independently and do
/// not form an atomic snapshot. The policy owns the description and may change its rendered value
/// independently; formatting it through [`Self::description`] reads that value when the caller
/// invokes [`Display`].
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
        let (regular_queue_len, urgent_queue_len) = queue_depths(state);

        Self {
            id,
            state,
            worker_count,
            regular_queue_len,
            urgent_queue_len,
            admitted_tasks: state.admitted_tasks(),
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
    /// outside pool locks.
    #[must_use]
    #[inline]
    pub fn description(&self) -> impl Display + '_ {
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

/// Captures queue lengths independently so neither queue waits for both observations.
fn queue_depths(state: &WorkerGroupState) -> (usize, usize) {
    // Inspection permits weakly consistent observations, so a stalled queue must not prevent
    // submissions or dequeues on the other queue while its metric is unavailable.
    let regular_queue_len = {
        // A regular-queue poison indicates an internal invariant failure: this guard covers only
        // length observation. Task movement, execution, destruction and formatting stay outside.
        let regular = state.regular_queue.lock().expect(NEVER_POISONED);
        regular.len()
    };
    let urgent_queue_len = {
        // The urgent queue has the same independent poison invariant; inspection must not invoke
        // caller code while holding either queue guard.
        let urgent = state.urgent_queue.lock().expect(NEVER_POISONED);
        urgent.len()
    };

    (regular_queue_len, urgent_queue_len)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::collections::HashSet;
    use std::fmt::{Display, Write as _};
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::sync::{Arc, Barrier, Mutex, OnceLock};

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;
    use crate::Pool;
    use crate::worker_policy::{BindContext, BindError, BoundPolicy, WorkerPolicy};

    assert_impl_all!(
        PoolInspection<'static>: Send,
        Sync,
        Unpin,
        UnwindSafe,
        RefUnwindSafe
    );
    assert_impl_all!(
        GroupSample<'static>: Send,
        Sync,
        Unpin,
        UnwindSafe,
        RefUnwindSafe
    );
    assert_not_impl_any!(PoolInspection<'static>: Copy);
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
    fn inspection_keeps_membership_while_refreshing_metrics() {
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
        let inspection = pool.inspect();
        let initial = inspection.groups().next().unwrap();
        let original_id = *route.get().unwrap();

        assert_eq!(inspection.id(), pool.inner.pool_id);
        assert_eq!(inspection.name(), "inspectable");
        assert!(!inspection.is_poisoned());
        assert_eq!(initial.id(), original_id);
        assert_eq!(initial.worker_count(), 0);
        assert_eq!(initial.regular_queue_len(), 0);
        assert_eq!(initial.urgent_queue_len(), 0);
        assert_eq!(initial.admitted_tasks(), 0);

        let late = groups.get().unwrap().add("late");
        pool.scheduler().spawn_and_forget(|| ());
        pool.scheduler().spawn_urgent_and_forget(|| ());

        let refreshed = inspection.groups().collect::<Vec<_>>();
        assert_eq!(refreshed.len(), 1);
        let refreshed = refreshed
            .iter()
            .find(|sample| sample.id() == original_id)
            .expect("the captured group remains in later passes");
        assert_eq!(refreshed.id(), initial.id());
        assert_eq!(refreshed.worker_count(), 0);
        assert_eq!(refreshed.regular_queue_len(), 1);
        assert_eq!(refreshed.urgent_queue_len(), 1);
        assert_eq!(refreshed.admitted_tasks(), 2);
        assert_eq!(initial.regular_queue_len(), 0);
        assert_eq!(initial.urgent_queue_len(), 0);
        assert_eq!(initial.admitted_tasks(), 0);

        let current_inspection = pool.inspect();
        let current = current_inspection.groups().collect::<Vec<_>>();
        assert_eq!(current.len(), 2);
        assert_eq!(
            current.iter().map(GroupSample::id).collect::<HashSet<_>>(),
            HashSet::from([original_id, late.id()])
        );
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
        let inspection = pool.inspect();
        let first_pass = inspection.groups().collect::<Vec<_>>();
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
        let healthy = pool.inspect();
        assert!(!healthy.is_poisoned());
        pool.inner
            .runtime
            .fail(crate::PanicFailures::new(Box::new(OriginalFailure)));

        assert!(!healthy.is_poisoned());
        assert!(pool.inspect().is_poisoned());
        assert!(
            pool.inner
                .runtime
                .take_failure()
                .unwrap()
                .into_primary()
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
        let sample = {
            let inspection = pool.inspect();
            inspection.groups().next().unwrap()
        };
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
                    assert!(pool.inspect().groups().next().is_some());
                    barrier.wait();
                }
            });

            let sample = pool.inspect().groups().next().unwrap();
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
            let regular = state.regular_queue.try_lock();
            let urgent = state.urgent_queue.try_lock();
            if regular.is_err() || urgent.is_err() {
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
        let inspection = pool.inspect();

        assert_unwind_safe(inspection.groups());
        let sample = inspection.groups().next().unwrap();
        assert_unwind_safe(sample.description());
    }
}

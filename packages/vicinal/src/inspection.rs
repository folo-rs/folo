//! Borrowed snapshots of pool and worker-group observations.

use std::any::type_name;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::iter::FusedIterator;

use crate::worker_policy::{WorkerGroupId, WorkerGroups};
use crate::{NEVER_POISONED, PoolInner, WorkerGroupState};

/// A captured view of one pool's identity, state and worker-group membership.
///
/// Membership and pool properties remain fixed for the lifetime of this value. Each
/// [`Self::groups`] pass resolves the captured group IDs again and samples fresh metrics without
/// retaining or cloning worker-group handles.
pub struct PoolInspection<'a> {
    id: u64,
    name: &'a str,
    poisoned: bool,
    groups: &'a WorkerGroups,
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
    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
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
    /// Formatting occurs only when the caller invokes [`Display`], outside pool locks.
    #[must_use]
    #[inline]
    pub fn description(&self) -> impl Display + '_ {
        &self.state.description
    }

    /// Returns the participating-worker observation captured in this sample.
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

    /// Returns the number of tasks admitted to this group.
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
        let regular = state.regular_queue.lock().expect(NEVER_POISONED);
        regular.len()
    };
    let urgent_queue_len = {
        let urgent = state.urgent_queue.lock().expect(NEVER_POISONED);
        urgent.len()
    };

    (regular_queue_len, urgent_queue_len)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::Display;
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::sync::{Arc, Mutex, OnceLock};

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
        UnwindSafe,
        RefUnwindSafe
    );
    assert_impl_all!(
        GroupSample<'static>: Send,
        Sync,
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
    #[derive(Clone, Debug)]
    struct DescriptionPolicy {
        text: Arc<Mutex<String>>,
        ids: Arc<OnceLock<Vec<WorkerGroupId>>>,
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

        assert_eq!(inspection.id(), pool.inner.pool_id);
        assert_eq!(inspection.name(), "inspectable");
        assert!(!inspection.is_poisoned());
        assert_eq!(initial.id(), *route.get().unwrap());
        assert_eq!(initial.worker_count(), 0);
        assert_eq!(initial.regular_queue_len(), 0);
        assert_eq!(initial.urgent_queue_len(), 0);
        assert_eq!(initial.admitted_tasks(), 0);

        let late = groups.get().unwrap().add("late");
        pool.scheduler().spawn_and_forget(|| ());
        pool.scheduler().spawn_urgent_and_forget(|| ());

        let refreshed = inspection.groups().collect::<Vec<_>>();
        assert_eq!(refreshed.len(), 1);
        let [refreshed] = refreshed.as_slice() else {
            panic!("the captured membership contains one group")
        };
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
        let [_, current_late] = current.as_slice() else {
            panic!("the current membership contains the original and late groups")
        };
        assert_eq!(current_late.id(), late.id());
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

        assert_eq!(
            first_pass.iter().map(GroupSample::id).collect::<Vec<_>>(),
            *expected_ids
        );
        let [dynamic, empty, duplicate_one, duplicate_two] = first_pass.as_slice() else {
            panic!("the description fixture registers every planned group")
        };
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
    fn queue_depths_release_guards_before_returning() {
        let state = WorkerGroupState::new("test");
        state.urgent_queue.lock().unwrap().reserve(0);

        _ = queue_depths(&state);

        drop(state.urgent_queue.try_lock().unwrap());
        drop(state.regular_queue.try_lock().unwrap());
    }
}

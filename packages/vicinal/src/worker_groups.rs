//! Dynamic registry and copyable routing identities for worker groups.

use std::any::type_name;
use std::cell::RefCell;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::marker::PhantomData;
use std::mem::replace;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::vec::IntoIter as VecIntoIter;

use crate::worker_policy::WorkerGroup;
use crate::{NEVER_POISONED, PoolRuntime, WorkerGroupState};

// The starting value is arbitrary: identities need uniqueness only, and a registry
// receives its owner at construction rather than using a numeric initialization sentinel.
static NEXT_REGISTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Deferred `LifecycleEvent::GroupAdded` notification collected while a policy's
/// `select_group` call is in progress on the current thread.
struct DeferredGroupAdded {
    runtime: Arc<PoolRuntime>,
    state: Arc<WorkerGroupState>,
    id: WorkerGroupId,
}

/// Active thread-local deferral frame scoped to one pool's `WorkerGroups` registry owner.
///
/// Tagging each frame with the selecting registry's `owner` ensures that constructing or
/// adding groups to an unrelated pool inside `select_group` notifies immediately rather than
/// deferring into the outer pool's batch.
struct DeferredGroupAddedFrame {
    owner: u64,
    pending: Vec<DeferredGroupAdded>,
}

thread_local! {
    // Active deferred `GroupAdded` frame for the current `PoolInner::select_group` call on this
    // thread. Nested frames save and restore the previous frame on the stack inside
    // `DeferredGroupAddedGuard`, avoiding an outer vector allocation on the first selection.
    static DEFERRED_GROUP_ADDED: RefCell<Option<DeferredGroupAddedFrame>> = const { RefCell::new(None) };
}

/// Scoped guard that defers `LifecycleEvent::GroupAdded` callbacks emitted on the current
/// thread for a specific registry until `BoundPolicy::select_group` returns and its route
/// publication is complete.
///
/// Bound to its originating thread (`!Send`, `!Sync`) because it saves and restores
/// thread-local deferral state.
pub(crate) struct DeferredGroupAddedGuard {
    previous: Option<DeferredGroupAddedFrame>,
    finished: bool,
    // Prevents moving the guard across threads where it would corrupt another thread's TLS slot.
    _not_send: PhantomData<*const ()>,
}

impl DeferredGroupAddedGuard {
    /// Enters a deferral frame for `owner` when a lifecycle hook is installed; returns `None` on
    /// unhooked pools so ordinary routing performs no thread-local access.
    pub(crate) fn enter(runtime: &PoolRuntime, owner: u64) -> Option<Self> {
        if !runtime.has_lifecycle_hook() {
            return None;
        }
        let previous = DEFERRED_GROUP_ADDED
            .try_with(|slot| {
                slot.borrow_mut().replace(DeferredGroupAddedFrame {
                    owner,
                    pending: Vec::new(),
                })
            })
            .ok()?;
        Some(Self {
            previous,
            finished: false,
            _not_send: PhantomData,
        })
    }

    /// Restores the outer deferral frame and delivers all `GroupAdded` notifications collected
    /// during this `select_group` call.
    pub(crate) fn finish(mut self) {
        self.finished = true;
        let pending = DEFERRED_GROUP_ADDED
            .try_with(|slot| replace(&mut *slot.borrow_mut(), self.previous.take()))
            .ok()
            .flatten()
            .map(|frame| frame.pending)
            .unwrap_or_default();
        for entry in pending {
            entry.state.notify_group_added(&entry.runtime, entry.id);
        }
    }
}

impl Drop for DeferredGroupAddedGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // `select_group` unwound before returning. Restore the outer frame and abort any
        // deferred notifications so workers spawned before the panic exit without `WorkerReady`.
        let pending = DEFERRED_GROUP_ADDED
            .try_with(|slot| replace(&mut *slot.borrow_mut(), self.previous.take()))
            .ok()
            .flatten()
            .map(|frame| frame.pending)
            .unwrap_or_default();
        for entry in pending {
            entry.state.abort_deferred_group_added();
        }
    }
}

/// A registry of the worker groups in one pool.
///
/// This is the registry a bound policy receives during routing. It can create new groups during
/// binding or selection, and a retained clone can add groups later. Every group and
/// [`WorkerGroupId`] created here belongs to this one pool; IDs from another collection cannot be
/// used for routing. Cloning the collection shares the registry but does not start workers or
/// create groups.
#[derive(Clone)]
pub struct WorkerGroups {
    inner: Arc<WorkerGroupsInner>,
}

impl WorkerGroups {
    pub(crate) fn new(runtime: Arc<PoolRuntime>) -> Self {
        // Checked transition preserves the unique-owner premise at the raw-pointer boundary:
        // exhaustion panics before a retained ID can alias a newly created registry.
        let owner = NEXT_REGISTRY_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |owner| {
                owner.checked_add(1)
            })
            .expect(
                "registry IDs wrap only after 2^64 allocations, beyond the finite process lifetime",
            );
        Self {
            inner: Arc::new(WorkerGroupsInner {
                owner,
                next_group_sequence: AtomicU64::new(0),
                runtime,
                groups: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Creates a worker group with an owned diagnostic description.
    ///
    /// Vicinal formats the description when a diagnostic needs it. The text may change and need
    /// not be unique; [`WorkerGroupId`] remains the routing identity. A string literal provides a
    /// fixed description, and an empty string provides no descriptive text.
    ///
    /// To include a worker in binding-time readiness, reserve it with
    /// [`WorkerGroup::add_worker`] during binding before spawning its thread. Move the returned
    /// worker into the thread. Use [`WorkerGroupId`] for task routing.
    ///
    /// # Panics
    ///
    /// Panics if the pool is poisoned. Clean shutdown alone does not prevent group creation.
    #[must_use]
    #[inline]
    pub fn add(&self, description: impl Display + Send + Sync + 'static) -> WorkerGroup {
        let needs_notification = self.inner.runtime.has_lifecycle_hook();
        let state = Arc::new(WorkerGroupState::new(description, needs_notification));
        // Relaxed ordering suffices: uniqueness within this registry is the only requirement.
        let sequence = self
            .inner
            .next_group_sequence
            .fetch_add(1, Ordering::Relaxed);
        let id = WorkerGroupId {
            owner: self.inner.owner,
            sequence,
            state: NonNull::from(Arc::as_ref(&state)),
        };
        let group = WorkerGroup::new(
            Arc::clone(&self.inner.runtime),
            GroupRegistration {
                id,
                state: Arc::clone(&state),
            },
        );
        {
            let mut groups = self.inner.groups.lock().expect(NEVER_POISONED);
            groups.push(group.clone());
        }

        if needs_notification {
            // If `add` was called inside this registry's `BoundPolicy::select_group`, defer
            // `GroupAdded` until `select_group` returns so the policy's route publication
            // completes first. Matching on `self.inner.owner` ensures an unrelated pool built
            // inside `select_group` notifies immediately instead of deadlocking eager startup.
            // Use `try_with` so a retained `WorkerGroups` clone used during thread-local teardown
            // falls back to immediate notification instead of panicking.
            let deferred = DEFERRED_GROUP_ADDED
                .try_with(|slot| {
                    if let Some(frame) = slot.borrow_mut().as_mut()
                        && frame.owner == self.inner.owner
                    {
                        frame.pending.push(DeferredGroupAdded {
                            runtime: Arc::clone(&self.inner.runtime),
                            state: Arc::clone(&state),
                            id,
                        });
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if !deferred {
                state.notify_group_added(&self.inner.runtime, id);
            }
        }

        group
    }

    /// Returns this registry's unique owner identifier for scoping thread-local deferral frames.
    pub(crate) fn owner(&self) -> u64 {
        self.inner.owner
    }

    /// Returns the number of worker groups in this registry.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.groups.lock().expect(NEVER_POISONED).len()
    }

    /// Returns whether this registry has no worker groups.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a snapshot of the current group handles.
    ///
    /// The snapshot clones every stored group handle. Policies that choose a group for each
    /// task should cache [`WorkerGroupId`] values instead of taking snapshots repeatedly.
    #[must_use]
    #[inline]
    pub fn iter(&self) -> VecIntoIter<WorkerGroup> {
        self.snapshot().into_iter()
    }

    pub(crate) fn resolve(&self, group: WorkerGroupId) -> &WorkerGroupState {
        assert!(
            group.owner == self.inner.owner,
            "policy returned a worker group ID from another pool; return an ID from this registry"
        );

        // SAFETY: With the matching unique owner, this ID came from our `add`. That method takes
        // a non-null, aligned pointer to the initialized Arc state, passes the exact pair to the
        // handle and retains its clone in this registry before exposing it. The registry never
        // removes a group, so its borrow keeps that allocation alive. State is shared through Arc
        // and modified only via interior synchronization; no exclusive reference exists alongside
        // the returned shared reference.
        unsafe { group.state.as_ref() }
    }

    pub(crate) fn snapshot(&self) -> Vec<WorkerGroup> {
        self.inner.groups.lock().expect(NEVER_POISONED).clone()
    }

    /// Captures fixed registry membership without cloning group handles.
    ///
    /// Inspection callers retain these copied IDs and resolve them later against this same
    /// append-only registry.
    pub(crate) fn capture_ids(&self) -> Vec<WorkerGroupId> {
        // Registry poison is an internal invariant failure: the guard covers append-only handle
        // retention or copy-only ID observation and never invokes policy code.
        let groups = self.inner.groups.lock().expect(NEVER_POISONED);
        groups.iter().map(WorkerGroup::id).collect()
    }

    #[cfg(test)]
    pub(crate) fn initialized(&self) -> InitializedGroups<'_> {
        let ids = self.capture_ids().into_iter();
        InitializedGroups { groups: self, ids }
    }

    #[cfg(test)]
    pub(crate) fn sole_group(&self) -> WorkerGroup {
        let groups = self.inner.groups.lock().expect(NEVER_POISONED);
        let [group] = groups.as_slice() else {
            panic!("the fixture requires exactly one existing worker group")
        };
        group.clone()
    }

    #[cfg(test)]
    pub(crate) fn sole_state(&self) -> &WorkerGroupState {
        self.resolve(self.sole_group().id())
    }

    #[cfg(test)]
    pub(crate) fn add_synthetic(&self, description: &'static str) -> WorkerGroup {
        self.add(description)
    }
}

impl Debug for WorkerGroups {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl IntoIterator for &WorkerGroups {
    type Item = WorkerGroup;
    type IntoIter = VecIntoIter<WorkerGroup>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl IntoIterator for WorkerGroups {
    type Item = WorkerGroup;
    type IntoIter = VecIntoIter<WorkerGroup>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Opaque, copyable identity for a worker group in one pool.
///
/// IDs let a bound policy route tasks without cloning group handles on established paths. Obtain
/// the value from [`WorkerGroup::id`] or route construction through the [`WorkerGroups`] supplied
/// during policy binding and selection. Returning an ID from another pool violates the
/// [`BoundPolicy::select_group`][crate::worker_policy::BoundPolicy::select_group] contract.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct WorkerGroupId {
    owner: u64,
    // Monotonic per-registry sequence number backing opaque `Display` formatting without
    // exposing raw heap addresses.
    sequence: u64,
    /// Stable address used by the owning registry for lock-free, ref-count-free resolution.
    ///
    /// An index into the registry's `Vec<WorkerGroup>` would require locking the vector and
    /// cloning its `Arc` on every submission because references cannot outlive the guard.
    /// Each state is instead independently allocated and retained for the registry's lifetime.
    state: NonNull<WorkerGroupState>,
}

// SAFETY: Moving an ID copies only its owner and address; it does not dereference or own
// the pointee. Resolution checks the registry owner and borrows the registry-retained state.
unsafe impl Send for WorkerGroupId {}

// SAFETY: Sharing an ID does not access the pointee. Only the matching registry can resolve
// it, returning a shared reference to state it retains for the duration of that borrow.
unsafe impl Sync for WorkerGroupId {}

/// Formats the worker-group identity as a consistent opaque label suitable for telemetry and logs.
///
/// Distinct groups within a live [`WorkerGroups`] registry produce distinct formatted labels.
/// Callers must not parse the formatted output or rely on it as a persistent identifier across
/// runs.
impl Display for WorkerGroupId {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{}-{}", self.owner, self.sequence)
    }
}

impl Debug for WorkerGroupId {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("owner", &self.owner)
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}

/// Transfers the registry-created identity and exact state together to a participation handle.
pub(crate) struct GroupRegistration {
    id: WorkerGroupId,
    state: Arc<WorkerGroupState>,
}

impl GroupRegistration {
    pub(crate) fn into_parts(self) -> (WorkerGroupId, Arc<WorkerGroupState>) {
        (self.id, self.state)
    }
}

/// Supplies the lifetime and synchronization domain for all public worker-group handles.
///
/// The unique owner makes pointer-bearing IDs pool-specific, while the retained runtime and
/// group handles keep every resolved state allocation alive for as long as the registry exists.
struct WorkerGroupsInner {
    owner: u64,
    // Assigns monotonic per-registry sequence numbers to `WorkerGroupId` values for `Display`.
    next_group_sequence: AtomicU64,
    runtime: Arc<PoolRuntime>,
    groups: Mutex<Vec<WorkerGroup>>,
}

#[cfg(test)]
/// Iterates copied group identities while retaining the registry borrow that owns their state.
pub(crate) struct InitializedGroups<'a> {
    groups: &'a WorkerGroups,
    ids: VecIntoIter<WorkerGroupId>,
}

#[cfg(test)]
impl<'a> Iterator for InitializedGroups<'a> {
    type Item = &'a WorkerGroupState;

    fn next(&mut self) -> Option<Self::Item> {
        self.ids.next().map(|id| self.groups.resolve(id))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use testing::assert_panics;

    use super::*;
    use crate::Pool;

    assert_impl_all!(WorkerGroups: Clone, Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(
        WorkerGroup: Clone,
        Send,
        Sync,
        UnwindSafe,
        RefUnwindSafe
    );
    assert_impl_all!(
        WorkerGroupId: Copy,
        Send,
        Sync,
        UnwindSafe,
        RefUnwindSafe
    );
    assert_not_impl_any!(WorkerGroups: Copy);
    assert_not_impl_any!(WorkerGroup: Copy);

    struct PanickingDescription;

    impl Display for PanickingDescription {
        fn fmt(&self, _f: &mut Formatter<'_>) -> FmtResult {
            panic!("ordinary group formatting must not call the policy description")
        }
    }

    #[test]
    fn foreign_group_id_is_rejected() {
        let hardware = || SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let first = Pool::builder().hardware(hardware()).build().unwrap();
        let second = Pool::builder().hardware(hardware()).build().unwrap();
        let foreign = first.inner.groups.add("").id();

        assert_panics(|| second.inner.groups.resolve(foreign));
    }

    #[test]
    fn concurrent_group_id_generation_produces_distinct_display_strings() {
        use std::array::from_fn;
        use std::collections::HashSet;
        use std::thread;

        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let handles: [_; 4] = from_fn(|_| {
            let groups = pool.inner.groups.clone();
            thread::spawn(move || groups.add("").id().to_string())
        });
        let labels: HashSet<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(labels.len(), 4);
    }

    #[test]
    fn registry_and_group_handles_format() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let group = pool.inner.groups.add(PanickingDescription);

        _ = format!("{:?}", pool.inner.groups);
        _ = format!("{group:?}");
        _ = format!("{:?}", group.id());
        let worker = group.add_worker();
        _ = format!("{worker:?}");
        drop(worker);
    }

    #[test]
    fn registry_reports_and_iterates_its_groups() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let groups = &pool.inner.groups;

        assert!(groups.is_empty());
        assert_eq!(groups.len(), 0);

        let group = groups.add("");
        assert!(!groups.is_empty());
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups
                .iter()
                .next()
                .expect("the registry retains its group")
                .id(),
            group.id()
        );
        assert_eq!(
            groups
                .into_iter()
                .next()
                .expect("borrowing iteration retains the group")
                .id(),
            group.id()
        );
        assert_eq!(
            groups
                .clone()
                .into_iter()
                .next()
                .expect("owned iteration retains the group")
                .id(),
            group.id()
        );
    }
}

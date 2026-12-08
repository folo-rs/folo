//! Dynamic registry and copyable routing identities for worker groups.

use std::any::type_name;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use std::vec::IntoIter as VecIntoIter;

use crate::worker_policy::WorkerGroup;
use crate::{NEVER_POISONED, PoolRuntime, WorkerGroupState};

// The starting value is arbitrary: identities need uniqueness only, and a registry
// receives its owner at construction rather than using a numeric initialization sentinel.
static NEXT_REGISTRY_ID: AtomicU64 = AtomicU64::new(1);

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
                deferred_group_added: Mutex::new(HashMap::new()),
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
    /// A configured [`GroupAdded`](crate::hooks::LifecycleEvent::GroupAdded) callback may run
    /// before this method returns.
    /// Policies must not hold locks that would prevent a callback from submitting to the pool.
    ///
    /// # Panics
    ///
    /// Panics if the pool is poisoned. Clean shutdown alone does not prevent group creation.
    #[must_use]
    pub fn add(&self, description: impl Display + Send + Sync + 'static) -> WorkerGroup {
        let needs_notification = self.inner.runtime.has_lifecycle_hook();
        let state = Arc::new(WorkerGroupState::new_with_runtime(
            description,
            needs_notification,
            &self.inner.runtime,
        ));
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
            // Consult registry-owned frames when this thread-local key is being destroyed.
            let deferred = DEFERRED_GROUP_ADDED
                .try_with(|slot| {
                    if let Some(frame) = slot
                        .frames
                        .borrow_mut()
                        .iter_mut()
                        .rfind(|frame| frame.owner == self.inner.owner)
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
                .unwrap_or_else(|_| {
                    self.inner.defer_group_added_in_registry(
                        thread::current().id(),
                        DeferredGroupAdded {
                            runtime: Arc::clone(&self.inner.runtime),
                            state: Arc::clone(&state),
                            id,
                        },
                    )
                });
            if !deferred {
                state.notify_group_added(&self.inner.runtime, id);
            }
        }

        group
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
    // `thread_local!` destruction is ordered per thread. Routing re-entered from another TLS
    // destructor must still defer, so this fallback stays valid after the deferral key is gone.
    deferred_group_added: Mutex<HashMap<ThreadId, Vec<DeferredGroupAddedFrame>>>,
}

impl WorkerGroupsInner {
    /// Defers a notification when the thread-local key is unavailable during TLS teardown.
    fn defer_group_added_in_registry(
        &self,
        thread_id: ThreadId,
        entry: DeferredGroupAdded,
    ) -> bool {
        let owner = entry.id.owner;
        let mut deferred = self.deferred_group_added.lock().expect(NEVER_POISONED);
        let Some(frames) = deferred.get_mut(&thread_id) else {
            return false;
        };
        let Some(frame) = frames.iter_mut().rfind(|frame| frame.owner == owner) else {
            return false;
        };
        frame.pending.push(entry);
        true
    }
}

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

/// Owns the thread's active frames and runs a test action as this thread-local key is destroyed.
struct DeferredGroupAddedThreadState {
    frames: RefCell<Vec<DeferredGroupAddedFrame>>,
    #[cfg(test)]
    teardown: RefCell<Option<Box<dyn FnOnce()>>>,
}

impl DeferredGroupAddedThreadState {
    const fn new() -> Self {
        Self {
            frames: RefCell::new(Vec::new()),
            #[cfg(test)]
            teardown: RefCell::new(None),
        }
    }
}

#[cfg(test)]
impl Drop for DeferredGroupAddedThreadState {
    fn drop(&mut self) {
        if let Some(teardown) = self.teardown.get_mut().take() {
            teardown();
        }
    }
}

thread_local! {
    // Active deferred `GroupAdded` scopes on this thread, from outermost to innermost.
    // `ThreadLocalKey::try_with` can fail after this key begins TLS teardown, so hooked registries
    // retain a narrow per-thread fallback for that phase.
    static DEFERRED_GROUP_ADDED: DeferredGroupAddedThreadState =
        const { DeferredGroupAddedThreadState::new() };
}

/// Selects the storage that owns a guard's deferral frame.
#[derive(Clone, Copy)]
enum DeferredGroupAddedStorage {
    ThreadLocal,
    Registry,
}

/// Scoped guard that defers `LifecycleEvent::GroupAdded` callbacks emitted on the current
/// thread for a specific registry until `BoundPolicy::select_group` returns and its route
/// publication is complete.
///
/// Bound to its originating thread (`!Send`, `!Sync`) because it saves and restores
/// thread-local deferral state.
pub(crate) struct DeferredGroupAddedGuard<'a> {
    // Registry-owned fallback survives destruction of the thread-local key.
    registry: &'a WorkerGroupsInner,
    // Identifies the frame this guard removes and same-owner frames that remain outside it.
    owner: u64,
    // Key for a registry-backed frame when thread-local storage is unavailable.
    thread_id: ThreadId,
    // Records which storage acquired the frame so removal uses the same container.
    storage: DeferredGroupAddedStorage,
    // Prevents `Drop` from aborting a frame already removed by `finish`.
    finished: bool,
    // Prevents moving the guard across threads where it would corrupt another thread's TLS slot.
    _not_send: PhantomData<*const ()>,
}

impl<'a> DeferredGroupAddedGuard<'a> {
    /// Enters a deferral frame when a lifecycle hook is installed; returns `None` on unhooked
    /// pools so ordinary routing performs no thread-local access.
    pub(crate) fn enter(groups: &'a WorkerGroups) -> Option<Self> {
        if !groups.inner.runtime.has_lifecycle_hook() {
            return None;
        }

        let thread_id = thread::current().id();
        let storage = match DEFERRED_GROUP_ADDED.try_with(|slot| {
            slot.frames.borrow_mut().push(DeferredGroupAddedFrame {
                owner: groups.inner.owner,
                pending: Vec::new(),
            });
        }) {
            Ok(()) => DeferredGroupAddedStorage::ThreadLocal,
            Err(_) => DeferredGroupAddedStorage::Registry,
        };

        if matches!(storage, DeferredGroupAddedStorage::Registry) {
            groups
                .inner
                .deferred_group_added
                .lock()
                .expect(NEVER_POISONED)
                .entry(thread_id)
                .or_default()
                .push(DeferredGroupAddedFrame {
                    owner: groups.inner.owner,
                    pending: Vec::new(),
                });
        }

        Some(Self {
            registry: &groups.inner,
            owner: groups.inner.owner,
            thread_id,
            storage,
            finished: false,
            _not_send: PhantomData,
        })
    }

    /// Removes this deferral frame and delivers its notifications once routes are published.
    pub(crate) fn finish(mut self) {
        self.finished = true;
        let pending = self.remove_frame(false);
        let mut pending = pending.into_iter();
        for entry in pending.by_ref() {
            entry.state.notify_group_added(&entry.runtime, entry.id);
            if entry.runtime.is_poisoned() {
                for remaining in pending {
                    remaining.state.abort_deferred_group_added();
                }
                break;
            }
        }
    }

    /// Removes this scope while either merging with an older same-owner scope or aborting it.
    fn remove_frame(&self, abort: bool) -> Vec<DeferredGroupAdded> {
        let pending = match self.storage {
            DeferredGroupAddedStorage::ThreadLocal => DEFERRED_GROUP_ADDED
                .try_with(|slot| {
                    let mut frames = slot.frames.borrow_mut();
                    let mut frame = frames
                        .pop()
                        .expect("every live deferral guard owns one thread-local frame");
                    debug_assert_eq!(frame.owner, self.owner);
                    if !abort
                        && let Some(outer) =
                            frames.iter_mut().rfind(|outer| outer.owner == self.owner)
                    {
                        outer.pending.append(&mut frame.pending);
                        Vec::new()
                    } else {
                        frame.pending
                    }
                })
                .expect("the active frame was entered before TLS teardown"),
            DeferredGroupAddedStorage::Registry => {
                let mut deferred = self
                    .registry
                    .deferred_group_added
                    .lock()
                    .expect(NEVER_POISONED);
                let frames = deferred
                    .get_mut(&self.thread_id)
                    .expect("a registry-backed deferral guard owns a frame for its thread");
                let mut frame = frames
                    .pop()
                    .expect("every live fallback deferral guard owns one registry frame");
                debug_assert_eq!(frame.owner, self.owner);
                let pending = if !abort
                    && let Some(outer) = frames.iter_mut().rfind(|outer| outer.owner == self.owner)
                {
                    outer.pending.append(&mut frame.pending);
                    Vec::new()
                } else {
                    frame.pending
                };
                if frames.is_empty() {
                    deferred.remove(&self.thread_id);
                }
                pending
            }
        };

        if abort {
            for entry in &pending {
                entry.state.abort_deferred_group_added();
            }
            return Vec::new();
        }

        pending
    }
}

impl Drop for DeferredGroupAddedGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // `select_group` unwound before returning. Workers spawned before the panic must wake
        // and exit without delivering `GroupAdded` or emitting `WorkerJoined`.
        _ = self.remove_frame(true);
    }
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
    use std::array::from_fn;
    use std::collections::HashSet;
    use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use ohno::ErrorExt;
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use testing::{assert_panics, with_watchdog};

    use super::*;
    use crate::build_error::BuildPanicked;
    use crate::hooks::{
        LifecycleEvent, PoolHooksConfig, TaskCompletion, TaskObserver, TypedTaskObserverFactory,
        WorkerEvent,
    };
    use crate::worker_policy::{BindContext, BindError, BoundPolicy, WorkerPolicy};
    use crate::{Pool, Scheduler};

    #[test]
    fn shutdown_before_registration_leaves_factory_owned_by_runtime() {
        with_watchdog(|| {
            struct PanickingCapture(Arc<AtomicUsize>);

            impl Drop for PanickingCapture {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::Release);
                    panic!("late group hook destructor");
                }
            }

            let drops = Arc::new(AtomicUsize::new(0));
            let capture = PanickingCapture(Arc::clone(&drops));
            let runtime = PoolRuntime::new(
                0,
                "late-registration".to_owned(),
                None,
                PoolHooksConfig {
                    task: Some(AssertUnwindSafe(Arc::new(TypedTaskObserverFactory::new(
                        move |_: crate::hooks::TaskInfo<'_>| {
                            _ = &capture;
                            LateObserver
                        },
                    )))),
                    ..PoolHooksConfig::default()
                },
            );
            let groups = WorkerGroups::new(Arc::clone(&runtime));
            let (entered_tx, entered_rx) = channel();
            let (release_tx, release_rx) = channel();
            let release_rx = Mutex::new(release_rx);
            runtime.observe_group_registration(move || {
                _ = entered_tx.send(());
                release_rx.lock().unwrap().recv().unwrap();
            });

            let registration = thread::spawn({
                let groups = groups.clone();
                move || {
                    catch_unwind(AssertUnwindSafe(|| {
                        _ = groups.add("late");
                    }))
                }
            });
            entered_rx.recv().unwrap();
            runtime.stop_workers();
            runtime.release_hooks();
            release_tx.send(()).unwrap();

            registration.join().unwrap().unwrap();
            assert_eq!(drops.load(Ordering::Acquire), 0);
            drop(groups);
            let release = catch_unwind(AssertUnwindSafe(|| drop(runtime))).unwrap_err();
            assert!(release.downcast_ref::<&str>().is_some());
            assert_eq!(drops.load(Ordering::Acquire), 1);
        });
    }

    #[cfg(test)]
    struct LateObserver;

    #[cfg(test)]
    impl TaskObserver for LateObserver {
        type Guard<'a> = ();
        fn started(&mut self, _: WorkerEvent<'_>) {}
        fn completed(self, _: TaskCompletion) {}
    }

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

    /// Observes admission exactly when an aborted gate first permits waiting workers to leave.
    #[derive(Debug)]
    struct AbortProbe {
        policy_panics: bool,
        observed: Sender<bool>,
    }

    impl WorkerPolicy for AbortProbe {
        fn bind(self, _: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(self)
        }
    }

    impl BoundPolicy for AbortProbe {
        fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
            let group = groups.add("deferred");
            let runtime = Arc::downgrade(&groups.inner.runtime);
            let observed = self.observed.clone();
            let policy_panics = self.policy_panics;
            assert!(
                group
                    .state()
                    .after_group_added_abort
                    .set(Box::new(move || {
                        let runtime = runtime.upgrade().unwrap();
                        // A worker reentering after a policy panic must see rejection without
                        // being able to claim the selecting submission's cause.
                        observed
                            .send(
                                runtime.is_poisoned()
                                    && (!policy_panics || runtime.take_failure().is_none()),
                            )
                            .unwrap();
                    }))
                    .is_ok()
            );
            assert!(!self.policy_panics, "policy failure");
            group.id()
        }
    }

    #[test]
    fn group_abort_releases_workers_only_after_poisoning() {
        for policy_panics in [true, false] {
            let (observed, state) = channel();
            let pool = Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(AbortProbe {
                    policy_panics,
                    observed,
                })
                .on_lifecycle(|event| {
                    assert!(
                        !matches!(event, LifecycleEvent::GroupAdded(_)),
                        "group failure"
                    );
                })
                .build()
                .unwrap();
            let panic = catch_unwind(|| pool.scheduler().spawn_and_forget(|| ())).unwrap_err();
            let cause = if policy_panics {
                "policy failure"
            } else {
                "group failure"
            };
            assert_eq!(panic.downcast_ref::<&str>(), Some(&cause));
            assert!(
                state.try_recv().unwrap(),
                "a newly released worker must see poison"
            );
        }
    }

    /// Returns from binding as soon as a non-worker registration thread starts reporting poison.
    #[derive(Debug)]
    struct PublishingDuringBinding {
        publishing: Mutex<Receiver<()>>,
        publisher_returned: Sender<()>,
        waiting: Sender<()>,
        thread: Sender<thread::JoinHandle<()>>,
    }

    impl WorkerPolicy for PublishingDuringBinding {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            let groups = context.groups().clone();
            groups
                .inner
                .runtime
                .before_build_failure_wait
                .set(self.waiting.clone())
                .unwrap();
            let returned = self.publisher_returned.clone();
            self.thread
                .send(thread::spawn(move || {
                    _ = catch_unwind(|| groups.add("background registration"));
                    // An unexpected normal return must also unblock the binding thread.
                    _ = returned.send(());
                }))
                .unwrap();
            self.publishing.lock().unwrap().recv().unwrap();
            Ok(self)
        }
    }

    impl BoundPolicy for PublishingDuringBinding {
        fn select_group(&self, _: &WorkerGroups) -> WorkerGroupId {
            unreachable!("construction rejects the registration failure")
        }
    }

    #[test]
    fn builder_waits_for_nonworker_failure_publication() {
        with_watchdog(|| {
            let (entered, publishing) = channel();
            let (waiting, release) = channel();
            let (thread, handle) = channel();
            let release = Mutex::new(release);
            let result = catch_unwind(AssertUnwindSafe(|| {
                Pool::builder()
                    .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                        nz!(1),
                        nz!(1),
                    )))
                    .worker_policy(PublishingDuringBinding {
                        publishing: Mutex::new(publishing),
                        publisher_returned: entered.clone(),
                        waiting: waiting.clone(),
                        thread,
                    })
                    .on_lifecycle(move |event| match event {
                        LifecycleEvent::GroupAdded(_) => panic!("background registration failure"),
                        LifecycleEvent::PoolPoisoned(_) => {
                            entered.send(()).unwrap();
                            release.lock().unwrap().recv().unwrap();
                        }
                        _ => {}
                    })
                    .build()
            }));
            // A broken builder may return or panic instead of waiting. Let the publisher
            // finish in that case too, then check the actual construction outcome.
            _ = waiting.send(());
            handle.try_recv().unwrap().join().unwrap();
            let error = result.unwrap().unwrap_err();
            assert!(
                error
                    .find_source::<BuildPanicked>()
                    .unwrap()
                    .to_string()
                    .contains("background registration failure")
            );
        });
    }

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
        with_watchdog(|| {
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
        });
    }

    #[test]
    fn nested_same_registry_group_addition_waits_for_outermost_selection() {
        let group_added_count = Arc::new(AtomicU64::new(0));
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .on_lifecycle({
                let group_added_count = Arc::clone(&group_added_count);
                move |event| {
                    if let LifecycleEvent::GroupAdded(_) = event {
                        group_added_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .build()
            .unwrap();

        let outer = DeferredGroupAddedGuard::enter(&pool.inner.groups).unwrap();
        _ = pool.inner.groups.add("outer");
        let inner_same_registry = DeferredGroupAddedGuard::enter(&pool.inner.groups).unwrap();
        _ = pool.inner.groups.add("inner");
        inner_same_registry.finish();

        assert_eq!(group_added_count.load(Ordering::Relaxed), 0);

        outer.finish();
        assert_eq!(group_added_count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn nested_selection_notifies_an_independent_pool_without_releasing_outer_pool() {
        let outer_count = Arc::new(AtomicU64::new(0));
        let outer_pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .on_lifecycle({
                let outer_count = Arc::clone(&outer_count);
                move |event| {
                    if let LifecycleEvent::GroupAdded(_) = event {
                        outer_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .build()
            .unwrap();
        let outer_guard = DeferredGroupAddedGuard::enter(&outer_pool.inner.groups).unwrap();
        _ = outer_pool.inner.groups.add("outer");

        let inner_count = Arc::new(AtomicU64::new(0));
        let inner_pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .on_lifecycle({
                let inner_count = Arc::clone(&inner_count);
                move |event| {
                    if let LifecycleEvent::GroupAdded(_) = event {
                        inner_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .build()
            .unwrap();
        let inner_guard = DeferredGroupAddedGuard::enter(&inner_pool.inner.groups).unwrap();
        _ = inner_pool.inner.groups.add("inner");

        let nested_outer_guard = DeferredGroupAddedGuard::enter(&outer_pool.inner.groups).unwrap();
        _ = outer_pool.inner.groups.add("nested-outer");
        nested_outer_guard.finish();
        assert_eq!(outer_count.load(Ordering::Relaxed), 0);

        inner_guard.finish();
        assert_eq!(inner_count.load(Ordering::Relaxed), 1);
        assert_eq!(outer_count.load(Ordering::Relaxed), 0);

        outer_guard.finish();
        assert_eq!(outer_count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn nested_selection_unwind_aborts_only_its_notifications() {
        let group_added_count = Arc::new(AtomicU64::new(0));
        let pool = Pool::builder()
            .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                nz!(1),
                nz!(1),
            )))
            .on_lifecycle({
                let group_added_count = Arc::clone(&group_added_count);
                move |event| {
                    if let LifecycleEvent::GroupAdded(_) = event {
                        group_added_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .build()
            .unwrap();
        let outer = DeferredGroupAddedGuard::enter(&pool.inner.groups).unwrap();
        _ = pool.inner.groups.add("outer");

        assert_panics(|| {
            let _inner = DeferredGroupAddedGuard::enter(&pool.inner.groups).unwrap();
            _ = pool.inner.groups.add("aborted");
            panic!("nested selection failed");
        });
        assert_eq!(group_added_count.load(Ordering::Relaxed), 0);

        outer.finish();
        assert_eq!(group_added_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn submission_from_tls_destructor_notifies_after_route_publication() {
        with_watchdog(|| {
            #[derive(Debug)]
            struct TeardownPolicy {
                route: Arc<OnceLock<WorkerGroupId>>,
                selection_count: Arc<AtomicU64>,
            }

            impl WorkerPolicy for TeardownPolicy {
                fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
                    Ok(self)
                }
            }

            impl BoundPolicy for TeardownPolicy {
                fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
                    self.selection_count.fetch_add(1, Ordering::Relaxed);
                    *self.route.get_or_init(|| {
                        let group = groups.add("tls-destructor");
                        group.id()
                    })
                }
            }

            let route = Arc::new(OnceLock::new());
            let selection_count = Arc::new(AtomicU64::new(0));
            let route_was_published = Arc::new(AtomicBool::new(false));
            let tls_was_unavailable = Arc::new(AtomicBool::new(false));
            let scheduler = Arc::new(OnceLock::<Scheduler>::new());

            let pool = Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(TeardownPolicy {
                    route: Arc::clone(&route),
                    selection_count: Arc::clone(&selection_count),
                })
                .on_lifecycle({
                    let route = Arc::clone(&route);
                    let route_was_published = Arc::clone(&route_was_published);
                    let scheduler = Arc::clone(&scheduler);
                    move |event| {
                        if let LifecycleEvent::GroupAdded(_) = event {
                            let published = route.get().is_some();
                            route_was_published.store(published, Ordering::Relaxed);
                            // Never re-enter an unpublished `OnceLock`: the observed publication
                            // check reports the regression without depending on a deadlock.
                            if published && let Some(scheduler) = scheduler.get() {
                                scheduler.spawn_and_forget(|| {});
                            }
                        }
                    }
                })
                .build()
                .unwrap();
            scheduler.set(pool.scheduler()).unwrap();

            let teardown_thread = thread::spawn({
                let scheduler = pool.scheduler();
                let tls_was_unavailable = Arc::clone(&tls_was_unavailable);
                move || {
                    DEFERRED_GROUP_ADDED
                        .try_with(|slot| {
                            *slot.teardown.borrow_mut() = Some(Box::new(move || {
                                tls_was_unavailable.store(
                                    DEFERRED_GROUP_ADDED.try_with(|_| ()).is_err(),
                                    Ordering::Relaxed,
                                );
                                scheduler.spawn_and_forget(|| {});
                            }));
                        })
                        .expect("a fresh thread can initialize the deferral thread-local state");
                }
            });
            teardown_thread.join().unwrap();

            assert!(tls_was_unavailable.load(Ordering::Relaxed));
            assert!(route_was_published.load(Ordering::Relaxed));
            assert_eq!(selection_count.load(Ordering::Relaxed), 2);
            drop(pool);
        });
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

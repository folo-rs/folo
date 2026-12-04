use std::cell::RefCell;
use std::fmt;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};
use std::thread::{self, ThreadId};

use crate::{EventName, HashMap, ObservationBagSync, ValidatedHistogramBuckets};

// Registry writers establish canonical buckets before constructing bags (so archive merges stay
// compatible) and never invoke caller code while holding a write guard.
const ERR_POISONED_REGISTRY_LOCK: &str = concat!(
    "registry lock poisoned; verify that canonical buckets are recorded before bag creation ",
    "and no panicking operation runs while holding a registry write guard"
);

/// Keeps track of the events registered on a single thread, for local access only.
///
/// Facilitates event registration and unregistration from the global registry. An
/// event is automatically registered globally for as long as it is registered locally.
///
/// The global registry is the sole owner of the per-thread observation bags. This type holds
/// no observation storage of its own; it only forwards registrations to the global registry
/// and, on drop, unregisters this thread from it.
#[derive(Debug)]
pub(crate) struct LocalEventRegistry<'g> {
    thread_id: ThreadId,
    global_registry: &'g GlobalEventRegistry,

    // Registration lifetime is tied to the thread identified above.
    _single_threaded: PhantomData<Rc<()>>,
}

impl<'g> LocalEventRegistry<'g> {
    pub(crate) fn new(global_registry: &'g GlobalEventRegistry) -> Self {
        Self {
            thread_id: thread::current().id(),
            global_registry,
            _single_threaded: PhantomData,
        }
    }

    /// Registers a pull event on this thread, returning the shared observation bag to record into.
    ///
    /// If the event name is already registered anywhere in the process, `requested_buckets` is
    /// ignored and the canonical buckets from the first registration are used. If already
    /// registered as a pull event on this thread, the existing bag is returned.
    pub(crate) fn register_pull(
        &self,
        name: EventName,
        requested_buckets: ValidatedHistogramBuckets,
    ) -> Arc<ObservationBagSync> {
        self.global_registry
            .register_pull(self.thread_id, name, requested_buckets)
    }

    /// Registers a push event on this thread and returns a dedicated global observation bag.
    ///
    /// The returned bag uses the canonical histogram buckets for `name`: if `name` is already
    /// registered anywhere in the process, `requested_buckets` is ignored and the buckets from
    /// the first registration are used.
    pub(crate) fn register_push(
        &self,
        name: EventName,
        requested_buckets: ValidatedHistogramBuckets,
    ) -> Arc<ObservationBagSync> {
        self.global_registry
            .register_push(self.thread_id, name, requested_buckets)
    }

    /// Returns the number of live observation bags currently registered for this thread.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn live_bag_count(&self) -> usize {
        // The global registry is authoritative for this thread's registrations.
        self.global_registry.thread_live_bag_count(self.thread_id)
    }
}

impl Drop for LocalEventRegistry<'_> {
    fn drop(&mut self) {
        // Use the stored thread id rather than the dropping thread's id: the registry is owned
        // by the thread that created it, and the stored id is the one it registered under.
        self.global_registry.unregister_thread(self.thread_id);
    }
}

/// Keeps track of the events registered on all threads.
///
/// This is typically used for collecting and reporting on metrics data from the entire process.
#[derive(Debug)]
pub(crate) struct GlobalEventRegistry {
    state: RwLock<GlobalObservationBagsState>,
}

impl GlobalEventRegistry {
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(GlobalObservationBagsState {
                canonical_buckets: HashMap::default(),
                thread_observation_bags: HashMap::default(),
                archived_observation_bags: HashMap::default(),
                retained_writable_bags: Vec::new(),
            }),
        }
    }

    /// Registers a pull event for `thread_id`, reusing the thread's existing pull bag for `name`
    /// if one is already registered.
    fn register_pull(
        &self,
        thread_id: ThreadId,
        name: EventName,
        requested_buckets: ValidatedHistogramBuckets,
    ) -> Arc<ObservationBagSync> {
        self.register_with(thread_id, name, requested_buckets, register_pull_core)
    }

    /// Registers a push event for `thread_id`, allocating a dedicated global bag so separate
    /// pushers do not overwrite one another during `copy_from`.
    fn register_push(
        &self,
        thread_id: ThreadId,
        name: EventName,
        requested_buckets: ValidatedHistogramBuckets,
    ) -> Arc<ObservationBagSync> {
        self.register_with(thread_id, name, requested_buckets, register_push_core)
    }

    /// Resolves the process-wide canonical histogram buckets for `name` and the per-thread
    /// registry entry for `thread_id`, then invokes `insert` to obtain the observation bag.
    ///
    /// Takes a shared lock on `self.state` when both the event name and thread are already known,
    /// falling back to an exclusive lock only to insert missing entries. The first registration
    /// of `name` wins its canonical buckets even under concurrent misses.
    fn register_with(
        &self,
        thread_id: ThreadId,
        name: EventName,
        requested_buckets: ValidatedHistogramBuckets,
        insert: fn(
            EventName,
            ValidatedHistogramBuckets,
            &RwLock<ThreadObservationBags>,
        ) -> Arc<ObservationBagSync>,
    ) -> Arc<ObservationBagSync> {
        // Optimistic fast path: both the event's canonical buckets and this thread's map are
        // already registered, so we only need a shared lock on the global state.
        {
            let state = self.state.read().expect(ERR_POISONED_REGISTRY_LOCK);

            if let (Some(&buckets), Some(thread_bags)) = (
                state.canonical_buckets.get(name.as_ref()),
                state.thread_observation_bags.get(&thread_id),
            ) {
                return insert(name, buckets, thread_bags);
            }
        }

        // Either the event name or this thread is new; take the exclusive lock to establish both.
        let mut state = self.state.write().expect(ERR_POISONED_REGISTRY_LOCK);

        // Borrowed lookup first avoids cloning owned dynamic `EventName`s when another thread
        // already established the canonical buckets.
        let buckets = if let Some(&buckets) = state.canonical_buckets.get(name.as_ref()) {
            buckets
        } else {
            state
                .canonical_buckets
                .insert(name.clone(), requested_buckets);
            requested_buckets
        };
        let thread_bags = state.thread_observation_bags.entry(thread_id).or_default();

        insert(name, buckets, thread_bags)
    }

    fn unregister_thread(&self, thread_id: ThreadId) {
        // This runs from `LocalEventRegistry::drop`, which may itself be unwinding from a panic.
        // It must therefore neither panic nor poison the global lock. A poisoned lock still holds
        // structurally valid data here (writers only ever complete whole map operations), so we
        // recover the guard rather than propagate. Every bag for a given event name was created
        // with its canonical buckets, so `merge_from` cannot hit its panicking path.
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);

        // Compact any previously retained bags whose external handles have since been dropped.
        Self::compact_retained_writable_bags(&mut state);

        let Some(removed_bags) = state.thread_observation_bags.remove(&thread_id) else {
            return;
        };

        // Take ownership of the removed bags so we no longer hold the inner lock while updating
        // the archive. It is normal for a thread to go away, but this must not cause data loss:
        // observations made on past threads remain valid until the end of the process.
        let removed = removed_bags
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);

        for (name, mut observation_bag) in removed.pull.into_iter().chain(removed.push) {
            // `Arc::get_mut` uses Acquire ordering to synchronize with the Release decrement of
            // any dropped external handle, ensuring all final writes are visible to `merge_from`.
            if Arc::get_mut(&mut observation_bag).is_some() {
                Self::archive_observation_bag(
                    &mut state.archived_observation_bags,
                    name,
                    observation_bag,
                );
            } else {
                // Another handle (for example a thread-local pusher whose destructor has not yet
                // run) still holds this bag. Keep it separate and report-visible so a later
                // `copy_from` cannot overwrite merged archive totals or write into a detached bag.
                state.retained_writable_bags.push((name, observation_bag));
            }
        }
    }

    /// Returns the number of live observation bags currently registered for the given thread.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn thread_live_bag_count(&self, thread_id: ThreadId) -> usize {
        let state = self.state.read().unwrap();

        state
            .thread_observation_bags
            .get(&thread_id)
            .map_or(0, |thread_bags| {
                let thread_bags = thread_bags.read().unwrap();
                thread_bags
                    .pull
                    .len()
                    .checked_add(thread_bags.push.len())
                    .expect("thread live bag count fits in usize")
            })
    }

    /// Inspects all known observation bags via callback, including those
    /// containing archived data from threads that no longer exist.
    ///
    /// The callback may be called multiple times for the same event name when multiple threads,
    /// push registrations, or archived bags hold observations for that event.
    ///
    /// This takes read locks, so the callback must not attempt to perform any operations
    /// that may want to register new events, under threat of deadlock.
    pub(crate) fn inspect(&self, mut f: impl FnMut(&EventName, &ObservationBagSync)) {
        let state = {
            let state = self.state.read().expect(ERR_POISONED_REGISTRY_LOCK);

            // Fast relaxed check: only upgrade to a write lock if a previously retained writable
            // bag has dropped its last external handle and is ready to compact into the archive.
            if state
                .retained_writable_bags
                .iter()
                .any(|(_, bag)| Arc::strong_count(bag) == 1)
            {
                drop(state);
                let mut state = self.state.write().expect(ERR_POISONED_REGISTRY_LOCK);
                Self::compact_retained_writable_bags(&mut state);
                drop(state);
                self.state.read().expect(ERR_POISONED_REGISTRY_LOCK)
            } else {
                state
            }
        };

        for thread_bags in state.thread_observation_bags.values() {
            let thread_bags = thread_bags.read().expect(ERR_POISONED_REGISTRY_LOCK);

            for (name, bag) in &thread_bags.pull {
                f(name, bag);
            }

            for (name, bag) in &thread_bags.push {
                f(name, bag);
            }
        }

        for (name, bag) in &state.retained_writable_bags {
            f(name, bag);
        }

        for (name, bag) in &state.archived_observation_bags {
            f(name, bag);
        }
    }

    /// Merges any retained bags whose external handles have all been dropped into the archive map.
    fn compact_retained_writable_bags(state: &mut GlobalObservationBagsState) {
        let mut index = 0;
        while index < state.retained_writable_bags.len() {
            // `Arc::get_mut` performs an acquiring uniqueness check so any final relaxed writes
            // performed before the external handle's Release drop are visible to `merge_from`.
            let can_archive = state
                .retained_writable_bags
                .get_mut(index)
                .is_some_and(|(_, bag)| Arc::get_mut(bag).is_some());

            if can_archive {
                let (name, bag) = state.retained_writable_bags.swap_remove(index);
                Self::archive_observation_bag(&mut state.archived_observation_bags, name, bag);
            } else {
                index = index
                    .checked_add(1)
                    .expect("retained bag count fits in usize");
            }
        }
    }

    /// Archives one observation bag into the process-wide archive map.
    ///
    /// All bags for a given event name share the canonical bucket configuration established at
    /// first registration, so merging into an existing archived bag is always compatible.
    fn archive_observation_bag(
        archived_bags: &mut ObservationBagMap,
        name: EventName,
        observation_bag: Arc<ObservationBagSync>,
    ) {
        if let Some(archived_bag) = archived_bags.get(name.as_ref()) {
            archived_bag.merge_from(&observation_bag);
        } else {
            archived_bags.insert(name, observation_bag);
        }
    }
}

/// The mutable state of the global registry, guarded as a unit by the registry's lock.
///
/// It holds the canonical histogram buckets established by the first registration of each event
/// name, the live observation bags of every currently registered thread, any bags still held by
/// writable handles after thread teardown, and a single archive map of compacted bags.
struct GlobalObservationBagsState {
    // Records the histogram bucket boundaries from the first registration of each event name in
    // the process. Subsequent registrations (on the same or any other thread) adopt these buckets
    // so every observation bag for an event name has an identical shape and can always be merged.
    canonical_buckets: HashMap<EventName, ValidatedHistogramBuckets>,

    // Each thread has a separate lock so registration and teardown can locate its entries without
    // placing synchronization on the observation hot path.
    thread_observation_bags: HashMap<ThreadId, RwLock<ThreadObservationBags>>,

    // If a thread is unregistered, its observations are merged into the archive once no external
    // handle can still write to them. Because all bags for an event name share the canonical
    // bucket configuration, a single archive map suffices.
    archived_observation_bags: ObservationBagMap,

    // Bags from unregistered threads that still have a live external handle (such as a pusher
    // whose thread-local destructor runs after `LOCAL_REGISTRY`), kept report-visible and
    // separate from compacted archives until those handles drop.
    retained_writable_bags: Vec<(EventName, Arc<ObservationBagSync>)>,
}

impl fmt::Debug for GlobalObservationBagsState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalObservationBagsState")
            .field("canonical_bucket_count", &self.canonical_buckets.len())
            .field("live_thread_count", &self.thread_observation_bags.len())
            .field("archived_bag_count", &self.archived_observation_bags.len())
            .field(
                "retained_writable_bag_count",
                &self.retained_writable_bags.len(),
            )
            .finish()
    }
}

/// Maps each event name to the shared observation storage that records that event within one
/// scope. A scope is either a single thread's pull registrations or the process-wide archive.
type ObservationBagMap = HashMap<EventName, Arc<ObservationBagSync>>;

/// The live observation bags registered on a single thread.
///
/// Pull registrations share one bag per event name because observations merge atomically.
/// Push registrations each keep their own bag because `MetricsPusher::push` overwrites its
/// global bag via `copy_from`, so sharing a bag across distinct pushers would clobber data.
#[derive(Default)]
struct ThreadObservationBags {
    pull: ObservationBagMap,
    push: Vec<(EventName, Arc<ObservationBagSync>)>,
}

impl fmt::Debug for ThreadObservationBags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadObservationBags")
            .field("pull_bag_count", &self.pull.len())
            .field("push_bag_count", &self.push.len())
            .finish()
    }
}

/// Inserts or reuses a thread's pull observation bag for `name` using the canonical `buckets`.
fn register_pull_core(
    name: EventName,
    buckets: ValidatedHistogramBuckets,
    thread_bags: &RwLock<ThreadObservationBags>,
) -> Arc<ObservationBagSync> {
    let mut thread_bags = thread_bags.write().expect(ERR_POISONED_REGISTRY_LOCK);

    Arc::clone(
        thread_bags
            .pull
            .entry(name)
            .or_insert_with(|| Arc::new(ObservationBagSync::new(buckets.as_slice()))),
    )
}

/// Allocates and records a dedicated push observation bag for `name` using the canonical `buckets`.
fn register_push_core(
    name: EventName,
    buckets: ValidatedHistogramBuckets,
    thread_bags: &RwLock<ThreadObservationBags>,
) -> Arc<ObservationBagSync> {
    let bag = Arc::new(ObservationBagSync::new(buckets.as_slice()));
    let mut thread_bags = thread_bags.write().expect(ERR_POISONED_REGISTRY_LOCK);
    thread_bags.push.push((name, Arc::clone(&bag)));
    bag
}

thread_local! {
    /// The events active on the current thread.
    ///
    /// This is only accessed when creating and collecting metrics,
    /// so it is not on the hot path.
    pub(crate) static LOCAL_REGISTRY: RefCell<LocalEventRegistry<'static>>
        = RefCell::new(LocalEventRegistry::new(&GLOBAL_REGISTRY));
}

pub(crate) static GLOBAL_REGISTRY: LazyLock<GlobalEventRegistry> =
    LazyLock::new(GlobalEventRegistry::new);

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::Barrier;

    use testing::with_watchdog;

    use super::*;
    use crate::{Magnitude, Observations};

    const TEST_EVENT_NAME: &str = "test_event";

    #[test]
    fn unregister_unregistered_thread_is_no_op() {
        let global_registry = GlobalEventRegistry::new();

        // Get a thread ID that was never registered.
        let unregistered_thread_id = thread::current().id();

        global_registry.unregister_thread(unregistered_thread_id);

        let state = global_registry.state.read().unwrap();
        assert!(state.archived_observation_bags.is_empty());
        assert!(state.thread_observation_bags.is_empty());
    }

    #[test]
    fn register_unregister_smoke_test() {
        let global_registry = GlobalEventRegistry::new();
        let local_registry = LocalEventRegistry::new(&global_registry);

        _ = local_registry.register_pull(TEST_EVENT_NAME.into(), ValidatedHistogramBuckets::EMPTY);

        // The global registry is the authoritative owner of the registration.
        assert_eq!(local_registry.live_bag_count(), 1);
        assert!(
            global_registry
                .state
                .read()
                .unwrap()
                .thread_observation_bags
                .contains_key(&local_registry.thread_id)
        );
        assert!(
            global_registry
                .state
                .read()
                .unwrap()
                .thread_observation_bags
                .get(&local_registry.thread_id)
                .unwrap()
                .read()
                .unwrap()
                .pull
                .contains_key(TEST_EVENT_NAME)
        );

        let thread_id = local_registry.thread_id;

        // This should unregister from the global registry, as well.
        drop(local_registry);

        assert!(
            !global_registry
                .state
                .read()
                .unwrap()
                .thread_observation_bags
                .contains_key(&thread_id)
        );
    }

    #[test]
    fn duplicate_pull_registration_merges_and_keeps_first_buckets() {
        const FIRST_BUCKETS: &[Magnitude] = &[10, 50];
        const SECOND_BUCKETS: &[Magnitude] = &[1, 2, 3];

        let global_registry = GlobalEventRegistry::new();
        let local_registry = LocalEventRegistry::new(&global_registry);

        let first = local_registry.register_pull(
            TEST_EVENT_NAME.into(),
            ValidatedHistogramBuckets::new(FIRST_BUCKETS),
        );
        let second = local_registry.register_pull(
            TEST_EVENT_NAME.into(),
            ValidatedHistogramBuckets::new(SECOND_BUCKETS),
        );

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.bucket_magnitudes(), FIRST_BUCKETS);
        assert_eq!(local_registry.live_bag_count(), 1);

        first.insert(5, 1);
        second.insert(25, 1);

        let snapshot = first.snapshot();
        assert_eq!(snapshot.count, 2);
        assert_eq!(snapshot.sum, 30);
        assert_eq!(snapshot.bucket_counts.as_ref(), [1, 1]);
    }

    #[test]
    fn duplicate_push_registration_keeps_first_buckets_and_distinct_bags() {
        const FIRST_BUCKETS: &[Magnitude] = &[10, 50];
        const SECOND_BUCKETS: &[Magnitude] = &[1, 2, 3];

        let global_registry = GlobalEventRegistry::new();
        let local_registry = LocalEventRegistry::new(&global_registry);

        let first = local_registry.register_push(
            TEST_EVENT_NAME.into(),
            ValidatedHistogramBuckets::new(FIRST_BUCKETS),
        );
        let second = local_registry.register_push(
            TEST_EVENT_NAME.into(),
            ValidatedHistogramBuckets::new(SECOND_BUCKETS),
        );

        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.bucket_magnitudes(), FIRST_BUCKETS);
        assert_eq!(local_registry.live_bag_count(), 2);

        first.insert(5, 1);
        second.insert(25, 1);

        drop(local_registry);

        let mut total_count = 0;
        let mut total_sum = 0;
        global_registry.inspect(|name, observations| {
            if name == TEST_EVENT_NAME {
                let snapshot = observations.snapshot();
                assert_eq!(snapshot.bucket_magnitudes, FIRST_BUCKETS);
                total_count += snapshot.count;
                total_sum += snapshot.sum;
            }
        });

        assert_eq!(total_count, 2);
        assert_eq!(total_sum, 30);
    }

    #[test]
    fn writable_push_bag_survives_registry_teardown_without_clobbering_archive() {
        use crate::ObservationBag;

        const EVENT_NAME: &str = "writable_push_after_teardown";
        const BUCKETS: &[Magnitude] = &[10, 50];

        let global_registry = GlobalEventRegistry::new();
        let local_registry = LocalEventRegistry::new(&global_registry);

        let first_global = local_registry
            .register_push(EVENT_NAME.into(), ValidatedHistogramBuckets::new(BUCKETS));
        let second_global = local_registry
            .register_push(EVENT_NAME.into(), ValidatedHistogramBuckets::new(BUCKETS));

        let first_local = ObservationBag::new(BUCKETS);
        first_local.insert(5, 1);
        first_global.copy_from(&first_local);

        let second_local = ObservationBag::new(BUCKETS);
        second_local.insert(25, 1);
        second_global.copy_from(&second_local);

        // Simulate `second_global` being released before teardown while `first_global` is still
        // held by a pusher whose thread-local destructor runs after `LOCAL_REGISTRY` drops.
        drop(second_global);
        drop(local_registry);

        // A final push from the still-live pusher must remain visible and not overwrite the
        // archived observations from the other pusher.
        first_local.insert(15, 1);
        first_global.copy_from(&first_local);

        let mut total_count = 0;
        let mut total_sum = 0;
        global_registry.inspect(|name, observations| {
            if name == EVENT_NAME {
                let snapshot = observations.snapshot();
                total_count += snapshot.count;
                total_sum += snapshot.sum;
            }
        });
        assert_eq!(total_count, 3);
        assert_eq!(total_sum, 45);

        // Dropping the last external handle allows the next inspection to compact the bag
        // without waiting for another thread to exit.
        drop(first_global);

        let mut compacted_count = 0;
        global_registry.inspect(|name, observations| {
            if name == EVENT_NAME {
                compacted_count += observations.snapshot().count;
            }
        });
        assert_eq!(compacted_count, 3);

        let state = global_registry.state.read().unwrap();
        assert!(state.retained_writable_bags.is_empty());
        assert_eq!(
            state
                .archived_observation_bags
                .get(EVENT_NAME)
                .unwrap()
                .snapshot()
                .count,
            3
        );
    }

    #[test]
    fn inspect_global_inspects_all() {
        with_watchdog(|| {
            let global_registry = GlobalEventRegistry::new();

            let thread1_local_registry = LocalEventRegistry::new(&global_registry);
            _ = thread1_local_registry
                .register_pull(TEST_EVENT_NAME.into(), ValidatedHistogramBuckets::EMPTY);

            thread::scope(|scope| {
                // Registering on another thread creates a distinct live bag for the same event.
                scope
                    .spawn(|| {
                        let thread2_local_registry = LocalEventRegistry::new(&global_registry);
                        _ = thread2_local_registry.register_pull(
                            TEST_EVENT_NAME.into(),
                            ValidatedHistogramBuckets::EMPTY,
                        );

                        let mut seen_bags: usize = 0;

                        global_registry.inspect(|name, _observation_bag| {
                            seen_bags += 1;
                            assert_eq!(name, TEST_EVENT_NAME);
                        });

                        assert_eq!(seen_bags, 2);
                    })
                    .join()
                    .unwrap();
            });
        });
    }

    #[test]
    fn data_remains_after_thread_terminates() {
        with_watchdog(|| {
            let global_registry = GlobalEventRegistry::new();

            // Register on another thread, then verify that the event remains visible after that
            // thread terminates.
            thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let local_registry = LocalEventRegistry::new(&global_registry);
                        _ = local_registry.register_pull(
                            TEST_EVENT_NAME.into(),
                            ValidatedHistogramBuckets::EMPTY,
                        );
                    })
                    .join()
                    .unwrap();
            });

            let mut seen_bags: usize = 0;

            global_registry.inspect(|name, _observation_bag| {
                seen_bags += 1;
                assert_eq!(name, TEST_EVENT_NAME);
            });

            assert_eq!(seen_bags, 1);
        });
    }

    #[test]
    fn concurrent_registration_is_visible_and_survives_teardown() {
        with_watchdog(|| {
            // The barrier keeps every registration live until the inspection is complete and
            // releases all workers together, exercising contended registration and teardown.
            const THREADS: usize = 4;

            let global_registry = GlobalEventRegistry::new();
            let checkpoint = Barrier::new(THREADS + 1);

            thread::scope(|scope| {
                for index in 0..THREADS {
                    let global_registry = &global_registry;
                    let checkpoint = &checkpoint;
                    scope.spawn(move || {
                        let local_registry = LocalEventRegistry::new(global_registry);

                        _ = local_registry.register_pull(
                            format!("concurrent_event_{index}").into(),
                            ValidatedHistogramBuckets::EMPTY,
                        );

                        checkpoint.wait();
                        checkpoint.wait();
                    });
                }

                checkpoint.wait();

                let mut live_events: usize = 0;
                global_registry.inspect(|_name, _observation_bag| {
                    live_events += 1;
                });

                checkpoint.wait();
                assert_eq!(live_events, THREADS);
            });

            let mut archived_events: usize = 0;
            global_registry.inspect(|_name, _observation_bag| {
                archived_events += 1;
            });
            assert_eq!(archived_events, THREADS);
        });
    }

    #[test]
    fn cross_thread_differing_buckets_adopt_first_registration_and_merge_on_teardown() {
        with_watchdog(|| {
            // The first registration establishes canonical buckets for the process; later threads
            // with different buckets adopt them and merge cleanly into the archive on teardown.
            const EVENT_NAME: &str = "shared_event";
            const FIRST_BUCKETS: &[Magnitude] = &[10];
            const SECOND_BUCKETS: &[Magnitude] = &[10, 20, 30];

            let global_registry = GlobalEventRegistry::new();

            thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let local_registry = LocalEventRegistry::new(&global_registry);
                        let observations = local_registry.register_pull(
                            EVENT_NAME.into(),
                            ValidatedHistogramBuckets::new(FIRST_BUCKETS),
                        );
                        observations.insert(5, 1);
                    })
                    .join()
                    .unwrap();

                scope
                    .spawn(|| {
                        let local_registry = LocalEventRegistry::new(&global_registry);
                        let observations = local_registry.register_pull(
                            EVENT_NAME.into(),
                            ValidatedHistogramBuckets::new(SECOND_BUCKETS),
                        );
                        assert_eq!(observations.bucket_magnitudes(), FIRST_BUCKETS);
                        observations.insert(15, 1);
                    })
                    .join()
                    .unwrap();
            });

            let mut total_count = 0;
            let mut total_first_bucket = 0;
            global_registry.inspect(|name, observations| {
                if name == EVENT_NAME {
                    let snapshot = observations.snapshot();
                    assert_eq!(snapshot.bucket_magnitudes, FIRST_BUCKETS);
                    total_count += snapshot.count;
                    total_first_bucket += snapshot.bucket_counts.first().unwrap();
                }
            });

            assert_eq!(total_count, 2);
            assert_eq!(total_first_bucket, 1);
        });
    }

    #[test]
    fn competing_first_registrations_converge_on_one_canonical_bucket_set() {
        with_watchdog(|| {
            const EVENT_NAME: &str = "competing_first_registration";
            const FIRST_BUCKETS: &[Magnitude] = &[10];
            const SECOND_BUCKETS: &[Magnitude] = &[10, 20, 30];

            let global_registry = GlobalEventRegistry::new();
            let start = Barrier::new(2);

            let (first_seen, second_seen) = thread::scope(|scope| {
                let t1 = scope.spawn(|| {
                    let local_registry = LocalEventRegistry::new(&global_registry);
                    start.wait();
                    let bag = local_registry.register_pull(
                        EVENT_NAME.into(),
                        ValidatedHistogramBuckets::new(FIRST_BUCKETS),
                    );
                    bag.insert(5, 1);
                    bag.bucket_magnitudes()
                });
                let t2 = scope.spawn(|| {
                    let local_registry = LocalEventRegistry::new(&global_registry);
                    start.wait();
                    let bag = local_registry.register_pull(
                        EVENT_NAME.into(),
                        ValidatedHistogramBuckets::new(SECOND_BUCKETS),
                    );
                    bag.insert(15, 1);
                    bag.bucket_magnitudes()
                });

                (t1.join().unwrap(), t2.join().unwrap())
            });

            assert_eq!(first_seen, second_seen);
            assert!(first_seen == FIRST_BUCKETS || first_seen == SECOND_BUCKETS);

            let mut total_count = 0;
            global_registry.inspect(|name, observations| {
                if name == EVENT_NAME {
                    let snapshot = observations.snapshot();
                    assert_eq!(snapshot.bucket_magnitudes, first_seen);
                    total_count += snapshot.count;
                }
            });
            assert_eq!(total_count, 2);
        });
    }
}

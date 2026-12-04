use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::rc::Rc;
use std::sync::Arc;

use crate::{
    EventName, HashMap, LOCAL_REGISTRY, ObservationBag, ObservationBagSync, Observations,
    ValidatedHistogramBuckets,
};

/// Publishes the metrics of events that use the push model.
///
/// When creating an event that uses the push model, you must provide an instance of
/// `MetricsPusher` to the event builder. This instance is typically stored in a thread-local
/// static variable.
///
/// On a regular basis, you must then call the `push` method on this instance to publish the metrics
/// to a storage location where they can be included in reports.
#[derive(Debug)]
pub struct MetricsPusher {
    /// The events that publish through this pusher, each represented by the pair of observation
    /// bags between which a push copies data.
    push_registry: Rc<RefCell<Vec<LocalGlobalPair>>>,

    /// Maps each event name registered with this pusher to its index in `push_registry`, allowing
    /// repeated registrations on the same pusher to reuse the existing bag pair without slowing
    /// down `push()` iteration.
    registered_names: Rc<RefCell<HashMap<EventName, usize>>>,

    // The pusher publishes thread-local observation bags and must not move between threads.
    _single_threaded: PhantomData<Rc<()>>,
}

// MetricsPusher is single-threaded (!Send, !Sync) and uses interior mutability only for
// metrics registration. Inconsistent state after a caught panic cannot affect safety.
impl UnwindSafe for MetricsPusher {}
impl RefUnwindSafe for MetricsPusher {}

impl MetricsPusher {
    /// Creates a new `MetricsPusher` instance.
    ///
    /// # Example
    ///
    /// ```
    /// use nm::MetricsPusher;
    ///
    /// thread_local! {
    ///     static PUSHER: MetricsPusher = MetricsPusher::new();
    /// }
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self {
            push_registry: Rc::new(RefCell::new(Vec::new())),
            registered_names: Rc::new(RefCell::new(HashMap::default())),
            _single_threaded: PhantomData,
        }
    }

    /// Pushes the metrics to a storage location where they can be included in reports.
    ///
    /// This method should be called periodically to ensure that the metrics of events using the
    /// push model are published. Observations recorded since the previous push appear in reports
    /// only once this method has published them.
    ///
    /// # Example
    ///
    /// ```
    /// use nm::{Event, MetricsPusher, Push};
    ///
    /// thread_local! {
    ///     static PUSHER: MetricsPusher = MetricsPusher::new();
    ///
    ///     static PUSH_EVENT: Event<Push> = Event::builder()
    ///         .name("push_example")
    ///         .pusher_local(&PUSHER)
    ///         .build();
    /// }
    ///
    /// // Observe some events first.
    /// PUSH_EVENT.with(Event::observe_once);
    ///
    /// // Periodically push the accumulated metrics.
    /// PUSHER.with(MetricsPusher::push);
    /// ```
    pub fn push(&self) {
        for pair in self.push_registry.borrow().iter() {
            let current_count = pair.local.count();

            // The local count is monotonically incremented by every data-changing
            // observation. If it has not advanced since the previous push, the local
            // bag's contents are identical to what we already published to the global
            // bag, so we can safely skip the copy. Events that are registered but rarely
            // observed are a common shape, so this skip is worth its comparison: see the
            // `push` benchmarks in `benches/nm_performance.rs`.
            //
            // Edge case (accepted under the crate's mathematics policy): if the local
            // count wraps back to the previously pushed value within a single push
            // interval (e.g., via `batch(usize::MAX).observe(...)`), this check
            // misidentifies the pair as clean. Treated as documented data mangling for
            // extreme values.
            if current_count == pair.last_pushed_count.get() {
                continue;
            }

            pair.global.copy_from(&pair.local);
            pair.last_pushed_count.set(current_count);
        }
    }

    pub(crate) fn pre_register(&self) -> PusherPreRegistration {
        PusherPreRegistration {
            push_registry: Rc::clone(&self.push_registry),
            registered_names: Rc::clone(&self.registered_names),
        }
    }

    /// The number of events currently registered for pushing.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn event_count(&self) -> usize {
        self.push_registry.borrow().len()
    }
}

impl Default for MetricsPusher {
    fn default() -> Self {
        Self::new()
    }
}

/// The pusher hands out pre-registrations to the builder because the builder may not yet
/// be ready to register when it is given the pusher.
///
/// For example, it might not know the histogram buckets yet. Therefore, we hand out this
/// pre-registration, which entitles the builder to register the local observation bag
/// with the pusher once it is ready.
#[derive(Debug)]
pub(crate) struct PusherPreRegistration {
    push_registry: Rc<RefCell<Vec<LocalGlobalPair>>>,
    registered_names: Rc<RefCell<HashMap<EventName, usize>>>,
}

impl PusherPreRegistration {
    /// Registers a push event for publishing and returns its local observation bag.
    ///
    /// If `name` is already registered with this pusher, its existing local observation bag is
    /// reused so repeated registrations on the same pusher do not allocate extra pairs or grow
    /// the push list. Otherwise, the registry resolves the canonical histogram buckets for `name`
    /// first so the local bag matches the global bag even when `name` was previously registered
    /// with different buckets.
    pub(crate) fn register(
        self,
        name: EventName,
        requested_buckets: ValidatedHistogramBuckets,
    ) -> Rc<ObservationBag> {
        if let Some(&index) = self.registered_names.borrow().get(name.as_ref()) {
            let push_registry = self.push_registry.borrow();
            let pair = push_registry
                .get(index)
                .expect("registered_names only stores valid indices into push_registry");
            return Rc::clone(&pair.local);
        }

        let global =
            LOCAL_REGISTRY.with_borrow(|r| r.register_push(name.clone(), requested_buckets));
        let local = Rc::new(ObservationBag::new(global.bucket_magnitudes()));

        let mut push_registry = self.push_registry.borrow_mut();
        let index = push_registry.len();
        push_registry.push(LocalGlobalPair {
            local: Rc::clone(&local),
            global,
            last_pushed_count: Cell::new(0),
        });
        self.registered_names.borrow_mut().insert(name, index);

        local
    }
}

/// One event's pair of observation bags: the thread-local bag that observations are recorded
/// into and the shared bag that reports read from.
///
/// A push copies the local bag into the global one, which is what makes observations of events
/// using the push model visible to reports. Keeping the two halves together lets a push walk
/// the pusher's registry without consulting any other data structure.
#[derive(Debug)]
struct LocalGlobalPair {
    local: Rc<ObservationBag>,
    global: Arc<ObservationBagSync>,

    /// The local bag's `count` at the time of the most recent push for this pair.
    ///
    /// On every push, we compare this to `local.count()`; if they match, no new
    /// observations have arrived since the last push and we can skip the copy.
    /// Initialized to the bag's initial count, which correctly causes the first push of a
    /// never-observed pair to be a no-op.
    last_pushed_count: Cell<u64>,
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;
    use crate::Magnitude;

    /// A single observation, used where a test only needs the local bag to become dirty.
    const ONE_OBSERVATION: usize = 1;

    /// An arbitrary magnitude for observations whose value is irrelevant to the assertion.
    const ANY_MAGNITUDE: Magnitude = 1;

    /// Observations written straight into a global bag to stand in for state that a push must
    /// not disturb. The count differs from `ONE_OBSERVATION` so an unwanted overwrite by a push
    /// is visible in the assertions.
    const EXTERNAL_OBSERVATION_COUNT: usize = 5;

    /// Expected count of a global bag that holds both a pushed local observation and the
    /// externally written observations.
    const LOCAL_PLUS_EXTERNAL_COUNT: u64 = (ONE_OBSERVATION + EXTERNAL_OBSERVATION_COUNT) as u64;

    /// The number of observations a test records when it needs more than one of them.
    const TWO_OBSERVATIONS: u64 = 2 * ONE_OBSERVATION as u64;

    assert_impl_all!(MetricsPusher: UnwindSafe, RefUnwindSafe);

    #[test]
    fn default_creates_valid_pusher() {
        let pusher = MetricsPusher::default();

        // Verify the pusher is functional by pre-registering and checking event count.
        assert_eq!(pusher.event_count(), 0);

        let pre_registration = pusher.pre_register();
        _ = pre_registration.register(
            "default_test_event".into(),
            ValidatedHistogramBuckets::EMPTY,
        );

        assert_eq!(pusher.event_count(), 1);
    }

    #[test]
    fn data_updated_only_on_push() {
        let pusher = MetricsPusher::new();
        let pre_registration = pusher.pre_register();
        let local =
            pre_registration.register("test_event".into(), ValidatedHistogramBuckets::EMPTY);

        // Observe one occurrence right away. We do NOT expect this to be published until a push.
        local.insert(ANY_MAGNITUDE, ONE_OBSERVATION);

        let global = Arc::clone(&pusher.push_registry.borrow().first().unwrap().global);

        let global_snapshot = global.snapshot();

        // Observations remain local until the first push.
        assert_eq!(0, global_snapshot.count);

        pusher.push();

        let global_snapshot = global.snapshot();
        assert_eq!(ONE_OBSERVATION as u64, global_snapshot.count);

        local.insert(ANY_MAGNITUDE, ONE_OBSERVATION);

        let global_snapshot = global.snapshot();
        assert_eq!(ONE_OBSERVATION as u64, global_snapshot.count);

        pusher.push();

        let global_snapshot = global.snapshot();
        assert_eq!(TWO_OBSERVATIONS, global_snapshot.count);

        pusher.push();
        let global_snapshot = global.snapshot();
        assert_eq!(TWO_OBSERVATIONS, global_snapshot.count);
    }

    #[test]
    fn idle_pair_is_skipped_by_push() {
        // Construct a pair, push it to anchor `last_pushed_count`, then mutate the
        // global bag directly to simulate "external" state. A subsequent idle push
        // (no new observations on local) must not overwrite the manipulated global,
        // proving that the skip path took effect.
        let pusher = MetricsPusher::new();
        let pre_registration = pusher.pre_register();
        let local =
            pre_registration.register("idle_skip_test".into(), ValidatedHistogramBuckets::EMPTY);
        local.insert(ANY_MAGNITUDE, ONE_OBSERVATION);

        let global = Arc::clone(&pusher.push_registry.borrow().first().unwrap().global);

        // First push synchronizes global with local.
        pusher.push();
        assert_eq!(global.snapshot().count, ONE_OBSERVATION as u64);

        // Mutate the global bag directly. A push that copies unconditionally would
        // overwrite this; a push that detects "local unchanged" leaves the global bag alone.
        global.insert(ANY_MAGNITUDE, EXTERNAL_OBSERVATION_COUNT);
        assert_eq!(global.snapshot().count, LOCAL_PLUS_EXTERNAL_COUNT);

        // No observations on `local` since the previous push.
        pusher.push();
        assert_eq!(global.snapshot().count, LOCAL_PLUS_EXTERNAL_COUNT);
    }

    #[test]
    fn observe_after_idle_push_still_publishes() {
        let pusher = MetricsPusher::new();
        let pre_registration = pusher.pre_register();
        let local = pre_registration.register(
            "observe_after_idle_test".into(),
            ValidatedHistogramBuckets::EMPTY,
        );

        let global = Arc::clone(&pusher.push_registry.borrow().first().unwrap().global);

        // Observe, push, then push again (idle): both pushes are exercised.
        local.insert(ANY_MAGNITUDE, ONE_OBSERVATION);
        pusher.push();
        assert_eq!(global.snapshot().count, ONE_OBSERVATION as u64);

        pusher.push();
        assert_eq!(global.snapshot().count, ONE_OBSERVATION as u64);

        // A subsequent observation must still be published by the next push.
        local.insert(ANY_MAGNITUDE, ONE_OBSERVATION);
        pusher.push();
        assert_eq!(global.snapshot().count, TWO_OBSERVATIONS);
    }

    #[test]
    fn never_observed_event_first_push_is_skipped() {
        // A freshly registered event has a local count equal to the initial
        // `last_pushed_count`, so the very first push is a no-op for it.
        let pusher = MetricsPusher::new();
        let pre_registration = pusher.pre_register();
        _ = pre_registration.register(
            "never_observed_test".into(),
            ValidatedHistogramBuckets::EMPTY,
        );

        let global = Arc::clone(&pusher.push_registry.borrow().first().unwrap().global);

        // Directly populate global to detect any unexpected overwrite by push().
        global.insert(ANY_MAGNITUDE, EXTERNAL_OBSERVATION_COUNT);
        assert_eq!(global.snapshot().count, EXTERNAL_OBSERVATION_COUNT as u64);

        pusher.push();

        assert_eq!(global.snapshot().count, EXTERNAL_OBSERVATION_COUNT as u64);
    }

    #[test]
    fn duplicate_push_registration_on_same_pusher_reuses_pair() {
        const FIRST_BUCKETS: &[Magnitude] = &[10, 50];
        const SECOND_BUCKETS: &[Magnitude] = &[1, 2, 3];

        let pusher = MetricsPusher::new();
        let first_local = pusher.pre_register().register(
            "same_pusher_duplicate_event".into(),
            ValidatedHistogramBuckets::new(FIRST_BUCKETS),
        );
        let second_local = pusher.pre_register().register(
            "same_pusher_duplicate_event".into(),
            ValidatedHistogramBuckets::new(SECOND_BUCKETS),
        );

        assert!(Rc::ptr_eq(&first_local, &second_local));
        assert_eq!(pusher.event_count(), 1);
        assert_eq!(second_local.bucket_magnitudes(), FIRST_BUCKETS);

        first_local.insert(5, ONE_OBSERVATION);
        second_local.insert(25, ONE_OBSERVATION);
        pusher.push();

        let global = Arc::clone(&pusher.push_registry.borrow().first().unwrap().global);
        let snapshot = global.snapshot();
        assert_eq!(snapshot.count, TWO_OBSERVATIONS);
        assert_eq!(snapshot.sum, 30);
        assert_eq!(snapshot.bucket_counts.as_ref(), [1, 1]);
    }

    #[test]
    fn duplicate_push_registration_adopts_first_buckets_without_clobbering() {
        const FIRST_BUCKETS: &[Magnitude] = &[10, 50];
        const SECOND_BUCKETS: &[Magnitude] = &[1, 2, 3];

        let first_pusher = MetricsPusher::new();
        let second_pusher = MetricsPusher::new();

        let first_local = first_pusher.pre_register().register(
            "duplicate_push_event".into(),
            ValidatedHistogramBuckets::new(FIRST_BUCKETS),
        );
        let second_local = second_pusher.pre_register().register(
            "duplicate_push_event".into(),
            ValidatedHistogramBuckets::new(SECOND_BUCKETS),
        );

        assert_eq!(second_local.bucket_magnitudes(), FIRST_BUCKETS);

        first_local.insert(5, ONE_OBSERVATION);
        second_local.insert(25, ONE_OBSERVATION);

        first_pusher.push();
        second_pusher.push();

        let first_global = Arc::clone(&first_pusher.push_registry.borrow().first().unwrap().global);
        let second_global =
            Arc::clone(&second_pusher.push_registry.borrow().first().unwrap().global);

        let first_snapshot = first_global.snapshot();
        let second_snapshot = second_global.snapshot();

        assert_eq!(first_snapshot.count, ONE_OBSERVATION as u64);
        assert_eq!(first_snapshot.sum, 5);
        assert_eq!(first_snapshot.bucket_counts.as_ref(), [1, 0]);

        assert_eq!(second_snapshot.count, ONE_OBSERVATION as u64);
        assert_eq!(second_snapshot.sum, 25);
        assert_eq!(second_snapshot.bucket_counts.as_ref(), [0, 1]);
    }
}

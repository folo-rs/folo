//! Pool configuration and ownership.

use std::any::type_name;
use std::fmt;
use std::iter::FusedIterator;
use std::num::NonZero;
use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use many_cpus::{ProcessorSet, SystemHardware};
use new_zealand::nz;

use crate::hooks::{
    LifecycleEvent, PoolHooksConfig, TaskInfo, TaskObserver, TypedTaskObserverFactory,
};
use crate::policies::WorkersPerProcessor;
use crate::worker_policy::{WorkerPolicy, WorkerPolicyBinding};
use crate::{BuildError, GroupSample, PoolInner, Scheduler, inspect_groups};

/// Experimentally determined as providing good throughput under
/// heavy I/O primitive create/destroy workload.
const DEFAULT_WORKERS_PER_PROCESSOR: NonZero<u32> = nz!(2_u32);

static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(0);

/// A synchronous worker pool with configurable processor affinity.
///
/// By default, tasks execute on the processor sampled during submission.
/// [`policies::WorkersPerMemoryRegion`][crate::policies::WorkersPerMemoryRegion] and
/// [`policies::WorkersPerSystem`][crate::policies::WorkersPerSystem] can instead share a fixed
/// worker count across each submitting memory region or across the system. A custom
/// [`WorkerPolicy`][crate::worker_policy::WorkerPolicy] can select and create groups independently.
/// Built-in policies start a group's workers on first use unless [`PoolBuilder::eager`]
/// requests their initialization during construction. A shared group's affinity starts with its
/// initial processors and expands as the policy selects the group for new submitting processors.
/// The group's worker count stays fixed, and its workers refresh their affinity at task boundaries.
/// A pool's policy does not change after construction.
///
/// # Lifetime
///
/// Dropping the pool closes admission, drains queued work and waits for every worker
/// participating in [`Worker::run()`][crate::worker_policy::Worker::run] to finish. Policy-owned
/// operating-system threads may perform cleanup after leaving that method; the pool does not
/// join them. Shutdown and poisoning are eventually consistent across worker groups. A worker
/// that has not observed its group's transition can still begin an already-queued task after the
/// transition starts on another thread. Neither transition promises immediate global cessation of
/// task execution. Cancelled joined tasks return a
/// [`TaskError`][crate::TaskError] that retains the original body for recovery;
/// fire-and-forget tasks release their captures. Retained schedulers cancel submissions that
/// observe clean shutdown.
/// Do not release the last owning `Pool` reference from a callback running on one of its workers.
/// Capture a [`Scheduler`] for follow-up submissions and retain the pool owner until
/// the required work finishes.
/// An infrastructure failure closes admission and permanently poisons the entire pool. Once a
/// panic payload is recorded in the poison slot, later failures do not overwrite it; before a
/// cause is recorded, concurrent failures or a panic during failure handling can win that slot.
/// If the recorded panic has not already propagated to its caller, the first scheduler submission
/// encountering poisoning resumes it, even during failure cleanup or notification. Subsequent
/// submissions use a generic poisoned-pool panic. The claim is shared by all submission variants
/// and remains available after the pool owner is dropped. Queued task and initializer cleanup
/// continue to poison through shutdown, and a retained scheduler can claim that cause.
/// Bound-policy cleanup occurs only when the last pool handle, including every scheduler, releases
/// its shared owner, so no retained scheduler can claim a policy-destructor failure.
/// Hook and observer callback and destructor behavior follows the contracts on their
/// registration and observation APIs.
///
/// To ensure all tasks complete, await their join handles before dropping the pool.
///
/// # Example
///
/// ```
/// # use std::error::Error;
/// use vicinal::Pool;
/// # use futures::executor::block_on;
///
/// # block_on(async {
/// let pool = Pool::new();
/// assert_eq!(pool.scheduler().spawn(|| 42).await?, 42);
/// # Ok::<(), Box<dyn Error>>(())
/// # }).unwrap();
/// ```
#[derive(Debug)]
pub struct Pool {
    pub(crate) inner: Arc<PoolInner>,
}

impl Pool {
    /// Creates a pool with default settings and lazily started processor-local workers.
    ///
    /// Use [`Self::builder`] with one of the [`policies`][crate::policies] types to configure
    /// built-in worker counts, or install a custom
    /// [`WorkerPolicy`][crate::worker_policy::WorkerPolicy].
    ///
    /// # Panics
    ///
    /// Panics if default pool construction fails.
    #[must_use]
    #[inline]
    pub fn new() -> Self {
        Self::builder()
            .build()
            .unwrap_or_else(|error| panic_any(error))
    }

    /// Creates a builder for configuring the pool.
    #[must_use]
    #[inline]
    pub fn builder() -> PoolBuilder {
        PoolBuilder::new()
    }

    /// Returns a scheduler that can be cloned and shared across threads.
    #[must_use]
    #[inline]
    pub fn scheduler(&self) -> Scheduler {
        Scheduler::new(Arc::clone(&self.inner))
    }

    /// Returns the configured or generated name of this pool.
    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
        self.inner.runtime.pool_name()
    }

    /// Returns whether this pool is currently poisoned.
    ///
    /// This is an observation only. Checking whether a pool is poisoned does not claim or report
    /// its recorded infrastructure failure.
    #[must_use]
    #[inline]
    pub fn is_poisoned(&self) -> bool {
        self.inner.runtime.is_poisoned()
    }

    /// Captures the current worker-group membership and streams a fresh sample for each group.
    ///
    /// Groups added after this call are not included in the returned iterator. Each yielded
    /// [`GroupSample`] contains current numeric observations captured when that item is produced.
    /// The samples borrow pool-owned state, so callers may retain them after dropping the
    /// iterator while the pool remains alive.
    ///
    /// Metrics within one sample are observed independently. Concurrent activity may make the
    /// values represent different instants rather than one atomic snapshot.
    #[inline]
    pub fn inspect_groups(
        &self,
    ) -> impl DoubleEndedIterator<Item = GroupSample<'_>> + ExactSizeIterator + FusedIterator {
        inspect_groups(&self.inner)
    }
}

impl Default for Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Pool {
    #[cfg_attr(test, mutants::skip)] // Removing shutdown strands sleeping workers.
    fn drop(&mut self) {
        self.inner.shutdown_and_wait_for_workers();
    }
}

/// Collects pool configuration before one fallible binding phase.
///
/// The builder chooses the concrete policy, topology and initialization callback before
/// construction, so binding starts with the final immutable configuration and can return
/// a policy error before publishing a usable pool.
pub struct PoolBuilder {
    name: Option<String>,
    // The builder only exposes policy access through consuming binding, never by reference.
    policy: Option<AssertUnwindSafe<Box<dyn WorkerPolicyBinding>>>,
    hardware: Option<SystemHardware>,
    thread_init: Option<ThreadInit>,
    hooks: PoolHooksConfig,
    eager: Option<ProcessorSet>,
}

impl PoolBuilder {
    fn new() -> Self {
        Self {
            name: None,
            policy: None,
            hardware: None,
            thread_init: None,
            hooks: PoolHooksConfig::default(),
            eager: None,
        }
    }

    /// Sets an identifier included in thread names created by built-in policies.
    ///
    /// The naming format and the identifier's position within it are unspecified. Custom policies
    /// can use [`BindContext::pool_name`][crate::worker_policy::BindContext::pool_name] when
    /// naming their own threads.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the policy that assigns tasks and creates worker groups.
    ///
    /// Replaces any previously selected policy; the last setter wins.
    ///
    /// Construction calls [`WorkerPolicy::bind`][crate::worker_policy::WorkerPolicy::bind] once
    /// with the final settings. All submission methods call the returned policy's
    /// [`select_group`][crate::worker_policy::BoundPolicy::select_group] when they reach routing.
    /// Submissions that observe clean shutdown before routing skip selection and do not enter
    /// the pool. Selection does not guarantee admission.
    #[must_use]
    pub fn worker_policy(mut self, policy: impl WorkerPolicy) -> Self {
        self.policy = Some(AssertUnwindSafe(Box::new(policy)));
        self
    }

    /// Selects processors for built-in worker initialization during construction.
    ///
    /// The final selection is passed to
    /// [`WorkerPolicy::bind`][crate::worker_policy::WorkerPolicy::bind] by [`Self::build`].
    /// Custom policies may ignore the selection. This setter starts no workers and takes
    /// ownership of the nonempty processor set. Repeated calls replace the selection.
    ///
    /// With [`policies::WorkersPerProcessor`][crate::policies::WorkersPerProcessor], each selected
    /// processor gets its configured worker count. With
    /// [`policies::WorkersPerMemoryRegion`][crate::policies::WorkersPerMemoryRegion], each
    /// represented region gets its count, with affinity limited to selected processors in that
    /// region. [`policies::WorkersPerSystem`][crate::policies::WorkersPerSystem] starts its count
    /// once, with affinity covering the entire selection. The constructing thread's affinity
    /// remains unchanged.
    ///
    /// This is an initial selection, not a permanent restriction. Later submissions from other
    /// eligible processors create worker groups on first use or expand a shared group's affinity.
    /// The selection must belong to the pool's
    /// [`many_cpus::SystemHardware`](https://docs.rs/many_cpus/latest/many_cpus/struct.SystemHardware.html)
    /// instance.
    ///
    /// # Example
    ///
    /// ```
    /// use many_cpus::SystemHardware;
    /// use vicinal::Pool;
    ///
    /// # fn main() -> Result<(), vicinal::BuildError> {
    /// let processors = SystemHardware::current().processors();
    /// let pool = Pool::builder().eager(processors).build()?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn eager(mut self, processors: ProcessorSet) -> Self {
        self.eager = Some(processors);
        self
    }

    /// Sets a function to run when each worker thread starts.
    ///
    /// The function runs once on each worker, after its initial affinity is set and before
    /// it executes any tasks. Calls on different workers may overlap, without a guaranteed
    /// order. Built-in lazy submission does not wait for initialization; [`Self::build`] waits
    /// for workers reserved during binding.
    ///
    /// The function must preserve worker affinity. It may submit work to the same pool,
    /// but must not wait for that work to complete or shut down the pool.
    /// For workers reserved during binding, the function must not depend on [`Self::build`]
    /// returning, including to publish the pool's scheduler.
    /// A panic is treated as a [worker failure][Scheduler#worker-failures].
    ///
    /// By default, no initialization function is configured. Repeated calls replace the function.
    ///
    /// # Example
    ///
    /// ```
    /// use std::cell::Cell;
    ///
    /// # use std::error::Error;
    /// use vicinal::Pool;
    /// # use futures::executor::block_on;
    ///
    /// thread_local! {
    ///     static WORKER_LABEL: Cell<&'static str> = const { Cell::new("uninitialized") };
    /// }
    ///
    /// # block_on(async {
    /// let pool = Pool::builder()
    ///     .thread_init(|| WORKER_LABEL.set("background"))
    ///     .build()?;
    ///
    /// assert_eq!(
    ///     pool.scheduler().spawn(|| WORKER_LABEL.get()).await?,
    ///     "background"
    /// );
    /// # Ok::<(), Box<dyn Error>>(())
    /// # }).unwrap();
    /// ```
    #[must_use]
    // Omitting the callback can strand tasks and tests that synchronize with initialization.
    #[cfg_attr(test, mutants::skip)]
    pub fn thread_init(mut self, thread_init: impl Fn() + Send + Sync + 'static) -> Self {
        self.thread_init = Some(AssertUnwindSafe(Box::new(thread_init)));
        self
    }

    /// Sets a callback to observe pool and worker lifecycle transitions.
    ///
    /// The callback receives [`LifecycleEvent`] values when worker groups are added, workers
    /// finish initialization or exit, the pool becomes poisoned, or the pool finishes stopping.
    ///
    /// A callback panic is an infrastructure failure that poisons the pool. Shutdown releases
    /// callback registrations after [`LifecycleEvent::PoolStopped`] is delivered, or when
    /// [`Self::build`] fails. Captures retained by an in-flight delivery are destroyed when that
    /// delivery finishes. A panic when releasing captures can propagate.
    ///
    /// A [`LifecycleEvent::GroupAdded`] callback must not wait for work or
    /// [`LifecycleEvent::WorkerJoined`] events from any group whose `GroupAdded` callback has not
    /// completed, including its own. It must not wait for its group's workers to initialize or
    /// for initialization of workers reserved during binding.
    /// A [`LifecycleEvent::WorkerJoined`] callback reached during eager pool construction
    /// must not wait for that construction to return: the worker reports readiness before the
    /// builder's initialization wait completes. A callback running on a worker must not
    /// synchronously shut down its own pool.
    /// Lifecycle events report pool state transitions. They do not make worker observation of
    /// shutdown or poisoning immediately global, and tasks already queued on another worker group
    /// can still begin while that group is converging on the transition.
    ///
    /// By default, no lifecycle hook is configured. Repeated calls replace the callback.
    #[must_use]
    pub fn on_lifecycle(
        mut self,
        callback: impl Fn(LifecycleEvent<'_>) + Send + Sync + 'static,
    ) -> Self {
        self.hooks.lifecycle = Some(AssertUnwindSafe(Arc::new(callback)));
        self
    }

    /// Registers a factory that creates an observer for each submitted task.
    ///
    /// A callback panic is an infrastructure failure that poisons the pool. Shutdown stops
    /// further factory invocation. The factory may remain alive while a retained [`Scheduler`]
    /// keeps the shared pool runtime alive, and is dropped when no remaining owner needs it. A
    /// panic when releasing its captures can propagate.
    ///
    /// By default, no task observer is configured. Repeated calls replace the factory.
    #[must_use]
    pub fn on_task<O>(mut self, factory: impl Fn(TaskInfo<'_>) -> O + Send + Sync + 'static) -> Self
    where
        O: TaskObserver,
    {
        let factory: Arc<dyn crate::hooks::TaskObserverFactory> =
            Arc::new(TypedTaskObserverFactory::new(factory));
        self.hooks.task = Some(AssertUnwindSafe(factory));
        self
    }

    /// Sets the hardware instance used for topology and locality.
    ///
    /// Defaults to
    /// [`many_cpus::SystemHardware::current()`](https://docs.rs/many_cpus/latest/many_cpus/struct.SystemHardware.html#method.current).
    /// A custom instance can provide simulated hardware. The pool does not refresh topology or
    /// operating-system restrictions.
    #[must_use]
    pub fn hardware(mut self, hardware: SystemHardware) -> Self {
        self.hardware = Some(hardware);
        self
    }

    /// Builds the pool with the configured worker policy and initialization.
    ///
    /// Calls [`WorkerPolicy::bind`][crate::worker_policy::WorkerPolicy::bind] with the final
    /// settings. Before returning a pool, the builder waits for each worker reserved during
    /// binding to finish initialization or for its reservation to be cancelled by dropping the
    /// unrun [`Worker`][crate::worker_policy::Worker]. This applies regardless of [`Self::eager`].
    /// Workers do not begin their initial update or initialization until binding returns
    /// successfully.
    ///
    /// # Errors
    ///
    /// Returns an error if default hardware discovery panics, the eager selection belongs to
    /// different hardware, [`WorkerPolicy::bind`][crate::worker_policy::WorkerPolicy::bind]
    /// reports a failure or worker infrastructure panics during binding or initialization.
    /// On binding or worker startup failure, the builder initiates pool shutdown and waits for
    /// participating workers to leave [`Worker::run`][crate::worker_policy::Worker::run]
    /// before returning the error; it does not join policy-owned threads.
    pub fn build(self) -> Result<Pool, BuildError> {
        let Self {
            name,
            policy,
            hardware,
            thread_init,
            hooks,
            eager,
        } = self;
        // Deferring the default box avoids allocating it for custom or abandoned builders.
        let policy: Box<dyn WorkerPolicyBinding> = match policy {
            Some(policy) => policy.0,
            None => Box::new(WorkersPerProcessor::new(DEFAULT_WORKERS_PER_PROCESSOR)),
        };
        let hardware = match hardware {
            Some(hardware) => hardware,
            None => match contain_build_setup(|| SystemHardware::current().clone()) {
                Ok(hardware) => hardware,
                Err(error) => {
                    // Release non-hook build state before dropping hooks so a panicking hook
                    // destructor cannot skip cleanup of the remaining build state.
                    drop(name);
                    drop(policy);
                    drop(thread_init);
                    drop(eager);
                    drop(hooks);
                    return Err(error);
                }
            },
        };
        let pool_id = NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed);
        let pool_name = name.unwrap_or_else(|| format!("vicinal-{pool_id}"));

        // Policy binding can start participating workers before the outer Pool exists.
        // PoolInner::new therefore owns binding failure cleanup through the runtime barrier.
        // Ref: docs/implementation/worker-lifecycle.md, "Eager construction".
        Ok(Pool {
            inner: Arc::new(PoolInner::new(
                pool_id,
                pool_name,
                &hardware,
                policy,
                thread_init,
                hooks,
                eager.as_ref(),
            )?),
        })
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl fmt::Debug for PoolBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("name", &self.name)
            .field("hardware", &self.hardware)
            .field("has_policy", &self.policy.is_some())
            .field("has_thread_init", &self.thread_init.is_some())
            .field("has_lifecycle_hook", &self.hooks.lifecycle.is_some())
            .field("has_task_hook", &self.hooks.task.is_some())
            .field("eager", &self.eager)
            .finish_non_exhaustive()
    }
}

/// Converts hardware-discovery panics before worker participation into a fallible build result.
fn contain_build_setup<T>(setup: impl FnOnce() -> T) -> Result<T, BuildError> {
    catch_unwind(AssertUnwindSafe(setup)).map_err(BuildError::from_panic)
}

/// Shared configuration invoked only on workers, behind their pool-poisoning unwind boundary.
///
/// The callback is never exposed through a builder or scheduler's unwind boundary, so its
/// captures need not be unwind-safe. See docs/implementation/worker-lifecycle.md, "Worker initialization".
pub(crate) type ThreadInit = AssertUnwindSafe<Box<dyn Fn() + Send + Sync>>;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::io::Error as IoError;
    use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe, catch_unwind, panic_any};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{Sender, channel};

    use many_cpus::fake::HardwareBuilder;
    use ohno::ErrorExt;
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;
    use crate::BuildPanicked;
    use crate::worker_policy::{BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups};

    assert_impl_all!(Pool: Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(PoolBuilder: UnwindSafe, RefUnwindSafe);
    assert_not_impl_any!(PoolBuilder: Send, Sync);

    /// Detects accidental application callbacks in owner and scheduler diagnostics.
    struct PanickingDebugPolicy;

    /// Identifies the initializer payload released by the final pool owner.
    struct InitializerDropFailure;

    /// Identifies a secondary panic from destruction of the bound policy.
    struct PolicyDropFailure;

    /// Reports a real panic from dropping the callback captured by `thread_init`.
    struct PanickingInitializer {
        dropped: Sender<()>,
    }

    impl Drop for PanickingInitializer {
        fn drop(&mut self) {
            self.dropped.send(()).unwrap();
            panic_any(InitializerDropFailure);
        }
    }

    /// Reports a real panic when the last `PoolInner` owner releases its bound policy.
    #[derive(Debug)]
    struct PanickingOwnedPolicy {
        dropped: Sender<()>,
    }

    impl WorkerPolicy for PanickingOwnedPolicy {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(self)
        }
    }

    impl BoundPolicy for PanickingOwnedPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            unreachable!("the destruction fixture never submits work")
        }
    }

    impl Drop for PanickingOwnedPolicy {
        fn drop(&mut self) {
            self.dropped.send(()).unwrap();
            panic_any(PolicyDropFailure);
        }
    }

    impl fmt::Debug for PanickingDebugPolicy {
        fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("pool diagnostics must not call the custom policy formatter");
        }
    }

    impl WorkerPolicy for PanickingDebugPolicy {
        fn bind(self, _context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(self)
        }
    }

    impl BoundPolicy for PanickingDebugPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            unreachable!("formatting does not submit tasks");
        }
    }

    #[test]
    fn setup_panics_become_build_errors() {
        let error = contain_build_setup(|| panic_any(IoError::other("setup failed"))).unwrap_err();

        assert!(error.find_source::<BuildPanicked>().is_some());
    }

    #[test]
    fn default_build_does_not_initialize_workers() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let initialized = Arc::new(AtomicBool::new(false));
        let pool = Pool::builder()
            .hardware(hardware)
            .thread_init({
                let initialized = Arc::clone(&initialized);
                // This flag reports only callback invocation, not other worker state.
                move || initialized.store(true, Ordering::Relaxed)
            })
            .build()
            .unwrap();

        assert!(!initialized.load(Ordering::Relaxed));
        drop(pool);
        assert!(!initialized.load(Ordering::Relaxed));
    }

    #[test]
    fn diagnostics_do_not_format_custom_policies() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let builder = Pool::builder()
            .hardware(hardware)
            .worker_policy(PanickingDebugPolicy);

        _ = format!("{builder:?}");

        let pool = builder.build().unwrap();
        let scheduler = pool.scheduler();
        _ = format!("{pool:?}");
        _ = format!("{scheduler:?}");
    }

    #[test]
    fn pool_names() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let default = Pool::builder().hardware(hardware.clone()).build().unwrap();
        let named = Pool::builder()
            .hardware(hardware)
            .name("named")
            .build()
            .unwrap();
        assert!(default.name().starts_with("vicinal-"));
        assert_eq!(named.name(), "named");
    }

    #[test]
    fn last_owner_contains_policy_and_initializer_destruction() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(1), nz!(1)));
        let (initializer_dropped, initializer_drop) = channel();
        let (policy_dropped, policy_drop) = channel();
        let initializer = PanickingInitializer {
            dropped: initializer_dropped,
        };
        let pool = Pool::builder()
            .hardware(hardware)
            .worker_policy(PanickingOwnedPolicy {
                dropped: policy_dropped,
            })
            .thread_init(move || {
                _ = &initializer;
            })
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        catch_unwind(AssertUnwindSafe(|| drop(pool))).unwrap();
        initializer_drop.try_recv().unwrap();
        let payload = catch_unwind(AssertUnwindSafe(|| scheduler.spawn(|| ()))).unwrap_err();
        assert!(payload.is::<InitializerDropFailure>());

        catch_unwind(AssertUnwindSafe(|| drop(scheduler))).unwrap();
        policy_drop.try_recv().unwrap();
    }
}

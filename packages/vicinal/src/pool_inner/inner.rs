//! Shared pool ownership, policy binding and terminal cleanup.

use std::any::type_name;
use std::fmt::{Debug, Formatter, Result as FmtResult};
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::num::NonZero;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::thread;
#[cfg(test)]
use std::thread::{Builder, JoinHandle};

use many_cpus::{ProcessorSet, SystemHardware};

use crate::hooks::PoolHooksConfig;
use crate::worker_groups::DeferredGroupAddedGuard;
#[cfg(test)]
use crate::worker_policy::WorkerGroup;
use crate::worker_policy::{
    BindContext, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicyBinding,
};
use crate::{BuildError, PanicFailures, PoolRuntime, ThreadInit, validate_eager_processors};
#[cfg(test)]
use crate::{SubmissionTarget, WorkerEntry};

pub(crate) const POOL_LOG_TARGET: &str = module_path!();

/// Keeps schedulers' shared storage alive while the owning pool controls worker lifetime.
pub(crate) struct PoolInner {
    pub(crate) pool_id: u64,
    pub(crate) groups: WorkerGroups,
    #[cfg(test)]
    pub(crate) hardware: SystemHardware,
    #[cfg(test)]
    // Test fixtures own these OS-thread handles independently of pool participation.
    pub(crate) worker_handles: Mutex<Vec<JoinHandle<()>>>,
    policy: Option<Box<dyn BoundPolicy>>,
    // Identifies the bound policy in diagnostics without invoking its formatter.
    policy_type: &'static str,
    pub(crate) runtime: Arc<PoolRuntime>,
}

impl PoolInner {
    pub(crate) fn new(
        pool_id: u64,
        pool_name: String,
        hardware: &SystemHardware,
        policy: Box<dyn WorkerPolicyBinding>,
        thread_init: Option<ThreadInit>,
        hooks: PoolHooksConfig,
        eager: Option<&ProcessorSet>,
    ) -> Result<Self, BuildError> {
        if let Some(processors) = eager
            && let Err(error) = validate_eager_processors(hardware, processors)
        {
            // Release non-hook build state before dropping hooks so a panicking hook destructor
            // cannot skip cleanup of the remaining build state before propagating.
            drop(policy);
            drop(thread_init);
            drop(hooks);
            return Err(error.into());
        }
        let runtime = PoolRuntime::new(pool_id, pool_name, thread_init, hooks);
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        runtime.begin_worker_binding();
        let result = catch_unwind(AssertUnwindSafe(|| {
            policy.bind(BindContext::new(
                hardware,
                eager,
                &groups,
                runtime.pool_name(),
            ))
        }));
        let bound = match result {
            Ok(bound) => bound,
            Err(payload) => {
                runtime.fail(PanicFailures::new(payload));
                finish_failed_binding(&runtime);
                let error = runtime_build_error(&runtime)
                    .expect("runtime.fail retained the binding panic before cleanup");
                return Err(error);
            }
        };
        let (policy, policy_type) = match bound {
            Ok(policy) => policy,
            Err(error) => {
                finish_failed_binding(&runtime);
                let error = runtime_build_error(&runtime).unwrap_or_else(|| error.into());
                return Err(error);
            }
        };
        runtime.end_worker_binding();
        runtime.wait_for_binding_workers();
        // Custom binding can return after a participating worker independently records
        // a failure. Construction must propagate that published failure rather than returning
        // an already-poisoned pool.
        if runtime.is_poisoned() {
            runtime.wait_for_workers();
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(policy))) {
                runtime.fail(PanicFailures::new(payload));
            }
            let error = runtime_build_error(&runtime)
                .expect("poisoned construction retains the selected primary failure");
            return Err(error);
        }

        Ok(Self {
            pool_id,
            groups,
            #[cfg(test)]
            hardware: hardware.clone(),
            #[cfg(test)]
            worker_handles: Mutex::new(Vec::new()),
            policy: Some(policy),
            policy_type,
            runtime,
        })
    }

    #[cfg(test)]
    pub(crate) fn stop_admission(&self) {
        self.runtime.stop_admission();
    }

    #[cfg(test)]
    pub(crate) fn start_workers(
        self: &Arc<Self>,
        group: &WorkerGroup,
        target: SubmissionTarget,
        count: NonZero<u32>,
        handles: &mut Vec<JoinHandle<()>>,
        spawn: impl FnMut(Builder, WorkerEntry) -> io::Result<JoinHandle<()>>,
        pin: impl Fn(&ProcessorSet) + Clone + Send + 'static,
    ) {
        let locality = target.group;
        let affinity = self
            .hardware
            .all_processors()
            .to_builder()
            .filter(|processor| processor.id() == target.processor && locality.contains(processor))
            .take_all()
            .unwrap_or_else(|| panic!("no eligible processors for worker group {locality:?}"));
        group.start_workers_with(locality, &Arc::new(affinity), count, handles, spawn, pin);
    }

    /// Selects a route through the immutable bound policy without exposing its ownership slot.
    pub(crate) fn select_group(&self) -> WorkerGroupId {
        let policy = self
            .policy
            .as_deref()
            .expect("the bound policy remains owned until the last pool handle is destroyed");
        let Some(defer) = DeferredGroupAddedGuard::enter(&self.groups) else {
            return policy.select_group(&self.groups);
        };
        let group_id = catch_unwind(AssertUnwindSafe(|| policy.select_group(&self.groups)))
            .unwrap_or_else(|payload| self.runtime.propagate_selection_failure(payload));
        defer.finish();
        group_id
    }

    /// Publishes shutdown, contains queue cleanup and waits for all participating workers.
    ///
    /// This owns pool destruction cleanup; policy-owned operating-system threads may perform
    /// cleanup after leaving [`Worker::run()`][crate::worker_policy::Worker::run].
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn shutdown_and_wait_for_workers(&self) {
        self.runtime.stop_workers();

        self.runtime.drain_groups(|result| {
            if let Err(payload) = result {
                let handling_selected_failure = self.runtime.has_retained_selected_failure();
                self.runtime
                    .fail_task_cleanup(PanicFailures::new(payload), handling_selected_failure);
            }
        });
        self.runtime.wait_for_workers();

        self.runtime.drain_groups(|result| {
            if let Err(payload) = result {
                let handling_selected_failure = self.runtime.has_retained_selected_failure();
                self.runtime
                    .fail_task_cleanup(PanicFailures::new(payload), handling_selected_failure);
            }
        });
        // Restore the established cleanup contract: initializer destruction is contained and
        // poisons the pool. The guard still delivers `PoolStopped` and detaches hooks if other
        // shutdown state unwinds.
        let hooks = ShutdownHookRelease::new(&self.runtime);
        self.runtime.release_thread_init();
        drop(hooks);
    }
}

/// Delivers `PoolStopped` and releases registrations after worker participation ends.
struct ShutdownHookRelease<'a> {
    runtime: &'a PoolRuntime,
}

impl<'a> ShutdownHookRelease<'a> {
    fn new(runtime: &'a PoolRuntime) -> Self {
        Self { runtime }
    }
}

impl Drop for ShutdownHookRelease<'_> {
    fn drop(&mut self) {
        // `PoolStopped` is called user code. Its panic remains an infrastructure failure even
        // when shutdown itself is already unwinding from an incidental destructor.
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            self.runtime.notify_pool_stopped();
        })) {
            self.runtime.fail(PanicFailures::new(payload));
        }

        if thread::panicking() {
            // Incidental capture destruction follows Rust's natural double-panic behavior.
            self.runtime.release_hooks();
            return;
        }

        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            self.runtime.release_hooks();
        })) {
            self.runtime.fail_for_direct_propagation(payload).resume();
        }
    }
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        if let Some(policy) = self.policy.take()
            && let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(policy)))
        {
            self.runtime.fail(PanicFailures::new(payload));
        }
        self.runtime.release_thread_init();
        self.runtime.release_hooks();
    }
}

/// Stops runtime workers and waits for reservations to resolve or the runtime to be poisoned.
///
/// The final wait always waits for active participation to end; it does not join policy-owned
/// threads. Both binding panics and ordinary errors share this cleanup barrier.
// Worker cleanup cannot finish its participation and queue barriers if binding failure cleanup
// is removed, leaving the surrounding construction fixture blocked.
#[cfg_attr(test, mutants::skip)]
fn finish_failed_binding(runtime: &PoolRuntime) {
    runtime.stop_workers();
    runtime.end_worker_binding();
    runtime.wait_for_binding_workers();
    runtime.wait_for_workers();
}

/// Releases builder-owned initialization state and hooks before converting the selected failure.
///
/// Ref: docs/implementation/worker-lifecycle.md, "Affinity and failure coordination".
// Returning no error after a retained failure makes failed construction continue into waiters
// with no result boundary to propagate the retained payload.
#[cfg_attr(test, mutants::skip)]
fn runtime_build_error(runtime: &PoolRuntime) -> Option<BuildError> {
    runtime.release_thread_init();
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| runtime.release_hooks())) {
        runtime.fail_for_direct_propagation(payload).resume();
    }
    let failure = runtime.take_build_failure();
    failure.map(|failures| BuildError::from_panic(failures.into_primary()))
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Debug for PoolInner {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("pool_id", &self.pool_id)
            .field("pool_name", &self.runtime.pool_name())
            .field("policy_type", &self.policy_type)
            .finish_non_exhaustive()
    }
}

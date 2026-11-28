//! Shared pool ownership, policy binding and terminal cleanup.

use std::any::{Any, type_name};
use std::fmt::{Debug, Formatter, Result as FmtResult};
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::num::NonZero;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::thread::Result as ThreadResult;
#[cfg(test)]
use std::thread::{Builder, JoinHandle};

use many_cpus::{ProcessorSet, SystemHardware};
use tracing::error;

use crate::worker_policy::{BindContext, BoundPolicy, WorkerGroups, WorkerPolicyBinding};
use crate::{
    BuildError, PanicFailures, PoolRuntime, ThreadInit, extract_panic_message,
    validate_eager_processors,
};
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
    pub(crate) policy: Box<dyn BoundPolicy>,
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
        eager: Option<&ProcessorSet>,
    ) -> Result<Self, BuildError> {
        if let Some(processors) = eager
            && let Err(error) = validate_eager_processors(hardware, processors)
        {
            // Configuration destructors may panic. Dispose of their captured state before
            // allocating the fallible return value so that this incidental panic cannot
            // bypass normal destruction of the eager-hardware error during unwind.
            drop(thread_init);
            drop(policy);
            return Err(error.into());
        }
        let runtime = PoolRuntime::new(pool_id, pool_name, thread_init);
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
        runtime.end_worker_binding();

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
        runtime.wait_for_binding_workers();
        // Custom binding can return after a participating worker independently records
        // a failure. Construction must propagate that published failure rather than returning
        // an already-poisoned pool.
        if runtime.is_poisoned() {
            runtime.wait_for_workers();
            drop(policy);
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
            policy,
            policy_type,
            runtime,
        })
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn stop_admission(&self) {
        self.runtime.stop_admission();
    }

    #[cfg(test)]
    pub(crate) fn start_workers(
        self: &Arc<Self>,
        target: SubmissionTarget,
        count: NonZero<u32>,
        handles: &mut Vec<JoinHandle<()>>,
        spawn: impl FnMut(Builder, WorkerEntry) -> io::Result<JoinHandle<()>>,
        pin: impl Fn(&ProcessorSet) + Clone + Send + 'static,
    ) {
        let destination = target.group;
        let affinity = self
            .hardware
            .all_processors()
            .to_builder()
            .filter(|processor| {
                processor.id() == target.processor && destination.contains(processor)
            })
            .take_all()
            .unwrap_or_else(|| panic!("no eligible processors for worker group {destination:?}"));
        let group = self.groups.group(destination);
        group.start_workers_with(destination, &Arc::new(affinity), count, handles, spawn, pin);
    }

    /// Terminates admission, drains accepted work and propagates the selected primary failure.
    ///
    /// Ref: docs/implementation.md, "Task storage" and "Affinity and failure coordination".
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn poison(&self, failure: Box<dyn Any + Send>, cleanup: Option<PanicFailures>) -> ! {
        let mut failures = self.runtime.fail_for_submission(failure, cleanup);
        self.runtime.drain_groups(|result| {
            if let Some(cleanup) = cleanup_failure(result, &self.runtime) {
                failures.append(cleanup);
            }
        });
        failures.resume();
    }

    /// Publishes shutdown, contains queue cleanup and waits for all participating workers.
    ///
    /// This owns pool destruction cleanup; policy-owned operating-system threads may perform
    /// cleanup after leaving [`Worker::run()`][crate::worker_policy::Worker::run].
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn shutdown_and_wait_for_workers(&self) {
        self.runtime.stop_workers();

        let mut failures = self.runtime.take_failure();
        if let Some(retained) = &mut failures {
            report_cleanup_failure(retained);
        }
        self.runtime.drain_groups(|result| {
            if let Some(cleanup) = cleanup_failure(result, &self.runtime) {
                PanicFailures::accumulate(&mut failures, cleanup);
            }
        });
        self.runtime.wait_for_workers();

        if let Some(mut retained) = self.runtime.take_failure() {
            report_cleanup_failure(&mut retained);
            PanicFailures::accumulate(&mut failures, retained);
        }

        if let Some(failures) = failures {
            failures.resume();
        }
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
    runtime.wait_for_binding_workers();
    runtime.wait_for_workers();
}

/// Releases builder-owned initialization state before converting the selected primary failure.
///
/// Ref: docs/implementation.md, "Affinity and failure coordination".
// Returning no error after a retained failure makes failed construction continue into waiters
// with no result boundary to propagate the retained payload.
#[cfg_attr(test, mutants::skip)]
fn runtime_build_error(runtime: &PoolRuntime) -> Option<BuildError> {
    let failure = runtime.take_failure();
    runtime.release_thread_init();
    failure.map(|failures| BuildError::from_panic(failures.into_latest()))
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

/// Records each cleanup failure and continues the required terminal-state cleanup.
fn cleanup_failure(result: ThreadResult<()>, runtime: &PoolRuntime) -> Option<PanicFailures> {
    let payload = result.err()?;
    runtime.stop_admission();
    let mut failures = PanicFailures::new(payload);
    report_cleanup_failure(&mut failures);
    Some(failures)
}

/// Reports cleanup failures without letting a tracing panic bypass remaining cleanup.
// This function changes only emitted diagnostics; the dedicated tracing integration target covers
// the event that the library-only mutation boundary cannot observe.
#[cfg_attr(test, mutants::skip)]
fn report_cleanup_failure(failures: &mut PanicFailures) {
    let message = extract_panic_message(failures.latest());
    failures.record_diagnostic(|| {
        error!(message, "failure during worker pool cleanup");
    });
}

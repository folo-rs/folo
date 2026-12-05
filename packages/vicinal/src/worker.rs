//! Public participation handles for policy-owned worker threads.

use std::any::type_name;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use crate::PoolRuntime;
use crate::worker_policy::WorkerGroup;

/// Keeps a single-thread callback `Sync` while its `Worker` remains a movable reservation.
type WorkerUpdate = AssertUnwindSafe<Mutex<Box<dyn FnMut() + Send>>>;

/// A single-use reservation for one policy-owned worker thread.
///
/// [`WorkerGroup::add_worker`][crate::worker_policy::WorkerGroup::add_worker] reserves capacity
/// before the policy creates or selects a thread. Moving this value into the thread and calling
/// [`run`][Self::run] transfers that reservation into Vicinal's participation and shutdown
/// barriers. The policy retains ownership of thread creation and joining outside this API.
///
/// A worker reserved while [`WorkerPolicy::bind`][crate::worker_policy::WorkerPolicy::bind] runs
/// must be run or dropped before binding completes so construction can establish whether every
/// selected worker initialized. Dropping an unrun reservation cancels that binding-time target.
#[must_use = "reserved workers must be run or explicitly dropped"]
pub struct Worker {
    group: WorkerGroup,
    reservation: BindingReservation,
    update: Option<WorkerUpdate>,
}

impl Worker {
    pub(crate) fn new(group: WorkerGroup, runtime: Arc<PoolRuntime>, active: bool) -> Self {
        Self {
            group,
            reservation: BindingReservation::new(runtime, active),
            update: None,
        }
    }

    /// Runs a policy-owned state refresh before initialization and at update boundaries.
    ///
    /// The callback first runs when this worker enters [`run`][Self::run], before the pool's
    /// initialization callback. The policy calls [`WorkerGroup::enqueue_update`] after changing
    /// shared state to request another invocation before the worker starts another task.
    pub fn on_update(mut self, update: impl FnMut() + Send + 'static) -> Self {
        self.update = Some(AssertUnwindSafe(Mutex::new(Box::new(update))));
        self
    }

    /// Enters the pool's worker lifecycle on the current thread.
    ///
    /// The method blocks while this worker participates in task execution and returns when the
    /// worker leaves during shutdown or after an infrastructure failure. If configured through
    /// [`on_update`][Self::on_update], the initial policy callback runs on this thread before the
    /// pool's initialization callback. The policy must call this method at most once.
    pub fn run(self) {
        let Self {
            group,
            reservation,
            update,
        } = self;
        group.execute_worker(
            reservation,
            update.map(|update| {
                update
                    .0
                    .into_inner()
                    .expect("worker update callback has never been invoked before run")
            }),
        );
    }

    /// Lets readiness fixtures verify their wait precondition without starting the worker.
    #[cfg(test)]
    pub(crate) fn is_binding_pending(&self) -> bool {
        self.reservation.is_binding_pending()
    }
}

impl Debug for Worker {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct(type_name::<Self>())
            .field("group", &self.group)
            .field("binding_pending", &self.reservation.is_binding_pending())
            .field("has_update", &self.update.is_some())
            .finish_non_exhaustive()
    }
}

/// Owns one builder readiness target until a reserved worker initializes or is abandoned.
///
/// Pool binding can reserve workers that a custom policy later decides not to run.
/// Dropping this guard cancels that outstanding target, while initialization consumes it
/// without releasing an additional reservation.
pub(crate) struct BindingReservation {
    runtime: Option<Arc<PoolRuntime>>,
}

impl BindingReservation {
    fn new(runtime: Arc<PoolRuntime>, active: bool) -> Self {
        Self {
            runtime: if active { Some(runtime) } else { None },
        }
    }

    pub(crate) fn initialize(&mut self) {
        self.complete();
    }

    /// Consumes the same readiness target whether initialization finished or was abandoned.
    fn complete(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.complete_binding_worker();
        }
    }

    // This predicate also supplies the Debug field for an unrun reservation. Its observable role
    // is test instrumentation and human-readable diagnostics, not production control flow.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn is_binding_pending(&self) -> bool {
        self.runtime.is_some()
    }
}

impl Drop for BindingReservation {
    fn drop(&mut self) {
        self.complete();
    }
}

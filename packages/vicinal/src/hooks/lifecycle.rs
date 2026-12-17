//! Pool and worker lifecycle event types.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use crate::worker_policy::WorkerGroupId;

/// Pool and worker lifecycle transitions reported to [`PoolBuilder::on_lifecycle`](crate::PoolBuilder::on_lifecycle).
///
/// Pool-level transitions are eventually consistent across worker groups. Delivery of an event
/// does not mean every worker has already observed it; an already-queued task can still begin on
/// a worker that has not observed shutdown or poisoning yet.
///
/// Additional event variants may be added in future versions; match expressions should handle
/// unknown variants.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum LifecycleEvent<'a> {
    /// A worker group was registered with the pool.
    GroupAdded(GroupEvent<'a>),

    /// A worker thread finished initialization and is ready to execute tasks.
    WorkerJoined(WorkerEvent<'a>),

    /// A worker left group participation after reaching [`WorkerJoined`](Self::WorkerJoined).
    ///
    /// The event is emitted after the worker leaves group participation. This normally follows
    /// work-loop exit, but can happen earlier when `WorkerJoined` notification panics before the
    /// worker enters that loop.
    WorkerLeft(WorkerEvent<'a>),

    /// The pool is poisoned after an infrastructure failure.
    ///
    /// This notification does not imply that every worker group has already stopped task
    /// execution.
    PoolPoisoned(PoolEvent<'a>),

    /// All pool-tracked worker participation has ended and the pool has stopped.
    ///
    /// Emitted once participating workers leave [`Worker::run()`](crate::worker_policy::Worker::run).
    /// Does not wait for policy-owned operating-system threads to exit.
    PoolStopped(PoolEvent<'a>),
}

/// Metadata for a pool-scoped lifecycle event.
#[derive(Clone, Copy, Debug)]
pub struct PoolEvent<'a> {
    pool_name: &'a str,
}

impl<'a> PoolEvent<'a> {
    pub(crate) fn new(pool_name: &'a str) -> Self {
        Self { pool_name }
    }

    /// Name of the pool emitting this event.
    #[must_use]
    #[inline]
    pub fn pool_name(&self) -> &'a str {
        self.pool_name
    }
}

/// Metadata for a worker-group lifecycle event.
#[derive(Clone, Copy, Debug)]
pub struct GroupEvent<'a> {
    pool_name: &'a str,
    group_id: WorkerGroupId,
}

impl<'a> GroupEvent<'a> {
    pub(crate) fn new(pool_name: &'a str, group_id: WorkerGroupId) -> Self {
        Self {
            pool_name,
            group_id,
        }
    }

    /// Name of the pool emitting this event.
    #[must_use]
    #[inline]
    pub fn pool_name(&self) -> &'a str {
        self.pool_name
    }

    /// Identifier of the worker group involved in this event.
    #[must_use]
    #[inline]
    pub fn group_id(&self) -> WorkerGroupId {
        self.group_id
    }
}

/// Metadata for a worker-scoped lifecycle event.
#[derive(Clone, Copy, Debug)]
pub struct WorkerEvent<'a> {
    pool_name: &'a str,
    group_id: WorkerGroupId,
}

impl<'a> WorkerEvent<'a> {
    pub(crate) fn new(pool_name: &'a str, group_id: WorkerGroupId) -> Self {
        Self {
            pool_name,
            group_id,
        }
    }

    /// Name of the pool emitting this event.
    #[must_use]
    #[inline]
    pub fn pool_name(&self) -> &'a str {
        self.pool_name
    }

    /// Identifier of the worker group that owns this worker.
    #[must_use]
    #[inline]
    pub fn group_id(&self) -> WorkerGroupId {
        self.group_id
    }
}

/// Shared callback invoked for pool and worker lifecycle transitions.
///
/// Its captures need not be unwind-safe because Vicinal invokes the callback only at infrastructure
/// failure boundaries.
pub(crate) type LifecycleHook = AssertUnwindSafe<Arc<dyn Fn(LifecycleEvent<'_>) + Send + Sync>>;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(LifecycleEvent<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(PoolEvent<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(GroupEvent<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(WorkerEvent<'_>: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);

    #[test]
    fn event_pool_names_preserve_distinctive_names() {
        let pool_name = "alpha-pool";
        let runtime = crate::PoolRuntime::new(
            1,
            pool_name.to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let groups = crate::worker_groups::WorkerGroups::new(runtime);
        let group_id = groups.add("").id();

        assert_eq!(PoolEvent::new(pool_name).pool_name(), pool_name);
        assert_eq!(GroupEvent::new(pool_name, group_id).pool_name(), pool_name);
        assert_eq!(WorkerEvent::new(pool_name, group_id).pool_name(), pool_name);
    }
}

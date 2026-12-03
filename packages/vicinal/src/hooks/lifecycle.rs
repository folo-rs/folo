//! Pool and worker lifecycle event types.

use std::panic::AssertUnwindSafe;

use crate::worker_policy::WorkerGroupId;

/// Shared callback invoked for pool and worker lifecycle transitions.
///
/// The callback is only invoked behind [`contain_hook_panic`](crate::hooks::registry::contain_hook_panic),
/// so its captures do not need to be unwind-safe.
pub(crate) type LifecycleHook = AssertUnwindSafe<Box<dyn Fn(LifecycleEvent<'_>) + Send + Sync>>;

/// Pool and worker lifecycle transitions reported to [`PoolBuilder::on_lifecycle`](crate::PoolBuilder::on_lifecycle).
///
/// New variants may be added in future versions without a breaking change.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum LifecycleEvent<'a> {
    /// A worker group was registered with the pool.
    GroupAdded(GroupEvent<'a>),

    /// A worker thread finished initialization and is ready to execute tasks.
    WorkerReady(WorkerEvent<'a>),

    /// A worker thread is exiting after having reached [`WorkerReady`](Self::WorkerReady).
    WorkerLeaving(WorkerEvent<'a>),

    /// The pool transitioned from healthy to poisoned after an infrastructure failure.
    PoolPoisoned(PoolEvent<'a>),

    /// All workers have exited and the pool has stopped.
    PoolStopped(PoolEvent<'a>),
}

/// Metadata for a pool-scoped lifecycle event.
#[derive(Clone, Copy, Debug)]
pub struct PoolEvent<'a> {
    pool_name: &'a str,
}

impl<'a> PoolEvent<'a> {
    #[inline]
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
    #[inline]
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
    #[inline]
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(LifecycleEvent<'_>: Copy, Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(PoolEvent<'_>: Copy, Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(GroupEvent<'_>: Copy, Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(WorkerEvent<'_>: Copy, Send, Sync, UnwindSafe, RefUnwindSafe);
}

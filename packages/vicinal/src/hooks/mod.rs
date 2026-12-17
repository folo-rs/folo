//! Lifecycle hooks for observing pool, worker, and task transitions.
//!
//! Configure hooks on [`PoolBuilder`](crate::PoolBuilder) before building a pool.
//! Panics from called hook callbacks are infrastructure failures and poison the pool through the
//! invoking lifecycle boundary. Capture destruction follows its cleanup boundary rather than
//! being treated as a callback invocation.

mod lifecycle;
mod observer;
mod registry;
mod task;

pub(crate) use lifecycle::LifecycleHook;
pub use lifecycle::{GroupEvent, LifecycleEvent, PoolEvent, WorkerEvent};
#[cfg(test)]
pub(crate) use observer::erase_observer_for_test;
pub(crate) use observer::{
    ErasedTaskObserverHandle, TaskAllocation, TaskObserverFactory, TaskObserverHook,
    TypedTaskObserverFactory,
};
pub use observer::{TaskCompletion, TaskObserver};
pub(crate) use registry::{PoolHooks, PoolHooksConfig, RetainedLifecycleHook};
pub use task::{TaskInfo, TaskPriority};

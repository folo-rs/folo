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
pub(crate) use observer::{
    InlineTaskObserver, NoTaskObserver, TaskExecutionObserver, TaskObserverPanic,
    wrap_observer_panic,
};
pub use observer::{TaskObserver, TaskObserverEnd};
pub(crate) use registry::{
    PoolHooks, PoolHooksConfig, RetainedLifecycleHook, RetainedTaskHook, TaskHookConfig,
    TaskHookPanic, TaskHookSnapshot,
};
pub(crate) use task::TaskHook;
pub use task::{TaskEvent, TaskEvents, TaskInfo, TaskKind, TaskOutcome, TaskPriority};

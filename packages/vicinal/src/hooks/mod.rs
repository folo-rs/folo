//! Lifecycle hooks for observing pool, worker, and task transitions.
//!
//! Configure hooks on [`PoolBuilder`](crate::PoolBuilder) before building a pool.
//! Hook failures are infrastructure failures. Callback and capture-destructor panics poison the
//! pool through the invoking lifecycle boundary. A second panic during unwinding follows Rust's
//! normal double-panic behavior; Vicinal does not suppress it.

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

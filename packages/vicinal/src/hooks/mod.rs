//! Lifecycle hooks for observing pool, worker, and task transitions.
//!
//! Configure hooks on [`PoolBuilder`](crate::PoolBuilder) before building a pool.
//! Hooks are purely observational: a hook panic that reaches Vicinal's containment
//! boundary is logged via [`tracing`] and discarded without poisoning the pool or
//! altering task outcomes. A second panic during unwinding follows Rust's normal
//! double-panic behavior; Vicinal does not suppress it.

mod lifecycle;
mod observer;
mod registry;
mod task;

pub(crate) use lifecycle::LifecycleHook;
pub use lifecycle::{GroupEvent, LifecycleEvent, PoolEvent, WorkerEvent};
pub(crate) use observer::{InlineTaskObserver, NoTaskObserver, TaskExecutionObserver};
pub use observer::{TaskObserver, TaskObserverEnd};
pub(crate) use registry::{
    PoolHooks, PoolHooksConfig, RetainedLifecycleHook, RetainedTaskHook, TaskHookConfig,
    TaskHookSnapshot, contain_hook_panic,
};
pub(crate) use task::TaskHook;
pub use task::{TaskEvent, TaskEvents, TaskInfo, TaskKind, TaskOutcome, TaskPriority};

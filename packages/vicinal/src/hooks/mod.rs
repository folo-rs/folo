//! Lifecycle hooks for observing pool, worker, and task transitions.
//!
//! Configure hooks on [`PoolBuilder`](crate::PoolBuilder) before building a pool.
//! Hooks are purely observational: any panic raised by a hook callback is caught,
//! logged via [`tracing`], and discarded without poisoning the pool or altering
//! task outcomes.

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
    contain_hook_panic, invoke_retained_task_cancelled,
};
pub(crate) use task::TaskHook;
pub use task::{TaskEvent, TaskEvents, TaskInfo, TaskKind, TaskOutcome, TaskPriority};

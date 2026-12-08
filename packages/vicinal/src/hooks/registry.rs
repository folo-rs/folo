//! Hook storage, fast-path dispatch, and callback release.

use std::any::type_name;
use std::fmt::{self, Debug, Formatter};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::hooks::{
    GroupEvent, LifecycleEvent, LifecycleHook, PoolEvent, TaskObserverHook, WorkerEvent,
};
use crate::worker_policy::WorkerGroupId;

/// Shared runtime hook registry.
pub(crate) struct PoolHooks {
    has_lifecycle: AtomicBool,
    lifecycle: Mutex<Option<LifecycleHook>>,
    has_task: AtomicBool,
    task: Mutex<Option<TaskObserverHook>>,
    stopped_notified: AtomicBool,
}

impl PoolHooks {
    pub(crate) fn new(config: PoolHooksConfig) -> Self {
        Self {
            has_lifecycle: AtomicBool::new(config.lifecycle.is_some()),
            lifecycle: Mutex::new(config.lifecycle),
            has_task: AtomicBool::new(config.task.is_some()),
            task: Mutex::new(config.task),
            stopped_notified: AtomicBool::new(false),
        }
    }

    pub(crate) fn has_lifecycle(&self) -> bool {
        // The registration is fixed until release; the mutex synchronizes retained readers.
        self.has_lifecycle.load(Ordering::Relaxed)
    }

    pub(crate) fn has_task_hook(&self) -> bool {
        // The registration is fixed until release; the mutex synchronizes retained readers.
        self.has_task.load(Ordering::Relaxed)
    }

    pub(crate) fn retain_task_hook(&self) -> Option<TaskObserverHook> {
        if !self.has_task_hook() {
            return None;
        }
        let task = self
            .task
            .lock()
            .expect("task hook slot is not poisoned by user code");
        task.as_ref()
            .map(|task| AssertUnwindSafe(Arc::clone(&task.0)))
    }

    pub(crate) fn retain_lifecycle_hook<'a>(
        &self,
        pool_name: &'a str,
    ) -> Option<RetainedLifecycleHook<'a>> {
        if !self.has_lifecycle() {
            return None;
        }
        let lifecycle = self
            .lifecycle
            .lock()
            .expect("lifecycle hook slot is not poisoned by user code");
        lifecycle.as_ref().map(|hook| RetainedLifecycleHook {
            hook: Some(AssertUnwindSafe(Arc::clone(&hook.0))),
            pool_name,
        })
    }

    pub(crate) fn notify_worker_joined(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::WorkerJoined(WorkerEvent::new(pool_name, group_id))
        });
    }

    pub(crate) fn notify_worker_left(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::WorkerLeft(WorkerEvent::new(pool_name, group_id))
        });
    }

    pub(crate) fn notify_pool_stopped(&self, pool_name: &str) {
        // Relaxed ordering is sufficient because this only deduplicates one shutdown sequence.
        if self.stopped_notified.swap(true, Ordering::Relaxed) {
            return;
        }
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::PoolStopped(PoolEvent::new(pool_name))
        });
    }

    pub(crate) fn release(&self, _pool_name: &str) {
        self.has_lifecycle.store(false, Ordering::Relaxed);
        self.has_task.store(false, Ordering::Relaxed);
        let lifecycle = take_slot(&self.lifecycle);
        let task = take_slot(&self.task);
        drop(lifecycle);
        drop(task);
    }

    fn notify_lifecycle<'a>(
        &self,
        pool_name: &'a str,
        build_event: impl FnOnce() -> LifecycleEvent<'a>,
    ) {
        if let Some(hook) = self.retain_lifecycle_hook(pool_name) {
            hook.notify(build_event);
        }
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Debug for PoolHooks {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("has_lifecycle", &self.has_lifecycle.load(Ordering::Relaxed))
            .field("has_task", &self.has_task.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Unbuilt hook configuration collected on [`PoolBuilder`](crate::PoolBuilder).
#[derive(Default)]
pub(crate) struct PoolHooksConfig {
    pub(crate) lifecycle: Option<LifecycleHook>,
    pub(crate) task: Option<TaskObserverHook>,
}

/// Keeps a lifecycle hook available until failure publication completes.
pub(crate) struct RetainedLifecycleHook<'a> {
    hook: Option<LifecycleHook>,
    pool_name: &'a str,
}

impl RetainedLifecycleHook<'_> {
    pub(crate) fn notify_group_added(&self, group_id: WorkerGroupId) {
        let pool_name = self.pool_name;
        self.notify(|| LifecycleEvent::GroupAdded(GroupEvent::new(pool_name, group_id)));
    }

    pub(crate) fn notify_pool_poisoned(&self) {
        let pool_name = self.pool_name;
        self.notify(|| LifecycleEvent::PoolPoisoned(PoolEvent::new(pool_name)));
    }

    fn notify<'a>(&self, build_event: impl FnOnce() -> LifecycleEvent<'a>) {
        if let Some(hook) = self.hook.as_ref() {
            (hook.0)(build_event());
        }
    }

    pub(crate) fn release(mut self) -> Option<Box<dyn std::any::Any + Send>> {
        let hook = self.hook.take()?;
        catch_unwind(AssertUnwindSafe(|| drop(hook))).err()
    }
}

impl Drop for RetainedLifecycleHook<'_> {
    fn drop(&mut self) {
        if let Some(hook) = self.hook.take() {
            drop(hook);
        }
    }
}

fn take_slot<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

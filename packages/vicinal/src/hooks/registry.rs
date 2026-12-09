//! Hook storage, fast-path dispatch, and callback release.

use std::any::type_name;
use std::fmt::{self, Debug, Formatter};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::NEVER_POISONED;
use crate::hooks::{
    GroupEvent, LifecycleEvent, LifecycleHook, PoolEvent, TaskObserverHook, WorkerEvent,
};
use crate::worker_policy::WorkerGroupId;

/// Shared runtime hook registry.
pub(crate) struct PoolHooks {
    has_lifecycle: AtomicBool,
    lifecycle: Mutex<Option<LifecycleHook>>,
    stopped_notified: AtomicBool,
}

impl PoolHooks {
    pub(crate) fn new(config: PoolHooksConfig) -> Self {
        Self {
            has_lifecycle: AtomicBool::new(config.lifecycle.is_some()),
            lifecycle: Mutex::new(config.lifecycle),
            stopped_notified: AtomicBool::new(false),
        }
    }

    pub(crate) fn has_lifecycle(&self) -> bool {
        // The registration is fixed until release; the mutex synchronizes retained readers.
        self.has_lifecycle.load(Ordering::Relaxed)
    }

    pub(crate) fn retain_lifecycle_hook(&self) -> Option<RetainedLifecycleHook> {
        if !self.has_lifecycle() {
            return None;
        }
        let lifecycle = self.lifecycle.lock().expect(NEVER_POISONED);
        lifecycle.as_ref().map(|hook| RetainedLifecycleHook {
            hook: AssertUnwindSafe(Arc::clone(&hook.0)),
        })
    }

    pub(crate) fn notify_worker_joined(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(|| {
            LifecycleEvent::WorkerJoined(WorkerEvent::new(pool_name, group_id))
        });
    }

    pub(crate) fn notify_worker_left(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(|| LifecycleEvent::WorkerLeft(WorkerEvent::new(pool_name, group_id)));
    }

    pub(crate) fn notify_pool_stopped(&self, pool_name: &str) {
        // Relaxed ordering is sufficient because this only deduplicates one shutdown sequence.
        if self.stopped_notified.swap(true, Ordering::Relaxed) {
            return;
        }
        self.notify_lifecycle(|| LifecycleEvent::PoolStopped(PoolEvent::new(pool_name)));
    }

    pub(crate) fn release(&self, _pool_name: &str) {
        self.has_lifecycle.store(false, Ordering::Relaxed);
        let lifecycle = self.lifecycle.lock().expect(NEVER_POISONED).take();
        drop(lifecycle);
    }

    fn notify_lifecycle<'a>(&self, build_event: impl FnOnce() -> LifecycleEvent<'a>) {
        if let Some(hook) = self.retain_lifecycle_hook() {
            hook.notify(build_event);
        }
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Debug for PoolHooks {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("has_lifecycle", &self.has_lifecycle.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Unbuilt hook configuration collected on [`PoolBuilder`](crate::PoolBuilder).
#[derive(Default)]
pub(crate) struct PoolHooksConfig {
    pub(crate) lifecycle: Option<LifecycleHook>,
    pub(crate) task: Option<TaskObserverHook>,
}

/// Keeps a lifecycle hook available across deferred or terminal notification delivery.
pub(crate) struct RetainedLifecycleHook {
    hook: LifecycleHook,
}

impl RetainedLifecycleHook {
    pub(crate) fn notify_group_added(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify(|| LifecycleEvent::GroupAdded(GroupEvent::new(pool_name, group_id)));
    }

    pub(crate) fn notify_pool_poisoned(&self, pool_name: &str) {
        self.notify(|| LifecycleEvent::PoolPoisoned(PoolEvent::new(pool_name)));
    }

    fn notify<'a>(&self, build_event: impl FnOnce() -> LifecycleEvent<'a>) {
        (self.hook.0)(build_event());
    }
}

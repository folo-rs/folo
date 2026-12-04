//! Hook storage, fast-path dispatch, panic containment, and callback release.

use std::any::type_name;
use std::fmt::{self, Debug, Formatter};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tracing::error;

use crate::hooks::{
    ErasedTaskObserver, GroupEvent, LifecycleEvent, LifecycleHook, PoolEvent, TaskEvent,
    TaskEvents, TaskHook, TaskInfo, TaskKind, TaskObserverFactory, TaskOutcome, TaskPriority,
    TaskSubmission, WorkerEvent,
};
use crate::pool_inner::POOL_LOG_TARGET;
use crate::task_panic::{PanicFailures, extract_panic_message};
use crate::worker_policy::WorkerGroupId;

/// Paired per-task hook callback and non-empty event mask collected on [`PoolBuilder`](crate::PoolBuilder).
pub(crate) struct TaskHookConfig {
    pub(crate) events: TaskEvents,
    callback: TaskHook,
}

impl TaskHookConfig {
    /// Returns `None` when `events` is empty so builder configuration cannot represent
    /// partial task-hook state.
    pub(crate) fn new(events: TaskEvents, callback: TaskHook) -> Option<Self> {
        if events.is_empty() {
            None
        } else {
            Some(Self { events, callback })
        }
    }
}

/// Unbuilt hook configuration collected on [`PoolBuilder`](crate::PoolBuilder).
///
/// Transferred into [`PoolHooks`] when constructing [`PoolRuntime`](crate::pool_runtime::PoolRuntime).
#[derive(Default)]
pub(crate) struct PoolHooksConfig {
    pub(crate) lifecycle: Option<LifecycleHook>,
    pub(crate) task: Option<TaskHookConfig>,
    pub(crate) observer_factory: Option<TaskObserverFactory>,
}

/// Retained task hook handle whose destructor contains panics on every exit path.
///
/// Ensures that if pool shutdown detaches the registry while a submitting thread still holds
/// this handle, dropping the last callback reference on rejection or early error return cannot
/// escape containment and poison the pool.
pub(crate) struct RetainedTaskHook<'a> {
    hook: Option<TaskHook>,
    pool_name: &'a str,
}

impl RetainedTaskHook<'_> {
    /// Emits `TaskEvent::Admitted` using this retained handle and drops it behind containment.
    pub(crate) fn notify_admitted(
        mut self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        if let Some(hook) = self.hook.take() {
            invoke_task_hook(hook, self.pool_name, || TaskEvent::Admitted {
                task: TaskInfo::new(self.pool_name, group_id, priority, kind),
            });
        }
    }
}

impl Drop for RetainedTaskHook<'_> {
    fn drop(&mut self) {
        if let Some(hook) = self.hook.take() {
            contain_hook_panic(self.pool_name, "drop task hook", || drop(hook));
        }
    }
}

/// Retained lifecycle hook handle whose destructor contains panics on every exit path.
///
/// Allows `PoolRuntime::fail` and `PoolRuntime::fail_for_submission` to reserve delivery of
/// `LifecycleEvent::PoolPoisoned` before publishing poison and running cleanup that may race
/// with or reentrantly trigger pool shutdown and hook detachment.
pub(crate) struct RetainedLifecycleHook<'a> {
    hook: Option<LifecycleHook>,
    pool_name: &'a str,
}

impl RetainedLifecycleHook<'_> {
    /// Emits `LifecycleEvent::PoolPoisoned` using this retained handle and drops it behind
    /// containment.
    pub(crate) fn notify_pool_poisoned(mut self) {
        if let Some(hook) = self.hook.take() {
            contain_hook_panic(self.pool_name, "on_lifecycle", || {
                (hook.0)(LifecycleEvent::PoolPoisoned(PoolEvent::new(self.pool_name)));
            });
            contain_hook_panic(self.pool_name, "drop lifecycle hook", || drop(hook));
        }
    }
}

impl Drop for RetainedLifecycleHook<'_> {
    fn drop(&mut self) {
        if let Some(hook) = self.hook.take() {
            contain_hook_panic(self.pool_name, "drop lifecycle hook", || drop(hook));
        }
    }
}

/// Shared runtime hook registry owned by [`PoolRuntime`](crate::pool_runtime::PoolRuntime).
///
/// Stores `Arc`-backed callback slots behind short-lived mutexes alongside lock-free
/// presence flags so turning off task observation adds no per-task allocation, registry lock
/// acquisition, or observer wrapper to ordinary submission. After the pool stops,
/// [`release`](Self::release) detaches the callback slots so idle
/// [`Scheduler`](crate::Scheduler) handles do not keep registered hooks alive.
pub(crate) struct PoolHooks {
    // Fast-path flag indicating whether `lifecycle` is currently populated. Updated on
    // construction and cleared when hooks are released after shutdown.
    has_lifecycle: AtomicBool,

    // Guards the `LifecycleHook` slot only long enough to clone the handle or take it
    // during shutdown release. The callback itself is never invoked while holding this lock.
    lifecycle: Mutex<Option<LifecycleHook>>,

    // Fast-path bitmask of subscribed `TaskEvents`. Zero when no task hook is configured or
    // after shutdown release, allowing unhooked submissions to skip all task-hook overhead.
    task_event_mask: AtomicU8,

    // Guards the `TaskHook` slot only long enough to clone or take it during shutdown.
    task: Mutex<Option<TaskHook>>,

    // Fast-path flag indicating whether `observer_factory` is currently populated.
    has_observer_factory: AtomicBool,

    // Guards the `TaskObserverFactory` slot only long enough to clone or take it on stop.
    observer_factory: Mutex<Option<TaskObserverFactory>>,

    // Ensures `PoolStopped` is emitted at most once even if `Pool::drop` retries shutdown
    // cleanup after a panic.
    stopped_notified: AtomicBool,
}

impl PoolHooks {
    pub(crate) fn new(config: PoolHooksConfig) -> Self {
        let has_lifecycle = config.lifecycle.is_some();
        let (task_mask, task) = match config.task {
            Some(task_config) => (task_config.events.bits(), Some(task_config.callback)),
            None => (0, None),
        };
        let has_observer_factory = config.observer_factory.is_some();
        Self {
            has_lifecycle: AtomicBool::new(has_lifecycle),
            lifecycle: Mutex::new(config.lifecycle),
            task_event_mask: AtomicU8::new(task_mask),
            task: Mutex::new(task),
            has_observer_factory: AtomicBool::new(has_observer_factory),
            observer_factory: Mutex::new(config.observer_factory),
            stopped_notified: AtomicBool::new(false),
        }
    }

    /// Returns whether a lifecycle callback is currently registered.
    pub(crate) fn has_lifecycle(&self) -> bool {
        // Relaxed suffices: hooks are fixed at construction and cleared on shutdown release.
        self.has_lifecycle.load(Ordering::Relaxed)
    }

    /// Invokes the configured task observer factory.
    ///
    /// Returns `None` if no factory is installed, if the factory opts out for this submission,
    /// or if the factory panics.
    pub(crate) fn create_task_observer(
        &self,
        pool_name: &str,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) -> Option<Box<dyn ErasedTaskObserver>> {
        // Fast path: skip locking when no observer factory is configured or after shutdown.
        // Relaxed is sufficient because the factory is installed before the registry is shared,
        // this flag is only a hint for the negative fast path, and the mutex-protected
        // `observer_factory` slot is always checked before cloning the callback.
        if !self.has_observer_factory.load(Ordering::Relaxed) {
            return None;
        }
        let factory = {
            let guard = self
                .observer_factory
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .map(|factory| AssertUnwindSafe(Arc::clone(&factory.0)))
        }?;
        // Keep the Arc outside the invocation boundary so a panicking capture destructor on
        // the last reference cannot double-panic during unwind or discard a returned observer.
        let observer = contain_hook_panic(pool_name, "observe_tasks", || {
            (factory.0)(TaskSubmission::new(pool_name, group_id, priority, kind))
        })
        .flatten();
        contain_hook_panic(pool_name, "drop task observer factory", || {
            drop(factory);
        });
        observer
    }

    /// Returns the currently active [`TaskEvents`] mask.
    pub(crate) fn task_event_mask(&self) -> TaskEvents {
        // Relaxed is sufficient: mask is fixed at construction and cleared on shutdown release,
        // where the task mutex synchronizes any concurrent reader that observed non-zero bits.
        TaskEvents::from_bits(self.task_event_mask.load(Ordering::Relaxed))
    }

    /// Clones the subscribed task hook if `TaskEvents::ADMITTED` is currently enabled.
    ///
    /// Callers retain this handle before queue admission so an accepted task still delivers
    /// `TaskEvent::Admitted` even if pool shutdown detaches the registry before the submitter
    /// resumes after enqueueing.
    pub(crate) fn retain_admitted_task_hook<'a>(
        &self,
        pool_name: &'a str,
    ) -> Option<RetainedTaskHook<'a>> {
        self.clone_task_hook(TaskEvents::ADMITTED)
            .map(|hook| RetainedTaskHook {
                hook: Some(hook),
                pool_name,
            })
    }

    /// Clones the subscribed task hook if `TaskEvents::CANCELLED` is currently enabled.
    ///
    /// Stored on `ObservedTask` before queue admission so an admitted task that is later
    /// cancelled during submission-failure cleanup still delivers `TaskEvent::Cancelled` even
    /// if concurrent pool shutdown detaches the registry while a stateful observer is running.
    pub(crate) fn retain_cancelled_task_hook(&self) -> Option<TaskHook> {
        self.clone_task_hook(TaskEvents::CANCELLED)
    }

    /// Clones the lifecycle hook if one is currently installed.
    ///
    /// Used by infrastructure-failure publication to preserve `PoolPoisoned` delivery across
    /// concurrent or reentrant pool shutdown.
    pub(crate) fn retain_lifecycle_hook<'a>(
        &self,
        pool_name: &'a str,
    ) -> Option<RetainedLifecycleHook<'a>> {
        if !self.has_lifecycle.load(Ordering::Relaxed) {
            return None;
        }
        let guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().map(|hook| RetainedLifecycleHook {
            hook: Some(AssertUnwindSafe(Arc::clone(&hook.0))),
            pool_name,
        })
    }

    /// Emits `TaskEvent::Started` if subscribed.
    pub(crate) fn notify_task_started(
        &self,
        pool_name: &str,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        self.notify_task(TaskEvents::STARTED, pool_name, || TaskEvent::Started {
            task: TaskInfo::new(pool_name, group_id, priority, kind),
            worker: WorkerEvent::new(pool_name, group_id),
        });
    }

    /// Emits `TaskEvent::Finished` if subscribed.
    pub(crate) fn notify_task_finished(
        &self,
        pool_name: &str,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
        outcome: TaskOutcome,
    ) {
        self.notify_task(TaskEvents::FINISHED, pool_name, || TaskEvent::Finished {
            task: TaskInfo::new(pool_name, group_id, priority, kind),
            worker: WorkerEvent::new(pool_name, group_id),
            outcome,
        });
    }

    /// Emits `TaskEvent::Cancelled` if subscribed.
    pub(crate) fn notify_task_cancelled(
        &self,
        pool_name: &str,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        self.notify_task(TaskEvents::CANCELLED, pool_name, || TaskEvent::Cancelled {
            task: TaskInfo::new(pool_name, group_id, priority, kind),
        });
    }

    /// Emits `LifecycleEvent::GroupAdded` if a lifecycle hook is installed.
    pub(crate) fn notify_group_added(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::GroupAdded(GroupEvent::new(pool_name, group_id))
        });
    }

    /// Emits `LifecycleEvent::WorkerReady` if a lifecycle hook is installed.
    pub(crate) fn notify_worker_ready(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::WorkerReady(WorkerEvent::new(pool_name, group_id))
        });
    }

    /// Emits `LifecycleEvent::WorkerLeaving` if a lifecycle hook is installed.
    pub(crate) fn notify_worker_leaving(&self, pool_name: &str, group_id: WorkerGroupId) {
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::WorkerLeaving(WorkerEvent::new(pool_name, group_id))
        });
    }

    /// Emits `LifecycleEvent::PoolStopped` at most once if a lifecycle hook is installed.
    pub(crate) fn notify_pool_stopped(&self, pool_name: &str) {
        // Relaxed is sufficient for deduplication: shutdown calls this only after pool-tracked
        // worker participation has ended (all participating workers have left `Worker::run()`).
        if self.stopped_notified.swap(true, Ordering::Relaxed) {
            return;
        }
        self.notify_lifecycle(pool_name, || {
            LifecycleEvent::PoolStopped(PoolEvent::new(pool_name))
        });
    }

    /// Detaches all stored hook callbacks so idle handles do not keep captures alive after stop.
    ///
    /// Called after `PoolStopped` has been emitted or when pool construction fails.
    /// Any panic raised by dropping a hook callback is contained and logged.
    pub(crate) fn release(&self, pool_name: &str) {
        // Relaxed suffices because the mutexes synchronize any concurrent reader that saw the
        // non-empty flag before this store.
        self.has_lifecycle.store(false, Ordering::Relaxed);
        self.task_event_mask.store(0, Ordering::Relaxed);
        self.has_observer_factory.store(false, Ordering::Relaxed);

        release_slot(&self.lifecycle, pool_name, "drop lifecycle hook");
        release_slot(&self.task, pool_name, "drop task hook");
        release_slot(
            &self.observer_factory,
            pool_name,
            "drop task observer factory",
        );
    }

    /// Clones the task hook if `flag` is currently enabled in the subscription mask.
    fn clone_task_hook(&self, flag: TaskEvents) -> Option<TaskHook> {
        if !self.task_event_mask().contains(flag) {
            return None;
        }
        let guard = self.task.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .map(|hook| AssertUnwindSafe(Arc::clone(&hook.0)))
    }

    /// Shared dispatcher for per-task hooks.
    ///
    /// Filters by the subscribed `TaskEvents` mask, clones the callback while holding only its
    /// slot lock, drops the guard before constructing the event lazily, and invokes the callback
    /// unlocked inside a panic boundary while releasing its `Arc` in a separate boundary.
    fn notify_task<'a>(
        &self,
        flag: TaskEvents,
        pool_name: &'a str,
        build_event: impl FnOnce() -> TaskEvent<'a>,
    ) {
        if let Some(hook) = self.clone_task_hook(flag) {
            invoke_task_hook(hook, pool_name, build_event);
        }
    }

    /// Shared dispatcher for pool and worker lifecycle hooks.
    ///
    /// Filters by lifecycle callback presence, clones the callback while holding only its slot
    /// lock, drops the guard before constructing the event lazily, and invokes the callback
    /// unlocked inside a panic boundary while releasing its `Arc` in a separate boundary.
    fn notify_lifecycle<'a>(
        &self,
        pool_name: &'a str,
        build_event: impl FnOnce() -> LifecycleEvent<'a>,
    ) {
        // Fast path: skip locking when no lifecycle hook is configured or after shutdown release.
        // Relaxed is safe because the hook is installed before any worker or caller can observe
        // the runtime, and `release` synchronizes through the mutex.
        if !self.has_lifecycle.load(Ordering::Relaxed) {
            return;
        }
        let hook = {
            let guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .map(|hook| AssertUnwindSafe(Arc::clone(&hook.0)))
        };
        if let Some(hook) = hook {
            contain_hook_panic(pool_name, "on_lifecycle", || {
                (hook.0)(build_event());
            });
            contain_hook_panic(pool_name, "drop lifecycle hook", || {
                drop(hook);
            });
        }
    }
}

/// Detaches one callback slot under its lock and drops any detached handle outside the lock
/// inside a panic boundary.
fn release_slot<T>(slot: &Mutex<Option<T>>, pool_name: &str, hook_kind: &str) {
    let detached = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(detached) = detached {
        contain_hook_panic(pool_name, hook_kind, || drop(detached));
    }
}

/// Invokes a retained task hook for `TaskEvent::Cancelled` and drops it in a separate boundary.
pub(crate) fn invoke_retained_task_cancelled(
    hook: TaskHook,
    pool_name: &str,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    kind: TaskKind,
) {
    invoke_task_hook(hook, pool_name, || TaskEvent::Cancelled {
        task: TaskInfo::new(pool_name, group_id, priority, kind),
    });
}

/// Invokes a cloned task hook and releases its `Arc` in separate panic boundaries.
fn invoke_task_hook<'a>(
    hook: TaskHook,
    pool_name: &'a str,
    build_event: impl FnOnce() -> TaskEvent<'a>,
) {
    contain_hook_panic(pool_name, "on_task", || {
        (hook.0)(build_event());
    });
    contain_hook_panic(pool_name, "drop task hook", || {
        drop(hook);
    });
}

#[cfg_attr(coverage_nightly, coverage(off))]
impl Debug for PoolHooks {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("has_lifecycle", &self.has_lifecycle.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Runs a user-supplied hook callback behind a panic boundary, logging and discarding any panic.
///
/// Hook failures are strictly observational: they must never unwind into pool coordination,
/// poison the pool, or alter task outcomes.
pub(crate) fn contain_hook_panic<R>(
    pool_name: &str,
    hook_kind: &str,
    callback: impl FnOnce() -> R,
) -> Option<R> {
    match catch_unwind(AssertUnwindSafe(callback)) {
        Ok(value) => Some(value),
        Err(payload) => {
            let mut failures = PanicFailures::new(payload);
            let message = extract_panic_message(failures.primary());
            failures.record_diagnostic(|| {
                error!(
                    target: POOL_LOG_TARGET,
                    pool_name,
                    hook_kind,
                    message,
                    "pool hook panicked; ignoring failure"
                );
            });
            drop(failures);
            None
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    /// Exercises concurrent hook dispatch and `release()` across threads under `--lib` Miri runs.
    #[test]
    fn concurrent_dispatch_and_release_synchronize_cleanly() {
        let lifecycle_calls = Arc::new(AtomicUsize::new(0));
        let task_calls = Arc::new(AtomicUsize::new(0));
        let config = PoolHooksConfig {
            lifecycle: Some(AssertUnwindSafe(Arc::new({
                let lifecycle_calls = Arc::clone(&lifecycle_calls);
                move |_| {
                    lifecycle_calls.fetch_add(1, Ordering::Relaxed);
                }
            }))),
            task: TaskHookConfig::new(
                TaskEvents::ADMITTED,
                AssertUnwindSafe(Arc::new({
                    let task_calls = Arc::clone(&task_calls);
                    move |_| {
                        task_calls.fetch_add(1, Ordering::Relaxed);
                    }
                })),
            ),
            observer_factory: None,
        };
        let hooks = Arc::new(PoolHooks::new(config));

        // Deterministic pre-release observation establishes that both callbacks are active before
        // racing with `release()`.
        hooks
            .retain_lifecycle_hook("test")
            .expect("lifecycle hook is installed before release")
            .notify_pool_poisoned();
        assert_eq!(lifecycle_calls.load(Ordering::Relaxed), 1);

        let runtime =
            crate::PoolRuntime::new(0, "test".to_owned(), None, PoolHooksConfig::default());
        let groups = crate::worker_policy::WorkerGroups::new(runtime);
        let group_id = groups.add("test").id();

        hooks
            .retain_admitted_task_hook("test")
            .expect("task hook is installed before release")
            .notify_admitted(group_id, TaskPriority::Regular, TaskKind::Joined);
        assert_eq!(task_calls.load(Ordering::Relaxed), 1);

        let dispatcher = thread::spawn({
            let hooks = Arc::clone(&hooks);
            move || {
                for _ in 0..4 {
                    if let Some(hook) = hooks.retain_lifecycle_hook("test") {
                        hook.notify_pool_poisoned();
                    }
                    if let Some(hook) = hooks.retain_admitted_task_hook("test") {
                        hook.notify_admitted(group_id, TaskPriority::Regular, TaskKind::Joined);
                    }
                }
            }
        });
        hooks.release("test");
        dispatcher.join().unwrap();

        let lifecycle_after_release = lifecycle_calls.load(Ordering::Relaxed);
        let task_after_release = task_calls.load(Ordering::Relaxed);
        assert!((1..=5).contains(&lifecycle_after_release));
        assert!((1..=5).contains(&task_after_release));
        assert!(hooks.task_event_mask().is_empty());
        assert!(hooks.retain_lifecycle_hook("test").is_none());
        assert!(hooks.retain_admitted_task_hook("test").is_none());
        assert_eq!(
            lifecycle_calls.load(Ordering::Relaxed),
            lifecycle_after_release
        );
        assert_eq!(task_calls.load(Ordering::Relaxed), task_after_release);
    }
}

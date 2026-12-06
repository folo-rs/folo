//! Hook storage, fast-path dispatch, infrastructure failure routing, and callback release.

use std::any::type_name;
use std::fmt::{self, Debug, Formatter};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::hooks::{
    GroupEvent, LifecycleEvent, LifecycleHook, PoolEvent, TaskEvent, TaskEvents, TaskHook,
    TaskInfo, TaskKind, TaskOutcome, TaskPriority, WorkerEvent,
};
use crate::worker_policy::WorkerGroupId;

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
        Self {
            has_lifecycle: AtomicBool::new(has_lifecycle),
            lifecycle: Mutex::new(config.lifecycle),
            task_event_mask: AtomicU8::new(task_mask),
            task: Mutex::new(task),
            stopped_notified: AtomicBool::new(false),
        }
    }

    /// Returns whether a lifecycle callback is currently registered.
    pub(crate) fn has_lifecycle(&self) -> bool {
        // Relaxed suffices: hooks are fixed at construction and cleared on shutdown release.
        self.has_lifecycle.load(Ordering::Relaxed)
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

    /// Captures the task hook and event mask for worker-side task transitions.
    ///
    /// `ObservedTask` retains one cloned `Arc` from this snapshot through execution or
    /// cancellation, so worker dispatch does not revisit this registry or clone the callback.
    pub(crate) fn retain_task_hook_snapshot(
        &self,
        pool_name: &Arc<str>,
    ) -> Option<TaskHookSnapshot> {
        let events = self
            .task_event_mask()
            .intersection(TaskEvents::STARTED | TaskEvents::FINISHED | TaskEvents::CANCELLED);
        if events.is_empty() {
            return None;
        }

        let guard = self.task.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().map(|hook| TaskHookSnapshot {
            events,
            hook: Some(AssertUnwindSafe(Arc::clone(&hook.0))),
            pool_name: Arc::clone(pool_name),
        })
    }

    /// Clones the lifecycle hook if one is currently installed.
    ///
    /// Used by infrastructure-failure publication to preserve `PoolPoisoned` delivery across
    /// concurrent or reentrant pool shutdown.
    pub(crate) fn retain_lifecycle_hook<'a>(
        &self,
        pool_name: &'a str,
    ) -> Option<RetainedLifecycleHook<'a>> {
        // The hook is installed before the runtime is visible, and release synchronizes
        // through the mutex, so the fast-path presence check needs only relaxed ordering.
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
    /// A callback destructor panic propagates through the current release boundary.
    pub(crate) fn release(&self, _pool_name: &str) {
        // Relaxed suffices because the mutexes synchronize any concurrent reader that saw the
        // non-empty flag before this store.
        self.has_lifecycle.store(false, Ordering::Relaxed);
        self.task_event_mask.store(0, Ordering::Relaxed);

        // Detach both registrations before dropping either. If the first destructor panics, the
        // second has still left its slot and drops naturally during unwind.
        let lifecycle = take_slot(&self.lifecycle);
        let task = take_slot(&self.task);
        drop(lifecycle);
        drop(task);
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

    /// Shared dispatcher for pool and worker lifecycle hooks.
    ///
    /// Filters by lifecycle callback presence, retains the callback under its slot lock, and
    /// releases that lock before constructing or delivering the event. The caller owns any
    /// callback and final-capture panic boundary; this dispatcher does not catch either panic.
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
            .finish_non_exhaustive()
    }
}

/// Per-task callback and event filter retained outside the shared hook registry.
///
/// A task acquires one snapshot during submission and reuses it for every selected worker-side
/// transition, avoiding registry lock acquisition and `Arc` cloning on those hot paths. Its
/// retained callback destructor remains on the task's ordinary destruction boundary.
pub(crate) struct TaskHookSnapshot {
    events: TaskEvents,
    hook: Option<TaskHook>,
    pool_name: Arc<str>,
}

impl TaskHookSnapshot {
    /// Emits `TaskEvent::Started` when the submission selected it.
    pub(crate) fn notify_started(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        if self.events.contains(TaskEvents::STARTED)
            && let Some(hook) = self.hook.as_ref()
        {
            invoke_task_hook(hook, &self.pool_name, || TaskEvent::Started {
                task: TaskInfo::new(&self.pool_name, group_id, priority, kind),
                worker: WorkerEvent::new(&self.pool_name, group_id),
            });
        }
    }

    /// Emits `TaskEvent::Finished` when the submission selected it.
    pub(crate) fn notify_finished(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
        outcome: TaskOutcome,
    ) {
        if self.events.contains(TaskEvents::FINISHED)
            && let Some(hook) = self.hook.as_ref()
        {
            invoke_task_hook(hook, &self.pool_name, || TaskEvent::Finished {
                task: TaskInfo::new(&self.pool_name, group_id, priority, kind),
                worker: WorkerEvent::new(&self.pool_name, group_id),
                outcome,
            });
        }
    }

    /// Emits `TaskEvent::Cancelled` when the submission selected it.
    pub(crate) fn notify_cancelled(
        &self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) {
        if self.events.contains(TaskEvents::CANCELLED)
            && let Some(hook) = self.hook.as_ref()
        {
            invoke_task_hook(hook, &self.pool_name, || TaskEvent::Cancelled {
                task: TaskInfo::new(&self.pool_name, group_id, priority, kind),
            });
        }
    }
}

impl Drop for TaskHookSnapshot {
    fn drop(&mut self) {
        if let Some(hook) = self.hook.take() {
            drop(hook);
        }
    }
}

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
}

/// Retained task hook handle released on every exit path.
///
/// Ensures that if pool shutdown detaches the registry while a submitting thread still holds
/// this handle, the final callback reference drops through the current infrastructure boundary.
pub(crate) struct RetainedTaskHook<'a> {
    // Notification takes the callback; Drop releases it if delivery never happens.
    hook: Option<TaskHook>,
    pool_name: &'a str,
}

impl RetainedTaskHook<'_> {
    /// Emits `TaskEvent::Admitted` using this retained handle.
    pub(crate) fn notify_admitted(
        mut self,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        kind: TaskKind,
    ) -> TaskHookDelivery {
        let Some(hook) = self.hook.take() else {
            return TaskHookDelivery::default();
        };
        let callback = catch_unwind(AssertUnwindSafe(|| {
            invoke_task_hook(&hook, self.pool_name, || TaskEvent::Admitted {
                task: TaskInfo::new(self.pool_name, group_id, priority, kind),
            });
        }))
        .err();
        TaskHookDelivery {
            callback,
            hook: Some(hook),
        }
    }

    /// Releases a retained hook when admission did not occur.
    pub(crate) fn release(mut self) -> Option<Box<dyn std::any::Any + Send>> {
        let hook = self.hook.take()?;
        catch_unwind(AssertUnwindSafe(|| drop(hook))).err()
    }
}

/// Retains the callback through failure publication, then exposes release failures separately.
#[derive(Default)]
pub(crate) struct TaskHookDelivery {
    // The called callback's panic, owned by the submission failure boundary.
    pub(crate) callback: Option<Box<dyn std::any::Any + Send>>,
    // Keeps the final capture alive until the submission failure boundary publishes poison.
    hook: Option<TaskHook>,
}

impl TaskHookDelivery {
    /// Releases the callback only after the caller has published any callback failure.
    pub(crate) fn release(mut self) -> Option<Box<dyn std::any::Any + Send>> {
        let hook = self.hook.take()?;
        catch_unwind(AssertUnwindSafe(|| drop(hook))).err()
    }
}

impl Drop for RetainedTaskHook<'_> {
    fn drop(&mut self) {
        if let Some(hook) = self.hook.take() {
            drop(hook);
        }
    }
}

/// Retained lifecycle hook handle released on every exit path.
///
/// Allows `PoolRuntime::fail` and `PoolRuntime::fail_for_submission` to reserve delivery of
/// `LifecycleEvent::PoolPoisoned` before publishing poison and running cleanup that may race
/// with or reentrantly trigger pool shutdown and hook detachment.
pub(crate) struct RetainedLifecycleHook<'a> {
    // Notification takes the callback; Drop releases it if delivery never happens.
    hook: Option<LifecycleHook>,
    pool_name: &'a str,
}

impl RetainedLifecycleHook<'_> {
    /// Emits `LifecycleEvent::PoolPoisoned` using this retained handle.
    pub(crate) fn notify_pool_poisoned(&self) {
        let pool_name = self.pool_name;
        self.notify(|| LifecycleEvent::PoolPoisoned(PoolEvent::new(pool_name)));
    }

    /// Builds and delivers an event outside the registry lock.
    fn notify<'a>(&self, build_event: impl FnOnce() -> LifecycleEvent<'a>) {
        if let Some(hook) = self.hook.as_ref() {
            (hook.0)(build_event());
        }
    }

    /// Releases the reserved callback while separating capture destruction from callback use.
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

/// Detaches one callback slot under its lock and drops the detached handle outside the lock.
fn take_slot<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Invokes a retained task hook without cloning or releasing its `Arc`.
fn invoke_task_hook<'a>(
    hook: &TaskHook,
    _pool_name: &'a str,
    build_event: impl FnOnce() -> TaskEvent<'a>,
) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        (hook.0)(build_event());
    })) {
        std::panic::resume_unwind(Box::new(TaskHookPanic::new(payload)));
    }
}

/// Marks a task-hook panic so cleanup owners can expose its original payload.
pub(crate) struct TaskHookPanic(Box<dyn std::any::Any + Send>);

impl TaskHookPanic {
    pub(crate) fn new(payload: Box<dyn std::any::Any + Send>) -> Self {
        Self(payload)
    }

    pub(crate) fn payload(&self) -> &Box<dyn std::any::Any + Send> {
        &self.0
    }

    pub(crate) fn into_payload(self) -> Box<dyn std::any::Any + Send> {
        self.0
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    use super::*;
    use crate::PoolRuntime;
    use crate::worker_policy::WorkerGroups;

    #[test]
    fn release_detaches_both_slots_before_dropping_either() {
        struct PanickingCapture(Arc<AtomicBool>);

        impl Drop for PanickingCapture {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
                panic!("lifecycle hook destructor");
            }
        }

        struct TaskCapture(Arc<AtomicBool>);

        impl Drop for TaskCapture {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let lifecycle_dropped = Arc::new(AtomicBool::new(false));
        let task_dropped = Arc::new(AtomicBool::new(false));
        let lifecycle_capture = PanickingCapture(Arc::clone(&lifecycle_dropped));
        let task_capture = TaskCapture(Arc::clone(&task_dropped));
        let hooks = PoolHooks::new(PoolHooksConfig {
            lifecycle: Some(AssertUnwindSafe(Arc::new(move |_| {
                _ = &lifecycle_capture;
            }))),
            task: TaskHookConfig::new(
                TaskEvents::ALL,
                AssertUnwindSafe(Arc::new(move |_| {
                    _ = &task_capture;
                })),
            ),
        });

        let payload = catch_unwind(AssertUnwindSafe(|| hooks.release("test"))).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"lifecycle hook destructor")
        );
        assert!(lifecycle_dropped.load(Ordering::Relaxed));
        assert!(task_dropped.load(Ordering::Relaxed));
    }

    /// Exercises concurrent hook dispatch and `release()` across threads under `--lib` Miri runs.
    #[test]
    fn concurrent_dispatch_and_release_synchronize_cleanly() {
        testing::with_watchdog(|| {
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
            };
            let hooks = Arc::new(PoolHooks::new(config));

            // Deterministic pre-release observation establishes that both callbacks are active
            // before racing with `release()`.
            hooks
                .retain_lifecycle_hook("test")
                .expect("lifecycle hook is installed before release")
                .notify_pool_poisoned();
            assert_eq!(lifecycle_calls.load(Ordering::Relaxed), 1);

            let runtime = PoolRuntime::new(0, "test".to_owned(), None, PoolHooksConfig::default());
            let groups = WorkerGroups::new(runtime);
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
        });
    }
}

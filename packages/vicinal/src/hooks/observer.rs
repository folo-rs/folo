//! Pool-created task observers and their type-erased storage bridge.

use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;

use pin_project::pin_project;
use plurality::{Box as PoolBox, MultiPool, coerce};

use crate::hooks::{TaskInfo, WorkerEvent};
use crate::with_task_pool;

/// Observes one task through execution or cancellation.
///
/// A pool invokes [`started`](Self::started) on the executing worker and holds
/// the returned guard across the task body. It invokes [`completed`](Self::completed)
/// exactly once with the task's terminal disposition.
///
/// Called observer methods and destruction of observer or guard state use the
/// pool's infrastructure-failure boundary. Their panics can poison the pool. A task may still
/// start on another worker group after poisoning begins but before that group observes the
/// transition; observation callbacks do not form an immediate global barrier.
pub trait TaskObserver: Send + 'static {
    /// Worker-local guard held while the task closure executes.
    type Guard<'a>
    where
        Self: 'a;

    /// Invoked on the worker immediately before the task body executes.
    fn started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_>;

    /// Invoked once when the task reaches a terminal disposition.
    fn completed(self, completion: TaskCompletion);
}

/// Implements task observation conditionally.
///
/// `Some(observer)` delegates to the contained observer; `None` returns no guard and does not
/// invoke any observer methods.
impl<O: TaskObserver> TaskObserver for Option<O> {
    type Guard<'a> = Option<O::Guard<'a>>;

    fn started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_> {
        self.as_mut().map(|observer| observer.started(worker))
    }

    fn completed(self, completion: TaskCompletion) {
        if let Some(observer) = self {
            observer.completed(completion);
        }
    }
}

/// Terminal disposition reported to [`TaskObserver::completed`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TaskCompletion {
    /// The task was never admitted into a queue.
    NotAdmitted,

    /// The task was admitted but cancelled before execution.
    Cancelled,

    /// The task body returned normally.
    Returned,

    /// The task body panicked.
    Panicked,
}

/// Object-safe bridge around the generic observer value.
pub(crate) trait ErasedTaskObserver: Send {
    /// Brackets task-body execution with the observer's worker-local guard.
    fn run_started(self: Pin<&mut Self>, worker: WorkerEvent<'_>, body: &mut dyn FnMut());

    /// Consumes and reports the observer's terminal disposition once.
    fn completed(self: Pin<&mut Self>, completion: TaskCompletion);
}

/// Holds a concrete observer inside a pooled pinned allocation.
#[pin_project]
pub(crate) struct ObserverSlot<O: TaskObserver> {
    observer: Option<O>,
}

impl<O: TaskObserver> ObserverSlot<O> {
    pub(crate) fn new(observer: O) -> Self {
        Self {
            observer: Some(observer),
        }
    }
}

impl<O: TaskObserver> ErasedTaskObserver for ObserverSlot<O> {
    fn run_started(self: Pin<&mut Self>, worker: WorkerEvent<'_>, body: &mut dyn FnMut()) {
        let this = self.project();
        let observer = this
            .observer
            .as_mut()
            .expect("started runs before the observer is completed");
        let _guard = observer.started(worker);
        body();
    }

    fn completed(self: Pin<&mut Self>, completion: TaskCompletion) {
        let this = self.project();
        if let Some(observer) = this.observer.take() {
            observer.completed(completion);
        }
    }
}

pub(crate) type ErasedTaskObserverHandle = PoolBox<dyn ErasedTaskObserver>;

/// Factory and per-task allocation bridge stored once in pool hooks.
pub(crate) trait TaskObserverFactory: Send + Sync {
    fn create_and_allocate(
        &self,
        info: TaskInfo<'_>,
        reservation: &mut dyn TaskAllocation,
    ) -> ErasedTaskObserverHandle;
}

/// Reserves and initializes a concrete task around an erased observer.
pub(crate) trait TaskAllocation {
    fn reserve(&mut self, pool: &MultiPool);
    fn initialize(&mut self, observer: ErasedTaskObserverHandle);
}

/// Concrete adapter bridging a configured observer factory to [`TaskObserverFactory`].
pub(crate) struct TypedTaskObserverFactory<F, O> {
    factory: F,
    _observer: PhantomData<fn() -> O>,
}

impl<F, O> TypedTaskObserverFactory<F, O> {
    pub(crate) fn new(factory: F) -> Self {
        Self {
            factory,
            _observer: PhantomData,
        }
    }
}

impl<F, O> TaskObserverFactory for TypedTaskObserverFactory<F, O>
where
    F: Fn(TaskInfo<'_>) -> O + Send + Sync + 'static,
    O: TaskObserver,
{
    fn create_and_allocate(
        &self,
        info: TaskInfo<'_>,
        reservation: &mut dyn TaskAllocation,
    ) -> ErasedTaskObserverHandle {
        let mut observer_slot = with_task_pool(|pool| {
            let observer_slot = pool.alloc_uninit_box::<ObserverSlot<O>>();
            reservation.reserve(pool);
            observer_slot
        });

        let observer = (self.factory)(info);
        {
            let slot = observer_slot.as_pin_mut();
            // SAFETY: The uniquely owned slot was freshly reserved and has never been
            // initialized. Writing before any pinning use establishes the ObserverSlot value.
            let slot = unsafe { Pin::get_unchecked_mut(slot) };
            slot.write(ObserverSlot::new(observer));
        }
        // SAFETY: The immediately preceding write initializes this exact slot.
        let observer = unsafe { observer_slot.assume_init() };
        PoolBox::unsize(observer, coerce!(dyn ErasedTaskObserver))
    }
}

pub(crate) type TaskObserverHook = AssertUnwindSafe<Arc<dyn TaskObserverFactory>>;

/// Erases a test observer into the same pooled pinned representation used by production dispatch.
#[cfg(test)]
pub(crate) fn erase_observer_for_test<O: TaskObserver>(observer: O) -> ErasedTaskObserverHandle {
    let mut observer_slot = with_task_pool(MultiPool::alloc_uninit_box::<ObserverSlot<O>>);
    {
        let slot = observer_slot.as_pin_mut();
        // SAFETY: The uniquely owned slot is freshly reserved and initialized before first use.
        let slot = unsafe { Pin::get_unchecked_mut(slot) };
        slot.write(ObserverSlot::new(observer));
    }
    // SAFETY: The immediately preceding write initializes this exact slot.
    let observer = unsafe { observer_slot.assume_init() };
    PoolBox::unsize(observer, coerce!(dyn ErasedTaskObserver))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::sync::{Arc, Mutex};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(TaskCompletion: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);

    #[test]
    fn optional_observer_delegates_start_guard_and_completion() {
        struct RecordingObserver {
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        struct RecordingGuard {
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl TaskObserver for RecordingObserver {
            type Guard<'a> = RecordingGuard;

            fn started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_> {
                assert_eq!(worker.pool_name(), "optional-pool");
                self.events.lock().unwrap().push("started");
                RecordingGuard {
                    events: Arc::clone(&self.events),
                }
            }

            fn completed(self, completion: TaskCompletion) {
                assert_eq!(completion, TaskCompletion::Returned);
                self.events.lock().unwrap().push("completed");
            }
        }

        impl Drop for RecordingGuard {
            fn drop(&mut self) {
                self.events.lock().unwrap().push("guard dropped");
            }
        }

        let runtime = crate::PoolRuntime::new(
            1,
            "optional-pool".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let groups = crate::worker_groups::WorkerGroups::new(runtime);
        let worker = WorkerEvent::new("optional-pool", groups.add("").id());
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut observer = Some(RecordingObserver {
            events: Arc::clone(&events),
        });

        let guard = observer.started(worker);
        assert_eq!(*events.lock().unwrap(), ["started"]);
        drop(guard);
        assert_eq!(*events.lock().unwrap(), ["started", "guard dropped"]);
        observer.completed(TaskCompletion::Returned);
        assert_eq!(
            *events.lock().unwrap(),
            ["started", "guard dropped", "completed"]
        );

        let mut absent: Option<RecordingObserver> = None;
        assert!(absent.started(worker).is_none());
        absent.completed(TaskCompletion::Returned);
        assert_eq!(
            *events.lock().unwrap(),
            ["started", "guard dropped", "completed"]
        );
    }
}

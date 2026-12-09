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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(TaskCompletion: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
}

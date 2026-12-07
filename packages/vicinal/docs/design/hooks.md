# Lifecycle hooks

`vicinal::hooks` lets callers observe pool, worker, and per-task lifecycle transitions.
Pool-wide callbacks are configured on `PoolBuilder`; stateful task observers belong to one
submission and are supplied through `Scheduler::task()`. Pool-wide hooks are registered once at
build time and cannot be added or removed after `PoolBuilder::build()` succeeds. Repeated calls to
a setter replace the previously configured callback (last setter wins).

## Design tenets

* **Infrastructure failure boundary.** Hook callbacks and per-task observer methods do not change
  task routing or task-body outcomes directly. A panic from invoking one is an infrastructure
  failure and poisons the pool through the invoking boundary. Destructor panics are not callback
  invocations: they use the cleanup boundary that owns the capture, observer or guard. That
  boundary retains the established poison and propagation behavior.
* **No extra per-task wrapping when unused.** Pools without execution-side task hooks or
  per-task observers use the standard task path without extra per-task allocation or wrapping.
* **Vicinal holds no internal locks during user callbacks.** Vicinal releases its queue,
  registry, and failure-coordination locks before invoking user callbacks, so callbacks may
  safely inspect the pool or submit follow-up work.
* **Bounded callback lifetime.** Configured hook registrations are detached once `PoolStopped`
  has been delivered (or when `PoolBuilder::build()` fails), so registered callbacks do not
  outlive the pool while retained `Scheduler` clones exist; any callback or observer already
  retained by an in-flight operation drops when that operation finishes.

## Pool and worker lifecycle (`on_lifecycle`)

`PoolBuilder::on_lifecycle` registers a callback receiving `LifecycleEvent`:

* `GroupAdded(GroupEvent)` — emitted after a worker group is registered, before workers for
  that group report `WorkerJoined`. When a policy adds a group during selection, the callback
  runs after selection returns, so selection must return before waiting for the group's
  `WorkerJoined`. Other additions can invoke the callback before `add` returns, so policies must
  not hold locks that prevent reentrant submission. The callback must not wait for work or
  `WorkerJoined` events from any group whose `GroupAdded` callback has not completed, including
  its own. It must not wait for its group's workers to initialize or for initialization of
  workers reserved during binding.
* `WorkerJoined(WorkerEvent)` — emitted on the worker thread after `Worker::on_update` and
  `PoolBuilder::thread_init` succeed and before the worker executes tasks. For workers
  reserved during `WorkerPolicy::bind`, `WorkerJoined` completes before `PoolBuilder::build()`
  returns.
* `WorkerLeft(WorkerEvent)` — emitted on the worker thread after it stops participating in its
  group, provided it reached `WorkerJoined`. This normally follows work-loop exit, but a panic
  from `WorkerJoined` causes it before the worker enters that loop. The pool's shutdown wait
  does not unblock until the callback returns. Workers that fail during initialization before
  `WorkerJoined` do not emit `WorkerLeft`.
* `PoolPoisoned(PoolEvent)` — emitted at most once when the pool transitions from healthy to
  poisoned after an infrastructure failure.
* `PoolStopped(PoolEvent)` — emitted at most once during `Pool::drop` after all pool-tracked
  worker participation has ended and builder-owned `thread_init` state has been released
  (including when the pool was previously poisoned). This does not wait for policy-owned
  operating-system threads to exit. Not emitted when `PoolBuilder::build()` fails.

`PoolBuilder::thread_init` remains separate from `on_lifecycle`: `thread_init` is a worker
setup step whose panic poisons the pool, whereas `on_lifecycle` is observational.
Callbacks running on a worker must not synchronously shut down their own pool.

## Pool-wide task events (`on_task`)

`PoolBuilder::on_task(events, callback)` registers a pool-wide callback filtered by a
`TaskEvents` bitmask (`ADMITTED`, `STARTED`, `COMPLETED`, `CANCELLED`, `TERMINAL`, `ALL`, `NONE`).
Events excluded from the mask are never emitted. Passing `TaskEvents::NONE` clears any
previously configured task hook. Vicinal constructs the `Started` and `Completed` events, keeping
their task and worker metadata associated with the same pool and group.

* `TaskEvent::Admitted { task }` — emitted on the submitting thread after queue admission.
  Ordering relative to `Started` on the worker thread is not serialized.
* `TaskEvent::Started { task, worker }` — emitted on the worker thread before the task closure
  executes. If observer startup fails, `Cancelled` can follow without running the closure.
* `TaskEvent::Completed { task, worker, outcome }` — emitted on the worker thread after the
  task closure finishes (`TaskOutcome::Returned` or `TaskOutcome::Panicked`) and before a
  `JoinHandle` receives its result.
* `TaskEvent::Cancelled { task }` — emitted when an admitted task is cancelled before starting
  (for example, drained during shutdown or poisoning) and before a `JoinHandle` receives its
  cancellation error.

## Stateful per-task observers

The one-shot builder returned by `Scheduler::task()` accepts a caller-created `TaskObserver`
with `TaskBuilder::observe(observer)`. The caller can give the observer and task body references
to the same metadata, so task correlation does not depend on ambient context or an internal map.
The observer type is local to that submission. `Pool`, `Scheduler`, and `JoinHandle<R>` do not
take an observer type parameter; `R` is still the task result type. Use `Scheduler::spawn*` for
submissions without a per-task observer. Applications that need observation on every submission
can wrap `Scheduler` and add the observer in that wrapper.

* `TaskObserver::started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_>` runs on the
  worker thread immediately before the task closure executes. The returned worker-local
  `Guard<'_>` does not need to be `Send` (so observers can return `tracing::span::Entered<'_>`
  or `tracing::span::EnteredSpan`), stays alive on the worker stack while the task closure
  executes, and drops on that same thread before `finished` runs.
* `TaskObserver::finished(self, outcome: TaskCompletion)` is guaranteed to run exactly once for
  every supplied observer with `Returned`, `Panicked`, `Cancelled`, or `NotAdmitted`, including
  tasks rejected during shutdown, poisoning, routing, or setup. Dropping the observed task
  builder before spawning also counts as `NotAdmitted`.

Called observer method failures do not become task-body `Panicked` outcomes. The task wrapper
still delivers an available joined result or cancellation when possible, then publishes the
observer failure as the pool's infrastructure cause. Dropping observer or guard state follows
the same task cleanup boundary, but is destruction rather than another observer callback.

When both `on_task` and a task-specific observer are active during execution, `on_task(Started)`
runs before `observer.started()`. After execution, the worker-local guard drops, then
`observer.finished()` runs before `on_task(Completed)`. This orders the observer as the inner
observation scope within the pool callback scope.

Cancellation before execution has no observation scope to unwind. For an admitted task,
`observer.finished(Cancelled)` runs before `on_task(Cancelled)`; a task rejected before admission
reports `NotAdmitted` to the observer and does not emit `on_task(Cancelled)`.

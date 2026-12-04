# Lifecycle hooks

Hook storage lives in `PoolHooks` on `PoolRuntime` under `src/hooks/`.

## Storage and fast path

`PoolHooks` keeps two lock-free fast-path indicators (`task_event_mask: AtomicU8` and
`has_observer_factory: AtomicBool`) alongside a `Mutex<PoolHooksSlots>` holding the optional
`Arc` callbacks (`lifecycle`, `task`, and `observer_factory`).

* On every task submission, `Scheduler` reads `task_event_mask` and `has_observer_factory`
  with `Ordering::Relaxed`. When both are empty (the default), submission takes the standard
  `TaskWrapper` path with no extra task allocation, mutex acquisition, or wrapper overhead.
* When only `TaskEvents::ADMITTED` is enabled and no observer factory is installed, submission
  still uses the standard task wrapper, retains the `Arc<TaskHook>` before `enqueue_result`,
  and emits `TaskEvent::Admitted` directly after `enqueue_result` returns
  `Ok(AdmissionOutcome::Admitted)` so concurrent shutdown cannot drop the registration in
  between.
* When any worker-side task event (`STARTED`, `FINISHED`, or `CANCELLED`) or a per-task
  observer is active, `Scheduler` wraps the task body in `ObservedTask<B>`, which is stored
  inline inside the same heterogeneous `infinity_pool` task slot. Only a non-`None`
  `TaskObserver` adds a single `Box<dyn ErasedTaskObserver>` allocation.

## Admission tracking and deterministic happens-before

`VicinalTask` exposes `mark_admitted(self: Pin<&mut Self>)` (default no-op). `enqueue_result`
calls `mark_admitted` under the queue mutex immediately before pushing the handle onto the
queue, then returns `Ok(AdmissionOutcome::Admitted)` once admitted or
`Ok(AdmissionOutcome::RejectedByShutdown)` on clean shutdown rejection.

`ObservedTask<B>` uses `#[pin_project(PinnedDrop)]` and tracks `body: Option<B>` and
`admitted: bool`:

* On execution (`VicinalTask::call`), `ObservedTask` keeps `body` intact across scheduling-delay
  metric preparation so a panic before execution falls through to `PinnedDrop` cancellation. It
  then invokes `on_task(Started)` and delegates execution through
  `ErasedTaskObserver::run_started`, which runs `observer.started(worker)` behind panic
  containment, holds the concrete `T::Guard<'_>` on the worker stack with no extra heap
  allocation while `body.run()` and execution-time metric observation execute, and drops the
  guard behind panic containment before returning. Any execution-time metric panic is held until
  after `observer.finished(Returned | Panicked)`, `on_task(Finished)`, and `B::finish(completion)`
  (sending joined results or logging and discarding fire-and-forget panic payloads) complete.
  Callers awaiting `JoinHandle` therefore observe all terminal hooks already completed.
* On drop (`PinnedDrop::drop`), if `body` is still `Some`:
  * If `admitted` is true, `ObservedTask` invokes `observer.finished(Cancelled)` and
    `on_task(Cancelled)` before `body.cancel()` delivers `Err(TaskError::cancelled(...))`.
  * If `admitted` is false (e.g., admission rejected due to concurrent shutdown after observer
    creation), `ObservedTask` invokes `observer.finished(NotAdmitted)` and does not emit
    `TaskEvent::Cancelled`.

## Panic containment and callback release

`PoolHooks` clones the callback `Arc` under the short `slots` mutex, releases the mutex, and
invokes the callback inside `contain_hook_panic`. Dropping the cloned `Arc` is contained in its
own `contain_hook_panic` boundary after the call returns (keeping a returned `TaskObserver`
outside the factory `Arc` drop boundary), so a panic in either the callback body or its `Drop`
is logged via `tracing::error!` and disposed of through `PanicFailures` without poisoning the
pool.

`PoolHooks::release()` zeroes the fast-path atomics and clears all three callback slots under
the mutex. During clean shutdown in `PoolInner::shutdown_and_wait_for_workers()`,
`release_thread_init()` runs first so a panicking initializer destructor still emits
`PoolPoisoned`, followed by `notify_pool_stopped()` and `release_hooks()`. On failed builds,
`runtime_build_error()` calls `release_thread_init()` before `release_hooks()`, and
`PoolInner::drop()` acts as a final safety net.

Built-in lazy policies register new groups with `WorkerGroups::add_without_notify` inside their
route `OnceLock`, then call `WorkerGroups::notify_group_added` and start workers after the
`OnceLock` publishes the route. This orders `GroupAdded` before `WorkerReady` while allowing
reentrant submissions from `GroupAdded` without deadlocking route initialization.

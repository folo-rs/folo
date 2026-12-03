# Lifecycle hooks

Hook storage lives in `PoolHooks` on `PoolRuntime` under `src/hooks/`.

## Storage and zero-overhead fast path

`PoolHooks` keeps two lock-free fast-path indicators (`task_event_mask: AtomicU8` and
`has_observer_factory: AtomicBool`) alongside a `Mutex<PoolHooksSlots>` holding the optional
`Arc` callbacks (`lifecycle`, `task`, and `observer_factory`).

* On every task submission, `Scheduler` reads `task_event_mask` and `has_observer_factory`
  with `Ordering::Relaxed`. When both are empty (the default), submission takes the unmodified
  `VicinalTask` / `VicinalTaskAndForget` path with zero extra allocations, mutex acquisitions,
  or wrapper overhead.
* When only `TaskEvents::ADMITTED` is enabled and no observer factory is installed, submission
  still uses the unmodified task wrapper and emits `TaskEvent::Admitted` directly after
  `enqueue_result` returns `Ok(true)`.
* When any worker-side task event (`STARTED`, `FINISHED`, or `CANCELLED`) or a per-task
  observer is active, `Scheduler` wraps the task body in `ObservedTask<B>`, which is stored
  inline inside the same heterogeneous `infinity_pool` task slot. Only a non-`None`
  `TaskObserver` adds a single `Box<dyn ErasedTaskObserver>` allocation.

## Admission tracking and deterministic happens-before

`VicinalTask` exposes `mark_admitted(self: Pin<&mut Self>)` (default no-op). `enqueue_result`
calls `mark_admitted` under the queue mutex immediately before pushing the handle onto the
queue, then returns `Ok(true)` once admitted or `Ok(false)` on clean shutdown rejection.

`ObservedTask<B>` uses `#[pin_project(PinnedDrop)]` and tracks `admitted: bool` and
`started: bool`:

* On execution (`VicinalTask::call`), `ObservedTask` marks `started = true`, invokes
  `on_task(Started)` and `observer.started(worker)`, runs the body inside `catch_unwind`,
  invokes `observer.finished(Returned | Panicked)` and `on_task(Finished)`, and only then
  completes the joined result channel. Callers awaiting `JoinHandle` therefore observe all
  terminal hooks already completed.
* On drop (`PinnedDrop::drop`), if `started` is false:
  * If `admitted` is true, `ObservedTask` invokes `observer.finished(Cancelled)` and
    `on_task(Cancelled)` before the inner `ObservedJoinedBody` drops and delivers
    `Err(TaskError::cancelled(...))`.
  * If `admitted` is false (e.g., admission rejected due to concurrent shutdown after observer
    creation), `ObservedTask` invokes `observer.finished(NotAdmitted)` and does not emit
    `TaskEvent::Cancelled`.

## Panic containment and callback release

`PoolHooks` clones the callback `Arc` under the short `slots` mutex, releases the mutex, and
invokes the callback inside `contain_hook_panic`. The cloned `Arc` (and any `Box<dyn
ErasedTaskObserver>` passed to `finished`) is moved into the `catch_unwind` closure so even a
panic in the callback's or observer's `Drop` is contained, logged via `tracing::error!`, and
disposed of through `PanicFailures` without poisoning the pool.

`PoolHooks::release()` zeroes the fast-path atomics and clears all three callback slots under
the mutex. It runs in `PoolInner::shutdown_and_wait_for_workers()` immediately after
`PoolStopped` is delivered, in `PoolInner::finish_failed_binding()` on build failure, and in
`PoolInner::drop()` as a final safety net.

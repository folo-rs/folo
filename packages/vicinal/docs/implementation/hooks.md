# Lifecycle hooks

Hook storage lives in `PoolHooks` on `PoolRuntime` under `src/hooks/`.

## Storage and fast path

`PoolHooks` keeps lock-free fast-path indicators (`has_lifecycle: AtomicBool` and
`task_event_mask: AtomicU8`) alongside independent per-slot mutexes holding the optional `Arc`
callbacks (`lifecycle` and `task`). Separate slot locks ensure that cloning or releasing one hook
kind never contends with another, and Vicinal always releases the slot lock before invoking or
dropping a cloned callback.

* On every ordinary submission, `Scheduler` reads `task_event_mask` with `Ordering::Relaxed`. When
  it is empty (the default), submission takes the standard `TaskWrapper` path with no extra task
  allocation, mutex acquisition, or wrapper overhead.
* When only `TaskEvents::ADMITTED` is enabled, submission still uses the standard task wrapper,
  retains the `Arc` task callback before `enqueue_result`, and emits `TaskEvent::Admitted`
  directly after admission succeeds so concurrent shutdown cannot detach the registration in
  between.
* A post-admission task event (`STARTED`, `FINISHED`, or `CANCELLED`) or a caller-provided task
  observer makes `Scheduler` wrap the body in `ObservedTask<B, O>`. The concrete observer is
  stored inline with the body inside one heterogeneous slot allocated from the selected worker
  group's `plurality::MultiPool`, preserving static dispatch. See [task storage] for the allocation
  and reuse path. During submission, `ObservedTask` captures one `Arc` callback and the mask of
  selected post-admission events. `STARTED`, `FINISHED`, and `CANCELLED` reuse that retained
  callback without acquiring the registry mutex or changing the callback reference count. This
  also keeps delivery stable if concurrent shutdown detaches the registry while an observer is
  finishing. The snapshot owns panic-contained release independently of transfer, so submission
  preparation can unwind without exposing the callback destructor. The worker group's task pool
  still allocates storage when the applicable layout has no reusable capacity.

## Admission tracking and deterministic happens-before

`VicinalTask` exposes `mark_admitted(self: Pin<&mut Self>)` (default no-op).
`TaskAdmissionTracking` records the concrete wrapper's requirement before type erasure, and
`Scheduler` selects one of two monomorphized `enqueue_result` admission paths. Ordinary
unobserved submissions therefore do not dispatch the virtual method or create an admission body
per closure type, while submissions wrapped in `ObservedTask` call it under the queue mutex
immediately before pushing the handle onto the queue. `enqueue_result` then returns
`Ok(AdmissionOutcome::Admitted)` once admitted or `Ok(AdmissionOutcome::RejectedByShutdown)` on
clean shutdown rejection.

`ObservedTask<B, O>` uses `#[pin_project(PinnedDrop)]` and tracks `body: Option<B>` and
`admitted: bool`:

* On execution (`VicinalTask::call`), `ObservedTask` keeps `body` intact across scheduling-delay
  metric preparation so a panic before execution falls through to `PinnedDrop` cancellation. It
  then invokes `on_task(Started)` and delegates execution through the concrete
  `TaskExecutionObserver`, which runs `observer.started(worker)` behind panic containment, holds
  `O::Guard<'_>` on the worker stack while `body.run()` and execution-time metric observation
  execute, and drops the guard behind panic containment before returning. Any execution-time
  metric panic is held until after `observer.finished(Returned | Panicked)`, `on_task(Finished)`,
  and `B::finish(completion)` complete. Callers awaiting `JoinHandle` therefore observe all
  terminal hooks already completed.
* On drop (`PinnedDrop::drop`), if `body` is still `Some`:
  * If `admitted` is true, `ObservedTask` invokes `observer.finished(Cancelled)` and
    `on_task(Cancelled)` before `body.cancel()` delivers `Err(TaskError::cancelled(...))`.
  * If `admitted` is false (e.g., admission rejected due to concurrent shutdown after observer
    creation), `ObservedTask` invokes `observer.finished(NotAdmitted)` and does not emit
    `TaskEvent::Cancelled`.

Before routing, `PreparedObservedSubmission` owns both the body and observer. `PoolInner` claims
or checks the pool's primary failure before disposing this preparation, so observer cleanup that
reenters submission cannot replace that primary failure. Cleanup reports `NotAdmitted` exactly
once and then releases the body. Joined clean-shutdown rejection rents its result channel first,
then reports `NotAdmitted` before recovering the body into the cancellation error.
`ObservedTaskBuilder` similarly owns its pending observer until transfer and reports
`NotAdmitted` from `Drop` when the caller abandons it. Its terminal callback and observer
destructor run behind the same panic containment.

`TaskExecutionObserver` contains the observer guard's destructor after both normal body
preparation and preparation unwinding. It catches an infrastructure panic while the guard is
alive, contains guard teardown, and resumes the original panic. Normal task-body panics already
become `TaskObserverEnd::Panicked` inside the observed body before this boundary.

## Panic containment and callback release

Submission-side and lifecycle paths clone callback `Arc`s under their short slot mutex and
invoke them after releasing the mutex. `ObservedTask` instead captures one task-hook snapshot at
submission and borrows its `Arc` for selected execution and cancellation events. Every callback
invocation runs inside `contain_hook_panic`. Releasing a transient or task-retained `Arc` happens
in a separate containment boundary outside registry and queue locks, so a panic in the callback
body or its `Drop` is logged via `tracing::error!` and disposed of through `PanicFailures` without
poisoning the pool.

`PoolHooks::release()` zeroes the fast-path atomics and clears both callback slots under
their respective slot mutexes, dropping each taken callback outside the lock behind panic
containment. During clean shutdown in `PoolInner::shutdown_and_wait_for_workers()`,
`release_thread_init()` runs first so a panicking initializer destructor still emits
`PoolPoisoned`, followed by `notify_pool_stopped()` and `release_hooks()`. On infrastructure
failure, `PoolRuntime::fail` and `fail_for_submission` retain the lifecycle callback before
publishing `poisoned = true` so concurrent shutdown cannot detach `PoolPoisoned` in between.
On failed builds, `runtime_build_error()` calls `release_thread_init()` before
`release_hooks()`, and `PoolInner::drop()` acts as a final safety net.

Panic containment applies when one panic unwinds to a Vicinal containment boundary. It does not
convert a second panic during that unwind into a recoverable observer failure; Rust's normal
double-panic behavior, including process termination, remains in effect.

## Group registration and worker readiness

Built-in and custom policies both register new groups through `WorkerGroups::add`. When a
lifecycle hook is configured, `PoolInner::select_group` enters a `DeferredGroupAddedGuard`
scope for the duration of `BoundPolicy::select_group`. A group added to the same registry
defers its `GroupAdded` callback until the outermost selection for that registry returns
normally, after policy-internal route locks and `OnceLock` initializers have published the
route. An unwind aborts that scope's deferred delivery instead of invoking user code.
Scopes normally use thread-local storage; when that storage is unavailable during thread
teardown, the registry holds per-thread scopes until selection finishes. Both paths release
their storage before invoking callbacks.
Each group tracks completion of its `GroupAdded` notification with a condition variable;
workers wait on that gate before emitting `WorkerReady`, and `WorkerGroupState::signal_shutdown`
wakes waiting workers so dropping the pool from inside `GroupAdded` exits cleanly without
deadlock. Pools without a lifecycle hook bypass both the thread-local deferral scope and the
worker gate.

[task storage]: task-storage.md#task-storage

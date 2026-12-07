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
* When only `TaskEvents::ADMITTED` is enabled, submission still uses the standard task wrapper.
  It retains the selected group's dispatch state before `enqueue_result`, then emits
  `TaskEvent::Admitted` directly after admission succeeds so concurrent shutdown cannot detach
  the registration in between.
* A post-admission task event (`STARTED`, `COMPLETED`, or `CANCELLED`) or a caller-provided task
  observer makes `Scheduler` wrap the body in `ObservedTask<B, O>`. The concrete observer is
  stored inline with the body inside one heterogeneous slot allocated from the selected worker
  group's `plurality::MultiPool`, preserving static dispatch. See [task storage] for the allocation
  and reuse path. Each worker group retains one callback snapshot and one weak runtime reference
  in group-owned dispatch state behind a synchronized detachable slot. A submission looks up the
  group's slot once; if `ADMITTED` is also enabled, it clones that group-local `Arc` for the
  observed task and retains its own copy for post-enqueue `Admitted` delivery.
  All task transitions therefore reuse the same group-local callback without acquiring the
  registry mutex or changing any pool-wide reference count. The weak runtime
  reference upgrades only on an infrastructure-failure path. Normal task execution and destruction
  touch no mutable pool-wide state outside the group's queues.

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
  `TaskExecutionObserver`, which runs `observer.started(worker)`, holds `O::Guard<'_>` on the
  worker stack while `body.run()` and execution-time metric observation execute, and then releases
  the guard. An observer or guard failure poisons the pool. `PendingTerminalGuard` retains the
  completed outcome and result while execution unwinds, so terminal notification still reaches
  the joined result channel.
* On drop (`PinnedDrop::drop`), if `body` is still `Some`:
  * If `admitted` is true, `ObservedTask` invokes `observer.finished(Cancelled)` and
    `on_task(Cancelled)` before `body.cancel()` delivers `Err(TaskError::cancelled(...))`.
  * If `admitted` is false (e.g., admission rejected due to concurrent shutdown after observer
    creation), `ObservedTask` invokes `observer.finished(NotAdmitted)` and does not emit
    `TaskEvent::Cancelled`.

Before routing, `PreparedObservedSubmission` owns both the body and observer. `PoolInner` claims
or checks the pool's primary failure before disposing this preparation. Observer cleanup reports
`NotAdmitted` exactly once; a later callback failure does not replace the claimed cause. Joined
clean-shutdown rejection rents its result channel first, then reports
`NotAdmitted` before recovering the body into the cancellation error.
`ObservedTaskBuilder` similarly owns its pending observer until transfer and reports
`NotAdmitted` from `Drop` when the caller abandons it. Outside an existing unwind, a first
callback failure poisons the runtime and propagates directly to the drop caller. During an
existing unwind, the runtime retains that first failure for a later submission instead. Later
callback failures are discarded. Observer destructor panics remain subject to the task
operation's established cleanup boundary rather than being treated as another called observer
method.

Normal task-body panics become `TaskOutcome::Panicked` inside the observed body and convert to
`TaskCompletion::Panicked` for observer delivery. Panics from called observer methods remain
infrastructure failures. Observer and guard destructor panics retain the cleanup boundary's
established infrastructure behavior. If a guard fails after body execution, the wrapper records
the body's outcome and still delivers `observer.finished(Returned | Panicked)` from task cleanup.
A second panic during that unwind uses Rust's normal double-panic behavior.

## Panic routing and callback release

Lifecycle paths clone callback `Arc`s under their short slot mutex and invoke them after
releasing the mutex. A worker group's stable dispatch state instead owns one task-hook snapshot
captured when the group is created; routed `Admitted` delivery and observed tasks both borrow
that group-local snapshot for admission, execution and cancellation events. Callback bodies run
outside registry and queue locks. A called
callback panic reaches the owning submission, worker, construction or shutdown boundary, which
publishes it as an infrastructure failure. Destructor panics instead follow that boundary's
normal destruction behavior. Failures during `PoolPoisoned` notification and cleanup do not
replace the first cause. The runtime allows submissions to claim that cause before notification
finishes, including submissions made by the notification callback itself.

Group-added delivery retains its callback until any callback failure has been published.
Its final capture is then released under a separate failure boundary, so reentrant destruction
cannot publish a later failure first.

`PoolHooks::release()` zeroes the fast-path atomics and clears both callback slots under
their respective slot mutexes, then drops each detached callback without a panic boundary around
both slots. Pool hook release also detaches every group's observation `Arc` outside registry
locks. An in-flight submission or queued task retains its own group-local copy, so detachment
cannot invalidate shared references or revoke an event snapshot. The callback capture is destroyed
only when the last such copy leaves. Rejection and worker cleanup catch that final destruction
through the existing task failure boundary. A group registered after the release scan observes
terminal runtime state and detaches its late copy before registration completes. During clean
shutdown in `PoolInner::shutdown_and_wait_for_workers()`, a guard owns
`notify_pool_stopped()` and `release_hooks()` while `release_thread_init()` runs before them.

Group registration and task-snapshot capture share the runtime group-registry lock with shutdown
publication. A group starts with a hook-free placeholder until registration observes that the
pool is still live. Only then does registration capture and install the snapshot, still before
the group is exposed. A late registration after shutdown receives no snapshot, so hook release
cannot make a constructor-created callback copy the incidental failure of registration.

An observed task owns the single task-dispatch `Arc`. During execution, a stack-only
`PendingTerminalGuard` keeps the completed outcome and result between the body and the remaining
terminal callbacks without changing task storage on the successful path. The worker's top-level
`worker_core::execute_task` unwind boundary catches execution, terminal delivery and task
destruction together. If body execution completed before a later operation panics, the guard moves
terminal state into the task during unwind. `ObservedTask`'s pinned drop then finishes observer
and hook delivery, releases the dispatch and delivers completion. Each of these cold cleanup
steps has its own caught boundary so one incidental panic cannot skip the remaining cleanup.
The observer and hook publish failures through the same task-cleanup order used by cancellation.

The successful path uses no `Arc` clone or callback wrapper panic markers. Tasks without a
caller-provided observer retain no fake observer state;
the generic observer's compile-time flag removes observer event construction and calls.
Cancellation and rejection retain the same observer-to-hook-to-dispatch-to-body ordering.
Terminal dispatch destruction occurs before result delivery or body cancellation, preserving
callback-capture release as the earlier cleanup operation.
Called `PoolStopped` failures poison the pool, including while another shutdown action is
unwinding. Final hook-capture destruction retains its existing release behavior: outside another
unwind, shutdown claims and propagates it; during an outer unwind, its panic follows Rust's normal
double-panic behavior. The guard still performs the remaining lifecycle cleanup. On infrastructure
failure, `PoolRuntime::fail` and `fail_for_submission` retain the lifecycle callback before
publishing `poisoned = true` so concurrent shutdown cannot detach `PoolPoisoned` in between.
An RAII shutdown release guard completes hook detachment if another shutdown action unwinds.
Failed construction releases `thread_init`, then releases hooks through the build-error boundary;
`PoolInner::drop()` acts as a final safety net.

Vicinal catches infrastructure panics at the highest boundary that can perform required ownership
and synchronization cleanup. Cold pinned-drop steps use narrow boundaries to finish all remaining
terminal delivery. Vicinal never suppresses a naturally occurring second panic; Rust's normal
double-panic behavior remains in effect.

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
workers wait on that gate before emitting `WorkerJoined`, and `WorkerGroupState::signal_shutdown`
wakes waiting workers so dropping the pool from inside `GroupAdded` exits cleanly without
deadlock. Consequently, a selection that adds a group must return before waiting for that group's
`WorkerJoined`; waiting inside `select_group` cannot complete because the deferred callback itself
does not run until the selection returns. Pools without a lifecycle hook bypass both the
thread-local deferral scope and the worker gate.

[task storage]: task-storage.md#task-storage

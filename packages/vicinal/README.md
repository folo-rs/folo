# vicinal

Worker pool with configurable processor affinity.

Processor affinity is the set of processors on which a worker is permitted to run.

A memory region groups processors with their local physical memory, as reported by
[`many_cpus`](https://docs.rs/many_cpus/). Access to local memory can be faster than access
across regions. Many systems have only one region.

A caller submits a task through one of a pool's `Scheduler::spawn*` methods. The pool samples
the calling thread's current logical processor; this is the task's submitting processor.
Tasks execute synchronously on that processor by default.
A regional policy shares a fixed worker count across submitting processors in each memory
region. A system policy shares a fixed count across all submitting processors, regardless
of region. A worker group owns the queues from which its workers take tasks.
By default, built-in policies start a group's workers on the first submission to that group.
Eager initialization starts the groups for the selected processors during pool construction.
Lazy submission does not wait for a started worker to enter the pool or finish initialization.

## Example

The example uses `ohno::AppError`; enable the `app-err` feature on `ohno`.

```rust
use many_cpus::SystemHardware;
use new_zealand::nz;
use ohno::AppError;
use vicinal::policies::{WorkersPerMemoryRegion, WorkersPerSystem};
use vicinal::{Pool, TaskError};

#[tokio::main]
async fn main() -> Result<(), AppError> {
    processor_local().await?;
    memory_region_local().await?;
    system_wide().await?;
    Ok(())
}

async fn processor_local() -> Result<(), AppError> {
    let pool = Pool::new();
    let scheduler = pool.scheduler();

    let task1 = scheduler.spawn(|| 42);
    let _task2 = scheduler.spawn(|| println!("doing some stuff"));

    assert_eq!(task1.await.map_err(TaskError::into_diagnostic)?, 42);

    let scheduler2 = scheduler.clone();
    let task3 = scheduler.spawn(move || scheduler2.spawn(|| 55));

    let task3 = task3.await.map_err(TaskError::into_diagnostic)?;
    assert_eq!(task3.await.map_err(TaskError::into_diagnostic)?, 55);
    Ok(())
}

async fn memory_region_local() -> Result<(), AppError> {
    // Use this same selection for the application's submitting threads.
    let processors = SystemHardware::current().processors();
    // Illustrative concurrency; choose the count for your blocking workload.
    let pool = Pool::builder()
        .worker_policy(WorkersPerMemoryRegion::new(nz!(2_u32)))
        .eager(processors)
        .build()?;

    assert_eq!(
        pool.scheduler()
            .spawn(|| 42)
            .await
            .map_err(TaskError::into_diagnostic)?,
        42
    );
    Ok(())
}

/// Demonstrates a worker count independent of the submitting processors' memory regions.
async fn system_wide() -> Result<(), AppError> {
    // Illustrative concurrency shared across every submitting processor in this pool.
    let pool = Pool::builder()
        .worker_policy(WorkersPerSystem::new(nz!(2_u32)))
        .build()?;

    assert_eq!(
        pool.scheduler()
            .spawn(|| 42)
            .await
            .map_err(TaskError::into_diagnostic)?,
        42
    );
    Ok(())
}
```

The regional count is per region, not per processor. The system count is per pool, not per
region. Regional and system policies can route multiple submitting processors to one shared
group. Its initial affinity is the eager selection for that group, or the first submitting
processor if the group starts lazily. Submissions from new processors
expand the group's permitted set without adding workers; processors neither selected nor
submitting remain excluded.
Membership is per pool and cumulative.
Workers refresh affinity at task boundaries, without preempting running tasks. They may
move within their permitted set even during one task. Regional workers never steal work from
other regions; system workers share all regions' work.
Configure fixed worker counts with `WorkersPerProcessor`, `WorkersPerMemoryRegion` or
`WorkersPerSystem`; counts may exceed processor counts for blocking work. The built-in
policy types live in `vicinal::policies`. Implement `vicinal::worker_policy::WorkerPolicy`
and use the same builder setter for custom group selection or thread-pinning strategies.
Each pool counts workers independently, while scheduler clones share their pool's workers.
Regions describe processor locality, not the task's allocations or data.

## Custom worker growth

The `vicinal::worker_policy` module contains the types used to implement a policy.
`WorkerPolicy::bind()` consumes the configuration and returns a `BoundPolicy` shared by the
pool's schedulers. The bound policy can retain a `WorkerGroup` handle and use `queue_len()`
when deciding whether to create another worker. The standalone
[`vicinal_growing_pool`](examples/vicinal_growing_pool.rs) example starts one worker and
tries to add another whenever a later submission observes queued work. If growth fails,
existing workers can drain the backlog. It has no maximum worker count and never shrinks.
Policy selection happens before admission, so `queue_len()` reports existing backlog rather
than reserving capacity for the current task.

Every group is created with a required `Display` description through
`WorkerGroups::add(description)`.
Descriptions render on demand in tracing events but do not route tasks and need not be unique or
fixed. Use `""` when no text is desired. Configure a worker with
`Worker::on_update(callback)` to apply policy-owned state on entry and at task boundaries. Change
the state before calling `WorkerGroup::enqueue_update()`; Vicinal wakes idle workers without
waiting for them or interrupting a running task.

## Pool inspection

`Pool::name()` and `Pool::is_poisoned()` expose the pool's name and observational poisoned state
directly. `Pool::inspect_groups()` captures the worker-group membership present at that moment and
streams a `GroupSample` for each captured group. Groups added later appear only in later calls.

Each yielded `GroupSample` samples participating workers, regular and urgent queue depths, and the
cumulative number of admitted tasks. A worker participates after entering `Worker::run()`,
including during initialization; reservations alone do not count. An admitted task was
successfully inserted into either queue, including tasks that are no longer queued. Admission does
not imply execution or completion. Every yielded `GroupSample` holds its numeric values fixed.
These fields are observed independently and do not form an atomic snapshot; concurrent activity
can make them represent different instants. Its description remains borrowed; only caller
formatting invokes its policy formatter. A policy can therefore render changing, empty or
duplicate descriptions without turning text into an identity.

Inspection does not claim or report a retained infrastructure failure, start workers, submit tasks
or expose worker-management handles.

## Eager initialization

[`PoolBuilder::eager(processors)`] takes ownership of a nonempty `ProcessorSet` from the pool's
hardware instance without starting any workers. [`PoolBuilder::build()`] binds the policy with
that selection. Built-in policies start the configured number of workers in each selected group.
The calling thread's affinity remains unchanged.
Custom policies create their own threads and may ignore the selection. A custom
`WorkerPolicy::bind()` must return without waiting for workers to initialize or report readiness,
and must run or drop each [`Worker`] reserved during `bind()` without waiting for `build()` to
return. Before returning a pool, `build()` waits for these workers to finish initialization or for
the policy to cancel their reservations by dropping them unrun, regardless of the selection. On
startup failure, `build()` initiates pool shutdown and waits for participating workers before
returning a `BuildError` (or unwinding if startup panicked). See [Shutdown](#shutdown) for the
limits of that wait.

[`PoolBuilder::eager(processors)`]: https://docs.rs/vicinal/latest/vicinal/struct.PoolBuilder.html#method.eager
[`PoolBuilder::build()`]: https://docs.rs/vicinal/latest/vicinal/struct.PoolBuilder.html#method.build
[`Worker`]: https://docs.rs/vicinal/latest/vicinal/worker_policy/struct.Worker.html

Callbacks run once per worker, may overlap, and must preserve affinity. They must not wait for
same-pool work or shut down their pool. Initializers for binding-time workers must not depend
on `build()` returning, including to publish the pool's scheduler.

The selection is initial membership, not a permanent limit. Later submissions from other eligible
processors create missing worker groups or expand a shared group's affinity. Choose a processor set
once and reuse it for the application and pool rather than independently choosing quota-sized
subsets. Eager construction prepares workers, not task-specific allocations or application caches.

## Tradeoffs

- **Single task latency on an idle pool** is prioritized. The expectation is that tasks are
  short-lived so that the pool is often idle.
- Shared workers stay within eagerly selected processors and submitters included during policy
  selection. Using one stable,
  quota-appropriate processor set for selection and submissions keeps workers within it.
  Using new processors grows the cumulative set. Quotas do not adjust worker counts or remove processors. Fractional
  quotas and other process work can still cause throttling: operating-system delays after
  exceeding the process's processor-time allowance. See
  [avoiding operating system quota penalties].
- Task code must preserve worker affinity. Affinity does not bind memory allocations,
  move data or guarantee cache hits. Topology and restriction refresh are not supported.

## Task outcomes

Awaiting a join handle returns `Result<R, TaskError<R>>`:

- **Success:** `Ok(value)` contains the task's return value.
- **Cancellation:** `is_cancel()` identifies cancellation before execution.
  `into_body()` recovers the task as `impl FnOnce() -> R + Send + 'static` for execution elsewhere.
- **Panic:** `is_panic()` identifies a task panic.
  `into_panic()` recovers the original panic payload.

Calling a recovery method for the other outcome returns the unchanged error.

When recovery is unnecessary, `into_diagnostic()` drops the body or panic payload and returns
a `Send + Sync` error retaining the message, source chain, backtrace and enrichment. This supports
application-level error reporting without turning the task error into a string.

Dropping a handle does not cancel the task.

## Task observation

`PoolBuilder::on_task` registers a factory that creates a `TaskObserver` on the submitting thread
after routing selects a worker group (the factory may opt out of individual tasks by returning
`Option::None`). The factory receives the pool name, selected group, priority, caller location,
and submitted closure size. The observer's worker-local guard surrounds task execution; its
consuming `completed` method runs exactly once for execution, cancellation, or rejection. Observer
failures poison the pool.

After shutdown starts, retained schedulers cancel tasks without invoking the factory. The factory
may remain alive until the pool and retained schedulers drop. Concurrent submissions already in
flight may retain and finish their observer state.

## Shutdown

Dropping the pool closes admission, drains queued work and waits for every participating worker
to leave `Worker::run()`. It does not join policy-owned operating-system threads after that point.
Cancelled joined tasks retain their captures for recovery until the handle, error or recovered
body is dropped or the body executes. Fire-and-forget cancellation releases captures.
Shutdown and poisoning propagate independently to worker groups and are eventually consistent
across them. An already-queued task can still begin on a worker that has not yet observed its
group's transition. These events therefore do not promise immediate global cessation of task
execution. Retained schedulers return cancelled join handles for submissions that observe clean
shutdown.
Await required work before dropping the pool.
Do not release the last pool owner from one of its worker callbacks; capture a scheduler
for follow-up submissions and retain the pool owner until required work finishes.

Infrastructure failures, including worker startup and affinity refresh, log an error at the
failure site and close admission to the entire pool. Tasks drained before execution are cancelled:
joined tasks retain their bodies for recovery and fire-and-forget tasks release their captures.
Executing tasks may finish, and queued tasks can still begin until the worker group involved
observes its transition.

The pool remains poisoned after its owner is dropped. The first submission to claim the
failure resumes the original panic payload; other submissions use a generic poisoned-pool panic.
The claim is shared by all `Scheduler::spawn*` variants. Dropping the pool runs shutdown cleanup
for queued tasks, builder initializers, and registered hooks; a panic in any of those cleanup
steps poisons the pool (recording the panic as the poison cause if none was recorded yet) so
retained schedulers can still claim it. The bound policy is destroyed when the last shared pool
owner, including every
scheduler, is dropped, so no scheduler remains to claim a policy-destructor panic; that panic
still poisons the pool during destruction. Task panics do not poison the pool.

## Platform support

The package is tested on the following operating systems:

* Windows 11 x64
* Windows Server 2022 x64
* Ubuntu 24.04 x64

On non-Windows non-Linux platforms (e.g. macOS), the package retains functional worker-pool
behavior without physical locality guarantees. The fallback topology has one memory region.

## See also

More details in the [package documentation](https://docs.rs/vicinal/).

This is part of the [Folo project](https://github.com/folo-rs/folo) that provides mechanisms for
high-performance hardware-aware programming in Rust.

[avoiding operating system quota penalties]:
  https://docs.rs/many_cpus/latest/many_cpus/#avoiding-operating-system-quota-penalties

# vicinal design

`vicinal` executes synchronous tasks on worker threads. A caller submits a task by calling
one of a pool's `Scheduler::spawn*` methods. The pool samples the calling thread's current
logical processor during that call; this is the task's submitting processor.

Callers choose whether locality means the same logical processor, the same memory region
or a shared set of processors across the system. Processor affinity is
the set of processors on which a worker is permitted to run.

## Target workload

`vicinal` optimizes for **balanced multi-processor workloads**, where callers on many
processors concurrently submit tasks matching their local worker groups (processor or memory
region).

**Single-producer fan-out** (one submitting thread generating work for workers across many
processors) is supported, for example through custom policies or system-wide groups, but is
**not an optimization target**. `vicinal` does not make design or performance tradeoffs for it.

## Target worker-count domain

Groups commonly contain as few as two workers, such as groups serving one processor or memory
region, and system-wide groups may contain about 500 workers. The design targets efficient
operation for groups containing 2–500 workers and for up to 500 total workers across any number
of groups.

## Single-worker groups

A group with one worker is an atypical outlier. The pool does not maintain a special
single-worker or single-shard fast path. It accepts a small amount of single-worker overhead in
exchange for simpler queue and parking behavior shared by every group size.

## Chapters

* [Worker policies](design/worker-policies.md) — `WorkerPolicy`, `WorkerGroups`, worker state
  updates, built-in locality policies, and locality boundaries.
* [Construction and initialization](design/construction-and-initialization.md) — eager
  construction, worker thread names, and `thread_init`.
* [Scheduling and lifecycle](design/scheduling-and-lifecycle.md) — task scheduling, priorities,
  result recovery, shutdown, and infrastructure failures.
* [Pool inspection](design/inspection.md) — observational pool and group inspection APIs.
* [Lifecycle hooks](design/hooks.md) — pool/worker lifecycle events (`on_lifecycle`) and
  pool-created per-task observers (`on_task`).

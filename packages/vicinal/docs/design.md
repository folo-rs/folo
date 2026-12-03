# vicinal design

`vicinal` executes synchronous tasks on worker threads. A caller submits a task by calling
one of a pool's `Scheduler::spawn*` methods. The pool samples the calling thread's current
logical processor during that call; this is the task's submitting processor.

Callers choose whether locality means the same logical processor, the same memory region
or a shared set of processors across the system. Processor affinity is
the set of processors on which a worker is permitted to run.

## Chapters

* [Worker policies](design/worker-policies.md) — `WorkerPolicy`, `WorkerGroups`, worker state
  updates, built-in locality policies, and locality boundaries.
* [Construction and initialization](design/construction-and-initialization.md) — eager
  construction, worker thread names, and `thread_init`.
* [Scheduling and lifecycle](design/scheduling-and-lifecycle.md) — task scheduling, priorities,
  result recovery, shutdown, and infrastructure failures.
* [Pool inspection](design/inspection.md) — observational pool and group inspection APIs.
* [Lifecycle hooks](design/hooks.md) — pool/worker lifecycle events (`on_lifecycle`), flat
  per-task events (`on_task`), and stateful per-task observers (`observe_tasks`).

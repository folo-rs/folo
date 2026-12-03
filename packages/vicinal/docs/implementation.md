# vicinal implementation

User-visible behavior is defined in the package [design](design.md).

## Chapters

* [Ownership and coordination](implementation/ownership-and-coordination.md) — pool/runtime
  ownership, `WorkerGroups` and `WorkerGroupId`, inspection sampling, thread naming, and
  built-in policy lookup structures.
* [Task storage](implementation/task-storage.md) — heterogeneous task pools, result channels,
  task wrappers, cancellation recovery, and diagnostic error conversion.
* [Queue and worker lifecycle](implementation/worker-lifecycle.md) — queues, worker startup
  and initialization, eager construction, affinity and failure coordination, shutdown, and
  mutation-test termination boundaries.
* [Lifecycle hooks](implementation/hooks.md) — `PoolHooks` storage, zero-overhead fast path,
  `ObservedTask` bracketing and cancellation tracking, panic containment, and callback release.
* [Benchmarks and diagnostics](implementation/benchmarks-and-diagnostics.md) — initialization
  and inspection benchmarks, tracing targets, and logging coverage.

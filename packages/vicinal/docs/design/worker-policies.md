# Worker policies

A worker group owns its task queues. Workers in the group take tasks only from those queues.

`vicinal::worker_policy::WorkerPolicy` assigns tasks to worker groups and decides when groups
and workers are created. The `vicinal::policies` module supplies processor,
memory-region and system implementations. The pool does not expose a generic type parameter for
either its policy or scheduler, so changing policies does not change the rest of the application
API.

The default is processor-local scheduling. Applications configure explicit counts through
`WorkersPerProcessor`, `WorkersPerMemoryRegion` or `WorkersPerSystem` and the builder's
`worker_policy(...)` setter. Custom policy values also use this setter. Each call replaces
the selected policy, so the last setter wins. A built pool's policy is immutable.

```rust
use new_zealand::nz;
use vicinal::policies::{
    WorkersPerMemoryRegion, WorkersPerProcessor, WorkersPerSystem,
};
use vicinal::Pool;

let processor_pool = Pool::builder()
    .worker_policy(WorkersPerProcessor::new(nz!(2_u32)))
    .build().unwrap();
let regional_pool = Pool::builder()
    .worker_policy(WorkersPerMemoryRegion::new(nz!(2_u32)))
    .build().unwrap();
let system_pool = Pool::builder()
    .worker_policy(WorkersPerSystem::new(nz!(2_u32)))
    .build().unwrap();
```

The pool calls `bind()` once, consuming the configured `WorkerPolicy` and passing the final
pool settings in a `BindContext`. The call returns the `BoundPolicy` shared by schedulers.
For each submission that reaches routing, `BoundPolicy::select_group()` returns a
`WorkerGroupId` belonging to the pool. Selection may add groups and workers, but it must return
before waiting for a newly added group's `WorkerJoined`: the deferred `GroupAdded` callback completes
only after selection returns, and workers wait for that callback before reporting readiness.
Selection does not guarantee admission.

A policy creates each group with `WorkerGroups::add(description)` during binding, selection or
later through a cloned `WorkerGroups` handle. The description implements `Display`. A string
literal gives the group a fixed description; `""` produces no text. A policy can instead supply
a value that formats its current state, such as the permitted processors of a shared group.
A built-in regional or system group is shared when tasks from multiple submitting processors
can route to the same worker group.

The group can describe itself from creation, even before `bind()` returns. Diagnostics format
the description when they need it. Its text need not be unique or stay the same: only the
`WorkerGroupId` identifies the group for routing. `WorkerGroupId` implements `Display` with an
opaque, deterministic representation suitable for telemetry metadata and logs.

To add a worker, the policy calls `WorkerGroup::add_worker()`, moves the returned `Worker`
into its thread and calls the blocking `Worker::run()` method. Vicinal then owns task
execution, worker initialization, failure containment and worker lifetime through shutdown.

Binding-time worker reservations and their readiness boundary follow the rules in
[Eager construction](construction-and-initialization.md#eager-construction).

A policy may retain a `WorkerGroup` handle and inspect its participating worker count with the
instantaneous `worker_count()` observation or its combined urgent/regular backlog with
`queue_len()`. The latter reads an approximate backlog estimate across all shards. During
concurrent activity, the estimate may not correspond to any single instant during the call.
These observations are not reservations. Selection runs before the incoming task is admitted,
so `queue_len()` does not include that task. The stand-alone `vicinal_growing_pool` example uses
this boundary to attempt growth whenever a later task submission observes existing backlog. It
requires one worker at binding time and leaves existing workers to drain the queue if later
growth fails. It has no configured maximum. Once a worker enters `Worker::run()`, the API keeps it
alive until the pool shuts down; policies cannot remove it.

`WorkerGroup::set_idle_spinning(bool)` configures an advisory scheduling hint that is enabled by
default. It indicates whether idle workers in that group may spin briefly before parking. It does
not promise a particular spin duration or that every idle wait uses the spin path, and changes take
effect eventually on subsequent idle waits.

## Updating worker state

A policy can configure a worker with `Worker::on_update(callback)`. This builder method takes
a `FnMut()` callback and returns the worker. The callback runs on the worker's own thread and
applies the policy's current state, first after any in-progress policy binding completes
successfully and before the application's `thread_init`, and again when the group has a pending
update. For example, a policy can pin the calling thread to the processors in a shared set. The
pool does not need to understand the state or what the callback does with it.

The policy changes its state first, then calls `WorkerGroup::enqueue_update()`. This wakes idle
workers and asks each worker with a callback to refresh before it starts another task. It does
not interrupt a running task or wait for any worker. Several requests may coalesce; a request
that arrives while a callback runs remains pending. A worker joining later applies the current
state on entry. An update is not a queued task that just one worker can consume.

## Built-in locality policies

The built-in policies assign a task using one processor observation during task submission;
regional routing derives the `many_cpus` memory region from that same processor.
Processor-policy workers are pinned to the sampled processor. Regional workers share work
from every submitting processor in the selected region. System workers share work from every
submitting processor in the pool, treating the whole system as one worker group.

Each shared worker group starts with an optional eager processor selection and accumulates
processors when their task submissions reach the built-in policy selection step. Without eager
selection, first use starts workers permitted to run only on the submitting processor. A new
submitting processor expands the permitted set without adding workers. Repeated task submissions
from known processors do not change the set. The policy cannot remove processors from that set.

Workers refresh their affinity at task boundaries; executing tasks may finish with the
previous narrower processor set. Migration within the permitted set is allowed even during a task,
but is not required. Regional work never moves to another region to obtain an idle worker.
System workers may move between permitted processors in different memory regions.

Each built-in worker group starts its configured worker count once, on first task use or
during eager construction. The default policy starts no workers during construction
unless eager selection is configured. Every policy receives the eager selection during
`bind()` through `BindContext::eager()`. Built-in policies honor it automatically;
a custom policy may interpret or ignore it. Workers persist until shutdown. Shared worker
counts are not multiplied by the number of submitting processors; a system count is also
independent of the number of submitting regions. Counts must be nonzero but may exceed the
processor count, supporting blocking workloads.

Built-in policies disable the spin hint for a newly prepared group that is restricted to one
processor, avoiding contention between a worker and submitters pinned to that processor.
A shared regional or system group enables the hint when its permitted affinity expands to another
processor. Eager shared groups begin with the hint enabled when their processor set already has
multiple processors.

## Locality boundaries

Every processor permitted by hard operating-system restrictions can submit tasks to the pool.
Processor-time quotas do not narrow that eligibility: a caller outside a quota-selected subset
still requires local workers.

Shared workers stay within their initial selection plus the cumulative submitting-processor set.
An orchestrator using the same suitable stable quota-obeying set for eager selection and
submission therefore keeps worker placement within that set. Changing the orchestrator's
processors can grow accumulated membership. The pool
does not enforce a quota, shrink membership or clamp the worker count. Fractional quotas
and other process work can still cause throttling.

Affinity does not bind memory allocations, move existing data or guarantee cache hits.
Task code must preserve worker affinity. Dynamic topology and restriction refresh are not
supported. Platforms without processor-pinning support retain functional worker-pool
behavior, with a single fallback memory region but no physical locality guarantee.

Single-task latency on an otherwise idle pool remains an optimization target alongside the
balanced multi-processor concurrent workload described in [the target workload](../design.md#target-workload).
Hot-loop work stays local to the submitting thread, worker, and worker group without touching
mutable pool-wide state. Mutable group-wide state is reserved for coordination that workers
inherently share, primarily access to the group's work queues, and is otherwise minimized.
Pool-wide shared state is reserved for cold paths such as poisoning the pool; accessing it in the
worker task-execution hot loop indicates a design flaw.

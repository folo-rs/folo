# Ownership and coordination

The public pool controls admission and terminal lifecycle; schedulers retain shared storage and
submit work through it. The selected policy controls routing plus group and thread creation.
Inside `pool_inner`, admission owns the task-transfer transaction, `PoolRuntime` coordinates
terminal state and worker participation, and the worker loop dispatches policy updates and tasks.
`WorkerCore` handles a single task iteration independently of thread management.

`vicinal::worker_policy::WorkerGroups` owns an append-only collection of stable group
allocations. `WorkerGroup` is a cloneable Arc handle that a policy uses to reserve workers
and observe its group. Policies can clone it for group-level operations, but need not clone
it to start a worker.
`WorkerGroupId` contains the registry identity, a monotonic per-registry group sequence number,
and the stable group address, so its selection and resolution are copy-only while `Display`
formats deterministically as `"{owner}-{sequence}"` without locking. The established scheduler
path neither clones nor upgrades an Arc; reference-count changes happen only through explicit
`WorkerGroups` or `WorkerGroup` cloning.
Group addition is serialized and cold. The registry never relocates or removes a live group.
It pairs its own identity with the address of the exact state it retains, then retains
the new handle before exposing the ID. The runtime has no role in routing identity.
The public APIs do not expose mutable queue or registry state.

`Pool::name()` and `Pool::is_poisoned()` read directly from `PoolRuntime` without locking the
group registry or allocating. `Pool::inspect_groups()` captures the registry's group identities by
copying every ID once while holding the append-only registry lock, returning an iterator that owns
that vector and borrows the registry. It never snapshots `WorkerGroup` records or handles.
Iterating streams the captured IDs, resolves one state at a time and returns a `GroupSample` after
copying its numeric observations. Queue depths and the cumulative admission count come from one
lock-free observation pass over active shards. The values are approximate during concurrent
admission or execution because the pass is not an atomic snapshot across shards. Inspection does
not acquire queue locks, so the sample can expose the policy-provided description to caller
formatting code without queue-state synchronization.

Each group starts with one inline `CachePadded<QueueShard>`, named shard 0. When participation
changes the worker count from one to two, the group allocates the remaining fixed shard slots
together in one `OnceLock<Box<[CachePadded<QueueShard>]>>` and publishes an active shard count of
32 with `SeqCst` ordering. The count never grows beyond that fixed value and never shrinks.
Expansion is skipped if it observes shutdown before allocating. An expansion that already started
may still publish the 32-shard count, but it never reopens admission because admission checks both
the group shutdown flag and shard closure. Each shard stores urgent and regular queues, its closed
flag and its cumulative admission count behind one mutex. It separately publishes lock-free lengths
and admission counters for observational inspection. Atomic non-empty bitmasks identify work-bearing
shards without scanning all queues. Successful insertion updates the shard counters in the same
locked scope, then wakes parking workers through a separate parking gate; an unsuccessful shutdown
rejection does not. Poison-state inspection calls only the runtime's observational predicate and
cannot transfer or report the retained failure payload.

Producers use shard 0 while a group remains single-shard. After expansion, each submitting thread
receives one stable index from `NEXT_PRODUCER_SHARD & 31`. A worker derives its home shard from its
monotonic worker index with the same mask, so indices wrap across shard 0 through shard 31 when
more than 32 workers participate. Urgent and regular work have independent rotating scan cursors.

Each worker registers a stable parking identity. Slot 0 is stored inline; slots 1 through 63 come
from one lazily allocated inline `OnceLock<Thread>` array. A 64-bit sleeping mask backs these slots.
Producers claim one bit and call `Thread::unpark` without taking a queue or parking lock; broadcasts
clear the whole mask and unpark every claimed worker. Workers beyond slot 63 share one lazily
initialized `OverflowPark` condvar. Its waiter count remains on the cold path, with a mutex closing
the predicate-to-wait notification gap. Before entering either parking primitive, a worker may
consume a bounded spin window when the group's advisory `idle_spinning` hint is enabled.

For binding-time startup, a policy borrows the group to synchronously reserve a
`vicinal::worker_policy::Worker`, then moves only that reserved value into the policy-owned
thread. This establishes the binding reservation before the thread starts.

The runtime separately retains a strong snapshot of each group state for terminal signaling
and failure cleanup, and owns `PoolHooks` so worker threads, group registration, and task
wrappers can dispatch observational callbacks without holding pool locks. Group state does not
directly retain the runtime, so group registration itself cannot form a strong cycle.

Observed tasks do not retain pool or callback handles. `PoolRuntime` owns one stable dispatch
allocation containing the pool name and task-hook snapshot. Submission borrows it through the
shared pool owner, so dispatch reads immutable state without a mutex or per-task reference-count
change. Workers, queue drainage and rejection paths pass the runtime separately for infrastructure
failure publication. Shutdown stops factory invocation before task construction; the factory may
remain alive until the runtime is dropped by the pool and retained schedulers.
Cleanup may clone registered group-state handles, but ordinary task routing resolves IDs to
registry-owned state without changing a reference count.

The default configuration uses two workers per processor, an internal tuning choice rather
than a numeric API promise. Thread names prefix the processor ID with `p` or the memory region
ID with `r` to identify the group's locality: `{pool_name}-p{processor_id}-{worker_index}` or
`{pool_name}-r{memory_region_id}-{worker_index}`. System workers use
`{pool_name}-s-{worker_index}` because they have no processor or region identity.
Default pool names include an incrementing pool counter. Only the inclusion of a caller's
chosen name is contractual; its position and the rest of the naming scheme are
implementation details.

The built-ins share policy-local routing code. Each submission samples one processor; regional
routing reads the memory region from that same topology entry. The policy caches the group handle
for updates and returns its copyable ID for routing. The registry need not know which processors
a group serves: the policy supplies its description and names its own threads.
This keeps routing, affinity and naming choices available equally to built-in and custom policies.

Each group owns its `Display` value rather than preformatted text or a reference to the bound
policy. A worker can therefore report its group even during binding. Format only when a diagnostic
needs the text, outside pool locks. Group lookup and the first infrastructure-failure event must
not invoke the formatter: one uses the group's identity, and the other must work even when policy
code fails.

Each group owns its queues, wake and shutdown signals, and participation state. Task and result
channel storage belongs to the submitting thread and crosses to workers through pooled handles.
Workers consume only their group's queues.
Processor groups use direct indexed lookup. Regional groups use compact slots for the
populated regions, with binary search over sorted IDs; storage does not scale with the
highest region ID. Regions without eligible processors have no slot. System pools have a
single group, independent of processor and region counts. Built-in policy lookups require
neither a global map lock nor topology filtering.

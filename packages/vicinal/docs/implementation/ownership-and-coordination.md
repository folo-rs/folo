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
lock-free observation pass over all shards. The values are approximate during concurrent
admission or execution because the pass is not an atomic snapshot across shards. Inspection does
not acquire queue locks, so the sample can expose the policy-provided description to caller
formatting code without queue-state synchronization.

Every group eagerly owns 64 shards in one `Box<[CachePadded<QueueShard>]>`. Each shard stores its
urgent and regular queues behind one mutex. Its atomic queue lengths and cumulative atomic
admission counter are updated under that mutex and read lock-free for observational inspection.
Shutdown publishes the group-wide atomic shutdown flag, then acquires and releases every shard's
mutex as a barrier. This ensures in-flight admissions finish before shutdown draining, while later
admissions observe shutdown under the shard lock. Atomic 64-bit non-empty masks identify
work-bearing shards without scanning all queues. Workers use the masks to find work without
locking empty shards, and `queue_len()` uses them for current backlog lookup. Group inspection
independently reads the published atomic counters across all shards without taking queue locks.
That multi-shard pass is approximate during concurrent activity because it is not one atomic
snapshot.

Sharding spreads lock traffic across independent queues. Dequeue scans use `try_lock` to skip
contended shards while other advertised shards remain, reducing mutex convoying, and block only for
the final candidate. Successful insertion updates the shard counters and sets a shard bit only
while changing an empty deque to non-empty under that shard's mutex. Limiting mask writes to queue
occupancy transitions reduces shared mask writes. A successful last dequeue clears its shard bit
under the same mutex; an already-empty deque has no redundant bit clear. Every successful insertion
then tries to wake a parking worker after releasing the shard lock; an unsuccessful shutdown
rejection does not. Poison-state inspection calls only the runtime's observational predicate and
cannot transfer or report the retained failure payload.

Each submitting thread acquires the next shard index once during thread-local initialization,
wraps it across the 64 shards and reuses that cached index for later submissions. A worker derives
its home shard from its monotonic worker index with the same wraparound, so worker indexes remain
distributed when a group has more workers than shards. Urgent and regular work have independent
rotating scan cursors.

Parking workers register stable identities in expanding 64-slot `ParkBlock` values. The first
eight blocks provide O(1)-indexed access and cover 512 workers. Higher block indexes continue
through a linked `next` chain. Each block has one atomic sleeping mask and stores each `Thread`
handle before publishing its sleeping bit. Admission tries to claim at most one advertised sleeper
and calls `Thread::unpark` only after a successful claim, without taking a queue or parking lock.
Broadcasts clear every published block's mask and unpark every claimed worker. Notifiers skip
indexed blocks that an out-of-order worker registration has not initialized yet. Before parking,
a worker may consume a bounded spin window when the group's advisory `idle_spinning` hint is enabled.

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

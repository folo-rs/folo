# vicinal implementation

User-visible behavior is defined in the package [design](design.md).

## Ownership and coordination

The public pool controls admission and terminal lifecycle; schedulers retain shared storage and
submit work through it. The selected policy controls routing plus group and thread creation.
Inside `pool_inner`, admission owns the task-transfer transaction, `PoolRuntime` coordinates
terminal state and worker participation, and the worker loop dispatches policy updates and tasks.
`WorkerCore` handles a single task iteration independently of thread management.

`vicinal::worker_policy::WorkerGroups` owns an append-only collection of stable group
allocations. `WorkerGroup` is a cloneable Arc handle that a policy uses to reserve workers
and observe its group. Policies can clone it for group-level operations, but need not clone
it to start a worker.
`WorkerGroupId` contains the registry identity and stable group address, so its selection and
resolution are copy-only. The established scheduler path neither clones nor upgrades an Arc;
reference-count changes happen only through explicit `WorkerGroups` or `WorkerGroup` cloning.
Group addition is serialized and cold. The registry never relocates or removes a live group.
It pairs its own identity with the address of the exact state it retains, then retains
the new handle before exposing the ID. The runtime has no role in routing identity.
The public APIs do not expose mutable queue or registry state.

`Pool::name()` and `Pool::is_poisoned()` read directly from `PoolRuntime` without locking the
group registry or allocating. `Pool::inspect_groups()` captures the registry's group identities by
copying every ID once while holding the append-only registry lock, returning an iterator that owns
that vector and borrows the registry. It never snapshots `WorkerGroup` records or handles.
Iterating streams the captured IDs, resolves one state at a time and returns a `GroupSample` after
copying its numeric observations. The queue depths are sampled independently so inspection never
holds one queue while waiting for the other. These observations are weakly consistent and may
represent different instants under concurrent activity. Queue locks are released before the sample
can expose the policy-provided description to caller formatting code.

Each group stores a relaxed cumulative admission counter. Successful queue insertion increments it
while holding the queue mutex before releasing the lock and notifying workers; unsuccessful
shutdown rejection does not. Poison-state inspection calls only the runtime's observational
predicate and cannot transfer or report the retained failure payload.

For binding-time startup, a policy borrows the group to synchronously reserve a
`vicinal::worker_policy::Worker`, then moves only that reserved value into the policy-owned
thread. This establishes the binding reservation before the thread starts.

The runtime separately retains a strong snapshot of each group state for terminal signaling
and failure cleanup. Group state does not retain the runtime, so these registrations cannot
form a strong cycle. Cleanup may clone registered group-state handles, but ordinary task
routing resolves IDs to registry-owned state without changing a reference count.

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

Each group owns its queues, wake and shutdown signals, task storage, result channels and
participation state. Workers consume only their group's queues.
Processor groups use direct indexed lookup. Regional groups use compact slots for the
populated regions, with binary search over sorted IDs; storage does not scale with the
highest region ID. Regions without eligible processors have no slot. System pools have a
single group, independent of processor and region counts. Built-in policy lookups require
neither a global map lock nor topology filtering.

## Task storage

Each worker group owns a heterogeneous object pool that routes task layouts to reusable
slots. Allocation is serialized because the pool facade is not shareable between threads.
The resulting owning handles can be queued, executed and released on worker threads
without holding or revisiting the allocation lock.

Task slot reservation happens while the allocation lock is held. Initialization and type
erasure happen after the lock is released so moving or dropping caller-owned task state
cannot poison shared allocator state. Workers obtain pinned access through the owning
handle, execute the task and then release the individual slot for reuse.

Task wrappers own execution and result delivery. Shared panic-disposal helpers isolate
user payload destruction from both task handling and pool cleanup.

Result channels use a separate typed pool because their layout and lifecycle do not
require heterogeneous task storage. Joined wrappers retain the original body and sender
together until execution consumes them. Dropping an unexecuted wrapper sends cancellation
with the original body, completing pending handles even while schedulers retain the registry.
After clean shutdown, joined submissions deliver the same cancellation directly without
preparing a task for timing or execution.
Only cancellation boxes the body; normal execution uses the existing pooled task slot.
The recovery API hides that storage behind an opaque callable type so storage choices remain
internal to the implementation.
Recovering the owning heterogeneous slot would require moving ownership out of the queue's
handle rather than cancellation from the stored wrapper's destructor.

The public error owns its recovery state separately from its shared diagnostic source:
task captures and panic payloads need only be `Send`, not `Sync`. Error inspection exposes
no user state; extraction consumes the error. Task panic payloads retain their owning wrapper
with protected disposal, so dropping either channel endpoint or an unobserved panic error
cannot turn its payload destructor into an infrastructure failure. Extracting a panic transfers
disposal responsibility to the caller. Cancelled captures live in the result until recovery
or disposal, rather than being destroyed by queue draining while a handle remains alive.

Diagnostic conversion drops the recovery state and moves the existing `OhnoCore` into a private
payload-free error. This preserves diagnostic ownership without formatting it into a new message
or making recovery payloads `Sync`. The public conversion exposes only standard error bounds;
the executable examples enable application-error support through development dependencies.

## Queue and worker lifecycle

Normal and urgent queues are independent. A worker removes a task while holding only the
corresponding queue lock, then executes it after releasing the lock. User task code
therefore runs without any group-state lock held.
Each enqueue wakes an additional sleeping worker: notification coalescing must not leave
idle workers asleep while an already notified worker enters a blocking task.

Policy selection happens before queue admission. On a new route the built-in policy serializes
group creation, publishes its initial policy state and requests the configured threads. It can
return the group ID without a handshake with those threads: the queues already exist. Established
routes do not repeat startup. A known submitting processor takes no registry lock and builds
no affinity mask.

Admission can finish before a lazily started worker enters `Worker::run()`. Introspection reports
the admitted task and queue depth in that interval without treating the observation as worker
readiness or a reservation. Worker participation remains the separate metric exposed by the
worker lifecycle handshake.

`Worker::run()` enters pool participation, runs the optional policy update and the application's
initializer, then enters the worker loop. Only construction waits for binding-time initialization
or cancellation, whether or not the caller supplied an eager selection. Shutdown waits for
participating workers to leave `run()`, not for their policy-owned OS threads to exit.

### Worker initialization

The pool's shared configuration owns an optional initialization callback. Workers
take a temporary shared reference before entering the task loop; task execution has no
callback lookup or additional allocation. Failed construction releases the callback after
the participation barrier, independently of any policy-owned worker handles that still
exist. The builder and schedulers do not expose the callback for invocation.
Its captures need not be unwind-safe because invocation happens only within the worker's
infrastructure-failure boundary, which stops and poisons the pool on panic.

Initial policy setup and `thread_init` run on the worker, inside pool failure handling and outside
pool-state locks. A lazy initializer can submit work to the same group: publishing the route
does not depend on the worker making progress. Different workers may initialize concurrently.
Participation covers initialization as well as task execution so shutdown cannot release the
worker's resources while an initializer still uses them.

### Eager construction

The builder owns its optional processor selection and resolves final configuration only at build
time. It constructs the runtime and worker-group registry before calling policy `bind()`.
If binding or worker infrastructure unwinds, the runtime stops every registered group and waits
for participating workers before converting the contained payload into a `BuildError`.

Pool construction validates an eager selection before invoking any `WorkerPolicy::bind`
implementation. It checks both supplied processor handles and processors rebuilt through the
selection's backing hardware against the pool's eligible set. Full processor equality includes
hardware-instance identity; supplied handles alone do not establish the backend used for pinning.
Validation converts a foreign selection into the private hardware-mismatch leaf under
`BuildError` without starting the policy. Destruction of rejected policy state remains outside
the fallible-result conversion, so an incidental destructor panic propagates instead of
being replaced by the ordinary construction error.
Built-in policies partition the selection into singletons for distinct processors, distinct
regions or one system mask according to the policy.
Repeated entries never create additional worker groups. Group masks and shared
membership are seeded before spawning; no synthetic task is allocated, counted or executed.

Lazy and eager startup share `Worker::run()`. Eager binding first seeds every selected
group's permitted processor set, then reserves and starts every selected worker. The builder
closes the binding reservation phase after `WorkerPolicy::bind()` returns and waits for each
reservation to reach the end of `thread_init()` or be cancelled by dropping the unrun `Worker`.
Callbacks can overlap across groups. A callback panic stops all groups and ends the reservation
wait. The builder still waits for participating workers to leave before converting the selected
primary failure into a `BuildError`.
An eager thread creation refusal instead returns a `BindError` carrying the group's locality and
original I/O error. The failed-binding path stops and waits for participating workers before
returning a `BuildError`. Lazy thread creation refusals still use the submission failure path.

The first submission from an eager processor needs neither startup nor membership expansion.
Other processors retain the ordinary lazy-startup and cumulative-expansion behavior.

### Affinity and failure coordination

The built-in policies own their permitted processor sets. Lazy creation uses the submitting
processor from `SystemHardware::all_processors()`; eager creation uses exactly the selected
processors for each group. A processor-local set never changes. Regional and system policies
merge new members into their shared snapshot before requesting an update. Selection must not
publish a CPU as already known until its snapshot and update request are visible; otherwise a
concurrent submitter could enqueue work that a worker executes with stale affinity. Repeated
submissions from known processors require neither a new snapshot nor a broadcast.

The worker loop knows only that a group has an update, not that it represents affinity.
Each worker tracks which request it has applied. It observes pending requests before invoking
task code, including after a dequeue that raced with publication, and rechecks after registering
to sleep so an idle worker cannot miss a wakeup. Capture the request being serviced *before*
invoking the callback, including on entry: recording a newer request after the callback returns
could lose an update made during the callback. Neither publication nor wakeup waits for workers.
Callbacks run outside runtime locks; a built-in takes a snapshot and releases its policy lock
before applying the pin. A worker callback must not synchronously drop its own pool because
shutdown waits for that worker to leave.

The submission boundary retains caller-owned task state outside topology, result-channel
and allocation operations. It also catches poisoned rejection before destroying captures.
Wrapping transfers ownership into another protected preparation boundary; allocation consumes
the wrapper only after slot reservation succeeds. That boundary also retains the joined
receiver, so a cancelled body with panicking captures is disposed of outside the original unwind
when submission fails before returning a handle. Infrastructure failures stop admission
before separately destroying retained captures, so reentrant destructors cannot submit work.
Task wrappers separately catch user-task panics, keeping them out of the infrastructure
boundary. Workers check the pool-wide stop flag before task execution, rather than waiting
for the group signal scan to reach their group.

The first infrastructure failure records its original payload and closes admission as a single
decision with respect to submissions. Do this before tracing, dropping captures or waking code
that can re-enter the pool. Keep a diagnostic description independent of payload ownership,
release the failure lock, then emit the error event at the failure site. That way reporting
does not require another API call, and a subscriber cannot deadlock the pool or replace its
cause. Use the panic message when available; arbitrary Rust panic payloads need not be printable.

Once a pool exists, only a submission can take the original payload, exactly once across all
schedulers. A submission that detects its own policy failure can claim it immediately. Retain
the poisoned state after transfer so every other submission rejects work without reporting the
same payload again. Destruction does not compete for it: schedulers can outlive the pool.
Secondary failures get separate diagnostics where possible, not ownership of the first cause.

Shutdown closes admission, signals every registered group, drains queues and waits for
participating workers. Enqueue checks the pool shutdown flag while holding its selected
queue lock. A group created by a retained scheduler after clean shutdown is terminal and
cannot start workers or retain work. Poisoned pools reject group creation entirely.
Draining pops tasks under the queue lock and destroys them outside it; reentrant callbacks
observe the terminal pool state. A cleanup panic can itself be the first cause of poisoning.
Contain cleanup failures so shutdown still drains other work, waits for participating workers
and does not unwind out of `Pool::drop()`, including during an outer unwind. Dispose of an
unclaimed payload outside locks when the last owner goes away; guard against its destructor
panicking without recursively invoking a failing diagnostic subscriber or destructor.
Exceptional payload disposal has a finite attempt budget. A destructor can always produce
another panicking payload, so cleanup deliberately forgets any terminal remainder rather than
running an unbounded chain. Ordinary terminating chains still release their captures.
Clean shutdown permits retained schedulers to cancel submissions normally. Poisoning
takes precedence over shutdown, permanently rejecting every submission with a panic.

### Mutation-test termination

Policy tests use real threads and explicit synchronization to establish execution, cancellation
and participation. Integration locality tests observe actual worker affinity, including
expanded shared masks. Self-submission tests transfer their only reporting sender into the
submitted task so missing submission disconnects the receiver.
Panic fixtures raise a safely droppable terminal replacement when their destructor fails:
missing containment must not cause unbounded recursive payload destruction.
The dedicated bounded-disposal fixture instead replaces a zero-sized payload indefinitely.
It owns no heap allocation in the forgotten remainder, allowing Miri to check this path without
disabling leak detection. A separate terminating chain verifies release of heap-owned captures.

Worker entry, readiness publication and terminal coordination retain narrow mutation
exclusions where omitting an operation leaves a blocking waiter with no way to proceed.
These include waits for an initializer signal, binding reservation completion, or worker
exit accounting. Detecting the missing transition in these cases would require a timeout.
Ordinary tests continue to exercise startup, participation, poisoning, queue draining and
shutdown.

Inspection fixtures retain their observations but finish barrier and channel coordination before
asserting on them. Missing groups or incorrect metrics therefore fail without stranding workers.
The binding-cancellation fixture also signals construction completion so unexpected early return
cannot strand its controller before cancellation checks readiness accounting.
Secondary-payload destruction tests use a nonblocking lock probe to verify that cleanup can
re-enter failure ownership.

Narrow expression exclusions also cover missing binding reservations, omitted failure publication
or payload containment, and an affinity intersection that poisons the mask lock before worker
signaling. Without binding reservations, early pool teardown can prevent a sibling initializer
from reaching a handshake already awaited by another initializer.
These mutations violate lifecycle requirements, but another test
detecting the violation cannot release a waiter already stranded in a concurrent fixture.
Submission cleanup can release secondary payloads immediately when it holds no shared lock;
its release timing is not a public promise. Diagnostic-only mutations use the same
integration-only exclusion as other tracing
events. Description and worker-update destruction have direct, nonblocking containment tests.

The native admission forwarder and task execution wrapper share their underlying coordination
exclusions. Removing either can omit an initializer or task-provided handshake. Cancellation
retains task captures for recovery, including senders, so blocked receivers cannot rely on
disconnection. Detecting cancellation alongside every lifecycle handshake would require a
separate completion-selection protocol throughout these fixtures. Ordinary tests retain real
thread startup, execution, cancellation recovery and cleanup coverage rather than replacing
those scenarios solely to mutate these coordination boundaries.

## Initialization benchmarks

The Criterion `vicinal/initialization` group compares lazy and eager startup separately from
steady-state dispatch. Both modes use the same fixed processor-local worker count and a caller
pinned to the eager selection's single processor. The first submission therefore uses a group
started during construction rather than starting another group. No application initialization
callback runs, so the comparison isolates the library's startup costs.

The `create` cases time `PoolBuilder::build()`, including eager worker readiness. Builder
configuration and processor-selection cloning happen outside measurement. The `first_task` cases
build a fresh pool and acquire its scheduler outside measurement, then time regular submission
through successful join-handle completion using the same small CPU-only task as the dispatch
benchmarks. No task has previously run on that pool, so both modes include first-use task storage
and result-channel allocation; lazy submission also includes worker startup.

Per-iteration batching keeps pool teardown and worker waits outside both measurements and finishes
them before preparing another pool. Criterion warmup also uses fresh pools rather than warming
the pool that a later iteration measures. These wall-clock comparisons include OS scheduling and
worker creation, so `.cargo/bench_history.toml` excludes the entire group from automated analysis
while retaining results for manual inspection. They have no Callgrind counterpart.

## Inspection benchmarks

The Criterion `vicinal_introspection/inspection` group uses worker-free custom policies with one and
64 groups.
Pool binding and output-buffer reservation remain outside measurement. Separate cases time
group-membership capture, a fresh full numeric export and a full export including on-demand
descriptions. The description case reuses a pre-sized buffer whose per-group capacity covers the
longest fixed fixture row plus headroom for formatted identifiers and numeric fields. Every
iteration consumes and drops its iterator.

Each wall-clock batch also records the inspecting thread's processor time with `all_the_time`
and allocated bytes and allocation count with `alloc_tracker`. All trackers use thread spans over
that identical batch and the exact Criterion history identifier, keeping wall time and
thread-local resource observations correlated without merging the wall-clock measurement with
tracker teardown.

## Logging coverage

Pool lifecycle events use the pool implementation's tracing target, and task events use the
task wrapper's target, including events emitted by their internal coordination and cleanup
modules. Log filtering therefore follows the owning component rather than its helper layout.

Ordinary unit and integration test executables initialize permanent silent formatting
with `testing::init_tracing!()`. Existing private failure adapters can therefore exercise
logging expressions and formatters without adding public test APIs. Tests share the
enabled subscriber configuration without capturing or mixing their output.

The dedicated `tracing_coverage` integration binary instead owns a capturing subscriber
for its single test, allowing assertions about events emitted across worker threads.
Its scenarios use the public pool and scheduler APIs with simulated hardware, including
both locality policies, priorities, task panic payloads, retained schedulers and shutdown
during an outer unwind.

Failure-path logging needs no private failure adapter: dropping a disconnected task result
can fail on its worker, poisoned rejection can encounter a panicking capture, and queued
capture destruction can fail during shutdown. A blocked worker keeps those captures queued;
another queued capture releases it during cleanup. Explicit signals establish execution
and pool destruction waits for workers before output inspection. These scenarios exercise the
production failure boundaries without relying on scheduling delays or exposing internals.

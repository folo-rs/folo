# Queue and worker lifecycle

Each group eagerly stores regular and urgent queues. Storage layout, shard indexing and capacity
details appear in [Ownership and coordination](ownership-and-coordination.md). Each submitting
thread acquires the next shard index once during thread-local initialization, wraps it across the
64 shards and reuses that cached index for later submissions. A worker's home shard follows its
worker index, so urgent and regular scans rotate independently from that home. Workers check for
urgent work across shards before selecting regular work. A concurrent admission on another shard
can race with that selection, so this is a preference rather than a global dequeue guarantee.
User task code runs after the selected shard lock is released.

Queue insertion publishes shard lengths and the cumulative admission count while holding the shard
lock. Workers use the non-empty masks to find work without locking empty shards, and `queue_len()`
uses that information for current-backlog lookup. Group inspection instead reads the published
atomic counters across all shards without taking queue locks. These lock-free group observations
are approximate under concurrent activity because they do not form one atomic snapshot.

An empty-to-nonempty transition sets the shard's occupancy bit; an append relies on the existing
bit. Every successful enqueue still attempts to wake a sleeper after releasing the shard lock.

Parking conditionally begins with a bounded spin while a worker rechecks shutdown, policy revision
and both work bitmasks. The group's advisory `idle_spinning` hint gates that spin. Reserving a
worker's stable parking slot stores its `Thread` handle and publishes the one-past-the-highest
block index for notifier scans. Blocks lazily expand without changing existing worker identities.
On each wait, the worker sets its sleeping bit with `SeqCst` ordering. Before `thread::park()`, it
performs one final `SeqCst` poll for work, a policy update or shutdown, skipping park when an event
is present. A notifier that claims the sleeping bit calls `unpark()` to supply the wake token.
After waking, the worker rechecks exit conditions with `Acquire` ordering. Admission tries to claim
at most one advertised sleeper and calls `Thread::unpark` only after a successful claim, without
taking a queue or parking lock. Policy updates and shutdown clear every published block's sleeping
mask and unpark all claimed workers. Notifiers tolerate out-of-order block initialization by
skipping unpublished indexed blocks.

Policy selection happens before queue admission. On a new route the built-in policy serializes
group creation, publishes its initial policy state and requests the configured threads. It can
return the group ID without a handshake with those threads: the queues already exist. Established
routes do not repeat startup. A known submitting processor takes no registry lock and builds
no affinity mask.

Admission can finish before a lazily started worker enters `Worker::run()`. Introspection reports
the admitted task and queue depth in that interval without treating the observation as worker
readiness or a reservation. Worker participation remains the separate metric exposed by the
worker lifecycle handshake.

`Worker::run()` enters pool participation, waits for policy binding to return, runs the optional
policy update and the application's initializer, emits `WorkerJoined`, then enters the worker loop.
Only construction waits for binding-time initialization or cancellation, whether or not the caller
supplied an eager selection. Shutdown waits for participating workers to leave `run()`, not for
their policy-owned OS threads to exit.

## Worker initialization

The pool's shared configuration owns an optional initialization callback. Workers
take a temporary shared reference before entering the task loop; task execution has no
callback lookup or additional allocation. Failed construction releases the callback after
the participation barrier, independently of any policy-owned worker handles that still
exist. The builder and schedulers do not expose the callback for invocation.
Its captures need not be unwind-safe because invocation happens only within the worker's
infrastructure-failure boundary, which initiates stop and poisoning on panic.

Initial policy setup and `thread_init` run on the worker, inside pool failure handling and outside
pool-state locks. A lazy initializer can submit work to the same group: publishing the route
does not depend on the worker making progress. Different workers may initialize concurrently.
Participation covers initialization as well as task execution so shutdown cannot release the
worker's resources while an initializer still uses them.

## Eager construction

The builder owns its optional processor selection and resolves final configuration only at build
time. It constructs the runtime and worker-group registry before calling policy `bind()`.
If binding or worker infrastructure unwinds, the runtime signals every registered group and waits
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

Lazy and eager startup share `Worker::run()`. Registered workers wait on the runtime's binding
condition before invoking their initial update, tracing or initializer. The worker lifecycle
mutex serializes that wait with binding completion and stop publication, preventing lost wakeups.
Failed binding publishes stop before releasing the condition; waiting workers leave without
initialization, and construction waits for their participation to end. No user callbacks run
under this mutex.

Eager binding first seeds every selected
group's permitted processor set, then reserves and starts every selected worker. The builder
closes the binding reservation phase after `WorkerPolicy::bind()` returns and waits for each
reservation to reach the end of `thread_init()` (and `WorkerJoined`) or be cancelled by dropping
the unrun `Worker`.
Callbacks can overlap across groups. A callback panic initiates every group's stop and ends the
reservation wait. The builder still waits for participating workers to leave before converting
the selected primary failure into a `BuildError`.
An eager thread creation refusal instead returns a `BindError` carrying the group's locality and
original I/O error. The failed-binding path stops and waits for participating workers before
returning a `BuildError`. Lazy thread creation refusals still use the submission failure path.

The first submission from an eager processor needs neither startup nor membership expansion.
Other processors retain the ordinary lazy-startup and cumulative-expansion behavior.

## Affinity and failure coordination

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
boundary. The worker hot loop checks only its group-local shutdown flag before policy updates
and task execution, avoiding pool-wide mutable state on the hot path; stop publication fans out
to every registered group's flag, and pool-wide runtime state is consulted only on failure or
exit paths. This fan-out is sequential and workers observe their group-local atomics independently.
Shutdown and poisoning are therefore eventually consistent: a worker that has passed its local
stop check can still start an already-dequeued task while another group has already received and
acted on its signal. Admission closure is the pool-wide transition; execution cessation becomes
global only after every participating worker leaves its loop and the shutdown waiter completes.

Panics from called hooks and observer methods enter the same infrastructure boundary. A group-start
coordination guard completes `GroupAdded` state even when notification unwinds. Worker exit
accounting first removes group participation, then emits `WorkerLeft`. This normally happens
after the work loop ends, but a `WorkerJoined` callback panic causes it before the worker enters
that loop. A separate runtime RAII guard keeps the shutdown waiter blocked until the callback
finishes and prevents a callback failure from stranding it. `WorkerCore::execute_task` reserves and
publishes a called callback failure, closing admission and making the poison cause claimable, before
dropping the task and delivering its pending joined result. Deferred diagnostics and failure
reporting finish afterward, so synchronous wakers awakened by joined-result delivery observe the
poisoned state and can claim the original failure. Destructor failures follow their owning cleanup
boundary.

Whichever infrastructure failure reaches the poison slot first records its payload and closes
admission as a single decision with respect to submissions. Once recorded, that cause is never
overwritten; before a payload is saved in the poison slot, concurrent failures or a panic raised
while handling an earlier failure can win the slot. Do this before tracing, dropping captures or
waking code that can re-enter the pool. Keep a diagnostic description independent of payload
ownership, release the failure lock, then emit the error event at the failure site. That way
reporting does not require another API call, and a subscriber cannot deadlock the pool or replace
its cause. Use the panic message when available; arbitrary Rust panic payloads need not be
printable.

Once a pool exists, a boundary that can directly propagate its own failure claims it before
running callbacks that could reenter. Otherwise, a submission can take the recorded payload
exactly once across all schedulers, including while failure cleanup or notification is still
running. Retain the poisoned state after transfer so every other submission rejects work without
reporting the same payload again. Pool destruction does not claim an already-recorded cause:
schedulers can outlive the pool. Secondary failures after the poison slot is populated get
separate diagnostics where possible, without overwriting the recorded cause.

Construction waits for failure reporting to finish even if the publisher is a policy thread
that never ran a worker. Submissions never wait for reporting: a callback can itself submit.

Shutdown closes admission, signals every registered group, drains queues and waits for
participating workers. Each group publishes its group-wide shutdown flag, then acquires and
releases every shard's queue lock as a barrier. This per-shard lock pass lets in-flight queue
insertions settle before the group broadcasts and drains. Any submission that acquires a shard
after that pass observes shutdown under the lock and cannot insert. Enqueue checks the runtime and
group shutdown state while holding its selected
queue lock. A group created by a retained scheduler after clean shutdown is terminal and cannot
start workers or retain work. Poisoned pools reject group creation entirely.
Draining pops tasks under the queue lock and destroys them outside it; reentrant callbacks
observe the terminal pool state. A cleanup panic can itself be the first cause of poisoning.
The drain races normally with workers: a worker may dequeue a task before its group observes the
stop and may start that task after stop publication has begun elsewhere. The public contract does
not treat an individual task's queue position as a guarantee of cancellation.
Contain queue-cleanup failures so shutdown still drains other work and waits for participating
workers, including when pool destruction is already unwinding. Queued capture and initializer
destruction retain their established infrastructure-poison behavior rather than turning into an
unrelated shutdown outcome. Bound-policy destruction also poisons, but it occurs only when the
last scheduler and pool owner release the shared inner owner, so a retained scheduler cannot
claim that failure. Dispose of an
unclaimed payload outside locks when the last owner goes away; guard against its destructor
panicking without recursively invoking a failing diagnostic subscriber or destructor.
Exceptional payload disposal has a finite attempt budget. A destructor can always produce
another panicking payload, so cleanup deliberately forgets any terminal remainder rather than
running an unbounded chain. Ordinary terminating chains still release their captures.
Clean shutdown permits retained schedulers to cancel submissions normally. Poisoning
takes precedence over shutdown, permanently rejecting every submission with a panic.

During hook release, `PoolStopped` callback failure follows the ordinary infrastructure boundary
and remains pool poison even during an outer unwind. Final hook-destructor failure follows its
registration cleanup boundary: it is propagated and claimed when shutdown is not already
unwinding, while an existing unwind preserves Rust's natural double-panic behavior. The shutdown
release guard still detaches all remaining registrations.

## Mutation-test termination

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

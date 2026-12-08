# Scheduling and lifecycle

## Scheduling

All regular/urgent and joined/fire-and-forget submissions that reach worker-group routing use
the selected policy. A submission that detects clean shutdown before routing bypasses the
policy; selection does not guarantee acceptance if shutdown starts before queue admission.
The scheduler can queue a task before any worker has entered the group. A built-in policy
may start threads on first submission, but submission does not wait for those threads to run,
apply affinity or finish initialization. Each worker finishes its own setup before it executes
a task; it does not wait for other workers to finish theirs.
Regular and urgent work use separate priority classes. Workers prefer urgent work, but
tasks within a class may execute in any order and urgent work does not preempt a task that
is already running.

Tasks with join handles return `Result<R, TaskError<R>>` asynchronously. Successful execution
returns `Ok(value)`. `is_cancel()` identifies cancellation before the body was called;
`is_panic()` identifies a panic during execution. Task panics do not automatically unwind
the awaiting caller. Fire-and-forget tasks discard their output and report panics through tracing.

`into_body()` recovers a cancelled task as `impl FnOnce() -> R + Send + 'static`, preserving its
captures so callers can execute it directly or submit it elsewhere. `into_panic()` recovers
the original panic payload for inspection or resumption. Both return `Result<_, Self>`,
preserving the error when its outcome does not match the requested extraction.
Dropping a join handle does not cancel execution.

For error reporting without recovery, `into_diagnostic()` consumes the task error and releases
the original body or panic payload. It returns an opaque `Error + Send + Sync + 'static` that
retains the message, source chain, backtrace and enrichment. Recovery state itself remains
`Send`-only; converting to a diagnostic does not require synchronization or message flattening.

## Shutdown

Dropping the pool stops accepting work and waits for participating workers to leave `Worker::run()`.
It does not join policy-owned operating-system threads.
Queued tasks that have not begun execution may be cancelled. Callers that require completion
await the corresponding join handles before dropping the pool. Cancellation completes joined
handles even when schedulers remain alive. Joined task captures remain available until their
handle, error or recovered body is dropped, or the recovered body executes. Fire-and-forget
cancellation releases captures during shutdown.
Pool shutdown and poisoning are eventually consistent across workers. Workers observe these
state transitions through their worker-group signals. After a transition starts, an individual
worker that has not yet observed its signal may still begin a task that was already queued in
its group. Publication therefore does not immediately prevent all task execution across the
pool. A drop waits for participating workers to observe the stop and leave `Worker::run()`, after
which no more pool-tracked task execution remains.

Task submissions through retained schedulers that observe clean shutdown are cancelled without
execution. A submission returns normally; a joined task submission yields a recoverable
cancellation. Keep a pool owner until required work finishes and do not release the last owner
from one of its worker callbacks. Capture a scheduler for follow-up submissions.

## Infrastructure failures

A panic in policy selection, worker setup, initialization, a worker update, a hook callback or
a task observer poisons the whole pool. The pool closes admission and begins stopping workers,
draining work that can still be cancelled and letting tasks already executing finish. Poisoning
has the same eventual-consistency boundary as shutdown: a queued task may still begin on a
worker that has not yet observed its group's signal. Joined handles for cancelled tasks retain
their bodies; they do not carry the failure that poisoned the pool. A panic in a task body is a
task failure and does not poison the pool.

Vicinal emits an error-level tracing event when an infrastructure failure records the pool's
poison cause, even if nobody submits another task. With tracing enabled, the application can
identify the pool and see the panic message when the payload carries one. Recording the event
does not consume the recorded panic payload.

Once a panic payload is recorded in the pool's poison slot, later failures during cleanup,
callbacks or tracing do not overwrite it. Before a payload is recorded, concurrent failures or
a panic raised while handling an earlier failure can win that slot; poisoning guarantees no
overwrites rather than a global ordering across failures. Some operations propagate a detected
panic directly to their caller. Otherwise, the first submission encountering the poisoned state
resumes the recorded panic, including during failure cleanup or notification. Once that recorded
panic has been reported, submissions to the poisoned pool panic with a generic message. This
applies across scheduler clones, task priorities and fire-and-forget calls. A worker panic after
a submission returns cannot retroactively fail the call.

An observer factory runs only after routing succeeds. If it creates an observer, terminal
callbacks and observer cleanup follow the submission, worker, or shutdown boundary that owns the
task. A routing panic occurs before observer creation and cannot produce an observer notification.

Dropping `Pool` still closes admission, signals participating workers to stop and waits for them
to leave, but it does not take or rethrow an already-recorded cause. A `PoolStopped` callback
panic during that drop poisons the pool through the shutdown boundary, where its cause remains
claimable by a retained scheduler, including when pool destruction is already unwinding. Queued
task and initializer cleanup retain their normal poison behavior during shutdown and can leave a
cause claimable by a retained scheduler. Bound-policy cleanup runs only after the last scheduler
releases the shared pool owner, so it cannot produce a cause for a retained scheduler to claim.
A panic from final hook registration destruction follows that registration's cleanup boundary
after required hook cleanup finishes. A retained scheduler can report an earlier worker or
submission cause after pool shutdown.
If nobody ever claims the cause, the error event is its report; destruction is not a second
reporting channel.

Construction is the exception: `PoolBuilder::build()` waits for workers reserved during
binding to initialize or for their reservations to be cancelled. Worker initialization and
initial policy updates start only after binding returns successfully. A policy must return
from binding without waiting for worker initialization or readiness. A binding or worker startup
failure starts construction shutdown. The builder waits for participating workers to leave and
returns `BuildError`, never a partial pool. If the operating system refuses to start an eager
worker, the error identifies the group's locality and retains the original I/O error in its source
chain.
Initialization side effects are not reversible, and the pool cannot forcibly terminate a callback
that does not return.

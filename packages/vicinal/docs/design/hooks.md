# Lifecycle hooks

Vicinal exposes pool, worker, and task observation through hooks configured on `PoolBuilder`.
Registrations are fixed when `build()` succeeds. Repeated setter calls replace the prior callback.

## Infrastructure failure boundary

Called hook or observer methods run inside the operation's infrastructure-failure boundary. A
panic poisons the pool. The pool calls no hook while holding queue or registry locks. Destruction
failures follow the cleanup boundary that owns the callback, observer, or guard.

## Pool and worker lifecycle

`PoolBuilder::on_lifecycle` observes group addition, worker join and exit, pool poisoning, and
pool stop. Lifecycle events are eventually consistent notifications, not globally ordered barriers
across threads; for example, `GroupAdded`, `WorkerJoined`, and `PoolStopped` are not promised to
appear in a single global order relative to one another across groups or concurrent callers. A
`PoolStopped` event marks the end of pool-tracked worker participation (when participating workers
leave `Worker::run()`) and builder initializer release; it does not wait for policy-owned
operating-system threads to exit. Similarly, other workers may observe and react to shutdown or
poisoning through their own group after `PoolPoisoned` begins publication, so an already-queued
task can still start before that worker observes the transition.

## Pool task observers

`PoolBuilder::on_task` accepts a factory `Fn(TaskInfo<'_>) -> O` where `O: TaskObserver`. Each
submission invokes the factory once on the submitting thread after routing succeeds. `TaskInfo`
contains the pool name, selected worker group, priority, caller source location, and the byte size
of the submitted closure.

The factory may inspect ambient submission state and allocate correlation metadata. A returned
observer follows one task to exactly one terminal disposition. `TaskObserver::started` runs on the
worker immediately before the task body. Its returned guard remains alive across body execution
and drops on that worker before `completed`. `TaskObserver::completed` runs once with `Returned`,
`Panicked`, `Cancelled`, or `NotAdmitted`.

Routing happens before observer construction. A routing failure therefore does not invoke the
factory or notify an observer. After a factory returns, queue rejection reports `NotAdmitted`. A
task admitted but not executed reports `Cancelled`. For joined cancellation, the observer's
`completed` call runs with `Cancelled` or `NotAdmitted` before the joined handle receives the
original closure in `TaskError`. The joined handle still receives the original closure if
observer completion panics.

`Option<O>` implements `TaskObserver`. A `None` observer still uses the hooked submission path but
performs no user callbacks.

After shutdown starts, retained `Scheduler` values cancel cleanly without invoking the factory.
The factory may remain alive while retained schedulers keep the pool runtime alive, and is dropped
when no remaining owner needs it. A completion callback on one worker does not imply that other
workers have already observed the same pool-level transition.

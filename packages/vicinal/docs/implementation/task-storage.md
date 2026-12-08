# Task storage

Each submitting thread owns a heterogeneous object pool through thread-local storage. This supports
the [balanced-workload tenet](../design.md#target-workload): threads on each submitting processor
allocate from their own uncontended local pool. Single-producer fan-out intentionally concentrates
allocations on one thread rather than adding synchronization for a non-target workload. The pool
routes task layouts to reusable slots. An owning handle can be queued, executed, and released on
another thread without accessing that thread-local pool object.

Joined-task result channels come from a separate `EventLake` owned by that submitting thread.
This removes contention between submitting threads. As with task storage, rented endpoint handles
retain the lake's backing plurality storage after their submitting thread exits.

Unhooked tasks reserve and initialize one task box. Hooked tasks reserve two uninitialized boxes
from the submitting thread's pool in one thread-local lookup: an `ObserverSlot<O>` and an
`ObservedTask<B>`. The submitting thread leaves the lookup before invoking the observer factory or
writing either value. The observer box is then coerced to `dyn ErasedTaskObserver`, and the task box
is coerced to `dyn VicinalTask`.

This ordering lets factories submit additional work on the same thread without recursive
thread-local access. Pool slots remain reusable and release lock-free from their owning handles
after execution or cancellation. A handle retains its pool chunks through atomic reference counting
if its submitting thread exits first.

Joined wrappers retain the original body and result sender until execution consumes them. Dropping
an unexecuted wrapper sends cancellation with that original body. Observer completion runs before
cancellation becomes visible and a cancellation guard preserves the body if observer completion
panics.

`TaskError` owns recovery state separately from its shared diagnostic source. Task captures and
panic payloads therefore need only be `Send`, not `Sync`. Inspection does not expose or mutate
user state, and extraction transfers exclusive ownership through the error. `TaskPanic` owns task
panic payloads across either result-channel endpoint: ordinary destruction uses the protected
panic-payload disposal boundary so a payload destructor cannot poison the pool, while
`into_panic()` transfers disposal responsibility to the caller. Cancelled captures remain in the
result until `into_body()` recovers them or the result is discarded.

`into_diagnostic()` drops recovery state and moves the existing `OhnoCore` into a private,
payload-free error. This preserves the original source chain, backtrace, and enrichment without
formatting them into a new message or requiring recovery payloads to be `Sync`. Conversion exposes
the resulting value through standard `Error + Send + Sync + 'static` bounds. A panicking recovery
payload destructor propagates its panic before conversion returns.

Normal execution, panic results, and cancellation all retain the original channel behavior while
observed tasks add the observer box and pending terminal handoff.

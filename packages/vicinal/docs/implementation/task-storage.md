# Task storage

Each submitting thread owns a heterogeneous object pool through thread-local storage. This supports
the [balanced-workload tenet](../design.md#target-workload): threads on each submitting processor
allocate from their own uncontended local pool. Single-producer fan-out intentionally concentrates
allocations on one thread rather than adding synchronization for a non-target workload. The pool
routes task layouts to reusable slots. An owning handle can be queued, executed, and released on
another thread without accessing that thread-local pool object.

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

Result channels use a separate typed pool. Normal execution, panic results, and cancellation all
retain the original channel behavior while observed tasks add the observer box and pending terminal
handoff.

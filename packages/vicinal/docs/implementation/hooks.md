# Hook implementation

`PoolHooks` owns lifecycle callbacks and one type-erased task-observer factory. Immutable presence
flags keep the ordinary task path free of observer allocation and wrapper overhead. Pool shutdown
detaches both registry slots after `PoolStopped` and then drops the detached captures.

Each worker group retains immutable task dispatch containing the pool name and the observer factory.
Submission first selects a group. It reserves two uninitialized slots from the submitting thread's
heterogeneous `MultiPool`: one `ObserverSlot<O>` and one `ObservedTask<B>`. Both reservations happen
in one thread-local lookup. The lookup finishes before the observer factory runs, so reentrant
submission and all initialization proceed without borrowing the thread-local pool.

`ObserverSlot<O>` implements `ErasedTaskObserver` with pinned receiver methods. The concrete
observer may be `!Unpin`; pin projection exposes only the internal `Option<O>` to the adapter. The
observer is consumed by `completed`, so a panicking terminal callback or consuming destructor cannot
be retried. A worker invokes `run_started`, which holds the observer's worker-local guard across the
body continuation.

`ObservedTask` stores the body, observer box, pending terminal result, admission bit, and spawn time.
Scheduling-delay and execution-time metrics surround the same execution path used by ordinary tasks.
The body continuation installs pending terminal state directly into `ObservedTask` before a guard can
panic during destruction. Pinned-drop then repeats neither body execution nor observer consumption:
it reports the available terminal disposition and delivers the joined result or original cancellation
body.

Submission, worker execution, and shutdown drainage retain their existing outer panic boundaries.
The observer adapter does not add nested `catch_unwind` boundaries.

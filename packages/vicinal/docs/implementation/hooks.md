# Hook implementation

`PoolHooks` owns lifecycle callbacks. `PoolRuntime` owns one immutable type-erased task-observer
factory through `TaskDispatch`. When no task-observer factory is registered, submissions take the
ordinary task path free of observer allocation and wrapper overhead. Shutdown prevents further
factory invocation before task construction once observed on the submitting thread.

Every scheduler resolves groups through a shared `PoolInner`, whose runtime owns the task dispatch.
Submission borrows the dispatch while the runtime remains live, so task construction performs no
dispatch lock or reference-count operation. It reserves two uninitialized slots from the
submitting thread's heterogeneous `MultiPool`: one `ObserverSlot<O>` and one `ObservedTask<B>`.
Both reservations happen in one thread-local lookup. The lookup finishes before the observer
factory runs, so reentrant submission and all initialization proceed without borrowing the
thread-local pool.

`ObserverSlot<O>` implements `ErasedTaskObserver` with pinned receiver methods. The concrete
observer may be `!Unpin`; pin projection exposes only the internal `Option<O>` to the adapter. The
observer is consumed by `completed`, so a panicking terminal callback or consuming destructor cannot
be retried. A worker invokes `run_started`, which holds the observer's worker-local guard across the
body continuation.

`ObservedTask` stores only task-unique state: the body, observer box, pending terminal result,
admission bit, and spawn time. Workers and cancellation paths supply `PoolRuntime` when invoking
terminal observation. Scheduling-delay and execution-time metrics surround the same execution
path used by ordinary tasks. The body continuation installs pending terminal state directly into
`ObservedTask` before a guard can panic during destruction. A local cleanup guard handles unwinding;
pinned-drop remains a fallback for task owners that do not supply a runtime.

Submission, worker execution, and shutdown drainage retain their existing outer panic boundaries.
The observer adapter does not add nested `catch_unwind` boundaries.

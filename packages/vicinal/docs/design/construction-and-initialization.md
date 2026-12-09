# Construction and initialization

## Eager construction

`PoolBuilder::eager` takes ownership of a nonempty `ProcessorSet` without starting workers.
`build()` passes the selection to the selected policy during `bind()`.
Repeated calls replace the selection; `build()` uses the final policy, hardware, name, hooks and
initialization callback regardless of setter order. A custom policy decides how the eager
selection maps to worker groups and may ignore it.

Regardless of eager selection, the builder waits after `bind()` returns for workers reserved
during binding to finish initialization or for the policy to cancel their reservations by
dropping the unrun workers. The policy must run or drop those workers without waiting for
`build()` to return. Workers reserved after `bind()` returns are not part of this wait.

The selection must belong to the pool's hardware instance. The pool validates the complete
selection before starting workers, including hardware identity rather than only numeric CPU IDs.
A mismatch returns `BuildError` without invoking the selected policy. Construction leaves the
calling thread's affinity unchanged.

Processor-local pools start the configured count for every selected processor, pinned individually.
Regional pools start the count for each distinct represented region, with affinity limited to
the selected processors in that region. System pools start their count once with the full selected
set as affinity. Shared workers may use selected processors before those processors submit work.
The pool respects the exact selection without independently applying a quota or widening regions.

With a built-in policy, successful eager construction means every worker required by the
eager selection has applied affinity and completed its initialization callback. The callback's
effects are visible to the constructing thread. This prepares workers, not task-specific
storage, application caches or a guaranteed sleeping state.

Selection seeds membership rather than restricting future task submissions. Task submissions
from other eligible processors create missing worker groups lazily or expand existing shared
groups. The worker group API and built-in policies never remove individual workers, and
built-in shared groups never remove processors from the set on which their workers may run.

## Worker thread names

`PoolBuilder::name` supplies an identifier included in thread names created by built-in policies.
The naming format and the identifier's position within it are unspecified. Custom policies can
read the identifier with `BindContext::pool_name()` when naming their own threads.

## Worker initialization

`PoolBuilder::thread_init` lets the pool owner configure thread-local state on each worker.
The optional function runs once per worker, after initial affinity setup and before that
worker executes any tasks. Built-in policies do not invoke it when building a lazy pool;
with eager selection, they initialize every selected worker. Repeated setters replace the function.

Initialization on different workers may overlap without a guaranteed order, and task submission
does not wait for it. Construction waits for workers reserved during binding to finish initialization.
Workers can therefore initialize independently, and an initializer may submit work to its
pool. Initializers must preserve affinity, must not wait for work submitted to the same
pool and must not shut down that pool. Initializers for binding-time workers must not depend on
construction returning, including to publish a scheduler for their own pool. They run with the worker
group's full initial permitted processor set. A panic is an infrastructure failure that stops and
poisons the pool, rather than a task failure. The stop converges through worker groups as
described by the [shutdown contract](scheduling-and-lifecycle.md#shutdown); it is not an immediate
global barrier.

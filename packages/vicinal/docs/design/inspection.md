# Pool inspection

`Pool::name()` returns the configured or generated pool name, and `Pool::is_poisoned()` observes
whether the pool is currently poisoned. `Pool::inspect_groups()` captures the worker-group IDs
present at call time and streams a `GroupSample` for each captured group. It is an observational
interface, not a worker-management API.

As the caller iterates, each group is resolved individually and sampled for its participating-worker
count, regular queue depth, urgent queue depth and cumulative admitted-task count. A yielded sample
retains those numeric values; later observations use a new `Pool::inspect_groups()` call. Under
concurrent activity, `regular_queue_len`, `urgent_queue_len`, and `admitted_tasks` are approximate
and may each combine observations from different instants, while `worker_count` is a separate
observation. Group descriptions remain borrowed formatters. Only caller formatting invokes the
policy formatter, outside queue synchronization, and the text can change, be empty or duplicate
without affecting group identity.

Inspection cannot add workers, admit work, route tasks or change shutdown and failure ownership.
`Pool::is_poisoned()` only observes the current state: it neither takes the recorded infrastructure
failure nor emits a report.

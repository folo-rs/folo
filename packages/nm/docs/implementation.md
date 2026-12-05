# nm implementation

The [`nm` design](design.md) defines the user-visible behavior owned by this package family.
This guide describes the internal boundaries that preserve that behavior.

## Package boundary

The published `nm` package is the public API shell. It selects and re-exports the public
surface implemented by the private `nm_impl` package. Keeping implementation dependencies
behind this shell prevents internal helpers and storage choices from becoming accidental
API while allowing examples, documentation, and re-export contract tests to live with the
owning package.

Preassembled report, event and histogram constructors are ordinary free functions in
`nm_impl`, not inherent methods on the shell's re-exported types. They reuse report
assembly without registering events and require no optional dependencies or substantial
fixture implementation, so they compile without a private feature. The shell's explicit
re-exports exclude these constructors.

## Publishing models

Pull publishing writes observations to storage that report collection can inspect directly.
It favors automatic visibility over the lowest possible observation overhead.

Push publishing writes to thread-local storage associated with a metrics pusher. Publication
copies the latest local state into report-visible storage via `copy_from`. Unchanged event
state can be skipped during later publications because observation counts advance whenever data
changes. This favors a cheaper observation path while making publication an explicit owner
responsibility.

## Observation storage

Each event handle owns publication-model-specific observation storage and a cached
low-precision clock. Event handles remain single-threaded so observation can use local
mutation without synchronization overhead on the hot path.

Registration connects a thread-local event handle to process-wide reporting by event name
and histogram configuration. The global registry records the canonical histogram buckets from
the first registration of each event name and applies them to every subsequent registration of
that name across all threads, ignoring later metadata. On a given thread, duplicate pull
registrations share one observation bag, and repeated registrations of the same event name on
the same metrics pusher reuse that pusher's local/global bag pair. Distinct pushers receive
separate global bags so they do not overwrite one another during `copy_from`. Thread teardown
merges the thread's report-visible observations (all pull observations and the last published
snapshot of push observations) into a single process-wide archive map, which is always compatible
because every bag for an event name shares its canonical buckets. Any bag still referenced by a
writable handle during thread teardown is retained separately until that handle is dropped so
later destructor pushes remain visible without overwriting archived totals.

## Report assembly

Report collection snapshots registered report-visible storage, groups snapshots by event
name, and combines their count, sum, and bucket counts. The resulting event metrics are sorted
by name to make human-readable output deterministic. Reports own their snapshots, so callers
can inspect or render them without holding registry access.

## API contract validation

The shell's integration test names every re-export and asserts the thread-safety and unwind
traits of concrete exported types and publication specializations. This guards item
reachability and type-level contracts at the public package boundary.

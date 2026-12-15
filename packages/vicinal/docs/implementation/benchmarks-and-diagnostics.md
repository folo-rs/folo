# Benchmarks and diagnostics

## Initialization benchmarks

The Criterion `vicinal/initialization` group compares lazy and eager startup separately from
steady-state dispatch. Both modes use the same fixed processor-local worker count and a caller
pinned to the eager selection's single processor. The first submission therefore uses a group
started during construction rather than starting another group. No application initialization
callback runs, so the comparison isolates the library's startup costs.

The `create` cases time `PoolBuilder::build()`, including eager worker readiness. Builder
configuration and processor-selection cloning happen outside measurement. The `first_task` cases
build a fresh pool and acquire its scheduler outside measurement, then time regular submission
through successful join-handle completion using the same small CPU-only task as the dispatch
benchmarks. Task storage lives in thread-local storage ([task-storage.md](task-storage.md)) and
reuses slots on the submitting thread across fresh pools; the result-channel backing storage is
similarly thread-local and reused across fresh pools. In lazy mode, worker startup is cold on the
first task of a fresh pool.

Per-iteration batching keeps pool teardown and worker waits outside both measurements and finishes
them before preparing another pool. Criterion warmup also uses fresh pools rather than warming
the pool that a later iteration measures. These wall-clock comparisons include OS scheduling and
worker creation, so `.cargo/bench_history.toml` excludes the entire group from automated analysis
while retaining results for manual inspection. They have no Callgrind counterpart.

## Balanced scaling benchmarks

The `vicinal/spawn/balanced` and `vicinal/spawn/task_hooks` groups exercise the balanced
multi-processor target workload from [the design document](../design.md#target-workload). They use
`WorkersPerProcessor::new(nz!(1_u32))` with eager startup and one pinned producer thread per
selected processor through `many_cpus::ProcessorSet::spawn_threads`. Producer threads remain alive
across Criterion iterations, keeping thread creation outside measurement and each producer's
thread-local task storage warm.

Producer and worker threads co-locate on each selected processor, so these cases measure
co-located dispatch throughput. Their throughput reports per-processor dispatch rate; equal rates
between the low and `every_processor` cases indicate ideal linear scaling across processors. The
single-caller batch cases under `vicinal/spawn/*_100` and `vicinal/fire_and_forget/*_100` remain
single-processor baselines for direct comparison with `thread::spawn` and `ThreadPool`.

The `vicinal/spawn/system_scaling` group applies the same balanced producer workload to a shared
`WorkersPerSystem` group. Its `one_processor` and `every_processor` cases select matching producer
and worker counts, isolating shared-group multi-producer and multi-worker scaling.

## Single-producer dispatch and parking benchmarks

The `vicinal/spawn/system_burst` group keeps one producer pinned to one processor and eagerly starts
one `WorkersPerSystem` worker per available processor. It times a warmed shared pool. `single`
measures one submission through completion, while `batch_100` measures a 100-task burst through
joined completion. The timings may include worker wake-ups, but they do not require workers to
park before submission.

The `vicinal/spawn/serial_handoff` group keeps the producer on one processor and compares one
worker with two workers in per-processor groups through serial joined-task handoffs. Each pool
starts eagerly and completes one unmeasured task before measurement. `WorkersPerProcessor`
disables idle spinning for both cases because each group selects only one processor. The
comparison therefore measures the one-versus-two-worker difference without an idle-spinning
hint difference.

The `vicinal/spawn/parking_scale` group times warmed full-pool batches at the low and high edges
of the target two-to-500-worker domain, from submission through joined completion. The
`2_workers` case uses two workers and two tasks that rendezvous at one barrier. The `500_workers`
case uses 500 workers and 500 tasks at one barrier, so the barrier ensures that all 500 workers
execute in every iteration. It does not require every worker to have parked first. Both pools start
eagerly on the available processors and complete an unmeasured rendezvous before measurement.
Each sample reuses one preallocated handle vector and includes wakes only when they happen. Flat
sampling keeps the full-domain case bounded despite the larger worker rendezvous.

## Built-in policy comparison benchmarks

The `vicinal/policies` Criterion group compares `WorkersPerProcessor`,
`WorkersPerMemoryRegion`, and `WorkersPerSystem` under the same hardware selection.
`WorkersPerProcessor` measures both one and two workers per processor to compare per-processor
worker scaling alongside the regional and system-wide policies. The other policies configure
worker counts that approximate one worker per processor. `WorkersPerMemoryRegion` uses
`ceil(processors / regions)` workers per region. The total is therefore
`regions × ceil(processors / regions)`. Because the rounded count applies to every region,
asymmetric processor selections can both over- and under-provision individual regions even when
the total matches; consider that effect when interpreting cross-policy timings. Each measurement
submits a fixed task batch, distributed evenly across producers pinned to every processor. Tasks
execute `simulate_work()`, giving every policy the same deterministic CPU-only workload.

Pool construction, eager worker startup, and the team's unmeasured warmup batch happen outside
measurement. Producer threads remain pinned across Criterion iterations, so measured time covers
dispatch and task completion rather than thread creation. Producers synchronize at Criterion
sample boundaries rather than after each batch, measuring sustained multi-producer throughput
without per-batch barrier overhead. The group is excluded by `.cargo/bench_history.toml` because
its concurrent workload depends on scheduler decisions, and results remain available for manual
inspection. It has no Callgrind counterpart.

## Inspection benchmarks

The Criterion `vicinal_introspection/inspection` group uses worker-free custom policies with one and
64 groups.
Pool binding and output-buffer reservation remain outside measurement. Separate cases time
group-membership capture, a fresh full numeric export and a full export including on-demand
descriptions. The description case reuses a pre-sized buffer whose per-group capacity covers the
longest fixed fixture row plus headroom for formatted identifiers and numeric fields. Every
iteration consumes and drops its iterator.

Each wall-clock batch also records the inspecting thread's processor time with `all_the_time`
and allocated bytes and allocation count with `alloc_tracker`. All trackers use thread spans over
that identical batch and the exact Criterion history identifier, keeping wall time and
thread-local resource observations correlated without merging the wall-clock measurement with
tracker teardown.

## Logging coverage

Pool lifecycle events use the pool implementation's tracing target, and task events use the
task wrapper's target, including events emitted by their internal coordination and cleanup
modules. Log filtering therefore follows the owning component rather than its helper layout.

Ordinary unit and integration test executables initialize permanent silent formatting
with `testing::init_tracing!()`. Existing private failure adapters can therefore exercise
logging expressions and formatters without adding public test APIs. Tests share the
enabled subscriber configuration without capturing or mixing their output.

The dedicated `tracing_coverage` integration binary instead owns a capturing subscriber
for its single test, allowing assertions about events emitted across worker threads.
Its scenarios use the public pool and scheduler APIs with simulated hardware, including
both locality policies, priorities, task panic payloads, retained schedulers and shutdown
during an outer unwind.

Failure-path logging needs no private failure adapter: dropping a disconnected task result
can fail on its worker, poisoned rejection can encounter a panicking capture, and queued
capture destruction can fail during shutdown. A blocked worker keeps those captures queued;
another queued capture releases it during cleanup. Explicit signals establish execution
and pool destruction waits for workers before output inspection. These scenarios exercise the
production failure boundaries without relying on scheduling delays or exposing internals.

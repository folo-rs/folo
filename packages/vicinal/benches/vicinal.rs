#![expect(missing_docs, reason = "benchmarks")]

use std::cell::Cell;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, Builder};
use std::time::{Duration, Instant};

use all_the_time::Session as TimeSession;
use alloc_tracker::{Allocator, Session as AllocSession};
use criterion::measurement::WallTime;
use criterion::{
    BatchSize, BenchmarkGroup, Criterion, SamplingMode, Throughput, criterion_group, criterion_main,
};
use events_once::EventPool;
use futures::executor::block_on;
use many_cpus::{ProcessorSet, SystemHardware};
use new_zealand::nz;
use testing::DefaultAllocator;
use threadpool::ThreadPool;
use vicinal::Pool;
use vicinal::hooks::{TaskEvent, TaskEvents};
use vicinal::policies::{WorkersPerMemoryRegion, WorkersPerProcessor};
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

#[global_allocator]
static ALLOCATOR: Allocator<DefaultAllocator> = Allocator::new(DefaultAllocator);

/// Keeps the low and high cases distinct without making each sample excessively long.
const TASK_BATCH_SIZE: usize = 100;

/// Matches the number of workers Vicinal assigns to each processor.
const THREADPOOL_WORKER_COUNT: usize = 2;

/// Makes it likely that every comparison-pool worker executes the pinning callback.
const THREADPOOL_PIN_TASK_COUNT: usize = 30;

/// Provides enough arithmetic to keep the task body observable without masking dispatch costs.
const WORK_STEP_COUNT: usize = 32;

/// Gives every worker enough short tasks for dispatch cost to dominate setup and timing noise.
const HOOK_TASKS_PER_WORKER: usize = 1000;

/// A deterministic input prevents the optimizer from replacing the task body with a constant.
const WORK_SEED: u32 = 42;

/// Standard LCG parameters provide inexpensive deterministic arithmetic.
const LCG_MULTIPLIER: u32 = 1_664_525;
const LCG_INCREMENT: u32 = 1_013_904_223;

thread_local! {
    /// Counts completed hooked tasks locally to each worker to avoid shared hot-path state.
    static FINISHED_HOOK_TASKS: Cell<usize> = const { Cell::new(0) };
}

/// Selects the worker topology used by the task-hook scaling scenarios.
#[derive(Clone, Copy, Debug)]
enum HookWorkerScale {
    One,
    EveryProcessor,
}

/// Creates one pinned worker group per selected processor during pool construction.
///
/// Workers remain policy-owned so the benchmark can choose deterministic processor
/// membership without relying on affinity expansion from submission threads.
#[derive(Debug)]
struct HookScalingPolicy {
    scale: HookWorkerScale,
    /// Identifies the processor occupied by the benchmark's submitting thread.
    producer: ProcessorSet,
}

impl WorkerPolicy for HookScalingPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let available = context.hardware().processors();
        let producer_processor_id = self
            .producer
            .iter()
            .next()
            .expect("the producer processor set contains one processor")
            .id();
        let (workers, first_processor_index) = match self.scale {
            // Keep the single worker off the actual producer selection when the
            // hardware provides another processor. A one-processor host must share it.
            HookWorkerScale::One => (
                1,
                available
                    .iter()
                    .position(|processor| processor.id() != producer_processor_id)
                    .unwrap_or(0),
            ),
            HookWorkerScale::EveryProcessor => (available.len(), 0),
        };
        let mut groups = Vec::with_capacity(workers);

        for (index, processor) in available
            .iter()
            .skip(first_processor_index)
            .take(workers)
            .enumerate()
        {
            let group = context
                .groups()
                .add(format!("processor-{}", processor.id()));
            let affinity = available
                .to_builder()
                .filter(|candidate| candidate.id() == processor.id())
                .take_all()
                .expect("the selected processor belongs to the available processor set");
            let worker = group
                .add_worker()
                .on_update(move || affinity.pin_current_thread_to());

            Builder::new()
                .name(format!("{}-hook-scaling-{index}", context.pool_name()))
                .spawn(move || worker.run())
                .map_err(BindError::new)?;
            groups.push(group.id());
        }

        Ok(BoundHookScalingPolicy {
            groups,
            next: AtomicUsize::new(0),
        })
    }
}

/// Routes consecutive submissions across policy-created groups in stable round-robin order.
///
/// With one worker per group and each measured round containing the same number of tasks
/// per group, every intended processor receives its own bounded batch.
#[derive(Debug)]
struct BoundHookScalingPolicy {
    groups: Vec<WorkerGroupId>,
    // Relaxed access is sufficient because the counter only distributes admissions; no
    // other state becomes visible through it.
    next: AtomicUsize,
}

impl BoundPolicy for BoundHookScalingPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        let last = self.groups.len().saturating_sub(1);
        let index = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(if current == last {
                    0
                } else {
                    current.wrapping_add(1)
                })
            })
            .expect("round-robin update always supplies its next value");
        *self
            .groups
            .get(index)
            .expect("round-robin counter stays within the nonempty group list")
    }
}

/// A small, deterministic, CPU-only stand-in for a real task body.
///
/// These benchmarks measure the overhead of *dispatching* work onto a worker,
/// so the task body must be cheap and predictable. It performs no syscalls (see
/// `docs/benchmarks.md`), which would otherwise inject kernel and filesystem
/// noise unrelated to the scheduling under test. A handful of LCG steps seeded
/// with `black_box` gives a fixed cost the optimizer cannot fold away.
fn simulate_work() -> u32 {
    let mut value = black_box(WORK_SEED);
    for _ in 0..WORK_STEP_COUNT {
        value = value
            .wrapping_mul(LCG_MULTIPLIER)
            .wrapping_add(LCG_INCREMENT);
    }
    value
}

/// Shares affinity and measurement sessions across initialization and dispatch comparisons.
fn entrypoint(criterion: &mut Criterion) {
    // Retain the unpinned topology before the main thread narrows its own affinity for
    // the single-threaded controls.
    let hardware = SystemHardware::current();

    // Pin the main thread to a single processor to eliminate OS migration impact.
    let one_processor = hardware.processors().to_builder().take(nz!(1)).unwrap();
    one_processor.pin_current_thread_to();

    let allocs = AllocSession::new();
    let times = TimeSession::new();

    initialization(criterion, &one_processor);
    joined_dispatch(criterion, &allocs, &times, &one_processor);
    fire_and_forget_dispatch(criterion, &allocs, &times);
    region_contention(criterion, &one_processor);
    task_hook_scaling(criterion, hardware, &one_processor);

    // The sessions emit their summaries and JSON after every group has completed.
}

/// Separates pool construction from the first joined task on a fresh pool.
///
/// Both modes use the same pinned caller and worker capacity. The pool itself supplies
/// the worker threads; an additional harness pool would not contribute to either measurement.
fn initialization(criterion: &mut Criterion, one_processor: &ProcessorSet) {
    let mut group = criterion.benchmark_group("vicinal/initialization");
    // OS worker startup and teardown exceed the default window with linear sampling's
    // minimum triangular iteration schedule. Flat sampling retains the full sample count.
    group.sampling_mode(SamplingMode::Flat);

    for (name, eager) in [("lazy", false), ("eager", true)] {
        let builder = || {
            // Fix the number of workers per group to match the dispatch comparison, independently
            // of future changes to the library default. No application initializer is installed.
            let builder = Pool::builder().worker_policy(WorkersPerProcessor::new(nz!(2_u32)));
            if eager {
                builder.eager(one_processor.clone())
            } else {
                builder
            }
        };

        group.bench_function(format!("create/{name}"), |b| {
            b.iter_batched(
                &builder,
                |builder| black_box(builder.build().unwrap()),
                // Drop each pool and wait for worker shutdown outside measurement.
                // Larger batches would leave idle worker pools competing with later iterations.
                BatchSize::PerIteration,
            );
        });

        group.bench_function(format!("first_task/{name}"), |b| {
            b.iter_batched_ref(
                || {
                    let pool = builder().build().unwrap();
                    let scheduler = pool.scheduler();
                    // Do not submit warmup work: task slots and result channels must be cold.
                    (pool, scheduler)
                },
                |(_, scheduler)| {
                    let handle = scheduler.spawn(|| black_box(simulate_work()));
                    black_box(block_on(handle).unwrap());
                },
                // Keep pool creation, scheduler acquisition and teardown outside measurement.
                // Each iteration owns a fresh pool, including during Criterion's warmup.
                BatchSize::PerIteration,
            );
        });
    }

    group.finish();
}

/// Keeps joined task dispatch and its thread-based baselines in one comparison group.
fn joined_dispatch(
    criterion: &mut Criterion,
    allocs: &AllocSession,
    times: &TimeSession,
    one_processor: &ProcessorSet,
) {
    let mut group = criterion.benchmark_group("vicinal/spawn");

    spawn_regular(&mut group, allocs, times);
    spawn_urgent(&mut group, allocs, times);
    spawn_threads(&mut group, allocs, times);
    spawn_threadpool(&mut group, allocs, times, one_processor);

    group.finish();
}

/// Measures joined regular tasks individually and as a queued batch.
fn spawn_regular(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
) {
    let spawn_single_alloc = allocs.operation("vicinal/spawn/spawn_single");
    let spawn_single_time = times.operation("vicinal/spawn/spawn_single");

    group.bench_function("spawn_single", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        b.iter_custom(|iterations| {
            let _alloc_span = spawn_single_alloc.measure_process().iterations(iterations);
            let _time_span = spawn_single_time.measure_process().iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let handle = scheduler.spawn(|| black_box(simulate_work()));
                black_box(block_on(handle).unwrap());
            }

            start.elapsed()
        });
    });

    let spawn_100_alloc = allocs.operation("vicinal/spawn/spawn_100");
    let spawn_100_time = times.operation("vicinal/spawn/spawn_100");

    group.bench_function("spawn_100", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        b.iter_custom(|iterations| {
            let mut handles = Vec::with_capacity(TASK_BATCH_SIZE);

            let _alloc_span = spawn_100_alloc.measure_process().iterations(iterations);
            let _time_span = spawn_100_time.measure_process().iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                for _ in 0..TASK_BATCH_SIZE {
                    handles.push(scheduler.spawn(move || black_box(simulate_work())));
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the vector in the next iteration"
                )]
                for handle in handles.drain(..) {
                    black_box(block_on(handle).unwrap());
                }
            }

            start.elapsed()
        });
    });
}

/// Applies the same dispatch workloads to the urgent queue.
fn spawn_urgent(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
) {
    let spawn_urgent_single_alloc = allocs.operation("vicinal/spawn/spawn_urgent_single");
    let spawn_urgent_single_time = times.operation("vicinal/spawn/spawn_urgent_single");

    group.bench_function("spawn_urgent_single", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        b.iter_custom(|iterations| {
            let _alloc_span = spawn_urgent_single_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = spawn_urgent_single_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let handle = scheduler.spawn_urgent(|| black_box(simulate_work()));
                black_box(block_on(handle).unwrap());
            }

            start.elapsed()
        });
    });

    let spawn_urgent_100_alloc = allocs.operation("vicinal/spawn/spawn_urgent_100");
    let spawn_urgent_100_time = times.operation("vicinal/spawn/spawn_urgent_100");

    group.bench_function("spawn_urgent_100", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        b.iter_custom(|iterations| {
            let mut handles = Vec::with_capacity(TASK_BATCH_SIZE);

            let _alloc_span = spawn_urgent_100_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = spawn_urgent_100_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                for _ in 0..TASK_BATCH_SIZE {
                    handles.push(scheduler.spawn_urgent(move || black_box(simulate_work())));
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the vector in the next iteration"
                )]
                for handle in handles.drain(..) {
                    black_box(block_on(handle).unwrap());
                }
            }

            start.elapsed()
        });
    });
}

/// Provides the cost baseline of creating an operating-system thread for every task.
fn spawn_threads(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
) {
    let thread_single_alloc = allocs.operation("vicinal/spawn/thread_single");
    let thread_single_time = times.operation("vicinal/spawn/thread_single");

    group.bench_function("thread_single", |b| {
        b.iter_custom(|iterations| {
            let _alloc_span = thread_single_alloc.measure_process().iterations(iterations);
            let _time_span = thread_single_time.measure_process().iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let handle = thread::spawn(|| black_box(simulate_work()));
                black_box(handle.join().unwrap());
            }

            start.elapsed()
        });
    });

    let thread_100_alloc = allocs.operation("vicinal/spawn/thread_100");
    let thread_100_time = times.operation("vicinal/spawn/thread_100");

    group.bench_function("thread_100", |b| {
        b.iter_custom(|iterations| {
            let mut handles = Vec::with_capacity(TASK_BATCH_SIZE);

            let _alloc_span = thread_100_alloc.measure_process().iterations(iterations);
            let _time_span = thread_100_time.measure_process().iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                for _ in 0..TASK_BATCH_SIZE {
                    handles.push(thread::spawn(move || black_box(simulate_work())));
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the vector in the next iteration"
                )]
                for handle in handles.drain(..) {
                    black_box(handle.join().unwrap());
                }
            }

            start.elapsed()
        });
    });
}

/// Compares an external pool at the same worker count and processor placement.
fn spawn_threadpool(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
    one_processor: &ProcessorSet,
) {
    let threadpool_single_alloc = allocs.operation("vicinal/spawn/threadpool_single");
    let threadpool_single_time = times.operation("vicinal/spawn/threadpool_single");

    group.bench_function("threadpool_single", |b| {
        let pool = pinned_threadpool(one_processor);
        let event_pool = EventPool::<u32>::new();

        b.iter_custom(|iterations| {
            let _alloc_span = threadpool_single_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = threadpool_single_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let (tx, rx) = event_pool.rent();
                pool.execute(move || {
                    tx.send(black_box(simulate_work()));
                });
                black_box(block_on(rx).unwrap());
            }

            start.elapsed()
        });
    });

    let threadpool_100_alloc = allocs.operation("vicinal/spawn/threadpool_100");
    let threadpool_100_time = times.operation("vicinal/spawn/threadpool_100");

    group.bench_function("threadpool_100", |b| {
        let pool = pinned_threadpool(one_processor);
        let event_pool = EventPool::<u32>::new();

        b.iter_custom(|iterations| {
            let mut receivers = Vec::with_capacity(TASK_BATCH_SIZE);

            let _alloc_span = threadpool_100_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = threadpool_100_time.measure_process().iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                for _ in 0..TASK_BATCH_SIZE {
                    let (sender, receiver) = event_pool.rent();
                    receivers.push(receiver);
                    pool.execute(move || {
                        sender.send(black_box(simulate_work()));
                    });
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the vector in the next iteration"
                )]
                for receiver in receivers.drain(..) {
                    block_on(receiver).unwrap();
                }
            }

            start.elapsed()
        });
    });
}

/// Prepares the comparison pool outside measurement, using the same placement for both cases.
fn pinned_threadpool(one_processor: &ProcessorSet) -> ThreadPool {
    let pool = ThreadPool::new(THREADPOOL_WORKER_COUNT);

    // Submit more pinning callbacks than workers because the pool does not guarantee
    // which worker runs each callback.
    for _ in 0..THREADPOOL_PIN_TASK_COUNT {
        pool.execute({
            let one_processor = one_processor.clone();
            move || one_processor.pin_current_thread_to()
        });
    }
    pool.join();

    pool
}

/// Uses identical event-channel completion signaling for joined and fire-and-forget dispatch.
fn fire_and_forget_dispatch(criterion: &mut Criterion, allocs: &AllocSession, times: &TimeSession) {
    let mut group = criterion.benchmark_group("vicinal/fire_and_forget");

    spawn_with_event(&mut group, allocs, times);
    spawn_and_forget(&mut group, allocs, times);

    group.finish();
}

/// Measures joined submission while an explicit event, rather than its handle, signals completion.
fn spawn_with_event(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
) {
    let spawn_with_event_single_alloc =
        allocs.operation("vicinal/fire_and_forget/spawn_with_event_single");
    let spawn_with_event_single_time =
        times.operation("vicinal/fire_and_forget/spawn_with_event_single");

    group.bench_function("spawn_with_event_single", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        b.iter_custom(|iterations| {
            let _alloc_span = spawn_with_event_single_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = spawn_with_event_single_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let (tx, rx) = event_pool.rent();
                let _handle = scheduler.spawn(move || {
                    let result = black_box(simulate_work());
                    tx.send(());
                    result
                });
                block_on(rx).unwrap();
            }

            start.elapsed()
        });
    });

    let spawn_with_event_100_alloc =
        allocs.operation("vicinal/fire_and_forget/spawn_with_event_100");
    let spawn_with_event_100_time = times.operation("vicinal/fire_and_forget/spawn_with_event_100");

    group.bench_function("spawn_with_event_100", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        b.iter_custom(|iterations| {
            let mut receivers = Vec::with_capacity(TASK_BATCH_SIZE);

            let _alloc_span = spawn_with_event_100_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = spawn_with_event_100_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                for _ in 0..TASK_BATCH_SIZE {
                    let (sender, receiver) = event_pool.rent();
                    receivers.push(receiver);
                    let _handle = scheduler.spawn(move || {
                        let result = black_box(simulate_work());
                        sender.send(());
                        result
                    });
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the vector in the next iteration"
                )]
                for receiver in receivers.drain(..) {
                    block_on(receiver).unwrap();
                }
            }

            start.elapsed()
        });
    });
}

/// Measures fire-and-forget dispatch with the same completion signals as the joined comparison.
fn spawn_and_forget(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
) {
    let spawn_and_forget_single_alloc =
        allocs.operation("vicinal/fire_and_forget/spawn_and_forget_single");
    let spawn_and_forget_single_time =
        times.operation("vicinal/fire_and_forget/spawn_and_forget_single");

    group.bench_function("spawn_and_forget_single", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        b.iter_custom(|iterations| {
            let _alloc_span = spawn_and_forget_single_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = spawn_and_forget_single_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let (tx, rx) = event_pool.rent();
                scheduler.spawn_and_forget(move || {
                    black_box(simulate_work());
                    tx.send(());
                });
                block_on(rx).unwrap();
            }

            start.elapsed()
        });
    });

    let spawn_and_forget_100_alloc =
        allocs.operation("vicinal/fire_and_forget/spawn_and_forget_100");
    let spawn_and_forget_100_time = times.operation("vicinal/fire_and_forget/spawn_and_forget_100");

    group.bench_function("spawn_and_forget_100", |b| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        b.iter_custom(|iterations| {
            let mut receivers = Vec::with_capacity(TASK_BATCH_SIZE);

            let _alloc_span = spawn_and_forget_100_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = spawn_and_forget_100_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                for _ in 0..TASK_BATCH_SIZE {
                    let (sender, receiver) = event_pool.rent();
                    receivers.push(receiver);
                    scheduler.spawn_and_forget(move || {
                        black_box(simulate_work());
                        sender.send(());
                    });
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the vector in the next iteration"
                )]
                for receiver in receivers.drain(..) {
                    block_on(receiver).unwrap();
                }
            }

            start.elapsed()
        });
    });
}

/// Measures competing submitters sharing a region; thread creation and affinity are untimed.
///
/// The workspace has no `bench_on_threadpool` helper. A scoped-thread harness runs both
/// caller-count cases with identical synchronization and measures only dispatch/completion.
fn region_contention(criterion: &mut Criterion, caller: &ProcessorSet) {
    let region_id = caller.iter().next().unwrap().memory_region_id();
    let region = SystemHardware::current()
        .all_processors()
        .to_builder()
        .filter(|p| p.memory_region_id() == region_id)
        .take_all()
        .unwrap();
    let mut group = criterion.benchmark_group("vicinal/region_contention");

    // A single submitter is the control; competing submitters expose regional queue contention.
    for callers in [1_usize, 2] {
        group.bench_function(format!("callers/{callers}"), |b| {
            // Keep the worker count per group fixed across submitter counts to isolate
            // producer contention.
            let pool = Pool::builder()
                .worker_policy(WorkersPerMemoryRegion::new(nz!(2_u32)))
                .build()
                .unwrap();
            let scheduler = pool.scheduler();

            // Only producers submit, including during setup, so the controller cannot expand
            // worker affinity beyond this case's intended caller processors.
            b.iter_custom(|iterations| {
                thread::scope(|scope| {
                    // The controller participates in both rendezvous barriers.
                    let participants = callers.checked_add(1).unwrap();
                    let start = Arc::new(Barrier::new(participants));
                    let finish = Arc::new(Barrier::new(participants));

                    for index in 0..callers {
                        // Small/one-CPU regions still exercise competing callers on the same CPU.
                        let processor = region
                            .iter()
                            .nth(index)
                            .unwrap_or_else(|| region.processors().first())
                            .id();
                        let affinity = region
                            .to_builder()
                            .filter(|p| p.id() == processor)
                            .take_all()
                            .unwrap();

                        scope.spawn({
                            let scheduler = scheduler.clone();
                            let start = Arc::clone(&start);
                            let finish = Arc::clone(&finish);
                            move || {
                                affinity.pin_current_thread_to();

                                // Membership expansion and initial slot/channel allocation are
                                // setup, not steady-state dispatch contention.
                                block_on(scheduler.spawn(|| {})).unwrap();
                                let mut handles = Vec::with_capacity(TASK_BATCH_SIZE);

                                // First rendezvous reports readiness; the second releases work.
                                start.wait();
                                start.wait();

                                for _ in 0..iterations {
                                    for _ in 0..TASK_BATCH_SIZE {
                                        handles
                                            .push(scheduler.spawn(|| black_box(simulate_work())));
                                    }

                                    #[expect(
                                        clippy::iter_with_drain,
                                        reason = "reuse the batch vector"
                                    )]
                                    for handle in handles.drain(..) {
                                        black_box(block_on(handle).unwrap());
                                    }
                                }
                                finish.wait();
                            }
                        });
                    }

                    // All producers have prepared affinity/storage before the measured release.
                    // The symmetric barriers include the same controller handoff in both cases.
                    start.wait();
                    let started = Instant::now();
                    start.wait();
                    finish.wait();

                    started.elapsed()
                })
            });
        });
    }

    group.finish();
}

/// Compares hooked task execution with one worker and with every available processor.
///
/// Pool construction, worker startup, affinity setup and shutdown remain outside the
/// measurement. Criterion throughput deliberately uses one worker's task count in both
/// cases, reporting the elapsed-time equivalent of average work per worker: equal values
/// therefore indicate ideal scaling rather than allowing aggregate throughput to conceal
/// a per-worker slowdown.
fn task_hook_scaling(
    criterion: &mut Criterion,
    hardware: &SystemHardware,
    producer: &ProcessorSet,
) {
    let available_processors = hardware.processors().len();
    let mut group = criterion.benchmark_group("vicinal/spawn/task_hooks");

    for (name, scale, worker_count) in [
        ("one_worker", HookWorkerScale::One, 1),
        (
            "every_processor",
            HookWorkerScale::EveryProcessor,
            available_processors,
        ),
    ] {
        let task_count = HOOK_TASKS_PER_WORKER
            .checked_mul(worker_count)
            .expect("bounded benchmark workloads fit in usize");
        // Each worker executes one gate followed by its fixed measured payload.
        let finished_tasks_per_worker = HOOK_TASKS_PER_WORKER
            .checked_add(1)
            .expect("one gate fits alongside the per-worker payload");
        let finished = Arc::new(Barrier::new(
            worker_count
                .checked_add(1)
                .expect("the controller participates in hook completion"),
        ));
        group.throughput(Throughput::Elements(HOOK_TASKS_PER_WORKER as u64));
        group.bench_function(name, |b| {
            let pool = Pool::builder()
                .hardware(hardware.clone())
                .worker_policy(HookScalingPolicy {
                    scale,
                    producer: producer.clone(),
                })
                .on_task(TaskEvents::STARTED | TaskEvents::FINISHED, {
                    let finished = Arc::clone(&finished);
                    move |event| {
                        black_box(event);
                        if let TaskEvent::Finished { .. } = event {
                            FINISHED_HOOK_TASKS.with(|count| {
                                let next = count
                                    .get()
                                    .checked_add(1)
                                    .expect("one worker's hook count fits in usize");
                                if next == finished_tasks_per_worker {
                                    count.set(0);
                                    finished.wait();
                                } else {
                                    count.set(next);
                                }
                            });
                        }
                    }
                })
                .build()
                .unwrap();
            let mut groups = pool.inspect_groups();
            assert_eq!(groups.len(), worker_count);
            assert!(
                groups.all(|sample| sample.worker_count() == 1),
                "the scaling policy starts exactly one worker in every selected group"
            );
            let scheduler = pool.scheduler();
            let mut handles = Vec::with_capacity(task_count);
            let mut gate_handles = Vec::with_capacity(worker_count);

            b.iter_custom(|iterations| {
                let mut elapsed = Duration::ZERO;

                for _ in 0..iterations {
                    let ready = Arc::new(Barrier::new(worker_count.checked_add(1).unwrap()));
                    let release = Arc::new(Barrier::new(worker_count.checked_add(1).unwrap()));

                    // One gate per round-robin destination proves that every worker owns and
                    // executes its gate before the measured tasks are submitted. The blocked
                    // workers prevent execution from racing ahead of prequeueing.
                    for _ in 0..worker_count {
                        gate_handles.push(scheduler.spawn({
                            let ready = Arc::clone(&ready);
                            let release = Arc::clone(&release);
                            move || {
                                ready.wait();
                                release.wait();
                            }
                        }));
                    }
                    ready.wait();

                    // The counter has completed one full cycle after the gates, so this divisible
                    // batch routes exactly the same number of short hooked tasks to every group.
                    for _ in 0..task_count {
                        handles.push(scheduler.spawn(|| black_box(WORK_SEED)));
                    }

                    let start = Instant::now();
                    // The barrier releases all gates as one cohort. All producer-side submission
                    // overhead stays unmeasured.
                    release.wait();

                    // Each worker reaches the barrier once, inside its final Finished hook.
                    // This avoids serially polling or dropping task handles during measurement.
                    finished.wait();
                    elapsed = elapsed
                        .checked_add(start.elapsed())
                        .expect("benchmark elapsed time fits in Duration");

                    // The last hooks finish after the rendezvous. Result delivery and handle
                    // destruction remain outside timing.
                    #[expect(
                        clippy::iter_with_drain,
                        reason = "the benchmark reuses one handle allocation across batches"
                    )]
                    for handle in handles.drain(..) {
                        black_box(block_on(handle).unwrap());
                    }

                    #[expect(
                        clippy::iter_with_drain,
                        reason = "the benchmark reuses one handle allocation across rounds"
                    )]
                    for handle in gate_handles.drain(..) {
                        block_on(handle).unwrap();
                    }
                }

                elapsed
            });
        });
    }

    group.finish();
}

criterion_group!(benches, entrypoint);
criterion_main!(benches);

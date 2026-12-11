#![expect(missing_docs, reason = "benchmarks")]

use std::collections::{BTreeMap, BTreeSet};
use std::hint::black_box;
use std::iter::repeat_with;
use std::num::NonZero;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, Builder, JoinHandle, Thread};
use std::time::{Duration, Instant};

use all_the_time::Session as TimeSession;
use alloc_tracker::{Allocator, Session as AllocSession};
use criterion::measurement::WallTime;
use criterion::{
    BatchSize, BenchmarkGroup, Criterion, SamplingMode, Throughput, criterion_group, criterion_main,
};
use events_once::EventPool;
use futures::executor::block_on;
use many_cpus::{Processor, ProcessorSet, SystemHardware};
use new_zealand::nz;
use testing::DefaultAllocator;
use threadpool::ThreadPool;
use vicinal::hooks::{TaskCompletion, TaskObserver, WorkerEvent};
use vicinal::policies::{WorkersPerMemoryRegion, WorkersPerProcessor, WorkersPerSystem};
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};
use vicinal::{Pool, Scheduler};

#[global_allocator]
static ALLOCATOR: Allocator<DefaultAllocator> = Allocator::new(DefaultAllocator);

/// Keeps the low and high cases distinct without making each sample excessively long.
const TASK_BATCH_SIZE: usize = 100;

/// Keeps serial handoff chains long enough to amortize timing noise while retaining short samples.
const SERIAL_HANDOFF_STEPS: usize = 100;

/// Keeps workers idle for a meaningful ring without making CI thread startup or teardown costly.
const IDLE_WORKER_COUNT: usize = 128;

/// Matches the number of workers Vicinal assigns to each processor.
const THREADPOOL_WORKER_COUNT: usize = 2;

/// Makes it likely that every comparison-pool worker executes the pinning callback.
const THREADPOOL_PIN_TASK_COUNT: usize = 30;

/// Provides enough arithmetic to keep the task body observable without masking dispatch costs.
const WORK_STEP_COUNT: usize = 32;

/// Gives each processor enough short tasks for dispatch cost to dominate setup and timing noise
/// while exercising the balanced workload in `docs/design.md`.
const BALANCED_TASKS_PER_PROCESSOR: usize = 1_000;

/// Keeps the fixed comparison batch large enough to reveal policy overhead without extending
/// Criterion samples beyond a bounded microbenchmark.
const POLICY_COMPARISON_TASK_COUNT: usize = 1_000;

/// Signals producer threads to leave their synchronization loop during team destruction.
const SHUTDOWN_SENTINEL: u64 = u64::MAX;

/// A deterministic input prevents the optimizer from replacing the task body with a constant.
const WORK_SEED: u32 = 42;

/// Standard LCG parameters provide inexpensive deterministic arithmetic.
const LCG_MULTIPLIER: u32 = 1_664_525;
const LCG_INCREMENT: u32 = 1_013_904_223;

/// Coordinates one producer's current batch with the tasks that complete it.
struct ProducerLatch {
    /// Tasks remaining in the producer's current batch; zero signals batch completion.
    remaining: AtomicUsize,
    /// Producer thread to unpark when the final task of its batch executes.
    producer: Thread,
}

/// Keeps pinned producers alive across multi-processor throughput measurements.
struct ProducerTeam {
    start: Arc<Barrier>,
    finish: Arc<Barrier>,
    iterations: Arc<AtomicU64>,
    handles: Vec<JoinHandle<()>>,
}

/// Creates one independent worker group per idle-pool route.
#[derive(Debug)]
struct IdlePoolWorkerPolicy;

impl WorkerPolicy for IdlePoolWorkerPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let processor_affinities = context
            .hardware()
            .all_processors()
            .decompose()
            .into_iter()
            .collect::<Vec<_>>();
        let mut groups = Vec::with_capacity(IDLE_WORKER_COUNT);

        for index in 0..IDLE_WORKER_COUNT {
            let group = context.groups().add(format!("idle-{index}"));
            let affinity = processor_affinities
                .get(index.checked_rem(processor_affinities.len()).unwrap())
                .expect("the system hardware always provides at least one processor")
                .clone();
            let worker = group
                .add_worker()
                .on_update(move || affinity.pin_current_thread_to());
            Builder::new()
                .name(format!("{}-idle-{index}", context.pool_name()))
                .spawn(move || worker.run())
                .map_err(BindError::new)?;
            groups.push(group.id());
        }

        Ok(IdlePoolBoundPolicy {
            groups,
            next_group: AtomicUsize::new(0),
        })
    }
}

/// Routes submissions around independent worker groups to wake parked workers repeatedly.
#[derive(Debug)]
struct IdlePoolBoundPolicy {
    groups: Vec<WorkerGroupId>,
    next_group: AtomicUsize,
}

impl BoundPolicy for IdlePoolBoundPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        // Relaxed ordering is sufficient because the counter only distributes submissions; no
        // other state depends on the publication order of its updates.
        let index = self.next_group.fetch_add(1, Ordering::Relaxed) % IDLE_WORKER_COUNT;
        *self
            .groups
            .get(index)
            .expect("binding creates every idle-pool route")
    }
}

impl ProducerTeam {
    /// Creates one producer on each selected processor and waits for every producer to warm up.
    fn new<F>(
        scheduler: Scheduler,
        selected_processors: &ProcessorSet,
        task_counts: Vec<usize>,
        task_body: F,
    ) -> Self
    where
        F: Fn() + Copy + Send + 'static,
    {
        assert_eq!(
            task_counts.len(),
            selected_processors.len(),
            "every selected processor must have a task count"
        );

        let participants = selected_processors
            .len()
            .checked_add(1)
            .expect("the controller and producers fit in a barrier");
        let ready = Arc::new(Barrier::new(participants));
        let start = Arc::new(Barrier::new(participants));
        let finish = Arc::new(Barrier::new(participants));
        let iterations = Arc::new(AtomicU64::new(0));
        let task_counts = Arc::new(
            selected_processors
                .iter()
                .map(Processor::id)
                .zip(task_counts)
                .collect::<BTreeMap<_, _>>(),
        );

        let handles = selected_processors
            .spawn_threads({
                let ready = Arc::clone(&ready);
                let start = Arc::clone(&start);
                let finish = Arc::clone(&finish);
                let iterations = Arc::clone(&iterations);
                let task_counts = Arc::clone(&task_counts);
                move |processor| {
                    let task_count = task_counts
                        .get(&processor.id())
                        .copied()
                        .expect("every selected processor has a task count");
                    let latch = Arc::new(ProducerLatch {
                        remaining: AtomicUsize::new(0),
                        producer: thread::current(),
                    });

                    submit_batch(&scheduler, &latch, task_count, task_body);
                    ready.wait();

                    loop {
                        start.wait();
                        // Acquire observes the controller's iteration count or shutdown command.
                        let iterations = iterations.load(Ordering::Acquire);
                        if iterations == SHUTDOWN_SENTINEL {
                            break;
                        }

                        for _ in 0..iterations {
                            submit_batch(&scheduler, &latch, task_count, task_body);
                        }
                        finish.wait();
                    }
                }
            })
            .into_vec();

        ready.wait();

        Self {
            start,
            finish,
            iterations,
            handles,
        }
    }

    /// Runs one Criterion sample batch and returns its producer-to-completion duration.
    fn run_iterations(&self, iterations: u64) -> Duration {
        self.iterations.store(
            iterations,
            // Release publishes the iteration count before producers leave the start barrier.
            Ordering::Release,
        );
        let started = Instant::now();
        self.start.wait();
        self.finish.wait();
        started.elapsed()
    }
}

impl Drop for ProducerTeam {
    fn drop(&mut self) {
        self.iterations.store(
            SHUTDOWN_SENTINEL,
            // Release publishes shutdown before producers leave the start barrier.
            Ordering::Release,
        );
        self.start.wait();

        for handle in self.handles.drain(..) {
            handle.join().unwrap();
        }
    }
}

/// Submits one local batch and waits without creating a second producer thread.
fn submit_batch<F>(
    scheduler: &Scheduler,
    latch: &Arc<ProducerLatch>,
    task_count: usize,
    task_body: F,
) where
    F: Fn() + Copy + Send + 'static,
{
    if task_count == 0 {
        return;
    }

    latch.remaining.store(task_count, Ordering::Relaxed);

    for _ in 0..task_count {
        let latch = Arc::clone(latch);
        scheduler.spawn_and_forget(move || {
            task_body();
            // AcqRel orders the final task's completion with the producer's completion check.
            if latch.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                latch.producer.unpark();
            }
        });
    }

    while latch.remaining.load(
        // Acquire observes the final task's decrement before the producer returns.
        Ordering::Acquire,
    ) != 0
    {
        thread::park();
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
    serial_handoff(criterion, &one_processor);
    parking_scale(criterion);
    fire_and_forget_dispatch(criterion, &allocs, &times);
    region_contention(criterion, &one_processor);
    policy_comparison(criterion, hardware);
    system_scaling(criterion, hardware, &one_processor);
    system_burst(criterion, hardware);
    balanced_scaling(
        criterion,
        hardware,
        &one_processor,
        "vicinal/spawn/balanced",
        "one_processor",
        false,
    );
    balanced_scaling(
        criterion,
        hardware,
        &one_processor,
        "vicinal/spawn/task_hooks",
        "one_worker",
        true,
    );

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
                    // Result channels, and lazy worker startup, must be cold. Thread-local
                    // task slots are reused across fresh pools on this submitting thread; see
                    // docs/implementation/task-storage.md.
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

    // The batch cases are single-caller baselines pinned by entrypoint to one processor for
    // direct comparison with thread::spawn and ThreadPool. Balanced multi-processor scaling is
    // measured separately according to docs/design.md.
    spawn_regular(&mut group, allocs, times);
    spawn_idle_round_robin(&mut group, allocs, times);
    spawn_urgent(&mut group, allocs, times);
    spawn_threads(&mut group, allocs, times);
    spawn_threadpool(&mut group, allocs, times, one_processor);

    group.finish();
}

/// Measures serial producer-to-worker handoffs with single-worker and multi-worker groups.
fn serial_handoff(c: &mut Criterion, one_processor: &ProcessorSet) {
    let mut group = c.benchmark_group("vicinal/spawn/serial_handoff");
    group.throughput(Throughput::Elements(SERIAL_HANDOFF_STEPS as u64));

    for (name, workers) in [("1_worker", nz!(1_u32)), ("2_workers", nz!(2_u32))] {
        group.bench_function(name, |b| {
            let pool = Pool::builder()
                .worker_policy(WorkersPerProcessor::new(workers))
                .eager(one_processor.clone())
                .build()
                .unwrap();
            let scheduler = pool.scheduler();

            block_on(scheduler.spawn(|| black_box(WORK_SEED))).unwrap();

            b.iter(|| {
                for _ in 0..SERIAL_HANDOFF_STEPS {
                    let handle = scheduler.spawn(|| black_box(WORK_SEED));
                    black_box(block_on(handle).unwrap());
                }
            });
        });
    }

    group.finish();
}

/// Measures parking wake-up costs at the low and high edges of the target worker domain.
fn parking_scale(c: &mut Criterion) {
    let hardware = SystemHardware::current();
    let every_processor = hardware.processors();
    let mut group = c.benchmark_group("vicinal/spawn/parking_scale");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);

    for (name, workers, task_count) in [
        ("2_workers", nz!(2_u32), 2),
        ("500_workers", nz!(500_u32), 500),
    ] {
        group.throughput(Throughput::Elements(task_count as u64));
        group.bench_function(name, |b| {
            let pool = Pool::builder()
                .hardware(hardware.clone())
                .worker_policy(WorkersPerSystem::new(workers))
                .eager(every_processor.clone())
                .build()
                .unwrap();
            let scheduler = pool.scheduler();
            let mut handles = Vec::with_capacity(task_count);

            let rendezvous = Arc::new(Barrier::new(task_count));
            for _ in 0..task_count {
                handles.push(scheduler.spawn({
                    let rendezvous = Arc::clone(&rendezvous);
                    move || {
                        rendezvous.wait();
                        simulate_work()
                    }
                }));
            }

            #[expect(
                clippy::iter_with_drain,
                reason = "we reuse the batch vector in the measured iterations"
            )]
            for handle in handles.drain(..) {
                black_box(block_on(handle).unwrap());
            }

            b.iter(|| {
                handles.clear();
                let rendezvous = Arc::new(Barrier::new(task_count));
                for _ in 0..task_count {
                    handles.push(scheduler.spawn({
                        let rendezvous = Arc::clone(&rendezvous);
                        move || {
                            rendezvous.wait();
                            simulate_work()
                        }
                    }));
                }

                #[expect(
                    clippy::iter_with_drain,
                    reason = "we reuse the batch vector in the next iteration"
                )]
                for handle in handles.drain(..) {
                    black_box(block_on(handle).unwrap());
                }
            });
        });
    }

    group.finish();
}

/// Measures round-robin wake latency and CPU cost across many sparsely used worker groups.
///
/// This is a complementary latency benchmark for sparse/idle-pool wake behavior; each task
/// targets the next group in a large ring so workers typically park between turns, though the
/// harness does not synchronize on OS-level parking.
fn spawn_idle_round_robin(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
) {
    let idle_round_robin_alloc = allocs.operation("vicinal/spawn/idle_round_robin");
    let idle_round_robin_time = times.operation("vicinal/spawn/idle_round_robin");

    group.bench_function("idle_round_robin", |b| {
        let pool = Pool::builder()
            .worker_policy(IdlePoolWorkerPolicy)
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        // Start and park every worker before Criterion begins tracking steady-state wake costs.
        for _ in 0..IDLE_WORKER_COUNT {
            let handle = scheduler.spawn(|| black_box(()));
            block_on(handle).unwrap();
        }

        b.iter_custom(|iterations| {
            let _alloc_span = idle_round_robin_alloc
                .measure_process()
                .iterations(iterations);
            let _time_span = idle_round_robin_time
                .measure_process()
                .iterations(iterations);
            let start = Instant::now();

            for _ in 0..iterations {
                let handle = scheduler.spawn(|| black_box(42_u64));
                black_box(block_on(handle).unwrap());
            }

            start.elapsed()
        });
    });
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

    // The batch cases are single-caller baselines pinned by entrypoint to one processor.
    // Balanced multi-processor scaling is measured separately according to docs/design.md.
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

/// Compares built-in worker policies under the same producer workload.
fn policy_comparison(criterion: &mut Criterion, hardware: &SystemHardware) {
    let every_processor = hardware.processors();
    let processor_count = every_processor.len();
    let region_count = every_processor
        .iter()
        .map(Processor::memory_region_id)
        .collect::<BTreeSet<_>>()
        .len();
    // WorkersPerMemoryRegion applies ceil(processors / regions) workers to every region. This
    // matches one worker per processor on symmetric topologies but can slightly overprovision
    // processors when regions have different sizes.
    let workers_per_region = NonZero::new(
        u32::try_from(processor_count.div_ceil(region_count))
            .expect("the processor count fits in the worker-count type"),
    )
    .expect("rounding up a positive processor count produces a positive worker count");
    let workers_per_system = NonZero::new(
        u32::try_from(processor_count).expect("the processor count fits in the worker-count type"),
    )
    .expect("the hardware exposes at least one processor");
    let tasks_per_processor = POLICY_COMPARISON_TASK_COUNT
        .checked_div(processor_count)
        .expect("the selected processor set is nonempty");
    let processors_with_extra_task = POLICY_COMPARISON_TASK_COUNT
        .checked_rem(processor_count)
        .expect("the selected processor set is nonempty");
    let task_counts: Vec<usize> = (0..processor_count)
        .map(|index| {
            tasks_per_processor
                .checked_add(usize::from(index < processors_with_extra_task))
                .expect("the task count fits in usize")
        })
        .collect();

    let mut group = criterion.benchmark_group("vicinal/policies");
    group.throughput(Throughput::Elements(POLICY_COMPARISON_TASK_COUNT as u64));

    group.bench_function("workers_per_processor/1", |b| {
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(WorkersPerProcessor::new(nz!(1_u32)))
            .eager(every_processor.clone())
            .build()
            .unwrap();
        let team = ProducerTeam::new(
            pool.scheduler(),
            &every_processor,
            task_counts.clone(),
            || {
                black_box(simulate_work());
            },
        );

        b.iter_custom(|iterations| team.run_iterations(iterations));
    });

    // The additional per-processor worker case reveals how this policy scales when each
    // processor can keep more than one task in flight.
    group.bench_function("workers_per_processor/2", |b| {
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(WorkersPerProcessor::new(nz!(2_u32)))
            .eager(every_processor.clone())
            .build()
            .unwrap();
        let team = ProducerTeam::new(
            pool.scheduler(),
            &every_processor,
            task_counts.clone(),
            || {
                black_box(simulate_work());
            },
        );

        b.iter_custom(|iterations| team.run_iterations(iterations));
    });

    group.bench_function("workers_per_memory_region", |b| {
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(WorkersPerMemoryRegion::new(workers_per_region))
            .eager(every_processor.clone())
            .build()
            .unwrap();
        let team = ProducerTeam::new(
            pool.scheduler(),
            &every_processor,
            task_counts.clone(),
            || {
                black_box(simulate_work());
            },
        );

        b.iter_custom(|iterations| team.run_iterations(iterations));
    });

    group.bench_function("workers_per_system", |b| {
        let pool = Pool::builder()
            .hardware(hardware.clone())
            .worker_policy(WorkersPerSystem::new(workers_per_system))
            .eager(every_processor.clone())
            .build()
            .unwrap();
        let team = ProducerTeam::new(
            pool.scheduler(),
            &every_processor,
            task_counts.clone(),
            || {
                black_box(simulate_work());
            },
        );

        b.iter_custom(|iterations| team.run_iterations(iterations));
    });

    group.finish();
}

/// Measures shared-group scaling from one selected processor to every selected processor.
///
/// Each selected processor owns one producer and one `WorkersPerSystem` worker. Pool and
/// producer startup remain outside measurement, isolating multi-producer dispatch to one
/// shared worker group.
fn system_scaling(
    criterion: &mut Criterion,
    hardware: &SystemHardware,
    one_processor: &ProcessorSet,
) {
    let mut group = criterion.benchmark_group("vicinal/spawn/system_scaling");
    group.throughput(Throughput::Elements(BALANCED_TASKS_PER_PROCESSOR as u64));

    for (name, selected_processors) in [
        ("one_processor", one_processor.clone()),
        ("every_processor", hardware.processors()),
    ] {
        group.bench_function(name, |b| {
            let worker_count =
                NonZero::new(u32::try_from(selected_processors.len()).unwrap()).unwrap();
            let pool = Pool::builder()
                .worker_policy(WorkersPerSystem::new(worker_count))
                .hardware(hardware.clone())
                .eager(selected_processors.clone())
                .build()
                .unwrap();
            let task_counts = vec![BALANCED_TASKS_PER_PROCESSOR; selected_processors.len()];
            let team =
                ProducerTeam::new(pool.scheduler(), &selected_processors, task_counts, || {
                    black_box(WORK_SEED);
                });

            b.iter_custom(|iterations| team.run_iterations(iterations));
        });
    }

    group.finish();
}

/// Measures wake-from-idle and burst submission into a multi-worker shared group.
///
/// The benchmark caller stays pinned to one processor while all selected processors host the
/// eagerly started workers. An unmeasured task batch warms the shared group and submitting
/// thread's storage before Criterion measures either workload.
fn system_burst(criterion: &mut Criterion, hardware: &SystemHardware) {
    let every_processor = hardware.processors();
    let worker_count = NonZero::new(u32::try_from(every_processor.len()).unwrap()).unwrap();
    let pool = Pool::builder()
        .worker_policy(WorkersPerSystem::new(worker_count))
        .hardware(hardware.clone())
        .eager(every_processor)
        .build()
        .unwrap();
    let scheduler = pool.scheduler();
    let mut handles = Vec::with_capacity(TASK_BATCH_SIZE);
    let warmup_handles = repeat_with(|| scheduler.spawn(|| black_box(simulate_work())))
        .take(TASK_BATCH_SIZE)
        .collect::<Vec<_>>();

    for handle in warmup_handles {
        black_box(block_on(handle).unwrap());
    }

    let mut group = criterion.benchmark_group("vicinal/spawn/system_burst");

    group.bench_function("single", |b| {
        b.iter(|| {
            let handle = scheduler.spawn(|| black_box(simulate_work()));
            black_box(block_on(handle).unwrap());
        });
    });

    group.bench_function("batch_100", |b| {
        b.iter(|| {
            for _ in 0..TASK_BATCH_SIZE {
                handles.push(scheduler.spawn(|| black_box(simulate_work())));
            }

            #[expect(
                clippy::iter_with_drain,
                reason = "we reuse the batch vector in the next iteration"
            )]
            for handle in handles.drain(..) {
                black_box(block_on(handle).unwrap());
            }
        });
    });

    group.finish();
}

/// Observes task lifecycle events without changing the balanced dispatch workload.
struct BenchTaskObserver;

impl TaskObserver for BenchTaskObserver {
    type Guard<'a> = ();

    fn started(&mut self, worker: WorkerEvent<'_>) -> Self::Guard<'_> {
        black_box(worker);
    }

    fn completed(self, completion: TaskCompletion) {
        black_box(completion);
    }
}

/// Measures balanced multi-processor dispatch with and without task observers.
///
/// Pool construction, worker startup, producer startup, affinity setup, warmup, and shutdown
/// remain outside measurement. Criterion throughput deliberately uses one processor's task count
/// in both cases, reporting per-processor dispatch rate. Equal rates therefore indicate ideal
/// linear scaling across processors.
fn balanced_scaling(
    criterion: &mut Criterion,
    hardware: &SystemHardware,
    one_processor: &ProcessorSet,
    group_name: &str,
    low_name: &str,
    with_hooks: bool,
) {
    let every_processor = hardware.processors();
    let mut group = criterion.benchmark_group(group_name);
    group.throughput(Throughput::Elements(BALANCED_TASKS_PER_PROCESSOR as u64));

    for (name, selected_processors) in [
        (low_name, one_processor.clone()),
        ("every_processor", every_processor),
    ] {
        group.bench_function(name, |b| {
            let builder = Pool::builder()
                .hardware(hardware.clone())
                .worker_policy(WorkersPerProcessor::new(nz!(1_u32)))
                .eager(selected_processors.clone());
            let pool = if with_hooks {
                builder
                    .on_task(|info| {
                        black_box(info);
                        BenchTaskObserver
                    })
                    .build()
                    .unwrap()
            } else {
                builder.build().unwrap()
            };
            let scheduler = pool.scheduler();
            let task_counts = vec![BALANCED_TASKS_PER_PROCESSOR; selected_processors.len()];
            let team = ProducerTeam::new(scheduler, &selected_processors, task_counts, || {
                black_box(WORK_SEED);
            });

            b.iter_custom(|iterations| team.run_iterations(iterations));
        });
    }

    group.finish();
}

criterion_group!(benches, entrypoint);
criterion_main!(benches);

#![expect(
    missing_docs,
    reason = "this benchmark executable exposes no consumer-facing API to document"
)]

use std::fmt::Write as _;
use std::hint::black_box;
use std::num::NonZero;
use std::time::Instant;

use all_the_time::Session as TimeSession;
use alloc_tracker::{Allocator, Session as AllocSession};
use criterion::measurement::WallTime;
use criterion::{BenchmarkGroup, Criterion, criterion_group, criterion_main};
use many_cpus::SystemHardware;
use new_zealand::nz;
use testing::DefaultAllocator;
use vicinal::Pool;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

#[global_allocator]
static ALLOCATOR: Allocator<DefaultAllocator> = Allocator::new(DefaultAllocator);

/// Exercises the meaningful low and high registry sizes without an oversized routine workload.
const INSPECTION_GROUP_COUNTS: [NonZero<usize>; 2] = [nz!(1_usize), nz!(64_usize)];

/// Sizes for the longest fixed fixture row with headroom for the formatted ID and numeric fields.
const INSPECTION_EXPORT_BYTES_PER_GROUP: usize = 128;

/// Creates worker groups for inspection without starting worker threads.
#[derive(Debug)]
struct InspectionPolicy {
    group_count: NonZero<usize>,
}

impl WorkerPolicy for InspectionPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        // The fixture populates only inspection state. It retains one valid placeholder route
        // because worker-policy construction requires a bound route even though this benchmark
        // never submits work.
        let mut route = None;
        for index in 0..self.group_count.get() {
            let group = context.groups().add(format!("inspection-{index}"));
            if route.is_none() {
                route = Some(group.id());
            }
        }
        Ok(InspectionBoundPolicy {
            route: route.expect("inspection fixtures always contain at least one group"),
        })
    }
}

/// Retains one valid route while leaving all benchmark groups worker-free.
#[derive(Debug)]
struct InspectionBoundPolicy {
    route: WorkerGroupId,
}

impl BoundPolicy for InspectionBoundPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.route
    }
}

/// Pins the inspecting thread and runs inspection benchmarks with shared resource sessions.
fn entrypoint(criterion: &mut Criterion) {
    // Pin the main thread to a single processor to eliminate OS migration impact.
    let one_processor = SystemHardware::current()
        .processors()
        .to_builder()
        .take(nz!(1))
        .unwrap();
    one_processor.pin_current_thread_to();

    let allocs = AllocSession::new();
    let times = TimeSession::new();

    inspection(criterion, &allocs, &times);

    // The sessions emit their summaries and JSON after every group has completed.
}

/// Registers one inspection scenario with shared resource and wall-clock measurement setup.
fn inspection_benchmark(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
    group_count: NonZero<usize>,
    scenario: &str,
    mut workload: impl FnMut(u64),
) {
    let name = format!("{scenario}/groups_{}", group_count.get());
    let history_id = format!("vicinal_introspection/inspection/{name}");
    let alloc = allocs.operation(history_id.clone());
    let time = times.operation(history_id);

    group.bench_function(name, |b| {
        b.iter_custom(|iterations| {
            let _alloc_span = alloc.measure_thread().iterations(iterations);
            let _time_span = time.measure_thread().iterations(iterations);
            let start = Instant::now();

            workload(iterations);

            start.elapsed()
        });
    });
}

/// Registers the inspection-capture-only scenario.
fn inspection_capture(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
    pool: &Pool,
    group_count: NonZero<usize>,
) {
    inspection_benchmark(group, allocs, times, group_count, "capture", |iterations| {
        for _ in 0..iterations {
            let inspection = pool.inspect();
            black_box(&inspection);
            drop(inspection);
        }
    });
}

/// Registers the fresh numeric-inspection-export scenario.
fn inspection_numeric(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
    pool: &Pool,
    group_count: NonZero<usize>,
) {
    inspection_benchmark(group, allocs, times, group_count, "numeric", |iterations| {
        for _ in 0..iterations {
            let inspection = pool.inspect();
            for sample in inspection.groups() {
                black_box(sample.id());
                black_box(sample.worker_count());
                black_box(sample.regular_queue_len());
                black_box(sample.urgent_queue_len());
                black_box(sample.admitted_tasks());
            }
            drop(inspection);
        }
    });
}

/// Registers the fresh inspection export that includes on-demand descriptions.
fn inspection_descriptions(
    group: &mut BenchmarkGroup<'_, WallTime>,
    allocs: &AllocSession,
    times: &TimeSession,
    pool: &Pool,
    group_count: NonZero<usize>,
) {
    let mut output =
        String::with_capacity(INSPECTION_EXPORT_BYTES_PER_GROUP.saturating_mul(group_count.get()));

    inspection_benchmark(
        group,
        allocs,
        times,
        group_count,
        "descriptions",
        |iterations| {
            for _ in 0..iterations {
                output.clear();
                let inspection = pool.inspect();
                for sample in inspection.groups() {
                    writeln!(
                        output,
                        "{:?}|{}|{}|{}|{}|{}",
                        sample.id(),
                        sample.description(),
                        sample.worker_count(),
                        sample.regular_queue_len(),
                        sample.urgent_queue_len(),
                        sample.admitted_tasks(),
                    )
                    .unwrap();
                }
                black_box(output.as_str());
                drop(inspection);
            }
        },
    );
}

/// Measures capture and export separately while sharing pool setup across all batches.
fn inspection(criterion: &mut Criterion, allocs: &AllocSession, times: &TimeSession) {
    let mut group = criterion.benchmark_group("vicinal_introspection/inspection");

    for group_count in INSPECTION_GROUP_COUNTS {
        let pool = Pool::builder()
            .worker_policy(InspectionPolicy { group_count })
            .build()
            .unwrap();

        inspection_capture(&mut group, allocs, times, &pool, group_count);
        inspection_numeric(&mut group, allocs, times, &pool, group_count);
        inspection_descriptions(&mut group, allocs, times, &pool, group_count);

        drop(pool);
    }

    group.finish();
}

criterion_group!(benches, entrypoint);
criterion_main!(benches);

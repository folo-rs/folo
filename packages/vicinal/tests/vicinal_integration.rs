//! Integration tests for the vicinal worker pool.
//!
//! These tests verify full pool functionality with real threads.

use std::iter::repeat_with;
use std::num::NonZero;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use events_once::EventPool;
use futures::executor::block_on;
use many_cpus::SystemHardware;
use many_cpus::fake::HardwareBuilder;
use new_zealand::nz;
use testing::with_watchdog;
use vicinal::Pool;
use vicinal::policies::WorkersPerSystem;

testing::init_tracing!();

#[test]
fn spawn_and_await_value() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| 42);
        let result = block_on(handle).unwrap();

        assert_eq!(result, 42);
    });
}

#[test]
fn spawn_and_await_unit() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| {});
        block_on(handle).unwrap();
    });
}

#[test]
fn spawn_and_await_panic() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| panic!("intentional panic"));
        assert!(block_on(handle).unwrap_err().is_panic());
    });
}

#[test]
fn clone_scheduler_spawn_from_both() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler1 = pool.scheduler();
        let scheduler2 = scheduler1.clone();

        let handle1 = scheduler1.spawn(|| 1);
        let handle2 = scheduler2.spawn(|| 2);

        assert_eq!(block_on(handle1).unwrap(), 1);
        assert_eq!(block_on(handle2).unwrap(), 2);
    });
}

#[test]
fn nested_spawn_via_captured_scheduler() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        let outer_handle = scheduler.spawn({
            let scheduler = scheduler.clone();
            move || scheduler.spawn(|| 99)
        });

        let inner_handle = block_on(outer_handle).unwrap();
        let result = block_on(inner_handle).unwrap();

        assert_eq!(result, 99);
    });
}

#[test]
fn drop_pool_with_no_tasks() {
    with_watchdog(|| {
        let pool = Pool::new();
        drop(pool);
    });
}

#[test]
fn drop_pool_after_awaiting_task() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| 42);
        assert_eq!(block_on(handle).unwrap(), 42);

        drop(pool);
    });
}

#[test]
fn spawn_many_tasks_await_all() {
    // Repeated submissions exercise task/result slot reuse; native runs retain the larger batch.
    const TASK_COUNT: usize = if cfg!(miri) { 4 } else { 100 };

    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        for (i, handle) in (0..TASK_COUNT)
            .map(|i| scheduler.spawn(move || i * 2))
            .enumerate()
        {
            assert_eq!(block_on(handle).unwrap(), i * 2);
        }
    });
}

#[test]
fn scheduler_sent_to_another_thread() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();

        let handle = thread::spawn(move || {
            let task_handle = scheduler.spawn(|| 123);
            block_on(task_handle).unwrap()
        });

        let result = handle.join().unwrap();
        assert_eq!(result, 123);
    });
}

#[test]
fn concurrent_spawns_from_multiple_threads() {
    // Keep multiple submissions from every producer under Miri, with native stress coverage.
    const TASKS_PER_PRODUCER: usize = if cfg!(miri) { 2 } else { 25 };

    with_watchdog(|| {
        assert_concurrent_spawns(&Pool::new(), TASKS_PER_PRODUCER);
    });
}

#[test]
fn spawn_and_forget_completes() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        let (tx, rx) = event_pool.rent();
        scheduler.spawn_and_forget(move || {
            tx.send(());
        });

        block_on(rx).unwrap();
    });
}

#[test]
fn spawn_urgent_and_forget_completes() {
    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        let (tx, rx) = event_pool.rent();
        scheduler.spawn_urgent_and_forget(move || {
            tx.send(());
        });

        block_on(rx).unwrap();
    });
}

#[test]
fn spawn_and_forget_multiple_tasks() {
    // A small batch still checks independent completion signals; native runs retain the burst.
    const TASK_COUNT: usize = if cfg!(miri) { 4 } else { 50 };

    with_watchdog(|| {
        let pool = Pool::new();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();
        let completed = Arc::new(AtomicUsize::new(0));

        let mut receivers = Vec::new();

        for _ in 0..TASK_COUNT {
            let (tx, rx) = event_pool.rent();
            let completed = Arc::clone(&completed);
            receivers.push(rx);

            scheduler.spawn_and_forget(move || {
                completed.fetch_add(1, Ordering::Relaxed);
                tx.send(());
            });
        }

        // Wait for all tasks to complete.
        for rx in receivers {
            block_on(rx).unwrap();
        }

        assert_eq!(completed.load(Ordering::Relaxed), TASK_COUNT);
    });
}

#[test]
fn spawn_and_await_with_fake_hardware() {
    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(2_usize), nz!(1_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| 42);
        assert_eq!(block_on(handle).unwrap(), 42);
    });
}

#[test]
fn spawn_many_tasks_with_single_processor_hardware() {
    // Repeated submissions reuse a single processor's state without a large interpreted batch.
    const TASK_COUNT: usize = if cfg!(miri) { 4 } else { 50 };

    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(1_usize), nz!(1_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let scheduler = pool.scheduler();

        for (i, handle) in (0..TASK_COUNT)
            .map(|i| scheduler.spawn(move || i))
            .enumerate()
        {
            assert_eq!(block_on(handle).unwrap(), i);
        }
    });
}

#[test]
fn fire_and_forget_with_fake_hardware() {
    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(2_usize), nz!(1_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let scheduler = pool.scheduler();
        let event_pool = EventPool::<()>::new();

        let (tx, rx) = event_pool.rent();
        scheduler.spawn_and_forget(move || {
            tx.send(());
        });

        block_on(rx).unwrap();
    });
}

#[test]
fn concurrent_spawns_with_fake_hardware() {
    // Keep multiple submissions from every producer under Miri, with native stress coverage.
    const TASKS_PER_PRODUCER: usize = if cfg!(miri) { 2 } else { 10 };

    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(4_usize), nz!(2_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();

        assert_concurrent_spawns(&pool, TASKS_PER_PRODUCER);
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "uses more than 64 OS threads to verify operation beyond the queue shard count"
)]
fn multi_shard_pool_exceeding_shard_count() {
    with_watchdog(|| {
        const WORKER_COUNT: NonZero<u32> = NonZero::new(70).unwrap();
        let worker_count = usize::try_from(WORKER_COUNT.get()).unwrap();

        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(WORKER_COUNT))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        // One blocked task per worker proves they all participate concurrently; it does not prove
        // every worker had parked before submission began.
        let rendezvous = Arc::new(Barrier::new(worker_count));
        let rendezvous_tasks = repeat_with(|| {
            scheduler.spawn({
                let rendezvous = Arc::clone(&rendezvous);
                move || rendezvous.wait()
            })
        })
        .take(worker_count)
        .collect::<Vec<_>>();
        for task in rendezvous_tasks {
            block_on(task).unwrap();
        }

        let group = pool
            .inspect_groups()
            .next()
            .expect("the system policy creates one group");
        assert_eq!(group.worker_count(), worker_count);
        assert_eq!(
            group.admitted_tasks(),
            u64::try_from(worker_count).expect("the test task count fits in the admission metric")
        );
    });
}

/// Keeps concurrent regular and urgent submissions covered under Miri with a small fake-hardware
/// fixture, independently of the native-only scale tests.
#[test]
fn workers_per_system_mixed_priority_concurrent_submissions() {
    with_watchdog(|| {
        const PRODUCERS: usize = 2;
        const TASKS_PER_PRODUCER: usize = 3;
        const TASK_COUNT: usize = PRODUCERS * TASKS_PER_PRODUCER;

        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(2_usize), nz!(1_usize)));
        let pool = Pool::builder()
            .hardware(hardware)
            .worker_policy(WorkersPerSystem::new(nz!(2_u32)))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();
        let completed = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(PRODUCERS));

        let producers = (0..PRODUCERS)
            .map(|producer| {
                thread::spawn({
                    let scheduler = scheduler.clone();
                    let completed = Arc::clone(&completed);
                    let start = Arc::clone(&start);
                    move || {
                        start.wait();
                        for sequence in 0..TASKS_PER_PRODUCER {
                            let completed = Arc::clone(&completed);
                            let task = move || {
                                completed.fetch_add(1, Ordering::Relaxed);
                                sequence
                            };
                            let priority_selector = producer.checked_add(sequence).unwrap();
                            let handle = if priority_selector & 1 == 0 {
                                scheduler.spawn(task)
                            } else {
                                scheduler.spawn_urgent(task)
                            };
                            assert_eq!(block_on(handle).unwrap(), sequence);
                        }
                    }
                })
            })
            .collect::<Vec<_>>();

        for producer in producers {
            producer.join().unwrap();
        }

        // Every result wait and producer join has completed, so this final load needs no ordering.
        assert_eq!(completed.load(Ordering::Relaxed), TASK_COUNT);
    });
}

#[test]
#[cfg(not(miri))]
fn all_500_workers_complete_a_shared_task_batch() {
    with_watchdog(|| {
        const WORKER_COUNT: NonZero<u32> = NonZero::new(500).unwrap();
        let worker_count = usize::try_from(WORKER_COUNT.get()).unwrap();

        let pool = Pool::builder()
            .worker_policy(WorkersPerSystem::new(WORKER_COUNT))
            .build()
            .unwrap();
        let scheduler = pool.scheduler();

        // One blocked task per worker proves they all participate concurrently; it does not prove
        // every worker had parked before submission began.
        let synchronized = Arc::new(Barrier::new(worker_count));
        let handles = repeat_with(|| {
            scheduler.spawn({
                let synchronized = Arc::clone(&synchronized);
                move || synchronized.wait()
            })
        })
        .take(worker_count)
        .collect::<Vec<_>>();

        for handle in handles {
            _ = block_on(handle).unwrap();
        }

        let group = pool
            .inspect_groups()
            .next()
            .expect("the system policy creates one group");
        assert_eq!(group.worker_count(), worker_count);
        assert_eq!(
            group.admitted_tasks(),
            u64::try_from(worker_count).expect("the test task count fits in the admission metric")
        );
    });
}

#[test]
fn spawn_and_await_panic_with_fake_hardware() {
    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(2_usize), nz!(1_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn(|| panic!("intentional panic"));
        assert!(block_on(handle).unwrap_err().is_panic());
    });
}

#[test]
fn spawn_urgent_with_fake_hardware() {
    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(3_usize), nz!(1_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let scheduler = pool.scheduler();

        let handle = scheduler.spawn_urgent(|| "urgent result");
        assert_eq!(block_on(handle).unwrap(), "urgent result");
    });
}

#[test]
fn nested_spawn_with_fake_hardware() {
    with_watchdog(|| {
        let hardware =
            SystemHardware::fake(HardwareBuilder::from_counts(nz!(2_usize), nz!(1_usize)));
        let pool = Pool::builder().hardware(hardware).build().unwrap();
        let scheduler = pool.scheduler();

        let outer_handle = scheduler.spawn({
            let scheduler = scheduler.clone();
            move || scheduler.spawn(|| 99)
        });

        let inner_handle = block_on(outer_handle).unwrap();
        assert_eq!(block_on(inner_handle).unwrap(), 99);
    });
}

/// Exercises the same competing-producer scenario with real or simulated hardware.
fn assert_concurrent_spawns(pool: &Pool, tasks_per_producer: usize) {
    // Retain competing producers even when Miri interprets only a small batch from each.
    const PRODUCER_COUNT: usize = 4;

    let scheduler = pool.scheduler();
    let completed = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(Barrier::new(PRODUCER_COUNT));

    let thread_handles: Vec<_> = repeat_with(|| {
        thread::spawn({
            let scheduler = scheduler.clone();
            let completed = Arc::clone(&completed);
            let start = Arc::clone(&start);

            move || {
                start.wait();

                #[expect(
                    clippy::needless_collect,
                    reason = "submit the whole batch before awaiting to exercise queue contention"
                )]
                let handles: Vec<_> = (0..tasks_per_producer)
                    .map(|i| {
                        scheduler.spawn({
                            let completed = Arc::clone(&completed);
                            move || {
                                completed.fetch_add(1, Ordering::Relaxed);
                                i
                            }
                        })
                    })
                    .collect();

                for (i, handle) in handles.into_iter().enumerate() {
                    assert_eq!(block_on(handle).unwrap(), i);
                }
            }
        })
    })
    .take(PRODUCER_COUNT)
    .collect();

    for handle in thread_handles {
        handle.join().unwrap();
    }

    assert_eq!(
        completed.load(Ordering::Relaxed),
        PRODUCER_COUNT.checked_mul(tasks_per_producer).unwrap()
    );
}

::testing::set_allocator!();

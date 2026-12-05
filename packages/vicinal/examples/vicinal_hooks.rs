//! Example demonstrating lifecycle hooks, flat task event counters, and stateful per-task
//! timing observers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ohno::AppError;
use vicinal::hooks::{
    LifecycleEvent, TaskEvent, TaskEvents, TaskObserver, TaskObserverEnd, TaskOutcome, WorkerEvent,
};
use vicinal::worker_policy::WorkerGroupId;
use vicinal::{Pool, TaskError};

/// Per-task observer that records caller-construction-to-start wait and execution duration.
struct TimingObserver {
    created_at: Instant,
    started: Option<(WorkerGroupId, Duration, Instant)>,
}

impl TaskObserver for TimingObserver {
    type Guard<'a> = ();

    fn started(&mut self, worker: WorkerEvent<'_>) {
        let now = Instant::now();
        let wait = now.saturating_duration_since(self.created_at);
        self.started = Some((worker.group_id(), wait, now));
    }

    fn finished(self, outcome: TaskObserverEnd) {
        if let Some((group_id, wait, start)) = self.started {
            let exec = start.elapsed();
            println!(
                "  [observer] group {group_id}, wait since observer creation {wait:?}, \
                 outcome {outcome:?}, approx exec {exec:?}"
            );
        } else {
            println!("  [observer] finished without starting: {outcome:?}");
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), AppError> {
    let completed = Arc::new(AtomicUsize::new(0));

    let pool = Pool::builder()
        .name("hooks-demo")
        .on_lifecycle(|event| match event {
            LifecycleEvent::GroupAdded(group) => {
                println!(
                    "[lifecycle] group added: {} (pool {})",
                    group.group_id(),
                    group.pool_name()
                );
            }
            LifecycleEvent::WorkerReady(worker) => {
                println!("[lifecycle] worker ready on group {}", worker.group_id());
            }
            LifecycleEvent::WorkerLeaving(worker) => {
                println!("[lifecycle] worker leaving group {}", worker.group_id());
            }
            LifecycleEvent::PoolPoisoned(pool) => {
                println!("[lifecycle] pool poisoned: {}", pool.pool_name());
            }
            LifecycleEvent::PoolStopped(pool) => {
                println!("[lifecycle] pool stopped: {}", pool.pool_name());
            }
            _ => {}
        })
        .on_task(TaskEvents::FINISHED, {
            let completed = Arc::clone(&completed);
            move |event| {
                if let TaskEvent::Finished {
                    outcome: TaskOutcome::Returned,
                    ..
                } = event
                {
                    // The counter publishes no other data, and each awaited result follows
                    // its Finished callback, so relaxed atomic increments suffice.
                    completed.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .build()?;

    let scheduler = pool.scheduler();

    let h1 = scheduler
        .task()
        .observe(TimingObserver {
            created_at: Instant::now(),
            started: None,
        })
        .spawn(|| 21 * 2);
    let h2 = scheduler
        .task()
        .observe(TimingObserver {
            created_at: Instant::now(),
            started: None,
        })
        .spawn_urgent(|| 100 + 23);

    println!(
        "task 1 result: {}",
        h1.await.map_err(TaskError::into_diagnostic)?
    );
    println!(
        "task 2 result: {}",
        h2.await.map_err(TaskError::into_diagnostic)?
    );

    drop(pool);

    println!(
        "total returned tasks counted by on_task: {}",
        // Both results were awaited, so their Finished callbacks have already incremented
        // the counter. The load does not synchronize any other data.
        completed.load(Ordering::Relaxed)
    );
    Ok(())
}

::testing::set_allocator!();

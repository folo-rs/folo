//! Example demonstrating lifecycle hooks, flat task event counters, and stateful per-task
//! timing observers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use ohno::AppError;
use vicinal::hooks::{
    LifecycleEvent, TaskEvent, TaskEvents, TaskObserver, TaskObserverEnd, TaskOutcome,
    TaskSubmission, WorkerEvent,
};
use vicinal::{Pool, TaskError};

/// Per-task observer that records factory-to-start wait and approximate execution duration.
struct TimingObserver {
    created_at: Instant,
    started_at: Option<Instant>,
}

impl TaskObserver for TimingObserver {
    type Guard<'a> = ();

    fn started(&mut self, worker: WorkerEvent<'_>) {
        let now = Instant::now();
        let wait = now.saturating_duration_since(self.created_at);
        println!(
            "  [observer] started on group {} after {wait:?} since observer creation",
            worker.group_id()
        );
        // Record after printing so the example's stdout formatting is excluded from execution time.
        self.started_at = Some(Instant::now());
    }

    fn finished(self, outcome: TaskObserverEnd) {
        if let Some(start) = self.started_at {
            let exec = start.elapsed();
            println!("  [observer] finished with outcome {outcome:?} (approx exec {exec:?})");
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
                    // Relaxed ordering suffices: `await`ing the task handles and `drop(pool)`
                    // both establish happens-before before the main thread reads the final count.
                    completed.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .observe_tasks(|submission: TaskSubmission<'_>| {
            println!(
                "[factory] observing {:?} {:?} task on group {}",
                submission.priority(),
                submission.kind(),
                submission.group_id()
            );
            Some(TimingObserver {
                created_at: Instant::now(),
                started_at: None,
            })
        })
        .build()?;

    let scheduler = pool.scheduler();

    let h1 = scheduler.spawn(|| 21 * 2);
    let h2 = scheduler.spawn_urgent(|| 100 + 23);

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
        // Relaxed ordering suffices because `drop(pool)` joined all workers that wrote to it.
        completed.load(Ordering::Relaxed)
    );
    Ok(())
}

::testing::set_allocator!();

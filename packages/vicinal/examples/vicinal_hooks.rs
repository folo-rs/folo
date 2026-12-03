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

/// Per-task observer that measures queue wait time and execution duration.
struct TimingObserver {
    submitted_at: Instant,
    started_at: Option<Instant>,
}

impl TaskObserver for TimingObserver {
    fn started(&mut self, worker: WorkerEvent<'_>) {
        let now = Instant::now();
        self.started_at = Some(now);
        let queue_wait = now.saturating_duration_since(self.submitted_at);
        println!(
            "  [observer] started on group {} after waiting {queue_wait:?}",
            worker.group_id()
        );
    }

    fn finished(self, outcome: TaskObserverEnd) {
        let exec = self
            .started_at
            .map(|start| start.elapsed())
            .unwrap_or_default();
        println!("  [observer] finished with outcome {outcome:?} (exec {exec:?})");
    }
}

#[tokio::main]
async fn main() -> Result<(), AppError> {
    let completed = Arc::new(AtomicUsize::new(0));
    let completed_for_hook = Arc::clone(&completed);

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
        .on_task(TaskEvents::TERMINAL, move |event| {
            if let TaskEvent::Finished {
                outcome: TaskOutcome::Returned,
                ..
            } = event
            {
                completed_for_hook.fetch_add(1, Ordering::Relaxed);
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
                submitted_at: Instant::now(),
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
        completed.load(Ordering::Relaxed)
    );
    Ok(())
}

::testing::set_allocator!();

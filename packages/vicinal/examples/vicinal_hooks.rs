//! Demonstrates pool lifecycle callbacks and a pool-created task observer.

use std::time::Instant;

use ohno::AppError;
use vicinal::hooks::{LifecycleEvent, TaskCompletion, TaskObserver, WorkerEvent};
use vicinal::{Pool, TaskError};

/// Measures elapsed time from observer creation or worker start to task completion.
///
/// When the task starts on a worker, `completed` reports elapsed time since `started`. If the task
/// is cancelled or not admitted before starting, `completed` reports elapsed time since the
/// observer was created during submission.
struct TimingObserver {
    created_at: Instant,
    started_at: Option<Instant>,
}

impl TaskObserver for TimingObserver {
    type Guard<'a> = ();

    fn started(&mut self, worker: WorkerEvent<'_>) {
        self.started_at = Some(Instant::now());
        println!("task started in group {}", worker.group_id());
    }

    fn completed(self, completion: TaskCompletion) {
        if let Some(started_at) = self.started_at {
            println!(
                "task completed as {completion:?} after {:?} since started",
                started_at.elapsed()
            );
        } else {
            println!(
                "task completed without starting as {completion:?} after {:?} since submission",
                self.created_at.elapsed()
            );
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), AppError> {
    let pool = Pool::builder()
        .name("hooks-demo")
        .on_lifecycle(|event| match event {
            LifecycleEvent::GroupAdded(group) => println!("group added: {}", group.group_id()),
            LifecycleEvent::WorkerJoined(worker) => {
                println!("worker joined: {}", worker.group_id());
            }
            LifecycleEvent::WorkerLeft(worker) => println!("worker left: {}", worker.group_id()),
            LifecycleEvent::PoolPoisoned(pool) => println!("pool poisoned: {}", pool.pool_name()),
            LifecycleEvent::PoolStopped(pool) => println!("pool stopped: {}", pool.pool_name()),
            _ => {}
        })
        .on_task(|info| {
            println!(
                "submitting {} bytes from {}:{}",
                info.body_size(),
                info.caller_location().file(),
                info.caller_location().line()
            );
            TimingObserver {
                created_at: Instant::now(),
                started_at: None,
            }
        })
        .build()?;

    let result = pool.scheduler().spawn(|| 21 * 2);
    println!(
        "task result: {}",
        result.await.map_err(TaskError::into_diagnostic)?
    );
    Ok(())
}

::testing::set_allocator!();

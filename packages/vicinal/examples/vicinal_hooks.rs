//! Demonstrates pool lifecycle callbacks and a pool-created task observer.

use std::time::Instant;

use ohno::AppError;
use vicinal::hooks::{LifecycleEvent, TaskCompletion, TaskObserver, WorkerEvent};
use vicinal::{Pool, TaskError};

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
        let elapsed = self.started_at.map_or_else(
            || Instant::now().saturating_duration_since(self.created_at),
            |started| started.elapsed(),
        );
        println!("task completed as {completion:?} after {elapsed:?}");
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

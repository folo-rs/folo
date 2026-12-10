#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(docsrs, feature(doc_cfg))]

//! Worker pool for running closures with configurable processor locality.
//!
//! A [`Pool`] coordinates worker participation and owns the queues shared by its cloned
//! [`Scheduler`] values.
//! Submitting a closure returns a [`JoinHandle`] immediately, while a worker runs the closure
//! independently on a worker thread. Await the handle when the result or completion matters.
//! Use a fire-and-forget spawn method when the result does not matter.
//!
//! # Quick start
//!
//! ```rust
//! # use std::error::Error;
//! use vicinal::Pool;
//! # use futures::executor::block_on;
//!
//! # block_on(async {
//! let pool = Pool::new();
//! let scheduler = pool.scheduler();
//!
//! let task1 = scheduler.spawn(|| 42);
//! let _task2 = scheduler.spawn(|| println!("doing some stuff"));
//!
//! assert_eq!(task1.await?, 42);
//!
//! let scheduler2 = scheduler.clone();
//! let task3 = scheduler.spawn(move || scheduler2.spawn(|| 55));
//!
//! assert_eq!(task3.await?.await?, 55);
//! # Ok::<(), Box<dyn Error>>(())
//! # }).unwrap();
//! ```
//!
//! # Choosing where work runs
//!
//! Systems with non-uniform memory access (NUMA) have processors connected to different physical
//! memory modules. [`many_cpus`](https://docs.rs/many_cpus/latest/many_cpus/) represents these
//! locality groups as memory regions. A system with uniform memory access may contain only one
//! region.
//!
//! A worker policy selects a [worker group][worker_policy::WorkerGroup] for each task. Workers
//! in a group take tasks from that group's queues. The default policy uses one worker group per
//! submitting processor and pins its workers to that processor. Implement custom policies with
//! the types in [`worker_policy`].
//!
//! [`policies::WorkersPerMemoryRegion`] uses one worker group per submitting memory region.
//! Submissions from processors in that region share those workers.
//! [`policies::WorkersPerSystem`] uses one worker group for the entire pool, so the
//! same workers handle submissions from every region.
//!
//! Placement and concurrency are separate choices. The worker count controls how many tasks may
//! execute at once. Processor affinity controls where those worker threads may execute. Regional
//! and system-wide workers begin with the eager selection or first submitting processor, then
//! become allowed to run on additional eligible processors as those processors submit work.
//! Expanding the allowed processors does not add worker threads. Affinity does not move task
//! allocations or guarantee cache hits.
//!
//! # Starting workers
//!
//! By default, built-in policies start workers lazily when their processor, region or pool first
//! receives work. This avoids creating threads an application never uses.
//!
//! [`PoolBuilder::eager`] records a
//! [`many_cpus::ProcessorSet`](https://docs.rs/many_cpus/latest/many_cpus/struct.ProcessorSet.html)
//! for built-in policies to use during binding. [`PoolBuilder::build`] binds the policy and
//! waits for binding-time worker initialization or cancellation. Custom policies own their
//! threads, may ignore the selection and must run or drop each
//! [`Worker`][worker_policy::Worker] they reserve during binding. See the [pool lifetime
//! contract](Pool#lifetime) for shutdown.
//!
//! For optimal task locality, use the same processor set for eager selection and the application's
//! submitting threads.
//! Later submissions from other eligible processors still start missing processor-local
//! workers or expand the processors on which shared workers may run.
//!
//! # Receiving task results
//!
//! Awaiting a [`JoinHandle`] returns `Result<R, TaskError<R>>`:
//!
//! - **Success:** `Ok(value)` contains the task's return value.
//! - **Cancellation:** [`TaskError::is_cancel()`] identifies cancellation before execution.
//!   [`TaskError::into_body()`] recovers the original task body for execution elsewhere.
//! - **Panic:** [`TaskError::is_panic()`] identifies a task panic.
//!   [`TaskError::into_panic()`] recovers the original panic payload.
//!
//! Calling a recovery method for the other outcome returns the unchanged error. For reporting
//! without recovery, [`TaskError::into_diagnostic()`] discards recovery data and retains a
//! thread-safe error with its source chain and backtrace. Fire-and-forget tasks log task panics
//! instead.
//!
//! # Shutting down
//!
//! Dropping a [`Pool`] closes admission, drains queued work and waits for participating workers.
//! Shutdown and poisoning propagate independently to worker groups. A worker that has not yet
//! observed its group's signal can begin an already-queued task after the transition starts, so
//! neither transition immediately stops all task execution. Await joined tasks before dropping
//! the pool if every submitted task must complete. Retained schedulers do not keep worker threads
//! alive, and submissions that observe clean shutdown return cancelled tasks.
//!
//! # Handling errors
//!
//! Worker-infrastructure failures close admission and permanently poison the entire pool. Vicinal
//! emits an error event when a failure records the pool's poison cause. Once a panic payload is
//! recorded in the poison slot, later failures do not overwrite it; before a cause is recorded,
//! concurrent failures or a panic during failure handling can win that slot. Tasks drained before
//! execution return cancellation errors; joined cancellations retain their bodies and
//! fire-and-forget cancellations release their captures. Executing tasks may finish. Because
//! worker groups observe poisoning independently, an already-queued task can still begin on a
//! worker that has not observed the transition. If the recorded panic has not already propagated
//! to its caller, the first submission encountering poisoning resumes it, even during failure
//! cleanup or notification. Later
//! submissions use a generic poisoned-pool panic, including after pool destruction. Every
//! `Scheduler::spawn*` variant shares this claim. Dropping the pool runs shutdown cleanup for
//! queued tasks and initialization state, whose failures continue normal cleanup poisoning and
//! remain claimable by retained schedulers. `PoolStopped` panics also poison during destruction.
//! The bound policy is destroyed when the final shared pool owner, including every scheduler,
//! is dropped, so no scheduler remains to claim a policy-destructor panic. That panic still
//! poisons the pool during destruction. Destruction does not rethrow an earlier worker or
//! submission cause. Task panics remain task results and do not poison the pool.
//!
//! # Inspecting a pool
//!
//! [`Pool::name`] and [`Pool::is_poisoned`] report the pool's name and observational
//! poisoned state directly. Call [`Pool::inspect_groups`] to capture the worker-group
//! membership present at that moment and stream a [`GroupSample`] for each captured group.
//! Each sample captures worker participation, regular and urgent queue depths, and cumulative
//! admitted tasks. The fields of one sample are observed independently, so concurrent activity
//! can make them represent different instants rather than one atomic snapshot. Group
//! descriptions format only when the caller formats them, so their text can remain dynamic and
//! is never used as an identity.
//!
//! Inspections are observational. They do not start or manage workers, admit work or change
//! poisoning and failure ownership.
//!
//! # Observing lifecycle and tasks
//!
//! Configure observational callbacks on [`PoolBuilder`] using the types in [`hooks`]:
//!
//! - [`PoolBuilder::on_lifecycle`] observes worker-group registration, worker readiness and exit,
//!   pool poisoning, and pool stop.
//! - [`PoolBuilder::on_task`] creates a [`hooks::TaskObserver`] for every submission.
//!
//! Hook and observer failures are infrastructure failures and poison the pool. Ordinary
//! submissions without execution-side task hooks or per-task observers incur no extra per-task
//! allocation or wrapping cost. Lifecycle callbacks report transitions, but do not create an
//! immediate global barrier across worker groups.
//!
//! # Choosing a processor set
//!
//! The pool favors low latency for one task on an idle pool and assumes that tasks are usually
//! short-lived. The worker count is explicit; processor-time quotas do not reduce or multiply it.
//!
//! Prefer one stable, quota-appropriate processor set for both eager selection and application
//! submission. Shared workers may grow their permitted set when a new processor submits work, but
//! the set never shrinks. Fractional quotas and unrelated process work can still cause operating
//! system throttling after the process exceeds its processor-time allowance. See
//! [avoiding operating system quota penalties] for guidance.
//!
//! Workers refresh shared affinity at task boundaries. A running task keeps its previous affinity
//! until it reaches the next boundary. Task code must preserve worker affinity. Affinity controls
//! execution placement only: it does not bind allocations, move data or guarantee cache hits.
//! The pool does not refresh topology or operating-system restrictions after construction.
//!
//! # Platform support
//!
//! The package is tested on the following operating systems:
//!
//! * Windows 11 x64
//! * Windows Server 2022 x64
//! * Ubuntu 24.04 x64
//!
//! On non-Windows non-Linux platforms (e.g. macOS), the package retains functional worker-pool
//! behavior without physical locality guarantees. The fallback topology has one memory region.
//!
//! [avoiding operating system quota penalties]:
//!   https://docs.rs/many_cpus/latest/many_cpus/#avoiding-operating-system-quota-penalties

mod build_error;
mod built_in_worker_policy;
mod constants;
mod group_id;
pub mod hooks;
mod inspection;
mod join_handle;
mod metrics;
pub mod policies;
mod pool;
mod pool_inner;
mod pool_runtime;
mod scheduler;
mod task;
mod task_error;
mod task_panic;
mod worker;
mod worker_core;
mod worker_group;
mod worker_groups;
pub mod worker_policy;

pub(crate) use build_error::EagerProcessorHardwareMismatch;
pub use build_error::*;
#[cfg(test)]
pub(crate) use built_in_worker_policy::PolicyKind;
pub(crate) use built_in_worker_policy::{BuiltInWorkerPolicy, validate_eager_processors};
pub(crate) use constants::NEVER_POISONED;
pub(crate) use group_id::*;
pub use inspection::*;
pub use join_handle::*;
pub use pool::*;
pub(crate) use pool_inner::PoolInner;
pub(crate) use pool_runtime::*;
pub use scheduler::*;
pub(crate) use task::*;
pub use task_error::*;
pub(crate) use task_panic::*;
pub(crate) use worker::BindingReservation;
pub(crate) use worker_core::*;
#[cfg(test)]
pub(crate) use worker_group::WorkerEntry;
pub(crate) use worker_group::WorkerGroupState;
pub(crate) use worker_group::{ParkOutcome, SHARD_MASK, ShardScanCursor};

#[cfg(test)]
::testing::set_allocator!();

#[cfg(test)]
::testing::init_tracing!();

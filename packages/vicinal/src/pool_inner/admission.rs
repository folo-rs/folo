//! Submission ownership, policy selection and queue admission.

use std::any::Any;
#[cfg(test)]
use std::mem::take;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::thread::JoinHandle as ThreadJoinHandle;

use tracing::trace;

#[cfg(test)]
use crate::NEVER_POISONED;
use crate::pool_inner::POOL_LOG_TARGET;
use crate::{ErasedTaskHandle, PoolInner, PoolRuntime, WorkerGroupState};

/// Outcome of attempting to enqueue a prepared task into a worker group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AdmissionOutcome {
    /// The task was pushed onto the worker group's queue.
    Admitted,
    /// The task was rejected because the pool had already started clean shutdown.
    RejectedByShutdown,
}

/// Describes terminal admission checks completed while a shard remains locked.
enum LockedAdmissionOutcome {
    Admitted,
    RejectedByShutdown,
    RejectedByPoison,
}

/// Carries a claimed infrastructure failure across nested submission boundaries.
///
/// `None` means another boundary already claimed the pool's original failure, so this submission
/// may report only the generic poisoned state.
pub(crate) struct SubmissionFailure {
    /// The first-claim owner, absent after another submission has taken the original panic.
    payload: Option<Box<dyn Any + Send>>,
}

impl SubmissionFailure {
    pub(crate) fn new(payload: Option<Box<dyn Any + Send>>) -> Self {
        Self { payload }
    }

    /// Transfers the owned cause or reports generic poisoning at the public boundary.
    pub(crate) fn resume(self) -> ! {
        if let Some(payload) = self.payload {
            resume_unwind(payload);
        }
        panic!("worker pool is poisoned");
    }
}

/// Cancels and drops a prepared task that was not admitted to a worker group queue.
fn cancel_rejected_task(runtime: &PoolRuntime, task: Option<ErasedTaskHandle>) {
    if let Some(mut task) = task {
        task.as_pin_mut().cancel(runtime);
        drop(task);
    }
}

impl PoolInner {
    /// Rejects ownership captured by a submission when selection exposes a new poison.
    pub(crate) fn reject_after_selection<T>(&self, task: &mut Option<T>) -> SubmissionFailure {
        let task = task
            .take()
            .expect("post-selection rejection consumes submission state once");
        self.reject_poisoned(task)
    }

    /// Holds caller-owned state outside fallible preparation and poisoned rejection.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit<T, R>(&self, task: T, action: impl FnOnce(&mut Option<T>) -> R) -> R {
        self.submit_result(task, |task| Ok(action(task)))
    }

    /// Completes a public submission after resolving ownership across its nested preparation.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit_result<T, R>(
        &self,
        task: T,
        action: impl FnOnce(&mut Option<T>) -> Result<R, SubmissionFailure>,
    ) -> R {
        match self.submit_nested(task, action) {
            Ok(result) => result,
            Err(failure) => failure.resume(),
        }
    }

    /// Retains a nested preparation failure until its public submission boundary.
    ///
    /// A nested joined submission may still own its receiver after another boundary claimed the
    /// original cause. Returning the claim explicitly prevents a later boundary from replacing
    /// that panic based on which task state the boundary still owns.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn submit_nested<T, R>(
        &self,
        task: T,
        action: impl FnOnce(&mut Option<T>) -> Result<R, SubmissionFailure>,
    ) -> Result<R, SubmissionFailure> {
        if self.runtime.is_poisoned() {
            return Err(self.reject_poisoned(task));
        }

        let mut task = Some(task);
        let result = catch_unwind(AssertUnwindSafe(|| action(&mut task)));

        match result {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(failure)) => {
                drop(task);
                Err(failure)
            }
            Err(payload) => {
                let payload = self.runtime.fail_for_submission(payload);
                drop(task);
                Err(SubmissionFailure::new(payload))
            }
        }
    }

    /// Rejects admission after the original failure has already been published.
    fn reject_poisoned<T>(&self, task: T) -> SubmissionFailure {
        let payload = self.runtime.take_failure();
        drop(task);
        SubmissionFailure::new(payload)
    }

    /// Admits a prepared task directly to policy-selected group storage.
    #[cfg(test)]
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn enqueue(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
    ) {
        match self.enqueue_result::<false>(state, task, urgent) {
            Ok(_) => {}
            Err(failure) => failure.resume(),
        }
    }

    /// Admits a task while retaining any claimed failure for an enclosing submission.
    ///
    /// Enqueues a prepared task into `state`, returning whether it was admitted or rejected by
    /// clean shutdown.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn enqueue_result<const TRACK_ADMISSION: bool>(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
    ) -> Result<AdmissionOutcome, SubmissionFailure> {
        let mut task = Some(task);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let shard_index = state.producer_shard();
            let mut locked = state.lock_shard(shard_index);

            if self.runtime.is_poisoned() {
                drop(locked);
                return LockedAdmissionOutcome::RejectedByPoison;
            }
            // Checking both terminal flags while holding the shard pairs with
            // `signal_shutdown`'s per-shard barrier. An admission that acquired a shard first
            // finishes here; later insertion observes terminal publication under the same lock.
            if self.runtime.is_shutdown() || state.shutdown_flag().load(Ordering::SeqCst) {
                drop(locked);
                // Recheck poison only after releasing the shard guard. This distinguishes failure
                // from clean shutdown, including when runtime shutdown bypassed the group flag.
                return if self.runtime.is_poisoned() {
                    LockedAdmissionOutcome::RejectedByPoison
                } else {
                    LockedAdmissionOutcome::RejectedByShutdown
                };
            }

            let mut prepared = task
                .take()
                .expect("the queue branch is the only consumer of this prepared task");
            // The const branch removes the virtual no-op entirely from the ordinary task path.
            // Observed tasks need this under the queue lock so their drop can distinguish an
            // admitted-then-cancelled task from one rejected before admission.
            if TRACK_ADMISSION {
                prepared.as_pin_mut().mark_admitted();
            }
            #[cfg(test)]
            if let Some(before_push) = state.before_locked_push.get() {
                before_push(shard_index);
            }
            locked.push(prepared, urgent);
            drop(locked);

            state.notify_after_enqueue(shard_index);
            #[cfg(test)]
            if let Some(after_admission) = state.after_admission.get() {
                after_admission();
            }
            LockedAdmissionOutcome::Admitted
        }));

        let outcome = match outcome {
            Ok(LockedAdmissionOutcome::Admitted) => AdmissionOutcome::Admitted,
            Ok(LockedAdmissionOutcome::RejectedByShutdown) => AdmissionOutcome::RejectedByShutdown,
            Ok(LockedAdmissionOutcome::RejectedByPoison) => {
                // Claim the retained cause without manufacturing and reporting a new panic for
                // ordinary rejection from an already-poisoned runtime.
                let poison_payload = self.runtime.take_failure();
                let cancellation = catch_unwind(AssertUnwindSafe(|| {
                    cancel_rejected_task(&self.runtime, task.take());
                }));
                if let Err(payload) = cancellation {
                    let cleanup_payload = self.runtime.fail_for_submission(payload);
                    return Err(SubmissionFailure::new(poison_payload.or(cleanup_payload)));
                }
                return Err(SubmissionFailure::new(poison_payload));
            }
            Err(payload) => {
                let payload = self.runtime.fail_for_submission(payload);
                cancel_rejected_task(&self.runtime, task.take());
                return Err(SubmissionFailure::new(payload));
            }
        };

        let diagnostic = match outcome {
            AdmissionOutcome::Admitted => catch_unwind(AssertUnwindSafe(|| {
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = self.pool_id,
                    description = %state.description,
                    urgent,
                    "spawned task"
                );
            })),
            AdmissionOutcome::RejectedByShutdown => catch_unwind(AssertUnwindSafe(|| {
                trace!(
                    target: POOL_LOG_TARGET,
                    pool_id = self.pool_id,
                    description = %state.description,
                    "abandoned task during shutdown"
                );
            })),
        };

        if let Err(payload) = diagnostic {
            // Publish poison before disposing of a rejected task. A policy description can panic
            // while tracing; if cleanup also panics, it naturally overrides the original failure.
            let payload = self.runtime.fail_for_submission(payload);
            cancel_rejected_task(&self.runtime, task.take());
            return Err(SubmissionFailure::new(payload));
        }
        if outcome == AdmissionOutcome::RejectedByShutdown {
            let cancellation = catch_unwind(AssertUnwindSafe(|| {
                cancel_rejected_task(&self.runtime, task.take());
            }));
            if let Err(payload) = cancellation {
                let payload = self.runtime.fail_for_submission(payload);
                return Err(SubmissionFailure::new(payload));
            }
        }
        Ok(outcome)
    }

    /// Adapts controlled worker startup into the production admission path for race fixtures.
    #[cfg(test)]
    pub(crate) fn enqueue_with(
        self: &Arc<Self>,
        state: &WorkerGroupState,
        task: ErasedTaskHandle,
        urgent: bool,
        start: impl FnOnce(&mut Vec<ThreadJoinHandle<()>>),
    ) {
        let mut task = Some(task);
        if self.runtime.is_shutdown() {
            self.enqueue(
                state,
                task.take()
                    .expect("shutdown admission takes the still-owned task exactly once"),
                urgent,
            );
            return;
        }

        let mut started = Vec::new();
        let result = catch_unwind(AssertUnwindSafe(|| start(&mut started)));
        self.worker_handles
            .lock()
            .expect(NEVER_POISONED)
            .append(&mut started);
        // Shutdown may drain the fixture handles before the injected callback returns its
        // newly started handle. Publish then join any late handles to close that ownership gap.
        if self.runtime.is_shutdown() {
            let handles = take(&mut *self.worker_handles.lock().expect(NEVER_POISONED));
            for handle in handles {
                _ = handle.join();
            }
        }
        if let Err(payload) = result {
            let failures = self.runtime.fail_for_submission(payload);
            drop(
                task.take()
                    .expect("startup failure occurs before the task can leave its Option"),
            );
            SubmissionFailure::new(failures).resume();
        }

        self.enqueue(
            state,
            task.take()
                .expect("successful startup is the first branch that consumes this task"),
            urgent,
        );
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::assert_matches;
    use std::fmt::{Debug, Formatter, Result as FmtResult};
    use std::panic::Location;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Sender, TryRecvError, channel};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use futures::FutureExt;
    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use testing::with_watchdog;

    use super::{AdmissionOutcome, SubmissionFailure, cancel_rejected_task};
    use crate::hooks::{
        PoolHooksConfig, TaskAllocation, TaskCompletion, TaskInfo, TaskObserver,
        TaskObserverFactory, TaskPriority, TypedTaskObserverFactory, WorkerEvent,
    };
    use crate::metrics::CLOCK;
    use crate::worker_group::SHARD_COUNT;
    use crate::worker_policy::{
        BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
    };
    use crate::{
        ErasedTaskHandle, JoinHandle, JoinedReservation, Pool, PoolRuntime, VicinalTask,
        alloc_uninit_task_slot, init_task, rent_result_channel,
    };

    /// Supplies a group without workers so shutdown owns queued task cleanup.
    #[derive(Debug)]
    struct NoWorkerPolicy;

    impl WorkerPolicy for NoWorkerPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            Ok(NoWorkerBoundPolicy {
                group: context.groups().add("").id(),
            })
        }
    }

    /// Keeps every task in one group for deterministic queue observation.
    #[derive(Debug)]
    struct NoWorkerBoundPolicy {
        group: WorkerGroupId,
    }

    impl BoundPolicy for NoWorkerBoundPolicy {
        fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
            self.group
        }
    }

    /// Counts cancellation and destruction of a task accepted before shutdown.
    struct CountingTask {
        cancelled: Arc<AtomicUsize>,
        dropped: Arc<AtomicUsize>,
    }

    impl VicinalTask for CountingTask {
        fn call(self: Pin<&mut Self>, _worker: WorkerEvent<'_>, _runtime: &PoolRuntime) {
            panic!("shutdown must cancel the task before any worker can run it");
        }

        fn cancel(self: Pin<&mut Self>, _runtime: &PoolRuntime) {
            self.cancelled.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Drop for CountingTask {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Releases a deterministic gate even if the coordinating thread unwinds.
    struct ReleaseOnDrop {
        sender: Option<Sender<()>>,
    }

    impl ReleaseOnDrop {
        fn new(sender: Sender<()>) -> Self {
            Self {
                sender: Some(sender),
            }
        }

        fn release(&mut self) {
            if let Some(sender) = self.sender.take() {
                sender.send(()).unwrap();
            }
        }
    }

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.sender.take() {
                _ = sender.send(());
            }
        }
    }

    /// Creates a task whose terminal dispositions are observable by this fixture.
    fn counting_task(cancelled: Arc<AtomicUsize>, dropped: Arc<AtomicUsize>) -> ErasedTaskHandle {
        init_task(
            alloc_uninit_task_slot(),
            CountingTask { cancelled, dropped },
        )
    }

    /// Coordinates the admission and shutdown fixture through one observable event stream.
    enum ShutdownAdmissionEvent {
        AdmissionHeld(usize),
        AdmissionDone(Result<AdmissionOutcome, SubmissionFailure>),
        ShutdownBlockedOnShard(usize),
        ShutdownDone,
    }

    impl Debug for ShutdownAdmissionEvent {
        fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
            match self {
                Self::AdmissionHeld(index) => f.debug_tuple("AdmissionHeld").field(index).finish(),
                Self::AdmissionDone(Ok(_)) => f.write_str("AdmissionDone(Ok(..))"),
                Self::AdmissionDone(Err(_)) => f.write_str("AdmissionDone(Err(..))"),
                Self::ShutdownBlockedOnShard(index) => f
                    .debug_tuple("ShutdownBlockedOnShard")
                    .field(index)
                    .finish(),
                Self::ShutdownDone => f.write_str("ShutdownDone"),
            }
        }
    }

    /// Reports early thread exit so the coordinator never waits for an absent fixture event.
    struct ReportThreadExitOnDrop {
        sender: Sender<ShutdownAdmissionEvent>,
        event: Option<ShutdownAdmissionEvent>,
    }

    impl ReportThreadExitOnDrop {
        fn admission(sender: Sender<ShutdownAdmissionEvent>) -> Self {
            Self {
                sender,
                event: Some(ShutdownAdmissionEvent::AdmissionDone(Err(
                    SubmissionFailure::new(None),
                ))),
            }
        }

        fn shutdown(sender: Sender<ShutdownAdmissionEvent>) -> Self {
            Self {
                sender,
                event: Some(ShutdownAdmissionEvent::ShutdownDone),
            }
        }

        fn completed(&mut self) {
            _ = self.event.take();
        }
    }

    impl Drop for ReportThreadExitOnDrop {
        fn drop(&mut self) {
            if let Some(event) = self.event.take() {
                _ = self.sender.send(event);
            }
        }
    }

    #[test]
    #[cfg_attr(test, mutants::skip)]
    fn shutdown_waits_for_admission_holding_accepted_task_shard() {
        with_watchdog(|| {
            // Avoids both default indices so `producer_shard` mutations returning 0 or 1 fail.
            const HELD_SHARD: usize = 2;

            let pool = Pool::builder()
                .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
                    nz!(1),
                    nz!(1),
                )))
                .worker_policy(NoWorkerPolicy)
                .build()
                .unwrap();
            let inner = Arc::clone(&pool.inner);
            let group = pool.inner.groups.iter().next().unwrap();
            let state = group.state();
            let (event_sender, events) = channel();
            let (admission_release_sender, admission_release) = channel();
            let admission_release = Mutex::new(admission_release);
            assert!(
                state
                    .before_locked_push
                    .set(Box::new({
                        let event_sender = event_sender.clone();
                        move |shard_index| {
                            event_sender
                                .send(ShutdownAdmissionEvent::AdmissionHeld(shard_index))
                                .unwrap();
                            admission_release.lock().unwrap().recv().unwrap();
                        }
                    }))
                    .is_ok()
            );
            assert!(
                state
                    .on_shutdown_shard_barrier_contended
                    .set(Box::new({
                        let event_sender = event_sender.clone();
                        move |shard_index| {
                            _ = event_sender
                                .send(ShutdownAdmissionEvent::ShutdownBlockedOnShard(shard_index));
                        }
                    }))
                    .is_ok()
            );
            let cancelled = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicUsize::new(0));

            thread::scope(|scope| {
                let mut release_admission = ReleaseOnDrop::new(admission_release_sender);
                scope.spawn({
                    let inner = Arc::clone(&inner);
                    let cancelled = Arc::clone(&cancelled);
                    let dropped = Arc::clone(&dropped);
                    let event_sender = event_sender.clone();
                    move || {
                        state.set_test_producer_shard(HELD_SHARD);
                        let mut report_exit =
                            ReportThreadExitOnDrop::admission(event_sender.clone());
                        let outcome = inner.enqueue_result::<false>(
                            state,
                            counting_task(cancelled, dropped),
                            false,
                        );
                        event_sender
                            .send(ShutdownAdmissionEvent::AdmissionDone(outcome))
                            .unwrap();
                        report_exit.completed();
                    }
                });

                let ShutdownAdmissionEvent::AdmissionHeld(shard_index) = events.recv().unwrap()
                else {
                    panic!("admission thread exited before holding its shard");
                };
                assert_eq!(shard_index, HELD_SHARD);
                assert_ne!(shard_index, 0);
                assert!(shard_index < SHARD_COUNT);
                scope.spawn({
                    let inner = Arc::clone(&inner);
                    let event_sender = event_sender.clone();
                    move || {
                        let mut report_exit =
                            ReportThreadExitOnDrop::shutdown(event_sender.clone());
                        inner.shutdown_and_wait_for_workers();
                        event_sender
                            .send(ShutdownAdmissionEvent::ShutdownDone)
                            .unwrap();
                        report_exit.completed();
                    }
                });

                let ShutdownAdmissionEvent::ShutdownBlockedOnShard(blocked_shard) =
                    events.recv().unwrap()
                else {
                    panic!("shutdown thread exited before blocking on the held shard");
                };
                assert_eq!(blocked_shard, shard_index);
                assert!(inner.runtime.is_shutdown());
                assert_matches!(events.try_recv(), Err(TryRecvError::Empty));

                release_admission.release();
                let mut admission_done = false;
                let mut shutdown_done = false;
                while !admission_done || !shutdown_done {
                    match events.recv().unwrap() {
                        ShutdownAdmissionEvent::AdmissionDone(Ok(AdmissionOutcome::Admitted)) => {
                            admission_done = true;
                        }
                        ShutdownAdmissionEvent::AdmissionDone(_) => {
                            panic!("admission did not complete successfully")
                        }
                        ShutdownAdmissionEvent::ShutdownBlockedOnShard(_) => {
                            panic!("shutdown reported unexpected shard contention")
                        }
                        ShutdownAdmissionEvent::ShutdownDone => {
                            shutdown_done = true;
                        }
                        ShutdownAdmissionEvent::AdmissionHeld(_) => {
                            panic!("admission reported its held state more than once")
                        }
                    }
                }
            });

            assert_eq!(cancelled.load(Ordering::Acquire), 1);
            assert_eq!(dropped.load(Ordering::Acquire), 1);
            assert!(state.test_queue_is_empty());
        });
    }

    #[test]
    fn rejected_observer_panic_preserves_cancellation_and_poisons_runtime() {
        struct PanickingObserver;

        impl TaskObserver for PanickingObserver {
            type Guard<'a> = ();

            fn started(&mut self, _worker: WorkerEvent<'_>) -> Self::Guard<'_> {}

            fn completed(self, completion: TaskCompletion) {
                assert_eq!(completion, TaskCompletion::NotAdmitted);
                panic!("terminal observer panic");
            }
        }

        let runtime = PoolRuntime::new(1, "rejected".to_owned(), None, PoolHooksConfig::default());
        let groups = WorkerGroups::new(Arc::clone(&runtime));
        let group_id = groups.add("").id();
        let (sender, receiver) = rent_result_channel();
        let mut body = Some(|| 31);
        let mut reservation = JoinedReservation::new(
            &mut body,
            sender,
            CLOCK.with_borrow_mut(fast_time::Clock::now),
        );
        let factory = TypedTaskObserverFactory::new(|_: TaskInfo<'_>| PanickingObserver);
        let observer = factory.create_and_allocate(
            TaskInfo::new(
                "rejected",
                group_id,
                TaskPriority::Regular,
                Location::caller(),
                0,
            ),
            &mut reservation,
        );
        reservation.initialize(observer);

        cancel_rejected_task(&runtime, Some(reservation.into_handle()));

        let error = JoinHandle::new(receiver)
            .now_or_never()
            .expect("rejected cancellation delivers synchronously")
            .unwrap_err();
        assert!(error.is_cancel());
        assert_eq!(error.into_body().unwrap()(), 31);
        assert!(runtime.is_poisoned());
        assert!(
            runtime
                .take_failure()
                .expect("observer panic remains the retained poison")
                .downcast_ref::<&str>()
                .is_some()
        );
    }
}

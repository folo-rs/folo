//! Submission, execution and shutdown diagnostics for each locality policy.

use std::any::Any;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::mem::forget;
use std::panic;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::spawn;

use futures::executor::block_on;
use new_zealand::nz;
use testing::TracingCapture;
use vicinal::policies::{WorkersPerMemoryRegion, WorkersPerProcessor};
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

use crate::fixtures::{PanickingPayload, pool};

/// Exercises worker group descriptions, task priorities and task-panic payload representations.
///
/// Tracing targets must follow their owning component so internal helpers share its log filters.
pub(crate) fn exercise(capture: &TracingCapture) {
    // The worker configuration prevents a later task's start signal from overtaking
    // an earlier task's remaining diagnostics.
    // Empty and multiline names also exercise diagnostic field escaping.
    let borrowed: Box<dyn Any + Send> = Box::new("borrowed panic canary");
    exercise_policy(
        capture,
        WorkersPerProcessor::new(nz!(1)),
        "",
        [borrowed, Box::new(String::from("owned panic canary"))],
        &["borrowed panic canary", "owned panic canary"],
    );
    exercise_policy(
        capture,
        WorkersPerMemoryRegion::new(nz!(1)),
        "logging\ncanary",
        [Box::new(42_i32), Box::new(String::from("regional panic"))],
        &[],
    );
    exercise_live_description(capture);

    exercise_payload_destruction();
    assert!(capture.snapshot().iter().any(|entry| {
        entry.contains("payload destruction failed") && entry.contains("vicinal::task:")
    }));
}

/// Formats the current value of policy state without allocating or freezing a description.
#[derive(Clone)]
struct LiveDescription {
    revision: Arc<AtomicUsize>,
}

impl Display for LiveDescription {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "live-{}", self.revision.load(Ordering::Acquire))
    }
}

/// Supplies one group whose description observes state shared with the policy controller.
#[derive(Debug)]
struct LiveDescriptionPolicy {
    revision: Arc<AtomicUsize>,
}

impl WorkerPolicy for LiveDescriptionPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add(LiveDescription {
            revision: Arc::clone(&self.revision),
        });
        let worker = group.add_worker();
        _ = spawn(move || worker.run());
        Ok(BoundLiveDescriptionPolicy { group: group.id() })
    }
}

/// Routes to the group created with the live diagnostic formatter.
#[derive(Debug)]
struct BoundLiveDescriptionPolicy {
    group: WorkerGroupId,
}

impl BoundPolicy for BoundLiveDescriptionPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.group
    }
}

/// Verifies later events format current state from the exact group created earlier.
fn exercise_live_description(capture: &TracingCapture) {
    let first_entry = capture.snapshot().len();
    let revision = Arc::new(AtomicUsize::new(0));
    let pool = pool(
        LiveDescriptionPolicy {
            revision: Arc::clone(&revision),
        },
        "live-description",
    );
    let scheduler = pool.scheduler();
    block_on(scheduler.spawn(|| ())).unwrap();

    revision.store(1, Ordering::Release);
    block_on(scheduler.spawn(|| ())).unwrap();
    drop(pool);

    let snapshot = capture.snapshot();
    let entries = snapshot.get(first_entry..).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| { entry.contains("worker thread started") && entry.contains("live-0") })
    );
    assert!(
        entries
            .iter()
            .any(|entry| { entry.contains("executed task") && entry.contains("live-1") })
    );
}

/// Exercises public task-error cleanup without recursively panicking in the tracing harness.
fn exercise_payload_destruction() {
    let pool = pool(WorkersPerProcessor::new(nz!(1)), "payload-destruction");
    let error = block_on(
        pool.scheduler()
            .spawn(|| panic::panic_any(PanickingPayload)),
    )
    .unwrap_err();
    let payload = panic::catch_unwind(panic::AssertUnwindSafe(|| {
        _ = error.into_diagnostic();
    }))
    .unwrap_err();
    assert!(payload.is::<PanickingPayload>());
    forget(payload);
    drop(pool);
}

/// Checks shared lifecycle events and the policy-supplied diagnostic description.
fn exercise_policy(
    capture: &TracingCapture,
    policy: impl WorkerPolicy,
    name: &str,
    payloads: [Box<dyn Any + Send>; 2],
    markers: &[&str],
) {
    let first_entry = capture.snapshot().len();
    let pool = pool(policy, name);
    let scheduler = pool.scheduler();
    assert_eq!(block_on(scheduler.spawn(|| "regular")).unwrap(), "regular");
    assert_eq!(
        block_on(scheduler.spawn_urgent(|| "urgent")).unwrap(),
        "urgent"
    );

    let expected_panics = payloads.len();
    for (urgent, payload) in [false, true].into_iter().zip(payloads) {
        let (started, receiver) = mpsc::channel();
        let task = move || {
            started.send(()).unwrap();
            panic::resume_unwind(payload);
        };
        if urgent {
            scheduler.spawn_urgent_and_forget(task);
        } else {
            scheduler.spawn_and_forget(task);
        }
        // A task that has started cannot be abandoned by the subsequent pool drop.
        receiver.recv().unwrap();
    }

    // Result delivery and the start signals precede the worker's final log statements.
    drop(pool);
    // Submission after shutdown emits the abandonment event synchronously.
    drop(scheduler.spawn(|| {}));

    let snapshot = capture.snapshot();
    let entries = snapshot.get(first_entry..).unwrap();
    let lifecycle_messages = [
        "worker thread started",
        "worker thread exiting",
        "executed task",
    ];
    for message in lifecycle_messages {
        assert!(
            entries.iter().any(|entry| {
                entry.contains(message)
                    && entry.contains("vicinal::pool_inner::inner:")
                    && entry.contains("description=")
                    && entry.contains("worker_index=")
                    && entry.contains("pool_id=")
            }),
            "missing {message} lifecycle event in {entries:#?}"
        );
    }
    for urgent in [false, true] {
        let urgent_field = format!("urgent={urgent}");
        assert!(entries.iter().any(|entry| {
            entry.contains("spawned task")
                && entry.contains("vicinal::pool_inner::inner:")
                && entry.contains(&urgent_field)
        }));
    }

    assert!(entries.iter().any(|entry| {
        entry.contains("abandoned task") && entry.contains("vicinal::pool_inner::inner:")
    }));
    for marker in markers {
        assert!(
            entries
                .iter()
                .any(|entry| { entry.contains("fire-and-forget") && entry.contains(marker) })
        );
    }
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.contains("fire-and-forget"))
            .count(),
        expected_panics
    );
}

#![expect(
    missing_docs,
    reason = "This is an integration test of the public introspection API."
)]

use vicinal::Pool;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

testing::init_tracing!();

/// Creates one observable group without starting a worker.
#[derive(Clone, Debug)]
struct InspectionPolicy;

impl WorkerPolicy for InspectionPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("public");
        Ok(InspectionBoundPolicy { group: group.id() })
    }
}

/// Routes every admission to the first group without starting a worker.
#[derive(Debug)]
struct InspectionBoundPolicy {
    group: WorkerGroupId,
}

impl BoundPolicy for InspectionBoundPolicy {
    fn select_group(&self, _groups: &WorkerGroups) -> WorkerGroupId {
        self.group
    }
}

#[test]
fn public_inspection_sample_outlives_its_iterator() {
    let pool = Pool::builder()
        .name("public-inspection")
        .worker_policy(InspectionPolicy)
        .build()
        .unwrap();

    assert_eq!(pool.name(), "public-inspection");
    assert!(!pool.is_poisoned());

    let captured = {
        let mut groups = pool.inspect_groups();
        groups.next().unwrap()
    };

    assert_eq!(format!("{}", captured.description()), "public");
    assert_eq!(captured.worker_count(), 0);
    assert_eq!(captured.regular_queue_len(), 0);
    assert_eq!(captured.urgent_queue_len(), 0);
    assert_eq!(captured.admitted_tasks(), 0);

    let description = pool.inspect_groups().next().unwrap().description();
    assert_eq!(format!("{description}"), "public");
}

::testing::set_allocator!();

#![expect(
    missing_docs,
    reason = "This is an integration test of the public introspection API."
)]

use std::sync::{Arc, OnceLock};

use many_cpus::SystemHardware;
use many_cpus::fake::HardwareBuilder;
use new_zealand::nz;
use vicinal::Pool;
use vicinal::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroupId, WorkerGroups, WorkerPolicy,
};

testing::init_tracing!();

/// Publishes the registry used to grow membership after inspection.
#[derive(Clone, Debug)]
struct InspectionPolicy {
    groups: Arc<OnceLock<WorkerGroups>>,
}

impl WorkerPolicy for InspectionPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        let group = context.groups().add("public");
        self.groups
            .set(context.groups().clone())
            .unwrap_or_else(|_| panic!("the fixture binds its registry once"));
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
fn public_inspection_reports_stable_membership_and_live_metrics() {
    let groups = Arc::new(OnceLock::new());
    let pool = Pool::builder()
        .name("public-inspection")
        .hardware(SystemHardware::fake(HardwareBuilder::from_counts(
            nz!(1),
            nz!(1),
        )))
        .worker_policy(InspectionPolicy {
            groups: Arc::clone(&groups),
        })
        .build()
        .unwrap();

    let captured = {
        let inspection = pool.inspect();
        assert_eq!(inspection.name(), "public-inspection");
        assert!(!inspection.is_poisoned());
        let group_id = inspection.groups().next().unwrap().id();

        _ = groups.get().unwrap().add("late");
        pool.scheduler().spawn_and_forget(|| {});

        let captured = inspection.groups().collect::<Vec<_>>();
        assert_eq!(captured.first().unwrap().id(), group_id);
        captured
    };
    assert_eq!(captured.len(), 1);
    let [captured] = captured.as_slice() else {
        panic!("the captured membership contains one group")
    };
    assert_eq!(format!("{}", captured.description()), "public");
    assert_eq!(captured.worker_count(), 0);
    assert_eq!(captured.regular_queue_len(), 1);
    assert_eq!(captured.urgent_queue_len(), 0);
    assert_eq!(captured.admitted_tasks(), 1);
    assert_eq!(pool.inspect().groups().count(), 2);
}

::testing::set_allocator!();

//! Task submission metadata and priority.

use std::panic::Location;

use crate::worker_policy::WorkerGroupId;

/// Queue priority of a submitted task.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TaskPriority {
    /// Regular queue priority (`spawn` / `spawn_and_forget`).
    Regular,

    /// Urgent queue priority (`spawn_urgent` / `spawn_urgent_and_forget`).
    Urgent,
}

impl TaskPriority {
    pub(crate) const fn from_urgent(urgent: bool) -> Self {
        if urgent { Self::Urgent } else { Self::Regular }
    }
}

/// Metadata provided to a pool's task-observer factory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskInfo<'a> {
    pool_name: &'a str,
    group_id: WorkerGroupId,
    priority: TaskPriority,
    caller_location: &'static Location<'static>,
    body_size: usize,
}

impl<'a> TaskInfo<'a> {
    pub(crate) const fn new(
        pool_name: &'a str,
        group_id: WorkerGroupId,
        priority: TaskPriority,
        caller_location: &'static Location<'static>,
        body_size: usize,
    ) -> Self {
        Self {
            pool_name,
            group_id,
            priority,
            caller_location,
            body_size,
        }
    }

    /// Returns the configured or generated name of the pool receiving this task.
    #[must_use]
    #[inline]
    pub const fn pool_name(&self) -> &'a str {
        self.pool_name
    }

    /// Returns the worker group selected for this task.
    #[must_use]
    #[inline]
    pub const fn group_id(&self) -> WorkerGroupId {
        self.group_id
    }

    /// Returns the queue priority requested by the `Scheduler::spawn*` call.
    #[must_use]
    #[inline]
    pub const fn priority(&self) -> TaskPriority {
        self.priority
    }

    /// Returns the source location of the `Scheduler::spawn*` caller.
    #[must_use]
    #[inline]
    pub const fn caller_location(&self) -> &'static Location<'static> {
        self.caller_location
    }

    /// Returns the size in bytes of the submitted task closure.
    #[must_use]
    #[inline]
    pub const fn body_size(&self) -> usize {
        self.body_size
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::Debug;
    use std::mem::size_of;
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(TaskPriority: Copy, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(
        TaskInfo<'static>:
            Copy, Clone, Debug, Eq, PartialEq, Send, Sync, Unpin, UnwindSafe, RefUnwindSafe
    );

    #[test]
    fn task_info_preserves_pool_name_and_body_size() {
        let runtime = crate::PoolRuntime::new(
            1,
            "metadata-pool".to_owned(),
            None,
            crate::hooks::PoolHooksConfig::default(),
        );
        let groups = crate::worker_groups::WorkerGroups::new(runtime);
        let group_id = groups.add("").id();

        for body_size in [0, size_of::<u64>()] {
            let info = TaskInfo::new(
                "metadata-pool",
                group_id,
                TaskPriority::Regular,
                Location::caller(),
                body_size,
            );

            assert_eq!(info.pool_name(), "metadata-pool");
            assert_eq!(info.body_size(), body_size);
        }
    }
}

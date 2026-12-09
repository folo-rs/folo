//! Public error aggregation for fallible pool construction.

use std::panic::{RefUnwindSafe, UnwindSafe};

use ohno::OhnoCore;

use crate::worker_policy::BindError;

/// Aggregates failures that prevent a configured pool from completing construction.
///
/// A build error preserves an eager-hardware mismatch or a policy's [`BindError`] in its source
/// chain. Participating workers have left [`Worker::run`][crate::worker_policy::Worker::run]
/// before this error reaches the caller; inspect the source chain when the failure category
/// matters.
#[derive(ohno::Error)]
#[no_constructors]
#[from(BindError, EagerProcessorHardwareMismatch)]
#[display("worker pool build failed")]
pub struct BuildError {
    #[error]
    core: OhnoCore,
}

// The erased source chain need not be unwind-safe. The wrapper guards no user data
// and exposes no mutation; reevaluate these impls if that changes.
impl UnwindSafe for BuildError {}
impl RefUnwindSafe for BuildError {}

/// The eager processor selection belongs to different hardware than the pool.
#[ohno::error]
#[display("eager processors belong to different hardware than the pool")]
pub(crate) struct EagerProcessorHardwareMismatch;

impl UnwindSafe for EagerProcessorHardwareMismatch {}
impl RefUnwindSafe for EagerProcessorHardwareMismatch {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::panic::{RefUnwindSafe, UnwindSafe};

    use static_assertions::assert_impl_all;

    use super::*;

    assert_impl_all!(BuildError: Send, Sync, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(
        EagerProcessorHardwareMismatch: Send,
        Sync,
        UnwindSafe,
        RefUnwindSafe
    );
}

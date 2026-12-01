#![cfg_attr(coverage_nightly, coverage(off))]

use std::fmt::Debug;

use derive_more::derive::Display;

#[cfg(any(test, feature = "test-util"))]
use crate::fake::platform::FakeProcessor;
#[cfg(any(test, all(windows, not(miri))))]
use crate::pal::fallback::ProcessorImpl as FallbackProcessor;
use crate::pal::{AbstractProcessor, ProcessorImpl};

#[derive(Clone, Display)]
pub(crate) enum ProcessorFacade {
    Target(ProcessorImpl),

    #[cfg(any(test, all(windows, not(miri))))]
    Fallback(FallbackProcessor),

    /// Fake processor for the public test-util feature.
    #[cfg(any(test, feature = "test-util"))]
    Fake(FakeProcessor),
}

impl ProcessorFacade {
    // Only available on platforms with native support. The fallback platform does not need
    // direct access to the underlying ProcessorImpl type.
    #[cfg(all(any(windows, target_os = "linux"), not(miri)))]
    pub(crate) fn as_target(&self) -> &ProcessorImpl {
        match self {
            Self::Target(p) => p,
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(_) => panic!("attempted to dereference facade into wrong type"),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(_) => panic!("attempted to dereference facade into wrong type"),
        }
    }
}

impl AsRef<Self> for ProcessorFacade {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl AbstractProcessor for ProcessorFacade {
    fn id(&self) -> crate::ProcessorId {
        match self {
            Self::Target(p) => p.id(),
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(p) => p.id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.id(),
        }
    }

    fn memory_region_id(&self) -> crate::MemoryRegionId {
        match self {
            Self::Target(p) => p.memory_region_id(),
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(p) => p.memory_region_id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.memory_region_id(),
        }
    }

    fn efficiency_class(&self) -> crate::EfficiencyClass {
        match self {
            Self::Target(p) => p.efficiency_class(),
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(p) => p.efficiency_class(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.efficiency_class(),
        }
    }

    fn relative_speed(&self) -> crate::RelativeSpeed {
        match self {
            Self::Target(p) => p.relative_speed(),
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(p) => p.relative_speed(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.relative_speed(),
        }
    }

    fn model(&self) -> Option<&str> {
        match self {
            Self::Target(p) => p.model(),
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(p) => p.model(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.model(),
        }
    }
}

impl From<ProcessorImpl> for ProcessorFacade {
    fn from(p: ProcessorImpl) -> Self {
        Self::Target(p)
    }
}

#[cfg(any(test, feature = "test-util"))]
impl From<FakeProcessor> for ProcessorFacade {
    fn from(p: FakeProcessor) -> Self {
        Self::Fake(p)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))] // No API contract to test.
impl Debug for ProcessorFacade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Target(inner) => inner.fmt(f),
            #[cfg(any(test, all(windows, not(miri))))]
            Self::Fallback(inner) => inner.fmt(f),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(inner) => inner.fmt(f),
        }
    }
}

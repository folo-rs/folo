#![cfg_attr(coverage_nightly, coverage(off))]

use std::fmt::Debug;

use derive_more::derive::Display;

#[cfg(any(test, feature = "test-util"))]
use crate::fake::platform::FakeProcessor;
#[cfg(any(
    all(windows, not(miri)),
    all(target_os = "linux", not(miri), test),
    all(target_os = "linux", not(miri), feature = "private-test-util")
))]
use crate::pal::fallback::ProcessorImpl as FallbackProcessor;
use crate::pal::{AbstractProcessor, ProcessorImpl};

/// Dispatches processor operations to the selected PAL implementation.
///
/// `Target` is the build-selected primary implementation; on unsupported platforms and under
/// Miri, that implementation is itself the fallback PAL. `ExplicitFallback` keeps fallback
/// processors distinguishable when a native Windows target selects that PAL at runtime.
#[derive(Clone, Display)]
pub(crate) enum ProcessorFacade {
    /// A processor from the build-selected primary PAL, which may be native or fallback.
    Target(ProcessorImpl),

    /// A processor from the explicitly selected fallback PAL.
    #[cfg(any(
        all(windows, not(miri)),
        all(target_os = "linux", not(miri), test),
        all(target_os = "linux", not(miri), feature = "private-test-util")
    ))]
    ExplicitFallback(FallbackProcessor),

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
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(_) => panic!(
                "native Windows platform received a processor from the explicit fallback PAL; processor enumeration and pinning must use the same selected PAL"
            ),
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
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.id(),
        }
    }

    fn memory_region_id(&self) -> crate::MemoryRegionId {
        match self {
            Self::Target(p) => p.memory_region_id(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.memory_region_id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.memory_region_id(),
        }
    }

    fn efficiency_class(&self) -> crate::EfficiencyClass {
        match self {
            Self::Target(p) => p.efficiency_class(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.efficiency_class(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.efficiency_class(),
        }
    }

    fn relative_speed(&self) -> crate::RelativeSpeed {
        match self {
            Self::Target(p) => p.relative_speed(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.relative_speed(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.relative_speed(),
        }
    }

    fn model(&self) -> Option<&str> {
        match self {
            Self::Target(p) => p.model(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.model(),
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
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(inner) => inner.fmt(f),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(inner) => inner.fmt(f),
        }
    }
}

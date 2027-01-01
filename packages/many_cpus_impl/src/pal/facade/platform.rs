#![cfg_attr(coverage_nightly, coverage(off))]

use std::fmt::Debug;
#[cfg(any(test, feature = "test-util"))]
use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
use crate::fake::FakePlatform;
#[cfg(all(windows, not(miri)))]
use crate::pal::fallback;
#[cfg(any(
    all(windows, not(miri)),
    all(target_os = "linux", not(miri), test),
    all(target_os = "linux", not(miri), feature = "private-test-util")
))]
use crate::pal::fallback::BuildTargetPlatform as ExplicitFallbackPlatform;
#[cfg(all(windows, not(miri)))]
use crate::pal::windows::{BuildTargetBindings, NativeCapabilityProbe};
use crate::pal::{BUILD_TARGET_PLATFORM, BuildTargetPlatform, Platform, ProcessorFacade};

/// Dispatches platform operations to the selected PAL implementation.
///
/// `Target` is the build-selected primary implementation; on unsupported platforms and under
/// Miri, that implementation is itself the fallback PAL. `ExplicitFallback` keeps the fallback
/// available beside a native Windows target for runtime capability selection.
#[derive(Clone)]
pub(crate) enum PlatformFacade {
    /// The build-selected primary PAL, which may be native or fallback.
    Target(&'static BuildTargetPlatform),

    /// The fallback PAL selected explicitly beside a native build-target PAL.
    #[cfg(any(
        all(windows, not(miri)),
        all(target_os = "linux", not(miri), test),
        all(target_os = "linux", not(miri), feature = "private-test-util")
    ))]
    ExplicitFallback(&'static ExplicitFallbackPlatform),

    /// Fake hardware for the public test-util feature.
    #[cfg(any(test, feature = "test-util"))]
    Fake(Arc<FakePlatform>),
}

impl PlatformFacade {
    #[cfg(all(windows, not(miri)))]
    pub(crate) fn target() -> Self {
        Self::from_windows_capabilities(BuildTargetBindings::native_capabilities())
    }

    #[cfg(not(all(windows, not(miri))))]
    pub(crate) fn target() -> Self {
        Self::Target(&BUILD_TARGET_PLATFORM)
    }

    /// Converts the one-time Windows capability decision into the selected PAL facade.
    #[cfg(all(windows, not(miri)))]
    fn from_windows_capabilities(capabilities: NativeCapabilityProbe) -> Self {
        if capabilities.supports_native_platform() {
            Self::Target(&BUILD_TARGET_PLATFORM)
        } else {
            Self::ExplicitFallback(&fallback::BUILD_TARGET_PLATFORM)
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn from_fake(fake: FakePlatform) -> Self {
        Self::Fake(Arc::new(fake))
    }

    /// Returns a reference to the inner `FakePlatform`, panicking if not a fake.
    #[cfg(test)]
    pub(crate) fn as_fake(&self) -> &FakePlatform {
        match self {
            Self::Fake(inner) => inner,
            _ => panic!("expected PlatformFacade::Fake"),
        }
    }
}

impl Platform for PlatformFacade {
    fn get_all_processors(&self) -> nonempty::NonEmpty<ProcessorFacade> {
        match self {
            Self::Target(p) => p.get_all_processors(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.get_all_processors(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.get_all_processors(),
        }
    }

    fn pin_current_thread_to<P>(&self, processors: &nonempty::NonEmpty<P>)
    where
        P: AsRef<ProcessorFacade>,
    {
        match self {
            Self::Target(p) => p.pin_current_thread_to(processors),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.pin_current_thread_to(processors),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.pin_current_thread_to(processors),
        }
    }

    fn current_processor_id(&self) -> crate::ProcessorId {
        match self {
            Self::Target(p) => p.current_processor_id(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.current_processor_id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.current_processor_id(),
        }
    }

    fn max_processor_id(&self) -> crate::ProcessorId {
        match self {
            Self::Target(p) => p.max_processor_id(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.max_processor_id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.max_processor_id(),
        }
    }

    fn max_memory_region_id(&self) -> crate::MemoryRegionId {
        match self {
            Self::Target(p) => p.max_memory_region_id(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.max_memory_region_id(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.max_memory_region_id(),
        }
    }

    fn current_thread_processors(&self) -> nonempty::NonEmpty<crate::ProcessorId> {
        match self {
            Self::Target(p) => p.current_thread_processors(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.current_thread_processors(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.current_thread_processors(),
        }
    }

    fn max_processor_time(&self) -> f64 {
        match self {
            Self::Target(p) => p.max_processor_time(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.max_processor_time(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.max_processor_time(),
        }
    }

    fn active_processor_count(&self) -> usize {
        match self {
            Self::Target(p) => p.active_processor_count(),
            #[cfg(any(
                all(windows, not(miri)),
                all(target_os = "linux", not(miri), test),
                all(target_os = "linux", not(miri), feature = "private-test-util")
            ))]
            Self::ExplicitFallback(p) => p.active_processor_count(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fake(p) => p.active_processor_count(),
        }
    }
}

impl From<&'static BuildTargetPlatform> for PlatformFacade {
    fn from(p: &'static BuildTargetPlatform) -> Self {
        Self::Target(p)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))] // No API contract to test.
impl Debug for PlatformFacade {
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

#[cfg(all(test, windows, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::assert_matches;

    use super::*;

    #[test]
    fn windows_uses_native_platform_when_capabilities_are_available() {
        let platform = PlatformFacade::from_windows_capabilities(NativeCapabilityProbe::test([
            true, true, true, true,
        ]));

        assert_matches!(platform, PlatformFacade::Target(_));
    }

    #[test]
    fn windows_uses_fallback_when_any_required_capability_is_unavailable() {
        for capabilities in [
            NativeCapabilityProbe::test([false, true, true, true]),
            NativeCapabilityProbe::test([true, false, true, true]),
            NativeCapabilityProbe::test([true, true, false, true]),
            NativeCapabilityProbe::test([true, true, true, false]),
        ] {
            let platform = PlatformFacade::from_windows_capabilities(capabilities);

            assert_matches!(platform, PlatformFacade::ExplicitFallback(_));
        }
    }

    #[test]
    fn windows_fallback_preserves_single_memory_region_behavior() {
        let platform = PlatformFacade::from_windows_capabilities(NativeCapabilityProbe::test([
            false, true, true, true,
        ]));

        assert_eq!(platform.max_memory_region_id(), 0);
    }
}

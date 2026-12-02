//! Exercises fallback hardware through the public `SystemHardware` contract.
//!
//! The real fallback implementation reads the operating system's available parallelism, so this
//! belongs in an integration target rather than the in-process unit-test suite.

use many_cpus_impl::{EfficiencyClass, SystemHardware};

#[test]
fn fallback_hardware_preserves_public_contract() {
    let hardware = SystemHardware::fallback();
    let processors = hardware.processors();

    assert!(processors.len() > 0);
    assert_eq!(hardware.max_memory_region_id(), 0);

    for processor in processors {
        assert_eq!(processor.memory_region_id(), 0);
        assert_eq!(processor.efficiency_class(), EfficiencyClass::Performance);
    }
}

::testing::set_allocator!();

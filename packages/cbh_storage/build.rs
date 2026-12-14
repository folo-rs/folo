//! Activates the host-side `syn/extra-traits` feature needed by `azure_core_macros`.
//!
//! Remove this build script when `azure_core_macros` enables `syn/extra-traits` directly.

// Reference the build dependency so Cargo does not warn about an unused dependency;
// its sole purpose is unifying `syn/extra-traits` on the host build graph.
use syn2 as _;

fn main() {}

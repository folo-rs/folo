#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(docsrs, feature(doc_cfg))]

//! **This package is no longer maintained.**
//!
//! This crate is obsolete. Consumers should move off `cargo-detect-package` and remove it
//! from their dependencies and tooling.

// The library wiring remains necessary to build the published binary and the repository's
// automation consumer. Ref: ../docs/implementation.md.

mod cli;
mod detection;
mod errors;
mod execution;
mod manifest;
mod pal;
mod query;
mod run;
mod types;
mod workspace;

pub use cli::{Cli, EarlyExit};
pub(crate) use errors::*;
#[doc(hidden)]
pub use query::query_package;
pub use run::run;
pub use types::*;

#[cfg(test)]
::testing::set_allocator!();

//! The figures, tables and excerpts embedded in each pipeline chapter.
//!
//! Each module owns one chapter or a cohesive group of related chapters, so the evidence
//! and its prose stay easy to keep in step. A module exposes a single `assets` function;
//! [`assets`] concatenates them.

pub use all::assets;

mod all;
pub mod coverage;
pub mod detection;
pub mod gates;
pub mod glossary;
pub mod pipeline;
pub mod reporting;
pub mod storage;

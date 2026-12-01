use crate::assets::Asset;
use crate::figures;

/// Collects every figure asset from every book chapter.
///
/// This keeps chapter-owned generation in dedicated modules while exposing one
/// ordered registry to the book generator.
#[must_use]
pub fn assets() -> Vec<Asset> {
    let mut assets = figures::glossary::assets();
    assets.extend(figures::storage::assets());
    assets.extend(figures::pipeline::assets());
    assets.extend(figures::detection::assets());
    assets.extend(figures::gates::assets());
    assets.extend(figures::coverage::assets());
    assets.extend(figures::reporting::assets());
    assets
}

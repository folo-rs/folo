// Failure conditions owned by this application's component. Leaves remain implementation details.
// The immutable ohno source chains permit shared observation across unwind boundaries.
// Repository, plan and command values use Quotable so control characters cannot create
// extra diagnostic lines. Ref: packages/cargo-release-plan/docs/implementation.md, "Diagnostics".
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::path::PathBuf;

use crp_diag::Quotable as _;
use crp_workspace::command::CommandError;
use ohno::AppError;
use semver::Version;

/// A Cargo command could not resolve offline because its registry index cache is incomplete.
#[ohno::error]
#[display(
    "Offline Cargo resolution failed because the local registry index cache appears cold or \
     incomplete; run `cargo fetch --locked` (or `cargo fetch` if Cargo.lock is missing or out \
     of date) against the workspace to populate the local Cargo cache, then retry"
)]
pub(crate) struct OfflineCargoCacheError;

impl UnwindSafe for OfflineCargoCacheError {}
impl RefUnwindSafe for OfflineCargoCacheError {}

/// Adds an actionable diagnosis when Cargo failed because its offline registry index is cold.
pub(crate) fn map_offline_cargo_error(error: CommandError) -> AppError {
    if error.stderr().is_some_and(is_cold_offline_cargo_cache) {
        OfflineCargoCacheError::caused_by(error).into()
    } else {
        error.into()
    }
}

/// Recognizes Cargo diagnostics that identify an unavailable registry index in offline mode.
fn is_cold_offline_cargo_cache(stderr: &str) -> bool {
    if stderr.contains("attempting to make an HTTP request, but --offline was specified")
        || (stderr.contains("cannot update the ")
            && stderr.contains(" index because --offline was passed"))
    {
        return true;
    }

    let reports_offline_mode = stderr.contains("offline mode (via `--offline`)")
        || stderr.contains("using offline mode (--offline)");
    let searches_registry_index = stderr.lines().any(|line| {
        let Some(location) = line
            .trim()
            .strip_prefix("location searched:")
            .map(str::trim)
        else {
            return false;
        };
        location == "crates.io index"
            || location.starts_with("registry ")
            || (location.starts_with('`') && location.contains("` index"))
    });

    reports_offline_mode && searches_registry_index
}

/// A file could not be read.
#[ohno::error]
#[display("Failed to read '{}'", path.quoted())]
pub(crate) struct ReadFileError {
    path: PathBuf,
}

impl UnwindSafe for ReadFileError {}
impl RefUnwindSafe for ReadFileError {}

/// A file could not be written.
#[ohno::error]
#[display("Failed to write '{}'", path.quoted())]
pub(crate) struct WriteFileError {
    path: PathBuf,
}

impl UnwindSafe for WriteFileError {}
impl RefUnwindSafe for WriteFileError {}

/// A release artifact cannot be decoded as the supported JSON document.
#[ohno::error]
#[display("Failed to parse release artifact '{}'", path.quoted())]
pub(crate) struct ParsePlanError {
    path: PathBuf,
}

impl UnwindSafe for ParsePlanError {}
impl RefUnwindSafe for ParsePlanError {}

/// A plan or report uses a schema version this tool does not implement.
#[ohno::error]
#[display(
    "Unsupported release artifact schema_version {version}; regenerate reports with \
     `cargo release-plan report` or prepared evidence with `cargo release-plan prepare`, \
     then regenerate plans with the current tool"
)]
pub(crate) struct UnsupportedPlanSchemaError {
    version: u32,
}

impl UnwindSafe for UnsupportedPlanSchemaError {}
impl RefUnwindSafe for UnsupportedPlanSchemaError {}

#[cfg(test)]
impl UnsupportedPlanSchemaError {
    pub(crate) fn version(&self) -> u32 {
        self.version
    }
}

/// An increment entry is missing `bump` and `version`, or supplies both.
#[ohno::error]
#[display(
    "Plan increment '{}' must supply exactly one of `bump` or `version`",
    name.quoted()
)]
pub(crate) struct PlanIncrementSpecError {
    name: String,
}

impl UnwindSafe for PlanIncrementSpecError {}
impl RefUnwindSafe for PlanIncrementSpecError {}

#[cfg(test)]
impl PlanIncrementSpecError {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

/// A plan names a package that is not a tracked workspace version target.
#[ohno::error]
#[display("Plan increment '{}' is not a tracked workspace member", name.quoted())]
pub(crate) struct UnknownPlanTargetError {
    name: String,
}

impl UnwindSafe for UnknownPlanTargetError {}
impl RefUnwindSafe for UnknownPlanTargetError {}

#[cfg(test)]
impl UnknownPlanTargetError {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

/// An expanded plan no longer names every package it reaches.
///
/// An expanded plan lists every package the decision moves, so presentation and
/// application use the same set. Expanding it again must therefore reproduce
/// exactly that set. Reaching a package it does not name means the workspace's
/// derived group changed after the document was produced, so applying it
/// would edit an unlisted package.
#[ohno::error]
#[display(
    "Expanded plan reaches packages it does not name: {}. The workspace's version groups changed \
     after this document was produced, so preview the proposal again and review the wider set",
    unnamed.join(", ")
)]
pub(crate) struct ExpandedPlanDriftError {
    unnamed: Vec<String>,
}

impl UnwindSafe for ExpandedPlanDriftError {}
impl RefUnwindSafe for ExpandedPlanDriftError {}

#[cfg(test)]
impl ExpandedPlanDriftError {
    pub(crate) fn unnamed(&self) -> &[String] {
        &self.unnamed
    }
}

/// An expanded plan carries a version bump instead of an explicit version.
///
/// An expanded plan records the version each package will take, which is what
/// makes reviewing one meaningful. A bump is resolved against the manifests as
/// they stand when it is applied, so the same expanded document could apply a
/// different version than the one that was reviewed.
#[ohno::error]
#[display(
    "Expanded plan leaves a version bump unresolved for: {}. An expanded plan records the \
     version each package takes, so preview the proposal again",
    unresolved.join(", ")
)]
pub(crate) struct UnresolvedExpandedPlanError {
    unresolved: Vec<String>,
}

impl UnwindSafe for UnresolvedExpandedPlanError {}
impl RefUnwindSafe for UnresolvedExpandedPlanError {}

#[cfg(test)]
impl UnresolvedExpandedPlanError {
    pub(crate) fn unresolved(&self) -> &[String] {
        &self.unresolved
    }
}

/// A version bump is not `major`, `minor`, or `patch`.
#[ohno::error]
#[display(
    "Unknown version bump '{}' for '{}'",
    bump.quoted(),
    name.quoted()
)]
pub(crate) struct UnknownVersionBumpError {
    name: String,
    bump: String,
}

impl UnwindSafe for UnknownVersionBumpError {}
impl RefUnwindSafe for UnknownVersionBumpError {}

/// History ended before a version change (including creation) was observed.
#[ohno::error]
#[display(
    "Shallow or truncated history: no version change found for package '{}' on the release-history first-parent line",
    package.quoted()
)]
pub(crate) struct ShallowHistoryError {
    package: String,
}

impl UnwindSafe for ShallowHistoryError {}
impl RefUnwindSafe for ShallowHistoryError {}

#[cfg(test)]
impl ShallowHistoryError {
    pub(crate) fn package(&self) -> &str {
        &self.package
    }
}

/// Two increments demand different explicit versions for the same group.
#[ohno::error]
#[display(
    "Conflicting explicit versions for version group '{}'",
    group.quoted()
)]
pub(crate) struct ConflictingPlanVersionError {
    group: String,
}

impl UnwindSafe for ConflictingPlanVersionError {}
impl RefUnwindSafe for ConflictingPlanVersionError {}

/// Entries affecting one target mix a version bump with an explicit version.
#[ohno::error]
#[display(
    "Plan target '{}' mixes version bumps with explicit versions",
    target.quoted()
)]
pub(crate) struct ConflictingPlanIncrementKindError {
    target: String,
}

impl UnwindSafe for ConflictingPlanIncrementKindError {}
impl RefUnwindSafe for ConflictingPlanIncrementKindError {}

/// A group is assigned an explicit version that exact pins cannot represent.
#[ohno::error]
#[display(
    "Version group '{}' cannot use non-plain target version '{}'; use a major.minor.patch version",
    group.quoted(),
    version
)]
pub(crate) struct NonPlainGroupVersionError {
    group: String,
    version: Version,
}

impl UnwindSafe for NonPlainGroupVersionError {}
impl RefUnwindSafe for NonPlainGroupVersionError {}

/// Incrementing a semantic-version component overflows `u64`.
#[ohno::error]
#[display("Incrementing version '{version}' overflows a SemVer component")]
pub(crate) struct VersionOverflowError {
    version: Version,
}

impl UnwindSafe for VersionOverflowError {}
impl RefUnwindSafe for VersionOverflowError {}

#[cfg(test)]
impl VersionOverflowError {
    pub(crate) fn version(&self) -> &Version {
        &self.version
    }
}

/// A declared version is lower than the version already released at the anchor.
#[ohno::error]
#[display(
    "Package '{}' declares version {declared}, which is lower than {anchor_version} \
     released at anchor {anchor_commit}",
    package.quoted()
)]
pub(crate) struct VersionRegressionError {
    package: String,
    declared: Version,
    anchor_version: Version,
    anchor_commit: String,
}

impl UnwindSafe for VersionRegressionError {}
impl RefUnwindSafe for VersionRegressionError {}

#[cfg(test)]
impl VersionRegressionError {
    pub(crate) fn package(&self) -> &str {
        &self.package
    }
}

/// A plan asks for a version lower than one a target already declares.
#[ohno::error]
#[display(
    "Plan sets '{}' to {requested}, which is lower than the declared {declared}",
    target.quoted()
)]
pub(crate) struct PlanVersionRegressionError {
    target: String,
    requested: Version,
    declared: Version,
}

impl UnwindSafe for PlanVersionRegressionError {}
impl RefUnwindSafe for PlanVersionRegressionError {}

#[cfg(test)]
impl PlanVersionRegressionError {
    pub(crate) fn target(&self) -> &str {
        &self.target
    }
}

/// A non-package input that must be read directly is a symbolic link.
#[ohno::error]
#[display(
    "Package '{}' requires '{}' as an ordinary file; symbolic links are unsupported for this input",
    package.quoted(),
    path.quoted()
)]
pub(crate) struct SymlinkInputError {
    package: String,
    path: String,
}

impl UnwindSafe for SymlinkInputError {}
impl RefUnwindSafe for SymlinkInputError {}

/// A released symbolic link has a target that is not valid UTF-8.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' whose target is not valid UTF-8; use a UTF-8 relative target inside the workspace",
    package.quoted(),
    path.quoted()
)]
pub(crate) struct SymlinkTargetEncodingError {
    package: String,
    path: String,
}

impl UnwindSafe for SymlinkTargetEncodingError {}
impl RefUnwindSafe for SymlinkTargetEncodingError {}

/// A released symbolic link has an absolute target.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' with absolute target '{}'; use a relative target to a tracked file or a directory established by tracked descendants inside the workspace",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct AbsoluteSymlinkTargetError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for AbsoluteSymlinkTargetError {}
impl RefUnwindSafe for AbsoluteSymlinkTargetError {}

/// A released symbolic link uses platform-dependent separator syntax.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' with non-portable target '{}'; use '/' separators in a relative workspace path",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct NonPortableSymlinkTargetError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for NonPortableSymlinkTargetError {}
impl RefUnwindSafe for NonPortableSymlinkTargetError {}

/// A released symbolic link resolves outside the selected workspace.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' whose target '{}' resolves outside the workspace; point it to a tracked file or a directory established by tracked descendants inside the workspace",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct EscapingSymlinkTargetError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for EscapingSymlinkTargetError {}
impl RefUnwindSafe for EscapingSymlinkTargetError {}

/// A released symbolic-link chain contains a cycle.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' whose chain cycles at '{}'; break the cycle or exclude the link from the package",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct SymlinkCycleError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for SymlinkCycleError {}
impl RefUnwindSafe for SymlinkCycleError {}

/// A released symbolic link does not resolve to a tracked present path.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' whose target '{}' is neither a tracked present file nor a present directory established by tracked descendants; track and restore the file or directory contents, or exclude the link from the package",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct MissingSymlinkTargetError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for MissingSymlinkTargetError {}
impl RefUnwindSafe for MissingSymlinkTargetError {}

/// A released symbolic link terminates at a non-regular path.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' whose target '{}' is neither a regular file nor a tracked directory; use a tracked file or directory inside the workspace",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct NonRegularSymlinkTargetError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for NonRegularSymlinkTargetError {}
impl RefUnwindSafe for NonRegularSymlinkTargetError {}

/// A released path crosses a work-tree directory symbolic link.
#[ohno::error]
#[display(
    "Package '{}' releases '{}' through symbolic-link directory '{}'; restore an ordinary workspace directory before assessment",
    package.quoted(),
    path.quoted(),
    ancestor.quoted()
)]
pub(crate) struct SymlinkedAncestorError {
    package: String,
    path: String,
    ancestor: String,
}

impl UnwindSafe for SymlinkedAncestorError {}
impl RefUnwindSafe for SymlinkedAncestorError {}

/// A released symbolic link uses a target spelling whose traversal cannot be reconstructed safely.
#[ohno::error]
#[display(
    "Package '{}' releases symbolic link '{}' with non-canonical target '{}'; use a normalized relative target without a trailing separator or parent traversal after a named component",
    package.quoted(),
    path.quoted(),
    target.quoted()
)]
pub(crate) struct NonCanonicalSymlinkTargetError {
    package: String,
    path: String,
    target: String,
}

impl UnwindSafe for NonCanonicalSymlinkTargetError {}
impl RefUnwindSafe for NonCanonicalSymlinkTargetError {}

/// A version string is not valid `SemVer`.
#[ohno::error]
#[display(
    "Invalid version '{}' for '{}'",
    version.quoted(),
    name.quoted()
)]
pub(crate) struct InvalidVersionError {
    name: String,
    version: String,
}

impl UnwindSafe for InvalidVersionError {}
impl RefUnwindSafe for InvalidVersionError {}

/// A Cargo lockfile does not describe a resolved dependency graph.
///
/// The lockfile is machine-written, so a lockfile that does not parse means the
/// tool is reading something other than what it believes. Guessing a closure
/// from it would silently under-report the dependencies a packaged target ships.
#[ohno::error]
#[display("Failed to read the resolved dependencies in '{}'", path.quoted())]
pub(crate) struct MalformedLockfileError {
    path: String,
}

impl UnwindSafe for MalformedLockfileError {}
impl RefUnwindSafe for MalformedLockfileError {}

/// A package's published dependency closure cannot be reconstructed.
///
/// Classification requires a workspace lockfile at every comparison endpoint
/// where the package has an installable binary target.
#[ohno::error]
#[display(
    "Cannot assess locked dependencies for package '{}' with an installable binary target: {reason}",
    package.quoted()
)]
pub(crate) struct LockfileClosureUnavailableError {
    package: String,
    reason: String,
}

impl UnwindSafe for LockfileClosureUnavailableError {}
impl RefUnwindSafe for LockfileClosureUnavailableError {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::Debug;
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::path::Path;
    use std::{error, io};

    use crp_workspace::testing::{command_failure, command_io_failure};
    use static_assertions::assert_impl_all;

    use super::*;
    assert_impl_all!(OfflineCargoCacheError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(ReadFileError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(WriteFileError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(ParsePlanError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(UnsupportedPlanSchemaError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(PlanIncrementSpecError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(UnknownPlanTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(ExpandedPlanDriftError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(UnresolvedExpandedPlanError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(UnknownVersionBumpError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(ShallowHistoryError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(ConflictingPlanVersionError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(ConflictingPlanIncrementKindError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(NonPlainGroupVersionError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(VersionOverflowError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(VersionRegressionError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(PlanVersionRegressionError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(SymlinkInputError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(SymlinkTargetEncodingError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(AbsoluteSymlinkTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(NonPortableSymlinkTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(EscapingSymlinkTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(SymlinkCycleError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(MissingSymlinkTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(NonRegularSymlinkTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(SymlinkedAncestorError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);
    assert_impl_all!(NonCanonicalSymlinkTargetError: Send, Sync, Debug, error::Error, UnwindSafe, RefUnwindSafe);

    #[test]
    fn recognizes_custom_registry_mirror_missing_from_cold_offline_cache() {
        let stderr = "\
error: no matching package named `serde` found
location searched: `ms_packagefeeproxy_io` index (which is replacing registry `crates-io`)
required by package `demo v0.1.0`
note: offline mode (via `--offline`) is enabled";

        assert_maps_cold_cache_error(stderr);
    }

    #[test]
    fn recognizes_crates_io_version_selection_with_cold_offline_cache() {
        let stderr = "\
error: failed to select a version for the requirement `serde = \"=9.9.9\"`
candidate versions found which did not match: 1.0.0
location searched: crates.io index
required by package `demo v0.1.0`
note: offline mode (via `--offline`) is enabled";

        assert_maps_cold_cache_error(stderr);
    }

    #[test]
    fn recognizes_direct_offline_http_refusal() {
        assert_maps_cold_cache_error(
            "error: attempting to make an HTTP request, but --offline was specified",
        );
    }

    #[test]
    fn recognizes_direct_offline_index_update_refusal() {
        assert_maps_cold_cache_error(
            "error: failed to download package: cannot update the crates.io index because --offline was passed",
        );
    }

    #[test]
    fn does_not_misclassify_manifest_syntax_errors() {
        assert_maps_ordinary_command_error(
            "error: failed to parse manifest at `/workspace/Cargo.toml`\n\
             Caused by:\n\
             TOML parse error at line 4, column 1",
        );
    }

    #[test]
    fn does_not_misclassify_missing_local_path_dependencies() {
        assert_maps_ordinary_command_error(
            "error: failed to load source for dependency `helper`\n\
             Caused by:\n\
             Unable to update /workspace/helper\n\
             Caused by:\n\
             failed to read `/workspace/helper/Cargo.toml`",
        );
    }

    #[test]
    fn does_not_misclassify_local_path_named_index() {
        assert_maps_ordinary_command_error(
            "error: failed to select a version for the requirement `helper = \"2.0.0\"`\n\
             candidate versions found which did not match: 1.0.0\n\
             note: offline mode (via `--offline`) is enabled\n\
             location searched: /workspace/index/member",
        );
    }

    #[test]
    fn does_not_misclassify_local_path_containing_index() {
        assert_maps_ordinary_command_error(
            "error: failed to select a version for the requirement `helper = \"2.0.0\"`\n\
             location searched: /workspace/my index/member\n\
             note: offline mode (via `--offline`) is enabled",
        );
    }

    #[test]
    fn does_not_misclassify_local_path_containing_registry() {
        assert_maps_ordinary_command_error(
            "error: failed to select a version for the requirement `helper = \"2.0.0\"`\n\
             location searched: /workspace/registry /member\n\
             note: offline mode (via `--offline`) is enabled",
        );
    }

    #[test]
    fn does_not_misclassify_backtick_location_without_index_marker() {
        assert_maps_ordinary_command_error(
            "error: failed to select a version for the requirement `helper = \"2.0.0\"`\n\
             location searched: `/workspace/helper`\n\
             note: offline mode (via `--offline`) is enabled",
        );
    }

    #[test]
    fn does_not_misclassify_index_marker_without_leading_backtick() {
        assert_maps_ordinary_command_error(
            "error: failed to select a version for the requirement `helper = \"2.0.0\"`\n\
             location searched: /workspace/`custom` index/member\n\
             note: offline mode (via `--offline`) is enabled",
        );
    }

    #[test]
    fn does_not_misclassify_registry_index_search_without_offline_mode() {
        assert_maps_ordinary_command_error(
            "error: no matching package named `serde` found\n\
             location searched: crates.io index",
        );
    }

    #[test]
    fn does_not_misclassify_partial_offline_index_refusal() {
        assert_maps_ordinary_command_error("error: cannot update the crates.io index");
    }

    #[test]
    fn does_not_misclassify_generic_non_offline_errors() {
        assert_maps_ordinary_command_error(
            "error: failed to compile `demo`, intermediate artifacts are missing",
        );
    }

    #[test]
    fn does_not_misclassify_command_io_errors_without_stderr() {
        let error = map_offline_cargo_error(command_io_failure());

        assert!(error.find_source::<OfflineCargoCacheError>().is_none());
        assert!(error.find_source::<CommandError>().is_some());
        assert!(error.find_source::<io::Error>().is_some());
    }

    fn assert_maps_cold_cache_error(stderr: &str) {
        let error = map_offline_cargo_error(command_failure(stderr));

        assert!(error.find_source::<OfflineCargoCacheError>().is_some());
        let source = error.find_source::<CommandError>().unwrap();
        assert_eq!(source.stderr(), Some(stderr));
        assert!(source.is_nonzero_exit());
        assert!(error.to_string().contains("cargo fetch --locked"));
    }

    fn assert_maps_ordinary_command_error(stderr: &str) {
        let error = map_offline_cargo_error(command_failure(stderr));

        assert!(error.find_source::<OfflineCargoCacheError>().is_none());
        let source = error.find_source::<CommandError>().unwrap();
        assert_eq!(source.stderr(), Some(stderr));
    }

    #[test]
    fn shallow_history_error_names_package() {
        let error = ShallowHistoryError::new("nm");
        assert_eq!(error.package(), "nm");
    }

    #[test]
    fn unsupported_plan_schema_error_carries_version() {
        // An arbitrary unsupported schema revision; the test covers round-tripping
        // through the error, not revision-compatibility semantics.
        let error = UnsupportedPlanSchemaError::new(9_u32);
        assert_eq!(error.version(), 9);
    }

    #[test]
    fn plan_increment_spec_error_names_target() {
        let error = PlanIncrementSpecError::new("nm");
        assert_eq!(error.name(), "nm");
    }

    #[test]
    fn unknown_plan_target_error_names_target() {
        let error = UnknownPlanTargetError::new("ghost");
        assert_eq!(error.name(), "ghost");
    }

    #[test]
    fn version_overflow_error_carries_version() {
        // An arbitrary ordinary semantic version; the test covers retained
        // context, not the overflow arithmetic that produces the error.
        let version: Version = "1.2.3".parse().unwrap();
        let error = VersionOverflowError::new(version.clone());
        assert_eq!(error.version(), &version);
    }

    #[test]
    fn version_regression_error_names_package() {
        // Arbitrary ordering-valid versions; the test covers retained context.
        let declared: Version = "0.1.0".parse().unwrap();
        let anchor: Version = "0.2.0".parse().unwrap();
        let error = VersionRegressionError::new("nm", declared, anchor, "abc123");
        assert_eq!(error.package(), "nm");
    }

    /// File-access paths follow the module's diagnostic escaping rule.
    #[test]
    fn a_repository_controlled_path_is_escaped_in_the_message() {
        let error = ReadFileError::caused_by(Path::new("a\nb"), io::Error::other("x"));
        let message = error.to_string();
        let first_line = message.lines().next().unwrap();
        assert!(first_line.contains(r"a\nb"), "{message}");
    }
}

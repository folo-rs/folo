// `check` command: fail on a release the workspace's manifests cannot support.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use crp_diag::Verbose;
use crp_workspace::command::{CommandError, run_capture};
use crp_workspace::git::os_path;
use crp_workspace::manifest::requirement_names_version;
use crp_workspace::metadata::{ExactDependency, VersionTarget};
use ohno::AppError;
use semver::Version;

use crate::classify::{
    ChangedItem, Classification, PackageClass, PackageStatus, Snapshots, classify_with_snapshots,
};
use crate::groups::GroupVerdict;
use crate::{map_offline_cargo_error, quote_path, short_commit};

/// Output format for `cargo release-plan check`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "Application code and maintainer tests exhaustively match internal output formats"
)]
pub enum CheckFormat {
    /// Human-readable lines on stderr when the check fails.
    Text,
    /// GitHub Actions workflow annotations in addition to the text lines.
    Github,
}

/// Inputs to the shared version-readiness operation, independent of application dispatch.
#[derive(Clone, Copy, Debug)]
pub struct CheckRequest<'a> {
    /// Actual committed release history; absence uses the remote-default-branch selection.
    pub release_history: Option<&'a str>,
    /// Cargo manifest identifying the workspace to assess.
    pub manifest_path: &'a Path,
    /// Diagnostic rendering format, without changing the verdict.
    pub format: CheckFormat,
    /// Also compare Cargo's packaged files and collect advisory discrepancies.
    pub verify_packaging: bool,
}

/// A version-readiness verdict with independent gating and advisory diagnostics.
#[derive(Clone, Debug)]
pub struct CheckOutcome {
    /// Whether all gating version-readiness checks passed.
    pub passed: bool,
    /// The success summary or gating failure diagnostics.
    pub message: String,
    /// Advisory packaging diagnostics; these never change passed.
    pub warnings: String,
}

/// Skill named in check failure text so a failing job is a sufficient prompt.
///
/// The name tracks the directory under `.github/skills`, not its recovery prose.
const INCREMENT_VERSIONS_SKILL: &str = "increment-versions";

// Classification and Cargo probing are real-system adapters. The shared check core below
// owns their coordination, verdict and output; see
// packages/cargo-release-plan/docs/implementation.md, "Test boundaries".
#[cfg_attr(test, mutants::skip)]
pub fn check(request: &CheckRequest<'_>, verbose: Verbose<'_>) -> Result<CheckOutcome, AppError> {
    check_with_target(request, None, verbose)
}

/// Checks readiness with an optional final unmerged predecessor snapshot.
#[cfg_attr(test, mutants::skip)] // Real acquisition is covered by boundary tests.
pub fn check_with_target(
    request: &CheckRequest<'_>,
    merge_target: Option<&str>,
    verbose: Verbose<'_>,
) -> Result<CheckOutcome, AppError> {
    let (passed, message, warnings) = check_workspace(
        || {
            classify_with_snapshots(
                request.manifest_path,
                request.release_history,
                merge_target,
                verbose,
                &mut Snapshots::default(),
            )
        },
        request.format,
        request.verify_packaging,
        verify_packaging_rules,
    )?;
    Ok(CheckOutcome {
        passed,
        message,
        warnings,
    })
}

fn check_workspace(
    classify: impl FnOnce() -> Result<Classification, AppError>,
    format: CheckFormat,
    verify_packaging: bool,
    packaging_warnings: impl FnOnce(&Classification) -> String,
) -> Result<(bool, String, String), AppError> {
    let classification = classify()?;
    let (passed, message) = check_classification(&classification, format);
    let warnings = if verify_packaging {
        packaging_warnings(&classification)
    } else {
        String::new()
    };
    Ok((passed, message, warnings))
}

/// Applies all readiness rules to the same observations used to produce the report.
pub(crate) fn check_classification(
    classification: &Classification,
    format: CheckFormat,
) -> (bool, String) {
    // Every gating defect appends at least one diagnostic line, so the verdict is read back from
    // the rendered diagnostics. Recomputing it from the classification instead would let a rule
    // added to the rendering below be reported without ever failing the check.
    let mut message = render_workspace_diagnostics(
        &classification.packages,
        &classification.groups,
        &classification.release_history_revision,
        format,
        &classification.work_tree.version_targets,
        &classification.work_tree.exact_dependencies,
    );

    let passed = message.is_empty();
    if !passed && let Some(target) = &classification.merge_target {
        writeln!(message,
            "Retain `--merge-target <target>` when preparing this assessment; set `<target>` to {}.",
            quote_path(target)).expect("writing a diagnostic to String cannot fail");
    }

    if let Some(success) = default_success_message(passed, &message) {
        message = success.to_string();
    }

    (passed, message)
}

fn default_success_message(passed: bool, message: &str) -> Option<&'static str> {
    if passed && message.is_empty() {
        Some("Every release and workspace-version check passed.")
    } else {
        None
    }
}

/// Renders the failing packages and groups as human- or workflow-readable text.
///
/// Takes the classified packages and group verdicts rather than the whole
/// [`Classification`] because the rendering depends on nothing else, and the
/// remainder carries the Git repository and work tree that a caller would
/// otherwise have to build.
fn render_workspace_diagnostics(
    packages: &[PackageClass],
    groups: &BTreeMap<String, GroupVerdict>,
    release_history: &str,
    format: CheckFormat,
    version_targets: &[VersionTarget],
    exact_dependencies: &[ExactDependency],
) -> String {
    let declared: BTreeMap<&str, &Version> = version_targets
        .iter()
        .map(|target| (target.name.as_str(), &target.version))
        .collect();
    let by_name: BTreeMap<&str, &PackageClass> = packages
        .iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    let mut lines = Vec::new();
    for package in packages {
        if package.status() != PackageStatus::NeedsIncrement {
            continue;
        }
        let anchor = package.anchor().expect(
            "a package can only fail against an anchor, so a needs-increment verdict always carries the commit it was compared with",
        );
        let anchor = format!("{} ({})", short_commit(&anchor.commit), anchor.version);
        let group_text = match &package.group {
            Some(group) => {
                let members = groups
                    .get(group)
                    .expect("every derived package group has a complete verdict")
                    .members()
                    .join(", ");
                format!(" Group {} also includes {members}.", quote_path(group))
            }
            None => String::new(),
        };
        let changed = match package.changed().first() {
            Some(ChangedItem::Package { path, .. }) => {
                format!("{} (and related paths) changed", quote_path(path))
            }
            Some(ChangedItem::Inherited { field }) => {
                format!("{} (and related paths) changed", quote_path(field))
            }
            Some(ChangedItem::Lockfile { dependency, .. }) => {
                format!(
                    "the locked dependency {} (and related paths) changed",
                    quote_path(dependency)
                )
            }
            None => "released content changed".to_string(),
        };
        let text = format!(
            "{}: needs-increment since {anchor}; {changed}.{group_text} {}",
            quote_path(&package.name),
            remedy(release_history)
        );
        if format == CheckFormat::Github {
            let file = os_path(&package.manifest_path);
            lines.push(format!(
                "::error file={},title=needs-increment::{}",
                escape_property(&file),
                escape_data(&text)
            ));
        }
        lines.push(text);
    }

    for (name, verdict) in groups {
        if verdict.is_consistent() {
            continue;
        }
        // Naming the version each member declares is what makes the mismatch
        // actionable; a bare member list only restates the group definition.
        let listed = verdict
            .members()
            .iter()
            .map(|member| match declared.get(member.as_str()) {
                Some(version) => Cow::Owned(format!("{}@{version}", quote_path(member))),
                None => quote_path(member),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!(
            "group {}: members declare different versions ({listed}). {}",
            quote_path(name),
            remedy(release_history)
        );
        if format == CheckFormat::Github {
            let file = verdict
                .members()
                .first()
                .and_then(|member| version_targets.iter().find(|target| target.name == *member))
                .map(|target| os_path(&target.manifest_path))
                .expect("every derived group member is a version target");
            lines.push(format!(
                "::error file={},title=inconsistent-group::{}",
                escape_property(&file),
                escape_data(&text)
            ));
        }
        lines.push(text);
    }

    for package in packages {
        for dependency in &package.dependencies {
            let Some(dependency_version) = declared.get(dependency.name.as_str()) else {
                continue;
            };
            if requirement_names_version(&dependency.req, dependency_version) {
                continue;
            }
            // The requirement Cargo would publish must name the version the workspace builds and
            // tests against. A wider requirement lets a consumer resolve a combination this
            // workspace never validated, and it makes the release decision depend on requirement
            // arithmetic rather than on the declared versions alone.
            // Ref: docs/dependencies.md, "Intra-workspace requirements name the declared version".
            let expected = if dependency.exact_pin {
                format!("={dependency_version}")
            } else {
                dependency_version.to_string()
            };
            let text = format!(
                "{}: requires {} {}, which does not name the version it declares ({dependency_version}). Change the requirement to {}. {}",
                quote_path(&package.name),
                quote_path(&dependency.name),
                quote_path(&dependency.req),
                quote_path(&expected),
                remedy(release_history)
            );
            if format == CheckFormat::Github {
                let file = os_path(&package.manifest_path);
                lines.push(format!(
                    "::error file={},title=stale-workspace-requirement::{}",
                    escape_property(&file),
                    escape_data(&text)
                ));
            }
            lines.push(text);
        }
    }

    for dependency in exact_dependencies {
        // Publishable sources already carry the same edge in `ReportedDep` and
        // were checked above. This pass adds declarations from helpers without
        // emitting the same finding twice.
        if by_name.contains_key(dependency.source.as_str()) {
            continue;
        }
        let dependency_version = declared
            .get(dependency.target.as_str())
            .expect("a validated exact dependency targets a tracked version target");
        if requirement_names_version(&dependency.requirement, dependency_version) {
            continue;
        }
        let expected = format!("={dependency_version}");
        let text = format!(
            "{}: requires {} {} in {}, which does not name the version it declares ({dependency_version}). Change the requirement to {}. {}",
            quote_path(&dependency.source),
            quote_path(&dependency.target),
            quote_path(&dependency.requirement),
            quote_path(&dependency.location),
            quote_path(&expected),
            remedy(release_history)
        );
        if format == CheckFormat::Github {
            let file = os_path(&dependency.manifest_path);
            lines.push(format!(
                "::error file={},title=stale-workspace-requirement::{}",
                escape_property(&file),
                escape_data(&text)
            ));
        }
        lines.push(text);
    }

    for package in packages {
        // A package the baseline has never published has no consumer contract to break, so it
        // cannot owe a breaking release. It also has no anchor to move away from, which means
        // this rule could never be satisfied by changing its version: reporting it would demand
        // an increment that does not exist. It takes the first-publication path instead.
        if package.anchor().is_none() || releases_breaking_change(package) {
            continue;
        }
        for origin in &package.public_origins {
            let Some(broken) = by_name.get(origin.as_str()) else {
                continue;
            };
            if !releases_breaking_change(broken) {
                continue;
            }
            // Public origins conservatively follow whole allow-lists, so an incompatible origin
            // release forces propagation even when the breaking diff is unrelated to a particular
            // permitted item. The report does not provide an item-level exposure path.
            // Ref: packages/cargo-release-plan/docs/design.md, "Public dependencies".
            let anchor = broken.anchor().expect(
                "only a package that releases a breaking change reaches here, which requires an anchor to compare against",
            );
            let text = format!(
                concat!(
                    "{}: must release an incompatible version because allow-list-based ",
                    "public origin {} moves from {} to incompatible {}. {}"
                ),
                quote_path(&package.name),
                quote_path(origin),
                anchor.version,
                broken.declared_version,
                remedy(release_history)
            );
            if format == CheckFormat::Github {
                let file = os_path(&package.manifest_path);
                lines.push(format!(
                    "::error file={},title=unpropagated-breaking-change::{}",
                    escape_property(&file),
                    escape_data(&text)
                ));
            }
            lines.push(text);
        }
    }

    lines.join("\n")
}

#[cfg(test)]
fn render_diagnostics(
    packages: &[PackageClass],
    groups: &BTreeMap<String, GroupVerdict>,
    release_history: &str,
    format: CheckFormat,
) -> String {
    let version_targets = packages
        .iter()
        .map(|package| VersionTarget {
            name: package.name.clone(),
            version: package.declared_version.clone(),
            manifest_path: package.manifest_path.clone(),
            publishable: true,
        })
        .collect::<Vec<_>>();
    render_workspace_diagnostics(
        packages,
        groups,
        release_history,
        format,
        &version_targets,
        &[],
    )
}

/// Whether the package's declared version is a semver-incompatible move from its last release.
///
/// Cargo treats the leftmost non-zero component as the major component, so this
/// is the comparison that decides whether a consumer of the last release
/// resolves the next one.
pub(crate) fn releases_breaking_change(package: &PackageClass) -> bool {
    let Some(anchor) = package.anchor() else {
        // Never released, so there is no consumer contract to break.
        return false;
    };
    compatibility_key(&anchor.version) != compatibility_key(&package.declared_version)
}

/// The components that must agree for two versions to be semver-compatible.
pub(crate) fn compatibility_key(version: &Version) -> (u64, u64, u64) {
    if version.major > 0 {
        return (version.major, 0, 0);
    }
    if version.minor > 0 {
        return (0, version.minor, 0);
    }
    (0, 0, version.patch)
}

/// Escapes the message body of a GitHub workflow command.
///
/// A workflow command ends at the first newline and treats `%` as the escape
/// introducer, so a message carrying either would be truncated or would let
/// repository-controlled text start a second command. The substitutions match
/// GitHub's own toolkit, which is what the runner decodes.
fn escape_data(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escapes a property value of a GitHub workflow command.
///
/// Property values are additionally delimited by `:` and `,`, so a path
/// containing either would otherwise split into further properties.
fn escape_property(value: &str) -> String {
    escape_data(value).replace(':', "%3A").replace(',', "%2C")
}

/// The remediation sentence appended to every gating diagnostic.
///
/// Planning belongs to the skill. The history ref is spelled out separately from its
/// preparation command because it can
/// come from a repository-controlled ref name and diagnostic quoting is not
/// shell quoting.
fn remedy(release_history: &str) -> String {
    format!(
        "Run the {INCREMENT_VERSIONS_SKILL} skill to assess semantic impact, generate a proposal, \
         preview its complete effects, and apply the resolved plan. Its preparation uses \
         `cargo release-plan prepare --output <dir> --release-history <history>`. \
         Set `<history>` to the release history reported here: {}.",
        quote_path(release_history)
    )
}

// Cross-checks against `cargo package --list`; not practical to mutate in unit tests.
#[cfg_attr(test, mutants::skip)]
fn verify_packaging_rules(classification: &Classification) -> String {
    verify_packaging_rules_with(classification, cargo_package_list)
}

// Cross-checks `cargo package --list` against the work tree; not practical to mutate in unit tests.
#[cfg_attr(test, mutants::skip)]
fn verify_packaging_rules_with(
    classification: &Classification,
    mut runner: impl FnMut(&Path, &str) -> Result<String, CommandError>,
) -> String {
    let mut warnings = String::new();
    for package in &classification.work_tree.packages {
        let listed = match cargo_package_list_with(
            &classification.work_tree.workspace_root,
            &package.manifest.name,
            &mut runner,
        ) {
            Ok(listed) => listed,
            Err(error) => {
                writeln!(
                    warnings,
                    "warning: packaging probe failed for {}: {error}",
                    quote_path(&package.manifest.name)
                )
                .expect("writing to String");
                continue;
            }
        };
        // The released-content selection has to come from classification itself:
        // rebuilding it from `include` and `exclude` would miss a README Cargo
        // detects for itself and take in a nested package's files, warning about a
        // package whose rules are right.
        let tool = match classification.released_work_tree_paths(package) {
            Ok(paths) => paths,
            Err(error) => {
                writeln!(
                    warnings,
                    "warning: listing released content failed for {}: {error}",
                    quote_path(&package.manifest.name)
                )
                .expect("writing to String");
                continue;
            }
        };
        let cargo: BTreeSet<String> = listed
            .into_iter()
            .filter(|path| !is_packaging_artifact(path))
            .collect();
        if tool == cargo {
            continue;
        }
        // Naming the paths is what makes the warning actionable: the reader has
        // to decide whether a released-content rule is wrong or the tree simply
        // is not clean, and only the differing paths distinguish those.
        let only_in_tool = difference_text(&tool, &cargo);
        let only_in_cargo = difference_text(&cargo, &tool);
        writeln!(
            warnings,
            "warning: packaging rule mismatch for {}: only in tool: {only_in_tool}; \
             only in `cargo package --list`: {only_in_cargo} (Cargo.lock ignored)",
            quote_path(&package.manifest.name)
        )
        .expect("writing to String");
    }
    warnings
}

/// Renders the paths in `left` that `right` does not have.
fn difference_text(left: &BTreeSet<String>, right: &BTreeSet<String>) -> String {
    let paths: Vec<Cow<'_, str>> = left
        .difference(right)
        .map(String::as_str)
        .map(quote_path)
        .collect();
    if paths.is_empty() {
        "nothing".to_string()
    } else {
        paths.join(", ")
    }
}

/// Whether `cargo package --list` produced this entry rather than the package source.
///
/// The list mixes the package's own files with entries Cargo synthesizes while
/// building the archive: a resolved lockfile, a record of the version-control
/// state, and the pre-normalization copy of the manifest. None of those exist in
/// the work tree, so comparing them against the tool's released-content set
/// would report a mismatch on every package. The lockfile is additionally
/// excluded by policy, because it is derived when the archive is built rather
/// than being a function of the package source; only the archive-root path is
/// synthesized, so a lockfile nested deeper stays in the comparison as the
/// ordinary source file it is.
/// Ref: packages/cargo-release-plan/docs/design.md, "Released content"; Cargo's `cargo package`
/// reference
/// for the entries it adds to an archive.
fn is_packaging_artifact(path: &str) -> bool {
    path == "Cargo.lock" || path == ".cargo_vcs_info.json" || path == "Cargo.toml.orig"
}

// Spawns `cargo package --list`; catching mutations would compile every fixture.
#[cfg_attr(test, mutants::skip)]
fn cargo_package_list(workspace_root: &Path, package: &str) -> Result<String, CommandError> {
    run_capture(
        "cargo",
        &[
            "package",
            "--list",
            "--offline",
            "--locked",
            "--allow-dirty",
            "-p",
            package,
        ],
        workspace_root,
    )
}

fn cargo_package_list_with(
    workspace_root: &Path,
    package: &str,
    mut runner: impl FnMut(&Path, &str) -> Result<String, CommandError>,
) -> Result<Vec<String>, AppError> {
    // Packaging uses the same cold-cache contract as preparation and prospective resolution.
    // Ref: packages/cargo-release-plan/docs/implementation.md,
    // "Prepared and prospective resolution".
    let stdout = runner(workspace_root, package).map_err(map_offline_cargo_error)?;
    Ok(parse_package_list(&stdout))
}

/// Parses the newline-delimited archive paths emitted by `cargo package --list`.
fn parse_package_list(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::Cell;
    use std::collections::{BTreeMap, HashSet};
    use std::panic::{RefUnwindSafe, UnwindSafe};
    use std::path::PathBuf;

    use crp_workspace::inherited::InheritedKeys;
    use crp_workspace::manifest::{InstallationDependencies, PackageManifest, TargetDiscovery};
    use crp_workspace::metadata::{DepKind, ReportedDep, WorkPackage};
    use crp_workspace::packaging::PackagingRules;
    use crp_workspace::testing::command_failure;
    use static_assertions::assert_impl_all;

    use super::*;
    use crate::anchor::Anchor;
    use crate::classify::fixture::{classification, package};

    assert_impl_all!(CheckFormat: UnwindSafe, RefUnwindSafe);

    /// Stands in for whichever revision a run classified against.
    const RELEASE_HISTORY: &str = "origin/main";

    /// Builds the publishable workspace observation needed by packaging-probe tests.
    fn work_package(name: &str) -> WorkPackage {
        WorkPackage {
            manifest: PackageManifest {
                name: name.to_owned(),
                version: Version::new(1, 0, 1),
                directory: name.to_owned(),
                packaging: PackagingRules::default(),
                inherited: InheritedKeys::default(),
                publish: true,
                path_dependencies: Vec::new(),
                inherited_path_dependencies: Vec::new(),
                installation_dependencies: InstallationDependencies::default(),
                resource_paths: Vec::new(),
                inherited_resource_paths: Vec::new(),
                auto_readme: false,
                targets: TargetDiscovery::default(),
            },
            manifest_path: PathBuf::from(name).join("Cargo.toml"),
            dependencies: Vec::new(),
            public_origins: Vec::new(),
            consumer_contract: true,
            proc_macro: false,
            has_lockfile_target: false,
            resources: BTreeMap::new(),
        }
    }

    #[test]
    fn reused_classifications_apply_the_same_gating_rules_as_fresh_checks() {
        let mut data = classification(vec![package("api", PackageStatus::NeedsIncrement, "")]);
        assert!(!check_classification(&data, CheckFormat::Text).0);
        data.packages = vec![package("api", PackageStatus::PendingRelease, "")];
        let outcome = check_classification(&data, CheckFormat::Text);
        assert!(outcome.0);
        let (passed, message, _) =
            check_workspace(|| Ok(data), CheckFormat::Text, false, |_| panic!()).unwrap();
        assert_eq!(outcome, (passed, message));
    }

    #[test]
    fn failed_target_assessments_retain_target_guidance_without_changing_success_output() {
        for format in [CheckFormat::Text, CheckFormat::Github] {
            for status in [PackageStatus::NeedsIncrement, PackageStatus::Unchanged] {
                let mut data = classification(vec![package("api", status, "")]);
                data.merge_target = Some("anticipated-parent".into());
                let (passed, message, warnings) =
                    check_workspace(|| Ok(data), format, false, |_| panic!("no probe")).unwrap();
                assert_eq!(passed, status == PackageStatus::Unchanged);
                assert_eq!(warnings, "");
                if passed {
                    assert_eq!(message, "Every release and workspace-version check passed.");
                } else {
                    assert!(message.contains("--merge-target <target>"));
                    assert!(message.contains("anticipated-parent"));
                    assert!(message.contains("api: needs-increment"));
                }
            }
        }
    }

    #[test]
    fn command_derives_verdict_and_runs_only_selected_packaging_probe() {
        for status in [PackageStatus::NeedsIncrement, PackageStatus::PendingRelease] {
            for verify in [false, true] {
                for format in [CheckFormat::Text, CheckFormat::Github] {
                    let data = classification(vec![package("api", status, "")]);
                    let expected = render_workspace_diagnostics(
                        &data.packages,
                        &data.groups,
                        &data.release_history_revision,
                        format,
                        &data.work_tree.version_targets,
                        &data.work_tree.exact_dependencies,
                    );
                    let probed = Cell::new(false);
                    let (passed, message, warnings) = check_workspace(
                        || Ok(data),
                        format,
                        verify,
                        |data| {
                            assert!(!probed.replace(true));
                            assert_eq!(data.packages.first().unwrap().name, "api");
                            "packaging observation".to_owned()
                        },
                    )
                    .unwrap();
                    assert_eq!(passed, status == PackageStatus::PendingRelease);
                    assert_eq!(probed.get(), verify);
                    assert_eq!(warnings, if verify { "packaging observation" } else { "" });
                    if passed {
                        assert_ne!(message, "");
                    } else {
                        assert_eq!(message, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn packaging_probe_warning_preserves_a_passing_verdict() {
        let mut data = classification(vec![package("api", PackageStatus::PendingRelease, "")]);
        data.work_tree.packages.push(work_package("api"));

        let (passed, _, warnings) = check_workspace(
            || Ok(data),
            CheckFormat::Text,
            true,
            |classification| {
                verify_packaging_rules_with(classification, |root, package| {
                    assert_eq!(root, Path::new("workspace"));
                    assert_eq!(package, "api");
                    Err(command_failure(
                        "error: no matching package named `serde` found\n\
                         location searched: crates.io index\n\
                         note: offline mode (via `--offline`) is enabled",
                    ))
                })
            },
        )
        .unwrap();

        assert!(passed);
        assert!(warnings.contains("warning: packaging probe failed for"));
        assert!(warnings.contains("cargo fetch --locked"));
    }

    #[test]
    fn command_fails_for_workspace_diagnostics_without_a_package_needing_increment() {
        let mut data = classification(vec![
            package("api", PackageStatus::Unchanged, ""),
            package("implementation", PackageStatus::PendingRelease, ""),
        ]);
        let members = data
            .packages
            .iter()
            .map(|package| package.name.clone())
            .collect::<Vec<_>>();
        let verdict =
            GroupVerdict::new(&members, &data.work_tree.target_versions(), &HashSet::new());
        data.groups.insert("api".to_owned(), verdict);
        let (passed, message, warnings) =
            check_workspace(|| Ok(data), CheckFormat::Text, false, |_| panic!()).unwrap();
        assert!(!passed);
        assert_ne!(message, "");
        assert_eq!(warnings, "");
    }

    #[test]
    fn command_propagates_classification_errors_before_optional_probes() {
        let error = check_workspace(
            || Err(CheckAcquisitionFailure::new().into()),
            CheckFormat::Text,
            true,
            |_| panic!(),
        )
        .unwrap_err();
        assert!(error.find_source::<CheckAcquisitionFailure>().is_some());
    }

    /// Identifies acquisition failures independently of their rendered diagnostics.
    #[ohno::error]
    struct CheckAcquisitionFailure;

    /// Package-list parsing preserves whitespace that belongs to a path.
    #[test]
    fn package_list_paths_are_preserved_verbatim() {
        assert_eq!(
            parse_package_list("ordinary.rs\n leading.rs\ntrailing.rs \n \n\n"),
            ["ordinary.rs", " leading.rs", "trailing.rs ", " ",]
        );
    }

    #[test]
    fn the_remedy_names_the_release_history_the_run_used() {
        // Following the remediation against a different release history would report a
        // different set of packages than the one that failed.
        let package = failing("demo", Vec::new());

        let text = render_diagnostics(&[package], &BTreeMap::new(), "deadbeef", CheckFormat::Text);

        assert!(text.contains("--release-history <history>"));
        assert!(text.contains("release history reported here: deadbeef"));
    }

    #[test]
    fn remedy_keeps_a_repository_controlled_history_out_of_commands() {
        let release_history = "release; echo injected";

        let text = remedy(release_history);
        let prepare_command = text.split('`').nth(1).unwrap();

        assert_eq!(
            prepare_command,
            "cargo release-plan prepare --output <dir> --release-history <history>"
        );
        assert!(!prepare_command.contains(release_history));
    }

    #[test]
    fn remedy_routes_planning_through_the_skill_and_preview() {
        let text = remedy(RELEASE_HISTORY);
        assert!(text.contains(&format!("Run the {INCREMENT_VERSIONS_SKILL} skill")));
        let proposal = text.find("generate a proposal").unwrap();
        let preview = text.find("preview its complete effects").unwrap();
        let apply = text.find("apply the resolved plan").unwrap();
        assert!(proposal < preview);
        assert!(preview < apply);
    }

    #[test]
    fn default_success_message_only_when_passed_without_diagnostics() {
        assert!(default_success_message(true, "").is_some());
        assert!(default_success_message(true, "diagnostic").is_none());
        assert!(default_success_message(false, "").is_none());
        assert!(default_success_message(false, "fail").is_none());
    }

    /// Compatibility follows Cargo's leftmost-non-zero rule rather than the major component.
    #[test]
    fn compatibility_is_decided_by_the_leftmost_non_zero_component() {
        // A 1.x line breaks on the major component.
        assert_eq!(
            compatibility_key(&Version::new(1, 2, 3)),
            compatibility_key(&Version::new(1, 9, 0))
        );
        assert_ne!(
            compatibility_key(&Version::new(1, 2, 3)),
            compatibility_key(&Version::new(2, 0, 0))
        );

        // A 0.x line breaks on the minor component.
        assert_eq!(
            compatibility_key(&Version::new(0, 1, 2)),
            compatibility_key(&Version::new(0, 1, 9))
        );
        assert_ne!(
            compatibility_key(&Version::new(0, 1, 2)),
            compatibility_key(&Version::new(0, 2, 0))
        );

        // A 0.0.x line admits no compatible change at all.
        assert_ne!(
            compatibility_key(&Version::new(0, 0, 1)),
            compatibility_key(&Version::new(0, 0, 2))
        );
    }

    /// A compatible move is not a breaking release.
    #[test]
    fn a_compatible_move_releases_no_breaking_change() {
        let package = with_dependencies(
            "demo",
            Version::new(0, 1, 3),
            Version::new(0, 1, 0),
            Vec::new(),
        );

        assert!(!releases_breaking_change(&package));
    }

    /// Builds an unchanged package carrying the given intra-workspace dependencies.
    fn with_dependencies(
        name: &str,
        declared: Version,
        anchor: Version,
        dependencies: Vec<(ReportedDep, bool)>,
    ) -> PackageClass {
        let mut package = PackageClass::unchanged(
            name,
            declared,
            Anchor {
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                version: anchor,
            },
            PathBuf::from(format!("packages/{name}/Cargo.toml")),
        );
        package.public_origins = dependencies
            .iter()
            .filter(|(_, exposed)| *exposed)
            .map(|(dependency, _)| dependency.name.clone())
            .collect();
        package.dependencies = dependencies
            .into_iter()
            .map(|(dependency, _)| dependency)
            .collect();
        package
    }

    fn dependency(name: &str, req: &str, public: bool) -> (ReportedDep, bool) {
        (
            ReportedDep {
                name: name.to_string(),
                req: req.to_string(),
                exact_pin: req.starts_with('='),
                kind: DepKind::Normal,
            },
            public,
        )
    }

    /// Builds an unchanged package in a version group, carrying the given dependencies.
    fn grouped(
        name: &str,
        group: &str,
        declared: Version,
        dependencies: Vec<(ReportedDep, bool)>,
    ) -> PackageClass {
        let mut package = with_dependencies(name, declared.clone(), declared, dependencies);
        package.group = Some(group.to_string());
        package
    }

    /// A compatible edge is valid between members connected through exact edges elsewhere.
    #[test]
    fn a_compatible_requirement_between_group_members_is_accepted() {
        let library = grouped("lib_impl", "lib", Version::new(1, 1, 0), vec![]);
        let shell = grouped(
            "lib",
            "lib",
            Version::new(1, 1, 0),
            vec![dependency("lib_impl", "^1.1.0", true)],
        );

        let text = render_diagnostics(
            &[shell, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// Packages in different groups may reference each other compatibly.
    #[test]
    fn a_compatible_requirement_across_groups_is_accepted() {
        let library = grouped("lib", "lib", Version::new(1, 1, 0), vec![]);
        let consumer = grouped(
            "app",
            "app",
            Version::new(0, 1, 0),
            vec![dependency("lib", "^1.1.0", false)],
        );

        let text = render_diagnostics(
            &[consumer, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// An ungrouped package may reference a group member compatibly.
    #[test]
    fn a_compatible_requirement_from_outside_a_group_is_accepted() {
        let library = grouped("lib", "lib", Version::new(1, 1, 0), vec![]);
        let consumer = with_dependencies(
            "app",
            Version::new(0, 1, 0),
            Version::new(0, 1, 0),
            vec![dependency("lib", "^1.1.0", false)],
        );

        let text = render_diagnostics(
            &[consumer, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// A requirement that does not name the version its target declares is rejected.
    #[test]
    fn a_requirement_that_does_not_name_the_declared_version_is_reported() {
        let library =
            with_dependencies("lib", Version::new(1, 1, 0), Version::new(1, 1, 0), vec![]);
        let dependent = with_dependencies(
            "app",
            Version::new(0, 1, 0),
            Version::new(0, 1, 0),
            vec![dependency("lib", "^1.0.0", false)],
        );

        let text = render_diagnostics(
            &[dependent, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert!(
            text.contains("does not name the version it declares"),
            "{text}"
        );
        assert!(text.contains("1.1.0"), "{text}");
    }

    /// A requirement naming the declared version passes in either accepted spelling.
    #[test]
    fn a_requirement_naming_the_declared_version_is_accepted() {
        let library =
            with_dependencies("lib", Version::new(1, 1, 0), Version::new(1, 1, 0), vec![]);
        for req in ["^1.1.0", "=1.1.0"] {
            let dependent = with_dependencies(
                "app",
                Version::new(0, 1, 0),
                Version::new(0, 1, 0),
                vec![dependency("lib", req, false)],
            );

            let text = render_diagnostics(
                &[dependent, library.clone()],
                &BTreeMap::new(),
                RELEASE_HISTORY,
                CheckFormat::Text,
            );

            assert_eq!(text, "", "requirement {req} was rejected");
        }
    }

    /// A package with an allow-list-based public origin that breaks must break too.
    ///
    /// The whole allow-list is deliberately conservative, so the rule does not require an
    /// item-level exposure path to propagate an incompatible origin release.
    #[test]
    fn a_public_dependency_releasing_a_breaking_change_forces_one_on_its_dependent() {
        // `lib` moves 1.1.0 -> 2.0.0, which is incompatible.
        let library =
            with_dependencies("lib", Version::new(2, 0, 0), Version::new(1, 1, 0), vec![]);
        let dependent = with_dependencies(
            "app",
            Version::new(0, 1, 1),
            Version::new(0, 1, 0),
            vec![dependency("lib", "^2.0.0", true)],
        );

        let text = render_diagnostics(
            &[dependent, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert!(
            text.contains(concat!(
                "must release an incompatible version because allow-list-based ",
                "public origin lib moves from 1.1.0 to incompatible 2.0.0"
            )),
            "{text}"
        );
        assert!(!text.contains("exposes types from"), "{text}");
    }

    /// The same dependency does not force anything when it is not publicly exposed.
    #[test]
    fn a_private_dependency_releasing_a_breaking_change_forces_nothing() {
        let library =
            with_dependencies("lib", Version::new(2, 0, 0), Version::new(1, 1, 0), vec![]);
        let dependent = with_dependencies(
            "app",
            Version::new(0, 1, 1),
            Version::new(0, 1, 0),
            vec![dependency("lib", "^2.0.0", false)],
        );

        let text = render_diagnostics(
            &[dependent, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// Each manifest-level diagnostic carries a workflow annotation naming its manifest.
    ///
    /// The annotation is what attaches a failure to the offending file in the pull-request
    /// view, so a wrong title or an unescaped body would leave CI reporting into the void
    /// while the text form still looked correct.
    #[test]
    fn github_format_annotates_each_manifest_diagnostic() {
        // A drifted requirement, from a package in no group.
        let stale = render_diagnostics(
            &[
                with_dependencies(
                    "app",
                    Version::new(0, 1, 0),
                    Version::new(0, 1, 0),
                    vec![dependency("lib", "^1.0.0", false)],
                ),
                with_dependencies("lib", Version::new(1, 1, 0), Version::new(1, 1, 0), vec![]),
            ],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Github,
        );
        assert!(
            stale.contains(
                "::error file=packages/app/Cargo.toml,title=stale-workspace-requirement::"
            ),
            "{stale}"
        );

        // A public dependency that breaks while its dependent stays compatible.
        let unpropagated = render_diagnostics(
            &[
                with_dependencies(
                    "app",
                    Version::new(0, 1, 1),
                    Version::new(0, 1, 0),
                    vec![dependency("lib", "=2.0.0", true)],
                ),
                with_dependencies("lib", Version::new(2, 0, 0), Version::new(1, 1, 0), vec![]),
            ],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Github,
        );
        assert!(
            unpropagated.contains(
                "::error file=packages/app/Cargo.toml,title=unpropagated-breaking-change::"
            ),
            "{unpropagated}"
        );
    }

    /// A drifted exact pin is corrected to an exact pin, not to a bare version.
    ///
    /// The suggested spelling has to keep the lockstep the author asked for, otherwise
    /// following the diagnostic would silently widen the requirement.
    #[test]
    fn a_drifted_exact_pin_is_corrected_to_an_exact_pin() {
        let text = render_diagnostics(
            &[
                with_dependencies(
                    "app",
                    Version::new(0, 1, 0),
                    Version::new(0, 1, 0),
                    vec![dependency("lib", "=1.0.0", false)],
                ),
                with_dependencies("lib", Version::new(1, 1, 0), Version::new(1, 1, 0), vec![]),
            ],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert!(text.contains("Change the requirement to =1.1.0"), "{text}");
    }

    /// A dependency on a package outside the assessed set is not judged.
    ///
    /// Only publishable, Git-tracked packages carry a declared version here, so an edge whose
    /// target is absent has nothing to compare against.
    #[test]
    fn a_dependency_on_an_unassessed_package_is_skipped() {
        let text = render_diagnostics(
            &[with_dependencies(
                "app",
                Version::new(0, 1, 0),
                Version::new(0, 1, 0),
                vec![dependency("absent", "^1.0.0", true)],
            )],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// A never-published dependent owes no breaking release.
    ///
    /// It has no consumer contract to break, and no anchor to move away from, so demanding one
    /// would be a diagnostic it could never satisfy: no version it declares would clear the
    /// rule. It takes the first-publication path instead.
    #[test]
    fn a_never_published_dependent_exposing_a_breaking_dependency_is_accepted() {
        let library =
            with_dependencies("lib", Version::new(2, 0, 0), Version::new(1, 1, 0), vec![]);
        let mut newcomer = PackageClass::new_package(
            "app",
            Version::new(0, 1, 0),
            PathBuf::from("packages/app/Cargo.toml"),
        );
        newcomer.dependencies = vec![dependency("lib", "=2.0.0", true).0];
        newcomer.public_origins = vec!["lib".to_owned()];

        let text = render_diagnostics(
            &[newcomer, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// A dependent that already releases a breaking change of its own satisfies the rule.
    #[test]
    fn a_dependent_already_releasing_a_breaking_change_is_accepted() {
        let library =
            with_dependencies("lib", Version::new(2, 0, 0), Version::new(1, 1, 0), vec![]);
        // 0.1.0 -> 0.2.0 is incompatible on a 0.x line.
        let dependent = with_dependencies(
            "app",
            Version::new(0, 2, 0),
            Version::new(0, 1, 0),
            vec![dependency("lib", "^2.0.0", true)],
        );

        let text = render_diagnostics(
            &[dependent, library],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    /// Builds a package that renders a diagnostic, with the rest left inert.
    ///
    /// Only status, name, anchor, group, and changed items reach the rendered
    /// text, so every other field carries a value the assertions never observe.
    fn failing(name: &str, changed: Vec<ChangedItem>) -> PackageClass {
        PackageClass::needs_increment(
            name,
            Version::new(0, 1, 0),
            Anchor {
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                version: Version::new(0, 1, 0),
            },
            changed,
            PathBuf::from("packages/demo/Cargo.toml"),
        )
    }

    #[test]
    fn released_packages_produce_no_diagnostics() {
        let package = PackageClass::unchanged(
            "demo",
            Version::new(0, 1, 0),
            Anchor {
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                version: Version::new(0, 1, 0),
            },
            PathBuf::from("packages/demo/Cargo.toml"),
        );

        let text = render_diagnostics(
            &[package],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert_eq!(text, "");
    }

    #[test]
    fn a_changed_path_is_named_ahead_of_an_inherited_field() {
        let package = failing(
            "demo",
            vec![
                ChangedItem::Package {
                    path: "src/lib.rs".to_string(),
                    change: "modified".to_string(),
                },
                ChangedItem::Inherited {
                    field: "package.rust-version".to_string(),
                },
            ],
        );

        let text = render_diagnostics(
            &[package],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert!(
            text.contains("src/lib.rs (and related paths) changed"),
            "{text}"
        );
    }

    #[test]
    fn an_inherited_field_is_named_when_it_is_the_only_change() {
        let package = failing(
            "demo",
            vec![ChangedItem::Inherited {
                field: "package.rust-version".to_string(),
            }],
        );

        let text = render_diagnostics(
            &[package],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert!(
            text.contains("package.rust-version (and related paths) changed"),
            "{text}"
        );
    }

    /// A package without changed items still reports.
    ///
    /// A package can reach `needs-increment` through an inherited value alone, which leaves no
    /// changed path to name.
    #[test]
    fn a_package_without_changed_items_still_reports() {
        let package = failing("demo", Vec::new());

        let text = render_diagnostics(
            &[package],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Text,
        );

        assert!(text.contains("released content changed"), "{text}");
    }

    #[test]
    fn a_grouped_package_names_the_other_members() {
        let mut package = failing("demo", Vec::new());
        package.group = Some("g".to_string());
        let groups = BTreeMap::from([(
            "g".to_string(),
            GroupVerdict::new(
                &["demo".to_string(), "sibling".to_string()],
                &BTreeMap::from([
                    ("demo".to_string(), Version::new(0, 1, 0)),
                    ("sibling".to_string(), Version::new(0, 1, 0)),
                ]),
                &HashSet::new(),
            ),
        )]);

        let text = render_diagnostics(&[package], &groups, RELEASE_HISTORY, CheckFormat::Text);

        assert!(
            text.contains("Group g also includes demo, sibling."),
            "{text}"
        );
    }

    #[test]
    fn an_inconsistent_group_names_the_version_each_member_declares() {
        let member = PackageClass::pending_release(
            "demo",
            Version::new(0, 2, 0),
            Anchor {
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
                version: Version::new(0, 1, 0),
            },
            PathBuf::from("packages/demo/Cargo.toml"),
        );
        let groups = BTreeMap::from([(
            "g".to_string(),
            GroupVerdict::new(
                // One member is not among the classified packages, so it has no
                // declared version to report and must still appear in the list.
                // The versions here are arbitrary; only the presence of a member
                // without a classification matters.
                &["demo".to_string(), "absent".to_string()],
                &BTreeMap::from([
                    ("demo".to_string(), Version::new(0, 2, 0)),
                    ("absent".to_string(), Version::new(0, 1, 0)),
                ]),
                &HashSet::new(),
            ),
        )]);

        let text = render_diagnostics(&[member], &groups, RELEASE_HISTORY, CheckFormat::Text);

        assert!(text.contains("demo@0.2.0"), "{text}");
        assert!(text.contains("absent"), "{text}");
        assert!(!text.contains("absent@"), "{text}");
    }

    #[test]
    fn inconsistent_group_annotation_targets_its_first_member_manifest() {
        let targets = [
            VersionTarget {
                name: "unrelated".to_string(),
                version: Version::new(9, 0, 0),
                manifest_path: PathBuf::from("elsewhere/Cargo.toml"),
                publishable: true,
            },
            VersionTarget {
                name: "library".to_string(),
                version: Version::new(1, 4, 0),
                manifest_path: PathBuf::from("packages/library/Cargo.toml"),
                publishable: true,
            },
            VersionTarget {
                name: "helper".to_string(),
                version: Version::new(1, 3, 0),
                manifest_path: PathBuf::from("tools/helper,notes/Cargo.toml"),
                publishable: false,
            },
        ];
        // The first member is unpublished and is not the first version target:
        // neither the classified package list nor positional lookup can locate it.
        let members = ["helper".to_string(), "library".to_string()];
        let declared = targets
            .iter()
            .map(|target| (target.name.clone(), target.version.clone()))
            .collect();
        let groups = BTreeMap::from([(
            "helper".to_string(),
            GroupVerdict::new(&members, &declared, &HashSet::new()),
        )]);
        let packages = [with_dependencies(
            "library",
            Version::new(1, 4, 0),
            Version::new(1, 4, 0),
            vec![],
        )];
        let render = |format| {
            render_workspace_diagnostics(&packages, &groups, RELEASE_HISTORY, format, &targets, &[])
        };
        let text = render(CheckFormat::Text);
        for member in &members {
            assert!(text.contains(&format!("{member}@{}", declared.get(member).unwrap())));
        }
        assert_annotation_pair(
            &text,
            &render(CheckFormat::Github),
            "tools/helper%2Cnotes/Cargo.toml",
            "inconsistent-group",
        );
    }

    #[test]
    fn unpublished_requirement_annotation_targets_the_declaring_manifest() {
        let targets = [
            VersionTarget {
                name: "library".to_string(),
                version: Version::new(1, 4, 0),
                manifest_path: PathBuf::from("packages/library/Cargo.toml"),
                publishable: true,
            },
            VersionTarget {
                name: "helper".to_string(),
                version: Version::new(1, 4, 0),
                manifest_path: PathBuf::from("tools/helper/Cargo.toml"),
                publishable: false,
            },
        ];
        let dependencies = [ExactDependency {
            source: "helper".to_string(),
            target: "library".to_string(),
            requirement: "=1.3.0".to_string(),
            manifest_path: targets[1].manifest_path.clone(),
            location: "build-dependencies".to_string(),
        }];
        let packages = [with_dependencies(
            "library",
            targets[0].version.clone(),
            targets[0].version.clone(),
            vec![],
        )];
        let render = |format| {
            render_workspace_diagnostics(
                &packages,
                &BTreeMap::new(),
                RELEASE_HISTORY,
                format,
                &targets,
                &dependencies,
            )
        };
        let text = render(CheckFormat::Text);
        let dependency = &dependencies[0];
        for value in [
            &dependency.source,
            &dependency.target,
            &dependency.requirement,
            &dependency.location,
            &format!("={}", targets[0].version),
        ] {
            assert!(text.contains(value));
        }
        assert_annotation_pair(
            &text,
            &render(CheckFormat::Github),
            "tools/helper/Cargo.toml",
            "stale-workspace-requirement",
        );
    }

    fn assert_annotation_pair(text: &str, github: &str, escaped_file: &str, title: &str) {
        assert!(!text.starts_with("::error"));
        assert_eq!(text.lines().count(), 1);
        let annotation = format!(
            "::error file={escaped_file},title={title}::{}",
            escape_data(text)
        );
        assert!(github.lines().eq([annotation.as_str(), text]));
    }

    #[test]
    fn github_format_precedes_each_diagnostic_with_an_annotation() {
        let package = failing("demo", Vec::new());

        let text = render_diagnostics(
            &[package],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Github,
        );

        let mut lines = text.lines();
        assert!(
            lines
                .next()
                .expect("a failing package renders at least one line")
                .starts_with("::error file=packages/demo/Cargo.toml,title=needs-increment::"),
            "{text}"
        );
        assert!(
            lines
                .next()
                .expect("the annotation is followed by the plain diagnostic")
                .starts_with("demo: needs-increment"),
            "{text}"
        );
    }

    #[test]
    fn packaging_differences_name_the_paths_on_each_side() {
        let tool = BTreeSet::from(["src/lib.rs".to_string(), "Cargo.toml".to_string()]);
        let cargo = BTreeSet::from(["Cargo.toml".to_string(), "src/extra.rs".to_string()]);

        assert_eq!(difference_text(&tool, &cargo), "src/lib.rs");
        assert_eq!(difference_text(&cargo, &tool), "src/extra.rs");
        assert_eq!(difference_text(&tool, &tool), "nothing");
    }

    /// A repository controlled name cannot break out of a diagnostic.
    ///
    /// Diagnostics are read from a CI log, where a name carrying a newline would let the tail of a
    /// repository-controlled path pose as a fresh workflow command and a terminal escape could
    /// rewrite what a reader sees.
    #[test]
    fn a_repository_controlled_name_cannot_break_out_of_a_diagnostic() {
        let package = failing(
            "demo",
            vec![ChangedItem::Package {
                path: "src/\n::error::spoofed".to_string(),
                change: "modified".to_string(),
            }],
        );

        let text = render_diagnostics(
            &[package],
            &BTreeMap::new(),
            RELEASE_HISTORY,
            CheckFormat::Github,
        );

        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains(r#""src/\n::error::spoofed""#), "{text}");

        let odd = BTreeSet::from(["src/\u{1b}[2Kgone.rs".to_string()]);
        assert_eq!(
            difference_text(&odd, &BTreeSet::new()),
            r#""src/\033[2Kgone.rs""#
        );
    }

    #[test]
    fn packaging_artifacts_are_ignored_in_verify() {
        assert!(is_packaging_artifact("Cargo.lock"));
        // Only the package-root lockfile is synthesized at pack time.
        assert!(!is_packaging_artifact("fixtures/Cargo.lock"));
        assert!(is_packaging_artifact(".cargo_vcs_info.json"));
        assert!(is_packaging_artifact("Cargo.toml.orig"));
        assert!(!is_packaging_artifact("src/lib.rs"));
    }

    #[test]
    fn workflow_command_data_is_escaped() {
        assert_eq!(escape_data("100% done"), "100%25 done");
        assert_eq!(escape_data("a\r\nb"), "a%0D%0Ab");
        // A colon or comma is only a delimiter in a property, not in the body.
        assert_eq!(escape_data("a:b,c"), "a:b,c");
    }

    #[test]
    fn workflow_command_properties_escape_their_delimiters() {
        assert_eq!(
            escape_property("odd,name/100%/a:b/Cargo.toml"),
            "odd%2Cname/100%25/a%3Ab/Cargo.toml"
        );
    }
}

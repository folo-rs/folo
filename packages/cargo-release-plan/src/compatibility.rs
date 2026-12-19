//! Explicit external API evidence, kept separate from offline classification and semantic decisions.

use std::collections::{BTreeMap, BTreeSet};
use std::env::consts::EXE_SUFFIX;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::{env, fs, io};

use crp_diag::{DiagnosticSink, Quotable as _, Stderr, Verbose};
use crp_versioning::classify::{Snapshots, classify_acquired};
use crp_versioning::inspect_plan::read_resolved_preview_with_snapshots;
use crp_versioning::preview::Prepared;
use crp_versioning::report::{ReportFile, read_report, write_report};
use crp_versioning::resolved::{Inputs, read_json};
use crp_versioning::semver_targets::{SemverTargets, semver_targets};
use crp_workspace::artifact_path::write_new;
use crp_workspace::command::{BUILD_CREDENTIAL_VARIABLES, run_capture};
use crp_workspace::git::GitRepo;
use crp_workspace::metadata::MetadataJson;
use ohno::AppError;
use semver::Version;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// Completed comparisons and their semantic floors, not an automatic semantic assessment.
#[derive(Debug, Serialize)]
struct CompatibilityOutcome {
    schema_version: u32,
    checker: String,
    report: PathBuf,
    completed: bool,
    findings: bool,
    packages: Vec<Comparison>,
}

impl CompatibilityOutcome {
    /// Seeds package evidence that is always unavailable for checker-based comparison.
    fn new(report: PathBuf, targets: &SemverTargets) -> Self {
        Self {
            schema_version: COMPATIBILITY_SCHEMA_VERSION,
            checker: if targets.comparable.is_empty() {
                "not invoked: no supported consumer contracts selected"
            } else {
                "selected: checker identity unavailable"
            }
            .to_owned(),
            report,
            completed: false,
            findings: false,
            packages: targets
                .unsupported_proc_macros
                .iter()
                .map(|name| {
                    Comparison::unavailable(name.clone(), NotComparedReason::UnsupportedProcMacro)
                })
                .collect(),
        }
    }

    /// Records admitted exclusions and absent baselines, returning only targets to compare.
    fn record_known(
        &mut self,
        anchors: &BTreeMap<String, ComparisonAnchor>,
        exclusions: &BTreeMap<String, Exclusion>,
    ) -> BTreeSet<String> {
        anchors
            .iter()
            .filter_map(|(name, anchor)| {
                if let Some(exclusion) = exclusions.get(name) {
                    let mut comparison =
                        Comparison::unavailable(name.clone(), NotComparedReason::ExplicitExclusion);
                    comparison.baseline_version = anchor.version.as_ref().map(ToString::to_string);
                    comparison.exclusion_reason = Some(exclusion.reason.clone());
                    self.packages.push(comparison);
                    None
                } else if anchor.version.is_none() {
                    self.packages.push(Comparison::unavailable(
                        name.clone(),
                        NotComparedReason::NoBaseline,
                    ));
                    None
                } else {
                    Some(name.clone())
                }
            })
            .collect()
    }

    fn identify(&mut self, result: &Output) -> Result<(), AppError> {
        if !result.status.success() {
            return Err(CheckerFailed::new("identify itself", result.status.code()).into());
        }
        String::from_utf8_lossy(&result.stdout)
            .trim()
            .clone_into(&mut self.checker);
        Ok(())
    }

    fn assess(
        &mut self,
        targets: impl IntoIterator<Item = String>,
        mut baseline: impl FnMut(&str) -> Result<Option<Version>, AppError>,
        mut compare: impl FnMut(&str, &Version) -> Result<Output, AppError>,
        output: &mut CheckerOutput<impl Write, impl Write>,
        verbose: Verbose<'_>,
    ) -> Result<(), AppError> {
        for name in targets {
            let baseline = baseline(&name)?;
            self.compare(
                &name,
                baseline,
                |baseline| compare(&name, baseline),
                output,
                verbose,
            )?;
        }
        self.completed = true;
        Ok(())
    }

    // Acquired baselines and checker output are interpreted separately from their I/O.
    // An absent baseline cannot invoke comparison or imply a compatibility conclusion.
    fn compare(
        &mut self,
        name: &str,
        baseline: Option<Version>,
        compare: impl FnOnce(&Version) -> Result<Output, AppError>,
        output: &mut CheckerOutput<impl Write, impl Write>,
        verbose: Verbose<'_>,
    ) -> Result<(), AppError> {
        let Some(baseline) = baseline else {
            verbose.note(|| {
                format!(
                    "{name} has no Git comparison anchor; no compatibility conclusion is inferred."
                )
            });
            self.packages.push(Comparison::unavailable(
                name.to_owned(),
                NotComparedReason::NoBaseline,
            ));
            return Ok(());
        };
        verbose.note(|| {
            format!(
                "Assessing {name} from the captured source workspace against baseline {baseline}; \
                 unexcluded comparisons use all features."
            )
        });
        let result = compare(&baseline)?;
        let text = output.record(&result)?;
        let floor = interpret(result.status.code(), &text)?;
        self.findings |= result.status.code() == Some(100);
        self.packages.push(Comparison {
            name: name.to_owned(),
            baseline_version: Some(baseline.to_string()),
            required_impact: floor,
            compared: true,
            not_compared_reason: None,
            exclusion_reason: None,
        });
        Ok(())
    }

    fn conclusion(&self, output: &Path, deny_findings: bool) -> (bool, String) {
        (
            !deny_findings || !self.findings,
            format!(
                "{}{}Compatibility evidence: {}.",
                if deny_findings && self.findings {
                    format!(
                        "Insufficient version increments: {}. ",
                        self.packages
                            .iter()
                            .filter_map(|package| package
                                .required_impact
                                .map(|impact| format!("{} requires {impact}", package.name)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                } else {
                    String::new()
                },
                if self
                    .packages
                    .iter()
                    .any(|package| package.exclusion_reason.is_some())
                {
                    "Explicit exclusions require semantic assessment; no compatibility pass is \
                     claimed for excluded packages. "
                } else {
                    ""
                },
                output.join("compatibility.json").display(),
            ),
        )
    }

    fn finish(
        &self,
        comparison: Result<(), AppError>,
        persist: impl FnOnce(&Self) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let persistence = persist(self);
        match (comparison, persistence) {
            (Err(operation), Err(persistence)) => {
                Err(EvidencePersistenceAlsoFailed::caused_by(persistence, operation).into())
            }
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }
}

/// One contract's baseline comparison and any floor supplied by the checker.
///
/// Unavailable evidence has no floor and is not compared; an explicit exclusion keeps its version.
/// Completed comparisons always identify their baseline; an absent floor means no minimum
/// was established.
/// Ref: book/src/reference/artifacts.md, "Compatibility evidence".
#[derive(Debug, Serialize)]
struct Comparison {
    name: String,
    baseline_version: Option<String>,
    required_impact: Option<&'static str>,
    compared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_compared_reason: Option<NotComparedReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exclusion_reason: Option<String>,
}

impl Comparison {
    fn unavailable(name: String, reason: NotComparedReason) -> Self {
        Self {
            name,
            baseline_version: None,
            required_impact: None,
            compared: false,
            not_compared_reason: Some(reason),
            exclusion_reason: None,
        }
    }
}

/// Records why a package was not compared, without implying compatibility.
#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
enum NotComparedReason {
    UnsupportedProcMacro,
    NoBaseline,
    ExplicitExclusion,
}

/// Current compatibility.json layout; independent of the report and plan schemas.
/// Revisions must update the canonical increment-versions skill's schema admission.
pub(crate) const COMPATIBILITY_SCHEMA_VERSION: u32 = 4;

/// A validated request; exact-anchor admission still occurs during report binding.
#[derive(Debug)]
struct Exclusion {
    baseline: Version,
    reason: String,
}

fn exclusions(
    values: &[String],
    targets: &SemverTargets,
) -> Result<BTreeMap<String, Exclusion>, AppError> {
    let mut exclusions = BTreeMap::new();
    for value in values {
        let invalid = || InvalidComparisonExclusion::new(value);
        let (identity, reason) = value.split_once('=').ok_or_else(invalid)?;
        let (name, version) = identity.split_once('@').ok_or_else(invalid)?;
        if !targets.comparable.contains(name) || reason.trim().is_empty() {
            return Err(invalid().into());
        }
        let baseline = Version::parse(version)?;
        if exclusions
            .insert(
                name.to_owned(),
                Exclusion {
                    baseline,
                    reason: reason.trim().to_owned(),
                },
            )
            .is_some()
        {
            return Err(invalid().into());
        }
    }
    Ok(exclusions)
}

impl Exclusion {
    fn admit(&self, name: &str, baseline: Option<&Version>) -> Result<(), AppError> {
        if baseline != Some(&self.baseline) {
            let selected = baseline.map_or_else(|| "none".to_owned(), ToString::to_string);
            return Err(
                ExclusionBaselineMismatch::new(name, self.baseline.to_string(), selected).into(),
            );
        }
        Ok(())
    }
}

/// Exceptions are scoped to selected packages and require a version and substantive reason.
#[ohno::error]
#[display(
    "invalid comparison exclusion {value}; use selected PACKAGE@VERSION=REASON once per package"
)]
struct InvalidComparisonExclusion {
    value: String,
}

/// An exception for one predecessor cannot silently waive comparison with a different one.
#[ohno::error]
#[display(
    "comparison exclusion for {name} requests {version}, but selected baseline is {selected}"
)]
struct ExclusionBaselineMismatch {
    name: String,
    version: String,
    selected: String,
}

/// Persists critical checker evidence while deferring secondary diagnostic-delivery failures.
struct CheckerOutput<L, M> {
    log: L,
    mirror: M,
    delivery_error: Option<AppError>,
}

impl<L: Write, M: Write> CheckerOutput<L, M> {
    fn new(log: L, mirror: M) -> Self {
        Self {
            log,
            mirror,
            delivery_error: None,
        }
    }

    fn record(&mut self, result: &Output) -> Result<String, AppError> {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let persisted = self
            .log
            .write_all(text.as_bytes())
            .map_err(CheckerLogFailed::caused_by);
        // Once delivery fails, keep collecting the critical log rather than repeatedly writing
        // to a broken secondary stream. Its original failure is returned only after finalization.
        if self.delivery_error.is_none()
            && let Err(error) = self.mirror.write_all(text.as_bytes())
        {
            self.delivery_error = Some(CheckerMirrorFailed::caused_by(error).into());
        }
        persisted?;
        Ok(text)
    }

    fn finish(self, operation: Result<(), AppError>) -> Result<(), AppError> {
        finish_delivery(operation, self.delivery_error)
    }
}

/// Defers errors from supporting diagnostics so retry/report notes cannot unwind checker cleanup.
///
/// The compatibility invocation owns final error propagation. This adapter does not change the
/// diagnostic component's general policy or hide its failure from that final result.
#[derive(Debug)]
struct DeferredDiagnostics {
    destination: Arc<dyn DiagnosticSink>,
    failure: Mutex<Option<AppError>>,
}

impl DeferredDiagnostics {
    fn new(destination: Arc<dyn DiagnosticSink>) -> Self {
        Self {
            destination,
            failure: Mutex::new(None),
        }
    }

    fn take_failure(&self) -> Option<AppError> {
        self.failure
            .lock()
            .expect("diagnostic state has no callbacks under its lock")
            .take()
    }
}

impl DiagnosticSink for DeferredDiagnostics {
    fn write(&self, text: &str) -> io::Result<()> {
        if self
            .failure
            .lock()
            .expect("diagnostic state has no callbacks under its lock")
            .is_some()
        {
            return Ok(());
        }
        if let Err(error) = self.destination.write(text) {
            let error = CheckerMirrorFailed::caused_by(error).into();
            let mut failure = self
                .failure
                .lock()
                .expect("diagnostic state has no callbacks under its lock");
            if failure.is_none() {
                *failure = Some(error);
            } else {
                drop(failure);
                drop(error);
            }
        }
        Ok(())
    }
}

fn finish_delivery<T>(
    operation: Result<T, AppError>,
    delivery: Option<AppError>,
) -> Result<T, AppError> {
    match (operation, delivery) {
        (Err(operation), Some(delivery)) => {
            Err(CheckerDeliveryAlsoFailed::caused_by(delivery, operation).into())
        }
        (Err(error), None) | (Ok(_), Some(error)) => Err(error),
        (Ok(value), None) => Ok(value),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Pass the explicit command options without a second application request type"
)]
// Native diagnostic wiring around the acquisition pipeline; exercised through run and the CLI.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn check_with_target(
    manifest: &Path,
    prepared: Option<&Path>,
    plan: Option<&Path>,
    release_history: Option<&str>,
    merge_target: Option<&str>,
    output: &Path,
    deny_findings: bool,
    exclude_comparison: &[String],
    verbose: bool,
) -> Result<(bool, String), AppError> {
    let deferred = Arc::new(DeferredDiagnostics::new(Arc::new(Stderr)));
    let result = check_with_output(
        manifest,
        prepared,
        plan,
        release_history,
        merge_target,
        output,
        deny_findings,
        exclude_comparison,
        Verbose::new(verbose, deferred.as_ref()),
    );
    finish_delivery(result, deferred.take_failure())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the command options together while substituting the diagnostic destination"
)]
// Acquires Git/Cargo/filesystem evidence and executes the checker. Selection, artifact ownership,
// comparison, finalization and diagnostic-failure decisions remain separate unit-test targets.
#[cfg_attr(test, mutants::skip)]
fn check_with_output(
    manifest: &Path,
    prepared: Option<&Path>,
    plan: Option<&Path>,
    release_history: Option<&str>,
    merge_target: Option<&str>,
    output: &Path,
    deny_findings: bool,
    exclude_comparison: &[String],
    verbose: Verbose<'_>,
) -> Result<(bool, String), AppError> {
    if output.try_exists()? {
        return Err(CompatibilityDestinationExists::new(output).into());
    }
    let mut snapshots = Snapshots::default();
    let (original_root, manifest, acquired) = if let Some(path) = prepared {
        let prepared: Prepared = read_json(path)?;
        let manifest = manifest.canonicalize()?;
        let (_, acquired) =
            prepared
                .inputs
                .verify_with_snapshots(&manifest, None, verbose, &mut snapshots)?;
        (prepared.inputs.root, manifest, acquired)
    } else if let Some(path) = plan {
        let (resolved, acquired) =
            read_resolved_preview_with_snapshots(path, manifest, verbose, &mut snapshots)?;
        (
            resolved.inputs.root,
            resolved.evidence_manifest_path,
            acquired,
        )
    } else {
        let manifest = manifest.canonicalize()?;
        let (inputs, acquired) = Inputs::capture_with_snapshots(
            &manifest,
            release_history,
            merge_target,
            verbose,
            &mut snapshots,
        )?;
        (inputs.root, manifest, acquired)
    };
    let classification = classify_acquired(acquired, verbose, &mut snapshots)?;
    write_report(output, &classification)?;
    let workspace_prefix = classification.git.prefix().to_owned();
    drop(classification);
    let report = output.join("report.json");
    let source_report = read_report(&report)?;
    let targets = semver_targets(&source_report, verbose);
    let exclusions = exclusions(exclude_comparison, &targets)?;
    let mut outcome = CompatibilityOutcome::new(report, &targets);
    let targets = targets.comparable;
    let all_excluded = targets.iter().all(|name| exclusions.contains_key(name));
    if !targets.is_empty() && all_excluded {
        "not invoked: exclusions requested for all selected comparisons"
            .clone_into(&mut outcome.checker);
    }
    let log = output.join("semver-checks.log");
    let log = fs::File::create(log).map_err(CheckerLogFailed::caused_by)?;
    let mut checker_output = CheckerOutput::new(log, io::stderr());
    let result = (|| {
        let (anchors, admission) = comparison_anchors(&targets, &source_report, &exclusions);
        let comparison_targets = outcome.record_known(&anchors, &exclusions);
        admission?;
        let comparison_groups = comparison_targets
            .iter()
            .filter_map(|name| {
                anchors
                    .get(name)
                    .and_then(|anchor| anchor.commit.as_deref())
                    .map(|commit| (commit, name.as_str()))
            })
            .fold(
                BTreeMap::<&str, Vec<String>>::new(),
                |mut groups, (commit, name)| {
                    groups.entry(commit).or_default().push(name.to_owned());
                    groups
                },
            );
        let needs_checker = !comparison_groups.is_empty();
        if !targets.is_empty() && !all_excluded && !needs_checker {
            "not invoked: no baselines available for selected comparisons"
                .clone_into(&mut outcome.checker);
        }
        // Resolve once outside the assessed Cargo configuration. An alias in that configuration
        // must not select a different checker for identity, canary or comparison.
        let checker = if !needs_checker {
            None
        } else {
            let checker = resolve_checker()?;
            let cache = cache_path(&env::temp_dir(), &original_root)?;
            fs::create_dir_all(&cache)?;
            Some((checker, cache))
        };
        if let Some((checker, cache)) = &checker {
            let identity = invoke(checker, &manifest, cache, &["--version"])?;
            outcome.identify(&identity)?;
            canary(checker, cache, &mut checker_output)?;
            admit_checker_resolution(&manifest, cache, &mut checker_output)?;
        }
        for (commit, names) in comparison_groups {
            let result: Result<(), AppError> = with_baseline_source(
                commit,
                |commit| BaselineSource::create(&original_root, commit),
                BaselineSource::verify,
                |source| {
                    let workspace_root = source.root.join(&workspace_prefix);
                    let names_by_reference = names.iter().map(String::as_str).collect::<Vec<_>>();
                    let package_roots = baseline_package_roots(
                        &workspace_root.join("Cargo.toml"),
                        manifest
                            .parent()
                            .expect("the selected checkout manifest has a parent"),
                        &names_by_reference,
                    )?;
                    outcome.assess(
                        names.iter().cloned(),
                        |name| {
                            Ok(anchors
                                .get(name)
                                .expect("every selected target has resolved anchor evidence")
                                .version
                                .clone())
                        },
                        |name, _baseline| {
                            let (checker, cache) = checker
                                .as_ref()
                                .expect("nonexcluded targets resolved the checker");
                            let root = package_roots
                                .get(name)
                                .expect("metadata resolves every package in the comparison group");
                            let command = comparison_command(checker, &manifest, name, root);
                            execute_checker(command, cache)
                        },
                        &mut checker_output,
                        verbose,
                    )
                },
                BaselineSource::finish,
            );
            if let Err(error) = result {
                outcome.completed = false;
                return Err(error);
            }
        }
        outcome.completed = true;
        Ok(())
    })();
    outcome
        .packages
        .sort_by(|left, right| left.name.cmp(&right.name));
    let destination = output.join("compatibility.json");
    outcome.finish(checker_output.finish(result), |outcome| {
        write_new(&destination, |file| {
            serde_json::to_writer_pretty(file, outcome)
                .map_err(|error| CompatibilityWriteError::caused_by(&destination, error).into())
        })
    })?;
    Ok(outcome.conclusion(output, deny_findings))
}

fn comparison_command(
    checker: &Path,
    manifest: &Path,
    name: &str,
    baseline_root: &Path,
) -> Command {
    checker_command(
        checker,
        manifest,
        &[
            "--all-features",
            "--manifest-path",
            &manifest.to_string_lossy(),
            "--baseline-root",
            &baseline_root.to_string_lossy(),
            "-p",
            name,
        ],
    )
}

/// Resolves the immutable Git evidence needed to compare one selected package.
struct ComparisonAnchor {
    /// Full SHA whose worktree supplies the baseline source.
    commit: Option<String>,
    /// Parsed version recorded at the anchor.
    version: Option<Version>,
}

/// Admits report anchors and exclusion identities before any worktree is created.
fn comparison_anchors(
    targets: &BTreeSet<String>,
    report: &ReportFile,
    exclusions: &BTreeMap<String, Exclusion>,
) -> (BTreeMap<String, ComparisonAnchor>, Result<(), AppError>) {
    let mut anchors = BTreeMap::new();
    let mut first_error = None;
    for name in targets {
        let anchor = report.anchor(name);
        let version = match anchor
            .map(|anchor| Version::parse(&anchor.version))
            .transpose()
        {
            Ok(version) => version,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error.into());
                }
                continue;
            }
        };
        if let Some(exclusion) = exclusions.get(name)
            && let Err(error) = exclusion.admit(name, version.as_ref())
        {
            if first_error.is_none() {
                first_error = Some(error);
            }
            continue;
        }
        anchors.insert(
            name.clone(),
            ComparisonAnchor {
                commit: anchor.map(|anchor| anchor.commit.clone()),
                version,
            },
        );
    }
    (anchors, first_error.map_or_else(|| Ok(()), Err))
}

/// Owns one immutable Git snapshot for all comparisons that share its commit.
struct BaselineSource {
    /// Keeps the temporary enclosure alive until Git and filesystem cleanup both finish.
    directory: Option<TempDir>,
    /// Repository that registered the detached worktree.
    repository: PathBuf,
    /// Registered worktree root, which owns cleanup even for nested workspaces.
    root: PathBuf,
    /// Immutable identity accepted during source verification.
    commit: String,
}

impl BaselineSource {
    #[cfg_attr(test, mutants::skip)] // Real Git worktree acquisition and cleanup use integration tests.
    fn create(repository: &Path, commit: &str) -> Result<Self, AppError> {
        let directory = tempfile::Builder::new()
            .prefix("crp-semver-baseline-")
            .tempdir()
            .map_err(|error| {
                BaselineSourceFailed::caused_by(commit.to_owned(), "create source directory", error)
            })?;
        let mut source = Self {
            root: directory.path().join("source"),
            directory: Some(directory),
            repository: repository.to_owned(),
            commit: commit.to_owned(),
        };
        let created = (|| {
            run_capture(
                "git",
                &[
                    "worktree",
                    "add",
                    "--detach",
                    &source.root.to_string_lossy(),
                    commit,
                ],
                repository,
            )
            .map_err(|error| {
                BaselineSourceFailed::caused_by(commit.to_owned(), "create source worktree", error)
            })?;
            // Resolve Git's registered spelling while the worktree exists. A short-name or
            // symlink alias cannot necessarily be resolved after failed removal closes TempDir.
            GitRepo::discover(&source.root)
                .map_err(|error| {
                    BaselineSourceFailed::caused_by(
                        commit.to_owned(),
                        "resolve registered source worktree",
                        error,
                    )
                })?
                .root()
                .clone_into(&mut source.root);
            Ok(())
        })();
        if let Err(error) = created {
            return finish_baseline_sources(Err(error), source.finish());
        }
        Ok(source)
    }

    #[cfg_attr(test, mutants::skip)] // Checks the pinned Git source, without resolution or compilation.
    fn verify(&self) -> Result<(), AppError> {
        let actual = GitRepo::discover(&self.root)?.rev_parse("HEAD^{commit}")?;
        if actual != self.commit {
            return Err(BaselineSourceFailed::new(
                self.commit.clone(),
                "retain immutable source HEAD",
            )
            .into());
        }
        run_capture("git", &["diff", "--exit-code", "HEAD", "--"], &self.root).map_err(
            |error| {
                BaselineSourceFailed::caused_by(
                    self.commit.clone(),
                    "retain unchanged source files",
                    error,
                )
            },
        )?;
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)] // Git and directory cleanup preserve their independent failures.
    fn finish(&mut self) -> Result<(), AppError> {
        let Some(directory) = self.directory.take() else {
            return Ok(());
        };
        let removed = run_capture(
            "git",
            &[
                "worktree",
                "remove",
                "--force",
                &self.root.to_string_lossy(),
            ],
            &self.repository,
        )
        .map(|_| ())
        .map_err(|error| BaselineSourceCleanupFailed::caused_by(&self.root, error).into());
        let closed = directory
            .close()
            .map_err(|error| BaselineSourceCleanupFailed::caused_by(&self.root, error).into());
        finish_baseline_sources(removed, closed)
    }
}

impl Drop for BaselineSource {
    #[cfg_attr(test, mutants::skip)] // Unwind fallback; normal execution explicitly finalizes.
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            // A failed diagnostic must not replace the unwind that caused fallback cleanup.
            drop(writeln!(io::stderr().lock(), "{error}"));
        }
    }
}

/// Owns the detached worktrees acquired for the invocation's unique anchor commits.
struct BaselineSources<T = BaselineSource> {
    /// Deduplicates anchors by commit and retains successful sources until explicit cleanup.
    sources: BTreeMap<String, T>,
}

impl<T> Default for BaselineSources<T> {
    fn default() -> Self {
        Self {
            sources: BTreeMap::new(),
        }
    }
}

impl<T> BaselineSources<T> {
    /// Registers each created source before verification and leaves it owned on failure.
    fn acquire_with(
        &mut self,
        commits: impl IntoIterator<Item = impl AsRef<str>>,
        mut create: impl FnMut(&str) -> Result<T, AppError>,
        mut verify: impl FnMut(&T) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        for commit in commits {
            let commit = commit.as_ref();
            if self.sources.contains_key(commit) {
                continue;
            }
            let source = create(commit)?;
            self.sources.insert(commit.to_owned(), source);
            verify(
                self.sources
                    .get(commit)
                    .expect("the created source was registered before verification"),
            )?;
        }
        Ok(())
    }

    /// Attempts cleanup for every registered source, retaining earlier failures.
    fn finish_with(
        &mut self,
        mut finish: impl FnMut(&mut T) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let mut result = Ok(());
        for mut source in std::mem::take(&mut self.sources).into_values() {
            result = finish_baseline_sources(result, finish(&mut source));
        }
        result
    }
}

/// Gives one shared source to every target in a commit group, then preserves cleanup failures.
fn with_baseline_source<T, R>(
    commit: &str,
    create: impl FnMut(&str) -> Result<T, AppError>,
    verify: impl FnMut(&T) -> Result<(), AppError>,
    use_source: impl FnOnce(&T) -> Result<R, AppError>,
    finish: impl FnMut(&mut T) -> Result<(), AppError>,
) -> Result<R, AppError> {
    let mut sources = BaselineSources::default();
    let operation = (|| {
        sources.acquire_with([commit], create, verify)?;
        use_source(
            sources
                .sources
                .get(commit)
                .expect("the selected commit was registered before group execution"),
        )
    })();
    finish_baseline_sources(operation, sources.finish_with(finish))
}

/// Resolves historical workspace members without searching unrelated repository manifests.
#[cfg_attr(test, mutants::skip)] // Real Cargo subprocess invocation is covered by integration tests.
fn baseline_package_roots(
    workspace_manifest: &Path,
    working_directory: &Path,
    packages: &[&str],
) -> Result<BTreeMap<String, PathBuf>, AppError> {
    // Cargo discovers configuration and toolchain selection from the selected checkout, while the
    // manifest path keeps metadata bound to the immutable baseline worktree.
    let metadata = run_capture(
        "cargo",
        &[
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
            &workspace_manifest.to_string_lossy(),
        ],
        working_directory,
    )
    .map_err(|error| BaselineMetadataFailed::caused_by(workspace_manifest.to_path_buf(), error))?;
    baseline_package_roots_from_metadata(workspace_manifest, &metadata, packages)
}

/// Resolves requested package names to unique member manifests within captured metadata.
fn baseline_package_roots_from_metadata(
    workspace_manifest: &Path,
    metadata_json: &str,
    packages: &[&str],
) -> Result<BTreeMap<String, PathBuf>, AppError> {
    let metadata: MetadataJson = serde_json::from_str(metadata_json).map_err(|error| {
        BaselineMetadataFailed::caused_by(workspace_manifest.to_path_buf(), error)
    })?;
    let workspace_members: BTreeSet<_> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let mut roots = BTreeMap::new();
    for package in packages {
        let candidates: Vec<_> = metadata
            .packages
            .iter()
            .filter(|candidate| {
                workspace_members.contains(candidate.id.as_str()) && candidate.name == *package
            })
            .collect();
        let [candidate] = candidates.as_slice() else {
            return Err(BaselinePackageMissing::new((*package).to_owned()).into());
        };
        roots.insert(
            (*package).to_owned(),
            PathBuf::from(&candidate.manifest_path)
                .parent()
                .expect("Cargo metadata package manifests have a parent")
                .to_owned(),
        );
    }
    Ok(roots)
}

/// Retains cleanup failure without replacing an independent operation failure.
fn finish_baseline_sources<T>(
    operation: Result<T, AppError>,
    cleanup: Result<(), AppError>,
) -> Result<T, AppError> {
    match (operation, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(cleanup)) => {
            Err(BaselineCleanupAlsoFailed::caused_by(cleanup, operation).into())
        }
    }
}

fn cache_path(temporary: &Path, root: &Path) -> Result<PathBuf, AppError> {
    // A stable short per-workspace root shares compiler artifacts across prepare/preview/verify
    // without exposing cargo-semver-checks' long generated paths to the Windows path limit.
    // The truncation is a practical compact cache namespace, not an integrity or authorization
    // identity. Cargo still validates cached build inputs; this is not a measured path limit.
    const ID_BYTES: usize = 8;
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    let mut id = String::new();
    for byte in digest.iter().take(ID_BYTES) {
        write!(id, "{byte:02x}")?;
    }
    Ok(temporary.join(format!("crp-semver-{id}")))
}

fn invoke(
    checker: &Path,
    manifest: &Path,
    cache: &Path,
    args: &[&str],
) -> Result<Output, AppError> {
    execute_checker(checker_command(checker, manifest, args), cache)
}

fn checker_command(checker: &Path, manifest: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(checker);
    command
        .arg("semver-checks")
        .args(args)
        .current_dir(manifest.parent().unwrap_or_else(|| Path::new(".")));
    command
}

// PATH, metadata and canonical paths are native observations; selection itself is unit-tested.
#[cfg_attr(test, mutants::skip)]
fn resolve_checker() -> Result<PathBuf, AppError> {
    let paths = env::var_os("PATH").ok_or_else(CheckerUnavailable::new)?;
    select_checker(
        &paths,
        |path| {
            fs::metadata(path).map(|metadata| {
                #[cfg(unix)]
                let mode = Some(metadata.permissions().mode());
                #[cfg(not(unix))]
                let mode = None;
                checker_file_is_executable(metadata.is_file(), mode)
            })
        },
        Path::canonicalize,
    )
}

fn checker_file_is_executable(is_file: bool, unix_mode: Option<u32>) -> bool {
    // Only Unix supplies permission bits; other platforms defer executable validation to launch.
    is_file && unix_mode.is_none_or(|mode| mode & 0o111 != 0)
}

fn select_checker(
    paths: &OsStr,
    mut inspect: impl FnMut(&Path) -> io::Result<bool>,
    canonicalize: impl FnOnce(&Path) -> io::Result<PathBuf>,
) -> Result<PathBuf, AppError> {
    let filename = format!("cargo-semver-checks{EXE_SUFFIX}");
    for directory in env::split_paths(paths) {
        let candidate = directory.join(&filename);
        let executable = match inspect(&candidate) {
            Ok(executable) => executable,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(CheckerLocationFailed::caused_by(&candidate, error).into()),
        };
        if !executable {
            continue;
        }
        return canonicalize(&candidate)
            .map_err(|error| CheckerLocationFailed::caused_by(&candidate, error).into());
    }
    Err(CheckerUnavailable::new().into())
}

// Compatibility compilation needs source-download access, not inherited upload or OIDC tokens.
// This controls the child environment, not same-user filesystem access or build-code isolation.
fn strip_checker_credentials(
    mut remove: impl FnMut(&OsStr),
    names: impl Iterator<Item = OsString>,
) {
    for name in BUILD_CREDENTIAL_VARIABLES {
        remove(OsStr::new(name));
    }
    for name in names {
        if is_registry_token(&name) {
            remove(&name);
        }
    }
}

fn is_registry_token(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        let name = name.to_ascii_uppercase();
        name == "CARGO_REGISTRY_TOKEN"
            || (name.starts_with("CARGO_REGISTRIES_") && name.ends_with("_TOKEN"))
    })
}

fn execute_checker(mut command: Command, cache: &Path) -> Result<Output, AppError> {
    // Windows environment-key ordering calls the OS even before a process starts,
    // so environment configuration belongs to this native execution boundary.
    command
        .env("CARGO_TARGET_DIR", cache)
        .env("CARGO_TERM_COLOR", "never");
    strip_checker_credentials(
        |name| {
            command.env_remove(name);
        },
        env::vars_os().map(|(name, _)| name),
    );
    command
        .output()
        .map_err(|error| CheckerStartFailed::caused_by(error).into())
}

// The supported checker runs default full metadata on the assessed workspace, then builds
// its own placeholder projects. Admit that exact resolution with Cargo's supported lock
// assertion before comparison; target redirection alone does not prevent lockfile writes.
// Ref: cargo-semver-checks v0.50.0 src/lib.rs::manifest_metadata and
// src/data_generation/generate.rs::generate_rustdoc.
#[cfg_attr(test, mutants::skip)]
fn admit_checker_resolution(
    manifest: &Path,
    cache: &Path,
    output: &mut CheckerOutput<impl Write, impl Write>,
) -> Result<(), AppError> {
    let mut command = Command::new("cargo");
    command
        .args([
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(manifest)
        .current_dir(
            manifest
                .parent()
                .expect("an acquired manifest has a parent"),
        );
    let result = execute_checker(command, cache)?;
    if !result.status.success() {
        output.record(&result)?;
        return Err(CheckerResolutionRequired::new(manifest).into());
    }
    Ok(())
}

// The native fixture and checker invocation are integration-tested; validate_canary owns admission.
#[cfg_attr(test, mutants::skip)]
fn canary(
    checker: &Path,
    cache: &Path,
    output: &mut CheckerOutput<impl Write, impl Write>,
) -> Result<(), AppError> {
    let fixture = tempfile::Builder::new()
        .prefix("crp-semver-canary-")
        .tempdir()?;
    fs::write(
        fixture.path().join("Cargo.toml"),
        "[package]\nname='release-plan-canary'\nversion='1.0.0'\nedition='2024'\n[lib]\npath='lib.rs'\n[workspace]\n",
    )?;
    fs::write(fixture.path().join("lib.rs"), "pub fn canary() {}\n")?;
    let manifest = fixture.path().join("Cargo.toml");
    let result = invoke(
        checker,
        &manifest,
        cache,
        &[
            "--manifest-path",
            &manifest.to_string_lossy(),
            "--baseline-root",
            &fixture.path().to_string_lossy(),
            "--all-features",
        ],
    )?;
    let text = output.record(&result)?;
    validate_canary(result.status.code(), &text)
}

fn validate_canary(code: Option<i32>, text: &str) -> Result<(), AppError> {
    if code != Some(0) {
        return Err(CheckerFailed::new("complete its identical-source canary", code).into());
    }
    if interpret(code, text)?.is_some() {
        return Err(CanaryComparisonChanged::new().into());
    }
    Ok(())
}

// The supported integration is tested against CARGO_SEMVER_CHECKS_VERSION in constants.env.
// cargo-semver-checks v0.50.0 main.rs::check_exit_code and check_release.rs::print_report
// supply these statuses and summaries; its CLI does not offer a stable structured report.
// Keep fixtures and the canary aligned when updating the pin. Unknown output is an operational
// failure, never missing evidence interpreted as compatibility.
fn interpret(code: Option<i32>, text: &str) -> Result<Option<&'static str>, AppError> {
    if !matches!(code, Some(0 | 100)) {
        return Err(CheckerFailed::new("complete the comparison", code).into());
    }
    if text
        .lines()
        .any(|line| line.contains("Summary semver requires new major version"))
    {
        return Ok(Some("breaking"));
    }
    if text
        .lines()
        .any(|line| line.contains("Summary semver requires new minor version"))
    {
        return Ok(Some("nonbreaking"));
    }
    if code == Some(0)
        && text
            .lines()
            .any(|line| line.contains("Summary no semver update required"))
    {
        return Ok(None);
    }
    Err(CheckerSummaryMissing::new().into())
}

/// Identifies a caller-selected destination that cannot hold a fresh evidence attempt.
#[ohno::error]
#[display("compatibility output directory must be new: '{}'", path.quoted())]
struct CompatibilityDestinationExists {
    path: PathBuf,
}

/// Retains the process-start cause separately from completed checker failures.
#[ohno::error]
#[display("failed to start cargo-semver-checks")]
struct CheckerStartFailed;

/// An installed checker could not be located without consulting candidate Cargo aliases.
#[ohno::error]
#[display("cargo-semver-checks executable is unavailable in PATH")]
struct CheckerUnavailable;

/// Preserves the failed filesystem observation while locating the checker.
#[ohno::error]
#[display("cannot inspect checker executable '{}'", path.quoted())]
struct CheckerLocationFailed {
    path: PathBuf,
}

/// Identifies which checker operation failed and its observed exit status.
#[ohno::error]
#[display("cargo-semver-checks failed to {operation} with status {status:?}")]
struct CheckerFailed {
    operation: &'static str,
    status: Option<i32>,
}

/// A successful process exit alone does not establish that comparison completed.
#[ohno::error]
#[display("compatibility checker supplied no recognized complete summary")]
struct CheckerSummaryMissing;

/// Failure to retain the critical checker log prevents accepting a comparison.
#[ohno::error]
#[display("failed to write the compatibility checker log")]
struct CheckerLogFailed;

/// A secondary output stream failed after the checker output was captured.
#[ohno::error]
#[display("failed to mirror compatibility checker diagnostics")]
struct CheckerMirrorFailed;

/// Retains secondary delivery failure alongside an independent checker or log failure.
#[ohno::error]
#[display("checker diagnostic delivery also failed: {delivery}")]
struct CheckerDeliveryAlsoFailed {
    delivery: AppError,
}

/// The identical-source canary cannot establish a semantic change requirement.
#[ohno::error]
#[display("compatibility checker reported a change in its identical-source canary")]
struct CanaryComparisonChanged;

/// Read-only comparisons require the assessed lockfile to match default Cargo resolution.
#[ohno::error]
#[display("compatibility requires unchanged Cargo resolution for {}; run prepare before checking", manifest.quoted())]
struct CheckerResolutionRequired {
    manifest: PathBuf,
}

/// Preserves an artifact-write failure alongside a prior comparison failure.
#[ohno::error]
#[display("compatibility evidence persistence also failed: {persistence}")]
struct EvidencePersistenceAlsoFailed {
    persistence: AppError,
}

/// Identifies failure to serialize the application's compatibility evidence.
#[ohno::error]
#[display("Failed to write '{}'", path.quoted())]
struct CompatibilityWriteError {
    path: PathBuf,
}

/// Identifies the fixed Git snapshot whose acquisition failed.
#[ohno::error]
#[display("cannot {operation} for comparison baseline {commit}")]
struct BaselineSourceFailed {
    commit: String,
    operation: &'static str,
}

/// Retains the failed owned source cleanup operation and its original cause.
#[ohno::error]
#[display("cannot clean up compatibility baseline source '{}'", path.quoted())]
struct BaselineSourceCleanupFailed {
    path: PathBuf,
}

/// A cleanup failure cannot erase an independent checker/acquisition failure.
#[ohno::error]
#[display("baseline source cleanup also failed: {cleanup}")]
struct BaselineCleanupAlsoFailed {
    cleanup: AppError,
}

/// Historical package metadata could not be observed for a comparison group.
#[ohno::error]
#[display("cannot read historical workspace metadata from '{}'", manifest.quoted())]
struct BaselineMetadataFailed {
    manifest: PathBuf,
}

/// A selected package no longer identifies exactly one historical workspace member.
#[ohno::error]
#[display("historical workspace does not identify package {} exactly once", package.quoted())]
struct BaselinePackageMissing {
    package: String,
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsStr;
    use std::io::Error;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    fn outcome() -> CompatibilityOutcome {
        CompatibilityOutcome {
            schema_version: COMPATIBILITY_SCHEMA_VERSION,
            checker: "not invoked".to_owned(),
            report: PathBuf::from("report.json"),
            completed: false,
            findings: false,
            packages: Vec::new(),
        }
    }

    /// Builds only the report fields needed to exercise comparison-anchor admission.
    fn comparison_report(anchors: &[(&str, Option<(&str, &str)>)]) -> ReportFile {
        let packages = anchors
            .iter()
            .map(|(name, anchor)| {
                let (declared_version, status) = anchor
                    .map_or(("1.0.0", "pending-release"), |(_, version)| {
                        (version, "unchanged")
                    });
                json!({
                    "name": name,
                    "declared_version": declared_version,
                    "status": status,
                    "anchor": anchor.map(|(commit, version)| json!({
                        "commit": commit,
                        "version": version,
                    })),
                    "changed": [],
                    "stat": {"files": 0, "insertions": 0, "deletions": 0},
                    "dependencies": [],
                    "public_origins": [],
                    "dependents": [],
                    "consumer_contract": true,
                    "proc_macro": false,
                })
            })
            .collect::<Vec<_>>();
        serde_json::from_value(json!({
            "schema_version": crp_versioning::plan::SCHEMA_VERSION,
            "head": "head",
            "release_history": "history",
            "packages": packages,
            "non_publishable_packages": [],
            "groups": {},
        }))
        .unwrap()
    }

    #[test]
    fn comparison_anchors_retain_anchored_and_unanchored_targets() {
        let targets = ["anchored".to_owned(), "unanchored".to_owned()].into();
        let report = comparison_report(&[
            ("anchored", Some(("anchor-commit", "1.2.3"))),
            ("unanchored", None),
        ]);
        let (anchors, admission) = comparison_anchors(&targets, &report, &BTreeMap::new());
        admission.unwrap();
        assert_eq!(
            anchors.keys().map(String::as_str).collect::<Vec<_>>(),
            ["anchored", "unanchored"]
        );
        assert_eq!(
            anchors.get("anchored").unwrap().commit.as_deref(),
            Some("anchor-commit")
        );
        assert_eq!(
            anchors.get("anchored").unwrap().version,
            Some(Version::new(1, 2, 3))
        );
        assert!(anchors.get("unanchored").unwrap().commit.is_none());
        assert!(anchors.get("unanchored").unwrap().version.is_none());
    }

    #[test]
    fn comparison_anchors_admit_matching_exclusions_and_reject_mismatches() {
        let targets = ["matching".to_owned(), "mismatching".to_owned()].into();
        let report = comparison_report(&[
            ("matching", Some(("matching-anchor", "1.0.0"))),
            ("mismatching", Some(("mismatching-anchor", "1.0.0"))),
        ]);
        let exclusions = BTreeMap::from([
            (
                "matching".to_owned(),
                Exclusion {
                    baseline: Version::new(1, 0, 0),
                    reason: "reviewed".to_owned(),
                },
            ),
            (
                "mismatching".to_owned(),
                Exclusion {
                    baseline: Version::new(2, 0, 0),
                    reason: "different baseline".to_owned(),
                },
            ),
        ]);
        let (anchors, admission) = comparison_anchors(&targets, &report, &exclusions);
        let error = admission.unwrap_err();
        let mismatch = error.find_source::<ExclusionBaselineMismatch>().unwrap();
        assert_eq!(mismatch.name, "mismatching");
        assert_eq!(
            anchors.keys().map(String::as_str).collect::<Vec<_>>(),
            ["matching"]
        );
    }

    #[test]
    fn comparison_anchors_retain_valid_targets_and_return_the_first_admission_error() {
        let targets = [
            "alpha-mismatch".to_owned(),
            "beta-mismatch".to_owned(),
            "valid-a".to_owned(),
            "valid-b".to_owned(),
        ]
        .into();
        let report = comparison_report(&[
            ("alpha-mismatch", Some(("alpha-anchor", "1.0.0"))),
            ("beta-mismatch", Some(("beta-anchor", "1.0.0"))),
            ("valid-a", Some(("valid-a-anchor", "2.0.0"))),
            ("valid-b", None),
        ]);
        let exclusions = BTreeMap::from([
            (
                "alpha-mismatch".to_owned(),
                Exclusion {
                    baseline: Version::new(2, 0, 0),
                    reason: "first mismatch".to_owned(),
                },
            ),
            (
                "beta-mismatch".to_owned(),
                Exclusion {
                    baseline: Version::new(3, 0, 0),
                    reason: "second mismatch".to_owned(),
                },
            ),
        ]);
        let (anchors, admission) = comparison_anchors(&targets, &report, &exclusions);
        let error = admission.unwrap_err();
        assert_eq!(
            error
                .find_source::<ExclusionBaselineMismatch>()
                .unwrap()
                .name,
            "alpha-mismatch"
        );
        assert_eq!(
            anchors.keys().map(String::as_str).collect::<Vec<_>>(),
            ["valid-a", "valid-b"]
        );
    }

    #[test]
    fn unsupported_targets_need_no_baseline_and_survive_other_comparison_failures() {
        for supported in [false, true] {
            let targets = SemverTargets {
                comparable: if supported {
                    ["library".to_owned()].into()
                } else {
                    BTreeSet::new()
                },
                unsupported_proc_macros: ["macros".to_owned()].into(),
            };
            let mut outcome = CompatibilityOutcome::new(PathBuf::from("report.json"), &targets);
            assert_eq!(
                outcome.checker,
                if supported {
                    "selected: checker identity unavailable"
                } else {
                    "not invoked: no supported consumer contracts selected"
                }
            );
            let result = outcome.assess(
                targets.comparable,
                |name| {
                    assert_eq!(name, "library");
                    Err(Error::other("baseline failure").into())
                },
                |_, _| panic!("unsupported targets and failed baselines cannot be compared"),
                &mut CheckerOutput::new(Vec::new(), io::sink()),
                Verbose::new(false, &crp_diag::Discard),
            );
            assert_eq!(result.is_err(), supported);
            assert_eq!(outcome.completed, !supported);
            assert!(!outcome.findings);
            let finalized = outcome.finish(result, |persisted| {
                assert_eq!(
                    serde_json::to_value(&persisted.packages).unwrap(),
                    json!([{
                        "name":"macros", "compared":false, "baseline_version":null,
                        "required_impact":null, "not_compared_reason":"unsupported-proc-macro"
                    }])
                );
                Ok(())
            });
            assert_eq!(finalized.is_err(), supported);
        }
    }

    #[test]
    fn compatibility_outcome_uses_only_canonical_schema_and_impact_field() {
        let mut outcome = outcome();
        outcome.packages.push(Comparison {
            name: "library".to_owned(),
            baseline_version: Some("1.2.3".to_owned()),
            required_impact: Some("breaking"),
            compared: true,
            not_compared_reason: None,
            exclusion_reason: None,
        });
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({
                "schema_version":4,
                "checker":"not invoked",
                "report":"report.json",
                "completed":false,
                "findings":false,
                "packages":[{
                    "name":"library","baseline_version":"1.2.3",
                    "required_impact":"breaking","compared":true
                }]
            }),
        );
    }

    fn checker_output(code: u8, stdout: &[u8], stderr: &[u8]) -> Output {
        // Unix from_raw consumes a wait status, whose exit-code field is the shifted byte.
        #[cfg(unix)]
        let status = ExitStatus::from_raw(i32::from(code) << 8);
        #[cfg(windows)]
        let status = ExitStatus::from_raw(u32::from(code));
        Output {
            status,
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    fn comparison_output(code: u8, stdout: &[u8], stderr: &[u8]) -> Output {
        checker_output(code, stdout, stderr)
    }

    #[test]
    fn exclusions_require_selected_package_version_reason_and_unique_identity() {
        let targets = SemverTargets {
            comparable: ["cli".to_owned()].into(),
            unsupported_proc_macros: ["macros".to_owned()].into(),
        };
        let values = ["cli@0.5.0= predecessor has no library ".to_owned()];
        let parsed = exclusions(&values, &targets).unwrap();
        let exclusion = parsed.get("cli").unwrap();
        assert_eq!(exclusion.reason, "predecessor has no library");
        exclusion
            .admit("cli", Some(&Version::new(0, 5, 0)))
            .unwrap();
        for baseline in [None, Some(Version::new(0, 5, 1))] {
            let error = exclusion.admit("cli", baseline.as_ref()).unwrap_err();
            let mismatch = error.find_source::<ExclusionBaselineMismatch>().unwrap();
            assert_eq!(mismatch.version, "0.5.0");
            assert_eq!(
                mismatch.selected,
                baseline.map_or_else(|| "none".to_owned(), |version| version.to_string())
            );
        }
        for value in [
            "cli",
            "cli=reason",
            "cli@0.5.0",
            "cli@0.5.0= ",
            "other@0.5.0=reason",
            "macros@0.5.0=reason",
        ] {
            assert!(
                exclusions(&[value.to_owned()], &targets)
                    .unwrap_err()
                    .find_source::<InvalidComparisonExclusion>()
                    .is_some()
            );
        }
        assert!(
            exclusions(&[values[0].clone(), values[0].clone()], &targets)
                .unwrap_err()
                .find_source::<InvalidComparisonExclusion>()
                .is_some()
        );
        _ = exclusions(&["cli@invalid=reason".to_owned()], &targets).unwrap_err();
    }

    #[test]
    fn explicit_exclusion_retains_version_and_reason_without_claiming_a_comparison_or_floor() {
        let mut outcome = outcome();
        let anchors = BTreeMap::from([(
            "cli".to_owned(),
            ComparisonAnchor {
                commit: Some("anchor".to_owned()),
                version: Some(Version::new(0, 5, 0)),
            },
        )]);
        let exclusions = BTreeMap::from([(
            "cli".to_owned(),
            Exclusion {
                baseline: Version::new(0, 5, 0),
                reason: "predecessor has no library".to_owned(),
            },
        )]);
        let comparison_targets = outcome.record_known(&anchors, &exclusions);
        outcome
            .assess(
                comparison_targets,
                |_| panic!("an excluded package cannot require a comparison"),
                |_, _| panic!("an excluded package cannot be compared"),
                &mut CheckerOutput::new(Vec::new(), io::sink()),
                Verbose::new(true, &crp_diag::Discard),
            )
            .unwrap();
        assert!(outcome.completed);
        assert!(!outcome.findings);
        assert_eq!(
            serde_json::to_value(&outcome.packages).unwrap(),
            json!([{
                "name":"cli", "baseline_version":"0.5.0", "compared":false,
                "required_impact":null, "not_compared_reason":"explicit-exclusion",
                "exclusion_reason":"predecessor has no library"
            }])
        );
        let (passed, message) = outcome.conclusion(Path::new("evidence"), true);
        assert!(passed);
        assert!(message.contains("Explicit exclusions require semantic assessment"));
    }

    #[test]
    fn explicit_exclusion_does_not_hide_another_packages_checker_failure() {
        let mut outcome = outcome();
        let mut log = Vec::new();
        let anchors = BTreeMap::from([
            (
                "excluded".to_owned(),
                ComparisonAnchor {
                    commit: Some("excluded-anchor".to_owned()),
                    version: Some(Version::new(1, 0, 0)),
                },
            ),
            (
                "library".to_owned(),
                ComparisonAnchor {
                    commit: Some("library-anchor".to_owned()),
                    version: Some(Version::new(1, 0, 0)),
                },
            ),
        ]);
        let exclusions = BTreeMap::from([(
            "excluded".to_owned(),
            Exclusion {
                baseline: Version::new(1, 0, 0),
                reason: "reviewed missing predecessor API".to_owned(),
            },
        )]);
        let comparison_targets = outcome.record_known(&anchors, &exclusions);
        let result = outcome.assess(
            comparison_targets,
            |_| Ok(Some(Version::new(1, 0, 0))),
            |_, _| Ok(comparison_output(101, b"", b"build failed")),
            &mut CheckerOutput::new(&mut log, io::sink()),
            Verbose::new(false, &crp_diag::Discard),
        );
        assert!(result.unwrap_err().find_source::<CheckerFailed>().is_some());
        assert!(!outcome.completed);
        assert!(!outcome.findings);
        assert_eq!(outcome.packages.len(), 1);
        let excluded = outcome.packages.first().unwrap();
        assert_eq!(excluded.name, "excluded");
        assert!(!excluded.compared);
        assert_eq!(log, b"build failed");
    }

    #[test]
    fn baseline_metadata_resolves_unique_workspace_member_roots() {
        let workspace_manifest = Path::new("baseline").join("Cargo.toml");
        let metadata = json!({
            "workspace_members": ["alpha-id", "beta-id"],
            "workspace_root": "baseline",
            "packages": [
                {
                    "name": "alpha",
                    "version": "1.0.0",
                    "id": "alpha-id",
                    "manifest_path": "baseline/packages/alpha/Cargo.toml"
                },
                {
                    "name": "beta",
                    "version": "2.0.0",
                    "id": "beta-id",
                    "manifest_path": "baseline/packages/beta/Cargo.toml"
                }
            ]
        })
        .to_string();
        assert_eq!(
            baseline_package_roots_from_metadata(
                &workspace_manifest,
                &metadata,
                &["alpha", "beta"]
            )
            .unwrap(),
            BTreeMap::from([
                ("alpha".to_owned(), PathBuf::from("baseline/packages/alpha")),
                ("beta".to_owned(), PathBuf::from("baseline/packages/beta")),
            ])
        );
    }

    #[test]
    fn baseline_metadata_ignores_same_named_nonmembers() {
        let workspace_manifest = Path::new("baseline").join("Cargo.toml");
        let metadata = json!({
            "workspace_members": ["member-id"],
            "workspace_root": "baseline",
            "packages": [
                {
                    "name": "library",
                    "version": "1.0.0",
                    "id": "unrelated-id",
                    "manifest_path": "dependency/library/Cargo.toml"
                },
                {
                    "name": "library",
                    "version": "1.0.0",
                    "id": "member-id",
                    "manifest_path": "baseline/library/Cargo.toml"
                }
            ]
        })
        .to_string();
        let roots =
            baseline_package_roots_from_metadata(&workspace_manifest, &metadata, &["library"])
                .unwrap();
        assert_eq!(
            roots.get("library"),
            Some(&PathBuf::from("baseline/library"))
        );
    }

    #[test]
    fn baseline_metadata_rejects_duplicate_workspace_members() {
        let workspace_manifest = Path::new("baseline").join("Cargo.toml");
        let metadata = json!({
            "workspace_members": ["first-id", "second-id"],
            "workspace_root": "baseline",
            "packages": [
                {
                    "name": "duplicate",
                    "version": "1.0.0",
                    "id": "first-id",
                    "manifest_path": "baseline/first/Cargo.toml"
                },
                {
                    "name": "duplicate",
                    "version": "1.0.0",
                    "id": "second-id",
                    "manifest_path": "baseline/second/Cargo.toml"
                }
            ]
        })
        .to_string();
        let error =
            baseline_package_roots_from_metadata(&workspace_manifest, &metadata, &["duplicate"])
                .unwrap_err();
        assert!(error.find_source::<BaselinePackageMissing>().is_some());
    }

    #[test]
    fn baseline_metadata_rejects_missing_packages() {
        let workspace_manifest = Path::new("baseline").join("Cargo.toml");
        let metadata = json!({
            "workspace_members": [],
            "workspace_root": "baseline",
            "packages": []
        })
        .to_string();
        let error =
            baseline_package_roots_from_metadata(&workspace_manifest, &metadata, &["missing"])
                .unwrap_err();
        assert!(error.find_source::<BaselinePackageMissing>().is_some());
    }

    #[test]
    fn baseline_metadata_rejects_malformed_json() {
        let error = baseline_package_roots_from_metadata(
            Path::new("baseline/Cargo.toml"),
            "{not valid json",
            &["library"],
        )
        .unwrap_err();
        assert!(error.find_source::<BaselineMetadataFailed>().is_some());
    }

    #[test]
    fn compiler_cache_is_stable_per_original_workspace() {
        let root = Path::new("workspace");
        let temporary = Path::new("temporary");
        assert_eq!(
            cache_path(temporary, root).unwrap(),
            cache_path(temporary, root).unwrap()
        );
        assert_ne!(
            cache_path(temporary, root).unwrap(),
            cache_path(temporary, Path::new("another")).unwrap()
        );
    }

    #[test]
    fn findings_and_execution_failure_are_distinct() {
        assert_eq!(
            interpret(Some(0), " Summary no semver update required").unwrap(),
            None
        );
        assert_eq!(
            interpret(Some(100), " Summary semver requires new minor version: 1").unwrap(),
            Some("nonbreaking")
        );
        assert_eq!(
            interpret(Some(100), " Summary semver requires new major version: 1").unwrap(),
            Some("breaking")
        );
        for code in [None, Some(1), Some(2), Some(101)] {
            interpret(code, " Summary no semver update required").unwrap_err();
        }
        interpret(Some(0), "checker did not compare").unwrap_err();
        interpret(Some(100), " Summary no semver update required").unwrap_err();
    }

    #[test]
    fn checker_identity_requires_success_and_preserves_its_reported_version() {
        let mut outcome = outcome();
        outcome
            .identify(&checker_output(1, b"partial identity", b"execution failed"))
            .unwrap_err();
        assert_eq!(outcome.checker, "not invoked");
        outcome
            .identify(&checker_output(
                0,
                b"cargo-semver-checks 0.50.0\n",
                b"diagnostic",
            ))
            .unwrap();
        assert_eq!(outcome.checker, "cargo-semver-checks 0.50.0");
    }

    #[test]
    fn missing_baseline_records_no_conclusion_and_never_runs_the_checker() {
        let mut outcome = outcome();
        let mut log = Vec::new();
        outcome
            .compare(
                "new-library",
                None,
                |_| panic!("an unpublished package cannot be compared"),
                &mut CheckerOutput::new(&mut log, io::sink()),
                Verbose::new(true, &crp_diag::Discard),
            )
            .unwrap();
        assert!(!outcome.findings);
        assert_eq!(log, Vec::<u8>::new());
        assert_eq!(
            serde_json::to_value(&outcome.packages).unwrap(),
            json!([{
                "name":"new-library", "baseline_version":null,
                "required_impact":null, "compared":false, "not_compared_reason":"no-baseline"
            }])
        );
        assert!(outcome.conclusion(Path::new("evidence"), true).0);
    }

    #[test]
    fn completed_comparisons_keep_floors_separate_from_increment_findings() {
        for code in [0, 100] {
            let mut outcome = outcome();
            let mut log = Vec::new();
            for (name, summary, floor) in [
                (
                    "breaking-library",
                    " Summary semver requires new major version: 1\n",
                    "breaking",
                ),
                (
                    "extended-library",
                    " Summary semver requires new minor version: 1\n",
                    "nonbreaking",
                ),
            ] {
                outcome
                    .compare(
                        name,
                        Some(Version::new(1, 2, 3)),
                        |baseline| {
                            assert_eq!(baseline, &Version::new(1, 2, 3));
                            Ok(comparison_output(code, b"comparison\n", summary.as_bytes()))
                        },
                        &mut CheckerOutput::new(&mut log, io::sink()),
                        Verbose::new(true, &crp_diag::Discard),
                    )
                    .unwrap();
                let comparison = outcome.packages.last().unwrap();
                assert_eq!(comparison.name, name);
                assert_eq!(comparison.baseline_version.as_deref(), Some("1.2.3"));
                assert_eq!(comparison.required_impact, Some(floor));
                assert!(comparison.compared);
            }
            outcome
                .compare(
                    "unchanged-library",
                    Some(Version::new(1, 2, 3)),
                    |_| {
                        Ok(comparison_output(
                            0,
                            b" Summary no semver update required\n",
                            b"",
                        ))
                    },
                    &mut CheckerOutput::new(&mut log, io::sink()),
                    Verbose::new(false, &crp_diag::Discard),
                )
                .unwrap();
            assert!(outcome.packages.last().unwrap().required_impact.is_none());
            assert_eq!(outcome.findings, code == 100);
            assert!(outcome.conclusion(Path::new("evidence"), false).0);
            let (passed, message) = outcome.conclusion(Path::new("evidence"), true);
            assert_eq!(passed, code == 0);
            if code == 100 {
                assert!(message.contains("breaking-library requires breaking"));
                assert!(message.contains("extended-library requires nonbreaking"));
                assert!(!message.contains("unchanged-library requires"));
            }
            assert!(
                message.contains(
                    &Path::new("evidence")
                        .join("compatibility.json")
                        .display()
                        .to_string()
                )
            );
            assert!(
                String::from_utf8(log)
                    .unwrap()
                    .contains("comparison\n Summary")
            );
        }
    }

    #[test]
    fn failed_or_incomplete_comparisons_keep_logs_without_inventing_results() {
        let mut outcome = outcome();
        let mut log = Vec::new();
        outcome
            .compare(
                "completed-library",
                Some(Version::new(1, 0, 0)),
                |_| {
                    Ok(comparison_output(
                        0,
                        b" Summary no semver update required\n",
                        b"",
                    ))
                },
                &mut CheckerOutput::new(&mut log, io::sink()),
                Verbose::new(false, &crp_diag::Discard),
            )
            .unwrap();
        let completed = serde_json::to_value(&outcome.packages).unwrap();
        for (code, text) in [
            (1, "compiler failed"),
            (0, "comparison was interrupted"),
            (100, " Summary no semver update required"),
        ] {
            outcome
                .compare(
                    "library",
                    Some(Version::new(1, 0, 0)),
                    |_| Ok(comparison_output(code, text.as_bytes(), b"")),
                    &mut CheckerOutput::new(&mut log, io::sink()),
                    Verbose::new(false, &crp_diag::Discard),
                )
                .unwrap_err();
            assert_eq!(serde_json::to_value(&outcome.packages).unwrap(), completed);
            assert!(!outcome.findings);
            assert!(log.ends_with(text.as_bytes()));
        }
        let previous = log.clone();
        outcome
            .compare(
                "library",
                Some(Version::new(1, 0, 0)),
                |_| Err(Error::other("unavailable checker").into()),
                &mut CheckerOutput::new(&mut log, io::sink()),
                Verbose::new(false, &crp_diag::Discard),
            )
            .unwrap_err();
        assert_eq!(log, previous);
        assert_eq!(serde_json::to_value(&outcome.packages).unwrap(), completed);
    }

    #[test]
    fn assessment_completes_only_after_every_selected_contract_is_processed() {
        let mut outcome = outcome();
        let mut queried = Vec::new();
        let mut compared = Vec::new();
        outcome
            .assess(
                vec!["new".to_owned(), "published".to_owned()],
                |name| {
                    queried.push(name.to_owned());
                    Ok((name == "published").then_some(Version::new(1, 0, 0)))
                },
                |name, baseline| {
                    compared.push((name.to_owned(), baseline.clone()));
                    Ok(comparison_output(
                        100,
                        b" Summary semver requires new major version: 1\n",
                        b"",
                    ))
                },
                &mut CheckerOutput::new(Vec::new(), io::sink()),
                Verbose::new(true, &crp_diag::Discard),
            )
            .unwrap();
        assert_eq!(queried, ["new", "published"]);
        assert_eq!(compared, [("published".to_owned(), Version::new(1, 0, 0))]);
        assert!(outcome.completed);
        assert!(outcome.findings);
        assert_eq!(
            serde_json::to_value(&outcome.packages).unwrap(),
            json!([
                {"name":"new","baseline_version":null,"required_impact":null,"compared":false,
                 "not_compared_reason":"no-baseline"},
                {"name":"published","baseline_version":"1.0.0","required_impact":"breaking","compared":true}
            ])
        );
    }

    #[test]
    fn failed_assessment_retains_completed_packages_and_stops_further_work() {
        for fail_query in [false, true] {
            let mut outcome = outcome();
            let mut queried = Vec::new();
            let mut compared = Vec::new();
            outcome
                .assess(
                    vec!["first".to_owned(), "failed".to_owned(), "later".to_owned()],
                    |name| {
                        queried.push(name.to_owned());
                        if fail_query && name == "failed" {
                            return Err(Error::other("query failed").into());
                        }
                        Ok(Some(Version::new(1, 0, 0)))
                    },
                    |name, _| {
                        compared.push(name.to_owned());
                        if name == "failed" {
                            return Ok(comparison_output(1, b"", b"comparison failed"));
                        }
                        Ok(comparison_output(
                            0,
                            b" Summary no semver update required",
                            b"",
                        ))
                    },
                    &mut CheckerOutput::new(Vec::new(), io::sink()),
                    Verbose::new(false, &crp_diag::Discard),
                )
                .unwrap_err();
            assert_eq!(queried, ["first", "failed"]);
            assert_eq!(
                compared,
                if fail_query {
                    vec!["first"]
                } else {
                    vec!["first", "failed"]
                }
            );
            assert!(!outcome.completed);
            assert!(!outcome.findings);
            assert_eq!(
                serde_json::to_value(&outcome.packages).unwrap(),
                json!([{"name":"first","baseline_version":"1.0.0","required_impact":null,"compared":true}])
            );
        }
    }

    #[test]
    fn failed_logging_cannot_promote_a_comparison_to_evidence() {
        let mut outcome = outcome();
        let mut full_log = &mut [][..];
        outcome
            .compare(
                "library",
                Some(Version::new(1, 0, 0)),
                |_| {
                    Ok(comparison_output(
                        0,
                        b" Summary no semver update required",
                        b"",
                    ))
                },
                &mut CheckerOutput::new(&mut full_log, io::sink()),
                Verbose::new(false, &crp_diag::Discard),
            )
            .unwrap_err();
        assert!(outcome.packages.is_empty());
        assert!(!outcome.findings);
    }

    #[test]
    fn supporting_diagnostic_failures_are_deferred_until_evidence_finalization() {
        let destination = Arc::new(ClosedDiagnostics(AtomicUsize::new(0)));
        let deferred = Arc::new(DeferredDiagnostics::new(Arc::<ClosedDiagnostics>::clone(
            &destination,
        )));
        let diagnostics = Verbose::new(true, deferred.as_ref());
        diagnostics.note(|| "later comparison".to_owned());
        assert_eq!(destination.0.load(Ordering::Relaxed), 1);
        let persisted = Cell::new(false);
        let result = outcome().finish(Err(ComparisonFailure::new().into()), |_| {
            persisted.set(true);
            Err(PersistenceFailure::new().into())
        });
        let error = finish_delivery(result, deferred.take_failure()).unwrap_err();
        assert!(persisted.get());
        let text = error.to_string();
        for marker in [
            "comparison canary",
            "persistence canary",
            "supporting mirror canary",
        ] {
            assert!(text.contains(marker));
        }
        assert!(deferred.take_failure().is_none());
    }

    /// Counts attempted delivery to an unavailable supporting diagnostic destination.
    #[derive(Debug)]
    struct ClosedDiagnostics(AtomicUsize);

    impl DiagnosticSink for ClosedDiagnostics {
        fn write(&self, _text: &str) -> io::Result<()> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(Error::other("supporting mirror canary"))
        }
    }

    #[test]
    fn mirror_failure_does_not_interrupt_comparisons_or_critical_logging() {
        let mut outcome = outcome();
        let mut output = CheckerOutput::new(Vec::new(), TestWriter::failing("mirror canary"));
        let result = outcome.assess(
            vec!["first".to_owned(), "second".to_owned()],
            |_| Ok(Some(Version::new(1, 0, 0))),
            |name, _| {
                Ok(comparison_output(
                    0,
                    name.as_bytes(),
                    b"\n Summary no semver update required\n",
                ))
            },
            &mut output,
            Verbose::new(false, &crp_diag::Discard),
        );
        result.as_ref().unwrap();
        assert!(outcome.completed);
        assert_eq!(outcome.packages.len(), 2);
        let log = String::from_utf8(output.log.clone()).unwrap();
        assert!(log.contains("first"));
        assert!(log.contains("second"));
        assert_eq!(output.mirror.writes, 1);
        let persisted = Cell::new(false);
        let error = outcome
            .finish(output.finish(result), |outcome| {
                assert!(outcome.completed);
                assert_eq!(outcome.packages.len(), 2);
                persisted.set(true);
                Ok(())
            })
            .unwrap_err();
        assert!(persisted.get());
        assert!(error.find_source::<CheckerMirrorFailed>().is_some());
    }

    #[test]
    fn finalization_retains_log_or_checker_mirror_and_persistence_failures() {
        for log_fails in [false, true] {
            for persistence_fails in [false, true] {
                let mut outcome = outcome();
                let mut output = CheckerOutput::new(
                    TestWriter {
                        fails: log_fails,
                        ..TestWriter::failing("log canary")
                    },
                    TestWriter::failing("mirror canary"),
                );
                let result = outcome.compare(
                    "library",
                    Some(Version::new(1, 0, 0)),
                    |_| {
                        Ok(comparison_output(
                            1,
                            b"captured stdout\n",
                            b"captured stderr\n",
                        ))
                    },
                    &mut output,
                    Verbose::new(false, &crp_diag::Discard),
                );
                result.as_ref().unwrap_err();
                assert!(outcome.packages.is_empty());
                let persisted = Cell::new(false);
                let error = outcome
                    .finish(output.finish(result), |outcome| {
                        assert!(!outcome.completed);
                        persisted.set(true);
                        if persistence_fails {
                            Err(PersistenceFailure::new().into())
                        } else {
                            Ok(())
                        }
                    })
                    .unwrap_err();
                assert!(persisted.get());
                assert_eq!(error.find_source::<CheckerLogFailed>().is_some(), log_fails);
                assert_eq!(error.find_source::<CheckerFailed>().is_some(), !log_fails);
                let delivery = error.find_source::<CheckerDeliveryAlsoFailed>().unwrap();
                assert!(
                    delivery
                        .delivery
                        .find_source::<CheckerMirrorFailed>()
                        .is_some()
                );
                let diagnostic = error.to_string();
                assert!(diagnostic.contains("mirror canary"));
                assert_eq!(diagnostic.contains("log canary"), log_fails);
                assert_eq!(diagnostic.contains("persistence canary"), persistence_fails);
            }
        }
    }

    /// Records successful writes or injects one attributable output failure without OS I/O.
    struct TestWriter {
        fails: bool,
        marker: &'static str,
        writes: usize,
        bytes: Vec<u8>,
    }

    impl TestWriter {
        fn failing(marker: &'static str) -> Self {
            Self {
                fails: true,
                marker,
                writes: 0,
                bytes: Vec::new(),
            }
        }
    }

    impl Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes = self.writes.checked_add(1).unwrap();
            if self.fails {
                Err(Error::other(self.marker))
            } else {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn finish_preserves_comparison_and_persistence_failures() {
        for comparison_fails in [false, true] {
            for persistence_fails in [false, true] {
                let mut outcome = outcome();
                outcome.completed = !comparison_fails;
                let persisted = Cell::new(false);
                let result = outcome.finish(
                    if comparison_fails {
                        Err(ComparisonFailure::new().into())
                    } else {
                        Ok(())
                    },
                    |outcome| {
                        assert_eq!(outcome.completed, !comparison_fails);
                        assert_eq!(
                            serde_json::to_value(outcome)
                                .unwrap()
                                .get("schema_version")
                                .unwrap(),
                            COMPATIBILITY_SCHEMA_VERSION
                        );
                        persisted.set(true);
                        if persistence_fails {
                            Err(PersistenceFailure::new().into())
                        } else {
                            Ok(())
                        }
                    },
                );
                assert!(persisted.get());
                if comparison_fails || persistence_fails {
                    let error = result.unwrap_err();
                    let diagnostic = error.to_string();
                    for (failed, marker) in [
                        (comparison_fails, "comparison canary"),
                        (persistence_fails, "persistence canary"),
                    ] {
                        assert_eq!(diagnostic.contains(marker), failed);
                    }
                    if persistence_fails && comparison_fails {
                        let combined = error
                            .find_source::<EvidencePersistenceAlsoFailed>()
                            .unwrap();
                        assert!(
                            combined
                                .persistence
                                .find_source::<PersistenceFailure>()
                                .is_some()
                        );
                    } else {
                        assert_eq!(
                            error.find_source::<PersistenceFailure>().is_some(),
                            persistence_fails
                        );
                    }
                    assert_eq!(
                        error.find_source::<ComparisonFailure>().is_some(),
                        comparison_fails
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }

    #[test]
    fn canary_requires_a_recognized_successful_unchanged_comparison() {
        validate_canary(Some(0), " Summary no semver update required").unwrap();
        for code in [None, Some(1), Some(100)] {
            let error = validate_canary(code, " Summary no semver update required").unwrap_err();
            let failure = error.find_source::<CheckerFailed>().unwrap();
            assert_eq!(failure.status, code);
        }
        let error = validate_canary(Some(0), "version only").unwrap_err();
        assert!(error.find_source::<CheckerSummaryMissing>().is_some());
        let error =
            validate_canary(Some(0), " Summary semver requires new major version").unwrap_err();
        assert!(error.find_source::<CanaryComparisonChanged>().is_some());
    }

    /// Independent failures distinguish the two retained diagnostic paths.
    #[ohno::error]
    #[display("comparison canary")]
    struct ComparisonFailure;

    /// A separate write failure must not erase the operation that required the evidence.
    #[ohno::error]
    #[display("persistence canary")]
    struct PersistenceFailure;

    #[test]
    fn registry_upload_token_family_excludes_noncredential_configuration() {
        for name in [
            "CARGO_REGISTRY_TOKEN",
            "CARGO_REGISTRIES_CRATES_IO_TOKEN",
            "CARGO_REGISTRIES_PRIVATE_TOKEN",
            "cargo_registries_private_token",
        ] {
            assert!(is_registry_token(OsStr::new(name)));
        }
        for name in [
            "CARGO_REGISTRIES_PRIVATE_INDEX",
            "CARGO_HOME",
            "RUSTUP_TOOLCHAIN",
        ] {
            assert!(!is_registry_token(OsStr::new(name)));
        }
    }

    #[test]
    fn credentials_are_removed_without_changing_source_download_configuration() {
        let mut environment = BTreeMap::from([
            (OsString::from("GH_TOKEN"), OsString::from("github secret")),
            (
                OsString::from("CARGO_REGISTRY_TOKEN"),
                OsString::from("upload secret"),
            ),
            (
                OsString::from("cargo_registries_private_token"),
                OsString::from("private secret"),
            ),
            (OsString::from("CARGO_HOME"), OsString::from("cargo-home")),
            (
                OsString::from("CARGO_REGISTRIES_PRIVATE_INDEX"),
                OsString::from("registry-index"),
            ),
            (OsString::from("RUSTUP_TOOLCHAIN"), OsString::from("stable")),
        ]);
        let inherited = environment.clone();
        let mut removed = Vec::new();
        strip_checker_credentials(
            |name| {
                removed.push(name.to_owned());
                environment.remove(name);
            },
            inherited.into_keys(),
        );
        for name in BUILD_CREDENTIAL_VARIABLES {
            assert!(removed.contains(&OsString::from(name)));
        }
        assert_eq!(
            environment,
            BTreeMap::from([
                (OsString::from("CARGO_HOME"), OsString::from("cargo-home")),
                (
                    OsString::from("CARGO_REGISTRIES_PRIVATE_INDEX"),
                    OsString::from("registry-index")
                ),
                (OsString::from("RUSTUP_TOOLCHAIN"), OsString::from("stable")),
            ])
        );
    }

    #[test]
    fn checker_selection_skips_missing_files_and_directories_and_stops_at_first_executable() {
        let paths = env::join_paths(["missing", "directory", "first", "later"]).unwrap();
        let mut inspected = Vec::new();
        let selected = select_checker(
            &paths,
            |path| {
                let directory = path.parent().unwrap();
                inspected.push(directory.to_path_buf());
                match directory.to_str().unwrap() {
                    "missing" => Err(ErrorKind::NotFound.into()),
                    "directory" => Ok(false),
                    "first" => Ok(true),
                    _ => panic!("selection must stop at the first executable"),
                }
            },
            |path| {
                assert_eq!(
                    path,
                    Path::new("first").join(format!("cargo-semver-checks{EXE_SUFFIX}"))
                );
                Ok(PathBuf::from("canonical-checker"))
            },
        )
        .unwrap();
        assert_eq!(selected, Path::new("canonical-checker"));
        assert_eq!(
            inspected,
            [
                Path::new("missing"),
                Path::new("directory"),
                Path::new("first")
            ]
        );
    }

    #[test]
    fn checker_selection_distinguishes_absence_from_observation_and_resolution_failure() {
        let paths = env::join_paths(["first", "later"]).unwrap();
        let absent = select_checker(
            &paths,
            |_| Err(ErrorKind::NotFound.into()),
            |_| panic!("an absent checker cannot be canonicalized"),
        )
        .unwrap_err();
        assert!(absent.find_source::<CheckerUnavailable>().is_some());
        for fail_inspection in [false, true] {
            let error = select_checker(
                &paths,
                |path| {
                    assert_eq!(path.parent().unwrap(), Path::new("first"));
                    if fail_inspection {
                        Err(ErrorKind::PermissionDenied.into())
                    } else {
                        Ok(true)
                    }
                },
                |_| {
                    assert!(!fail_inspection);
                    Err(ErrorKind::PermissionDenied.into())
                },
            )
            .unwrap_err();
            assert_eq!(
                error.find_source::<CheckerLocationFailed>().unwrap().path,
                Path::new("first").join(format!("cargo-semver-checks{EXE_SUFFIX}"))
            );
            assert_eq!(
                error.find_source::<Error>().unwrap().kind(),
                ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn checker_file_eligibility_requires_a_regular_file_and_platform_execute_permission() {
        assert!(!checker_file_is_executable(false, None));
        assert!(checker_file_is_executable(true, None));
        // Each Unix execute class suffices for selection; the actual launch decides accessibility.
        for mode in [0o100, 0o010, 0o001, 0o111, 0o755] {
            assert!(checker_file_is_executable(true, Some(mode)));
            assert!(!checker_file_is_executable(false, Some(mode)));
        }
        for mode in [0, 0o644] {
            assert!(!checker_file_is_executable(true, Some(mode)));
        }
    }

    #[test]
    fn checker_arguments_bind_package_baseline_features_and_source() {
        let manifest = Path::new("candidate").join("Cargo.toml");
        let checker = Path::new("installed-checker");
        let baseline = Path::new("anchor").join("nested-workspace");
        let command = comparison_command(checker, &manifest, "library", &baseline);
        assert_eq!(command.get_program(), checker);
        assert_eq!(command.get_current_dir(), Some(Path::new("candidate")));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                OsStr::new("semver-checks"),
                OsStr::new("--all-features"),
                OsStr::new("--manifest-path"),
                manifest.as_os_str(),
                OsStr::new("--baseline-root"),
                baseline.as_os_str(),
                OsStr::new("-p"),
                OsStr::new("library"),
            ]
        );
        assert!(!args.contains(&OsStr::new("--baseline-version")));
        assert_eq!(
            checker_command(checker, Path::new(""), &["--version"]).get_current_dir(),
            Some(Path::new("."))
        );
    }

    #[test]
    fn baseline_cleanup_preserves_both_comparison_and_cleanup_failures() {
        let error = finish_baseline_sources::<()>(
            Err(CheckerSummaryMissing::new().into()),
            Err(BaselineSourceCleanupFailed::new(Path::new("baseline-source")).into()),
        )
        .unwrap_err();
        assert!(error.find_source::<CheckerSummaryMissing>().is_some());
        assert!(
            error
                .find_source::<BaselineCleanupAlsoFailed>()
                .unwrap()
                .cleanup
                .find_source::<BaselineSourceCleanupFailed>()
                .is_some()
        );
        let error = finish_baseline_sources(
            Ok(()),
            Err(BaselineSourceCleanupFailed::new(Path::new("baseline-source")).into()),
        )
        .unwrap_err();
        assert!(error.find_source::<BaselineSourceCleanupFailed>().is_some());
    }

    #[test]
    fn failed_group_verification_cleans_the_registered_source() {
        let events = RefCell::new(Vec::new());
        let result: Result<(), AppError> = with_baseline_source(
            "commit",
            |commit| {
                events.borrow_mut().push(format!("create {commit}"));
                Ok(commit.to_owned())
            },
            |source| {
                events.borrow_mut().push(format!("verify {source}"));
                Err(ComparisonFailure::new().into())
            },
            |_| panic!("failed verification cannot execute a comparison group"),
            |source| {
                events.borrow_mut().push(format!("finish {source}"));
                Ok(())
            },
        );
        assert!(
            result
                .unwrap_err()
                .find_source::<ComparisonFailure>()
                .is_some()
        );
        assert_eq!(
            events.into_inner(),
            ["create commit", "verify commit", "finish commit"]
        );
    }

    #[test]
    fn group_comparisons_reuse_one_verified_source_before_cleanup() {
        let events = RefCell::new(Vec::new());
        let created = Cell::new(0_u8);
        let verified = Cell::new(0_u8);
        with_baseline_source(
            "shared",
            |commit| {
                created.set(created.get().checked_add(1).unwrap());
                events.borrow_mut().push(format!("create {commit}"));
                Ok(commit.to_owned())
            },
            |source| {
                verified.set(verified.get().checked_add(1).unwrap());
                events.borrow_mut().push(format!("verify {source}"));
                Ok(())
            },
            |source| {
                for name in ["alpha", "beta"] {
                    events
                        .borrow_mut()
                        .push(format!("compare {name} against {source}"));
                }
                Ok(())
            },
            |source| {
                events.borrow_mut().push(format!("finish {source}"));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(created.get(), 1);
        assert_eq!(verified.get(), 1);
        assert_eq!(
            events.into_inner(),
            [
                "create shared",
                "verify shared",
                "compare alpha against shared",
                "compare beta against shared",
                "finish shared"
            ]
        );
    }

    #[test]
    fn group_cleanup_failure_preserves_comparison_failure() {
        let events = RefCell::new(Vec::new());
        let error = with_baseline_source(
            "commit",
            |commit| Ok(commit.to_owned()),
            |_| Ok(()),
            |_| Err::<(), _>(ComparisonFailure::new().into()),
            |source| {
                events.borrow_mut().push(format!("finish {source}"));
                Err(PersistenceFailure::new().into())
            },
        )
        .unwrap_err();
        assert!(error.find_source::<ComparisonFailure>().is_some());
        assert!(
            error
                .find_source::<BaselineCleanupAlsoFailed>()
                .unwrap()
                .cleanup
                .find_source::<PersistenceFailure>()
                .is_some()
        );
        assert_eq!(events.into_inner(), ["finish commit"]);
    }

    #[test]
    fn record_keeps_both_streams_readable_when_checker_output_is_not_utf8() {
        let mut log = Vec::new();
        let text = CheckerOutput::new(&mut log, io::sink())
            .record(&checker_output(1, b"stdout\xff", b"stderr\n"))
            .unwrap();
        assert_eq!(text, "stdout\u{fffd}stderr\n");
        assert_eq!(log, text.as_bytes());
    }
}

// Increment-plan parsing, validation, and group expansion.
//
// Plans name package or version-group decisions. Expansion resolves those
// decisions to explicit package versions for preview; application verifies the captured set.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use crp_diag::Verbose;
use ohno::AppError;
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::groups::Groups;
use crate::resolved::{Inputs, ResolvedState};
use crate::{
    ConflictingPlanIncrementKindError, ConflictingPlanVersionError, ExpandedPlanDriftError,
    InvalidVersionError, NonPlainGroupVersionError, PlanIncrementSpecError,
    PlanVersionRegressionError, UnknownPlanTargetError, UnknownVersionBumpError,
    UnresolvedExpandedPlanError, UnsupportedPlanSchemaError, VersionOverflowError, quote_path,
};

/// Shared plan and report schema revision.
///
/// Plan and report formats advance together. Incompatible field, enum, or
/// path-layout changes increment this constant. Contract:
/// packages/cargo-release-plan/book/src/reference/artifacts.md,
/// "Local decisions and plans" and "Reports".
///
/// Only a captured preview is an applicable plan.
/// Command and JSON incompatibilities require a breaking semantic decision even
/// when comparison of the public Rust API finds no incompatible signatures.
pub const SCHEMA_VERSION: u32 = 8;

/// On-disk plan file.
///
/// Preview expands the proposal into explicit package/version decisions and attaches the
/// captured state required to apply them.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PlanFile {
    pub schema_version: u32,
    /// Report history from which the skill's proposal was generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_history: Option<String>,
    /// The anticipated predecessor used by the bound report, not an independently selected target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_target: Option<String>,
    /// Set by preview to bind explicit versions to the complete package set.
    ///
    /// Read through [`PlanFile::stage`] rather than directly, so the two stages
    /// are matched on by name instead of by a bare condition.
    #[serde(default)]
    pub expanded: bool,
    pub increments: Vec<PlanIncrement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<ResolvedState>,
}

impl PlanFile {
    /// Rejects an unsupported protocol before workspace discovery or mutation.
    pub(crate) fn validate_schema(&self) -> Result<(), AppError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(UnsupportedPlanSchemaError::new(self.schema_version).into());
        }
        if self.merge_target.is_some() && self.release_history.is_none() {
            return Err(UnboundMergeTarget::new().into());
        }
        Ok(())
    }

    pub(crate) fn validate_history(&self, inputs: &Inputs) -> Result<(), AppError> {
        self.validate_schema()?;
        if self.release_history.as_ref().is_some_and(|history| {
            history != &inputs.release_history || self.merge_target != inputs.merge_target
        }) {
            return Err(PlanHistoryMismatch::new().into());
        }
        Ok(())
    }

    #[must_use]
    pub fn stage(&self) -> PlanStage {
        if self.expanded {
            PlanStage::Expanded
        } else {
            PlanStage::Proposed
        }
    }

    #[must_use]
    pub fn new(stage: PlanStage, increments: Vec<PlanIncrement>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            release_history: None,
            merge_target: None,
            expanded: matches!(stage, PlanStage::Expanded),
            increments,
            resolved: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_schema_version(schema_version: u32) -> Self {
        Self {
            schema_version,
            release_history: None,
            merge_target: None,
            expanded: false,
            increments: Vec::new(),
            resolved: None,
        }
    }
}

/// A target identity is meaningful only with the actual release history it extends.
#[ohno::error]
#[display("plan merge_target requires a bound release_history")]
struct UnboundMergeTarget;

/// Decisions from another assessment cannot be previewed or applied against this captured source.
#[ohno::error]
#[display("plan release history or merge target differs from prepared evidence")]
struct PlanHistoryMismatch;

/// Which stage of planning a plan document belongs to.
///
/// The two stages carry different guarantees about the packages a document
/// names, so resolving one is not the same operation as resolving the other.
/// Application additionally requires the preview's captured source and file effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanStage {
    /// A planner's input, which may name a version group or a single member of
    /// one and leave resolution to reach the rest. What it names is therefore a
    /// starting point rather than the full set of packages it moves, and an
    /// entry may carry a version bump to be resolved by preview.
    Proposed,
    /// The document preview writes, which names every package whose version
    /// the plan sets and records the version each will carry. Both halves
    /// matter: the first makes the captured set complete with respect to the
    /// release decision, and the second makes it stable, since a
    /// bump would be re-resolved against whatever the manifests say when the
    /// document is applied. Resolving one must therefore reproduce it exactly.
    ///
    /// The captured manifest and lockfile effects are required for application.
    Expanded,
}

/// Package name → resolved version.
///
/// Preview computes this set from a proposal; application recomputes it only to verify
/// that the captured package set and explicit versions still match.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedVersions {
    pub packages: BTreeMap<String, Version>,
}

/// Resolves `plan` into the version each package it reaches will carry.
///
/// `target_versions` maps every package a plan may target to the version its
/// manifest declares today. A package outside it is not a valid plan target, and
/// the highest version among a group's members in it is the increment base.
///
/// The plan's stage decides whether reaching a package the document does not
/// name is expected or is a failure.
pub(crate) fn resolve_plan(
    plan: &PlanFile,
    groups: &Groups,
    target_versions: &BTreeMap<String, Version>,
    verbose: Verbose<'_>,
) -> Result<ResolvedVersions, AppError> {
    plan.validate_schema()?;

    // An expanded plan claims two things: that it records the version each package takes, and
    // that it names every package the plan reaches. The first is a property of the document
    // alone and is checked here; the second needs the resolved set and is checked below, once
    // that set exists. Enforcing only one of them would leave the stage a half-kept promise.
    if matches!(plan.stage(), PlanStage::Expanded) {
        let unresolved: Vec<String> = plan
            .increments
            .iter()
            .filter(|increment| increment.version.is_none())
            .map(|increment| increment.name.clone())
            .collect();
        if !unresolved.is_empty() {
            return Err(UnresolvedExpandedPlanError::new(unresolved).into());
        }
    }

    let mut decisions: BTreeMap<String, IncrementSpec> = BTreeMap::new();

    for increment in &plan.increments {
        let targets = resolve_targets(&increment.name, groups, target_versions)?;
        let spec = increment.spec()?;
        verbose.note(|| {
            format!(
                "{} requests {} and resolves to {}",
                quote_path(&increment.name),
                spec.describe(),
                targets.join(", ")
            )
        });
        for key in decision_keys(&targets, groups) {
            let decision = match decisions.remove(&key) {
                Some(existing) => {
                    let merged = existing.merge(spec.clone(), &key)?;
                    verbose.note(|| {
                        format!(
                            "{}: folded {} into the running decision, giving {}",
                            quote_path(&key),
                            spec.describe(),
                            merged.describe()
                        )
                    });
                    merged
                }
                None => spec.clone(),
            };
            decisions.insert(key, decision);
        }
    }

    let mut packages = BTreeMap::new();
    for (key, decision) in decisions {
        let members = members_for_key(&key, groups, target_versions);
        let highest = members
            .iter()
            .filter_map(|member| target_versions.get(member))
            .max()
            .cloned()
            .expect(
                "every decision key comes from a tracked target, and every target has a declared version",
            );
        let new_version = match &decision {
            IncrementSpec::Version(version) => {
                // An explicit version must not regress: a lower one would
                // re-publish a released version with different content. Equality
                // is accepted because exact realignment leaves the member that
                // already declares the highest version unchanged.
                // Ref: packages/cargo-release-plan/docs/design.md, "Version monotonicity".
                if version < &highest {
                    return Err(
                        PlanVersionRegressionError::new(&key, version.clone(), highest).into(),
                    );
                }
                if !groups.members(&key).is_empty()
                    && (!version.pre.is_empty() || !version.build.is_empty())
                {
                    return Err(NonPlainGroupVersionError::new(&key, version.clone()).into());
                }
                version.clone()
            }
            IncrementSpec::Bump(bump) => increment_version(&highest, *bump)?,
        };
        verbose.note(|| {
            format!(
                "{}: {} declares the highest version among {}, so {} yields {}, which every member \
                 takes",
                quote_path(&key),
                highest,
                members.join(", "),
                decision.describe(),
                new_version
            )
        });
        for member in members {
            packages.insert(member, new_version.clone());
        }
    }

    match plan.stage() {
        // Reaching a package the document does not name is what a proposal is
        // for: naming a version group, or one member of it, and letting
        // resolution find the rest is how such a plan is written.
        PlanStage::Proposed => {}
        // An expansion names every package it reaches, and that set is what a
        // plan records and what the publication check ran over. Resolution
        // reads the derived group as it stands now, so a member newly connected
        // after the document was written would otherwise be picked up
        // here, widening the recorded set without a new complete plan.
        PlanStage::Expanded => {
            let named: BTreeSet<&str> = plan
                .increments
                .iter()
                .map(|increment| increment.name.as_str())
                .collect();
            let unnamed: Vec<String> = packages
                .keys()
                .filter(|package| !named.contains(package.as_str()))
                .cloned()
                .collect();
            if !unnamed.is_empty() {
                return Err(ExpandedPlanDriftError::new(unnamed).into());
            }
        }
    }

    Ok(ResolvedVersions { packages })
}

/// One increment entry as stored in plan JSON.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanIncrement {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bump: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl PlanIncrement {
    fn spec(&self) -> Result<IncrementSpec, AppError> {
        match (&self.bump, &self.version) {
            (Some(bump), None) => {
                let bump = VersionBump::from_str(bump)
                    .map_err(|()| UnknownVersionBumpError::new(&self.name, bump))?;
                Ok(IncrementSpec::Bump(bump))
            }
            (None, Some(version)) => {
                let version = version
                    .parse::<Version>()
                    .map_err(|error| InvalidVersionError::caused_by(&self.name, version, error))?;
                Ok(IncrementSpec::Version(version))
            }
            (None, None) | (Some(_), Some(_)) => {
                Err(PlanIncrementSpecError::new(&self.name).into())
            }
        }
    }
}

/// Requested version increment relative to the highest declared member version.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum VersionBump {
    Patch,
    Minor,
    Major,
}

impl FromStr for VersionBump {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "patch" => Ok(Self::Patch),
            "minor" => Ok(Self::Minor),
            "major" => Ok(Self::Major),
            _ => Err(()),
        }
    }
}

impl Display for VersionBump {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        };
        f.write_str(name)
    }
}

/// Exactly one of `bump` or `version`, parsed.
///
/// A plan entry declares one or the other, and expansion accumulates entries for
/// the same group into the same shape, so this doubles as the running decision
/// for a group or ungrouped package.
#[derive(Clone)]
enum IncrementSpec {
    Bump(VersionBump),
    Version(Version),
}

impl IncrementSpec {
    /// Renders the decision for an explanatory note.
    fn describe(&self) -> String {
        match self {
            Self::Bump(bump) => format!("version bump {bump}"),
            Self::Version(version) => format!("exact version {version}"),
        }
    }

    /// Folds a further plan entry for the same key into this decision.
    ///
    /// Two bumps take the higher and matching explicit versions coalesce.
    /// Different explicit versions and mixed decision kinds contradict each other.
    fn merge(self, other: Self, key: &str) -> Result<Self, AppError> {
        match (self, other) {
            (Self::Bump(existing), Self::Bump(added)) => Ok(Self::Bump(existing.max(added))),
            (Self::Version(existing), Self::Version(added)) => {
                if existing == added {
                    Ok(Self::Version(existing))
                } else {
                    Err(ConflictingPlanVersionError::new(key).into())
                }
            }
            (Self::Version(_), Self::Bump(_)) | (Self::Bump(_), Self::Version(_)) => {
                Err(ConflictingPlanIncrementKindError::new(key).into())
            }
        }
    }
}

fn resolve_targets(
    name: &str,
    groups: &Groups,
    target_versions: &BTreeMap<String, Version>,
) -> Result<Vec<String>, AppError> {
    if target_versions.contains_key(name) {
        return Ok(groups.closure(name));
    }
    Err(UnknownPlanTargetError::new(name).into())
}

fn decision_keys(targets: &[String], groups: &Groups) -> BTreeSet<String> {
    targets
        .iter()
        .map(|target| groups.group_of(target).unwrap_or(target).to_string())
        .collect()
}

fn members_for_key(
    key: &str,
    groups: &Groups,
    target_versions: &BTreeMap<String, Version>,
) -> Vec<String> {
    let group_members = groups.members(key);
    if group_members.is_empty() {
        if target_versions.contains_key(key) {
            vec![key.to_string()]
        } else {
            Vec::new()
        }
    } else {
        group_members.to_vec()
    }
}

pub(crate) fn increment_version(version: &Version, bump: VersionBump) -> Result<Version, AppError> {
    match bump {
        VersionBump::Major => {
            let major = version
                .major
                .checked_add(1)
                .ok_or_else(|| VersionOverflowError::new(version.clone()))?;
            Ok(Version::new(major, 0, 0))
        }
        VersionBump::Minor => {
            let minor = version
                .minor
                .checked_add(1)
                .ok_or_else(|| VersionOverflowError::new(version.clone()))?;
            Ok(Version::new(version.major, minor, 0))
        }
        VersionBump::Patch => {
            let patch = version
                .patch
                .checked_add(1)
                .ok_or_else(|| VersionOverflowError::new(version.clone()))?;
            Ok(Version::new(version.major, version.minor, patch))
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn bound_plans_require_both_captured_history_identities() {
        let inputs = Inputs {
            root: "unused".into(),
            manifest: "Cargo.toml".into(),
            head: "head".into(),
            release_history: "released".into(),
            release_history_revision: "release-branch".into(),
            merge_target: Some("parent".into()),
            merge_target_revision: Some("parent-branch".into()),
            index: String::new(),
            paths: BTreeSet::new(),
            symlink_inputs: BTreeSet::new(),
            directory_inputs: BTreeSet::new(),
            digest: "digest".into(),
        };
        for stage in [PlanStage::Proposed, PlanStage::Expanded] {
            let mut plan = PlanFile::new(stage, Vec::new());
            // Unbound proposals remain supported even when the prepared inputs have a target.
            plan.validate_history(&inputs).unwrap();
            plan.merge_target = Some("parent".into());
            assert!(
                plan.validate_history(&inputs)
                    .unwrap_err()
                    .find_source::<UnboundMergeTarget>()
                    .is_some()
            );
            for (history, target, accepted) in [
                ("released", Some("parent"), true),
                ("other-history", Some("parent"), false),
                ("released", Some("other-parent"), false),
                ("other-history", Some("other-parent"), false),
                ("released", None, false),
            ] {
                plan.release_history = Some(history.into());
                plan.merge_target = target.map(str::to_owned);
                let result = plan.validate_history(&inputs);
                if accepted {
                    result.unwrap();
                } else {
                    assert!(
                        result
                            .unwrap_err()
                            .find_source::<PlanHistoryMismatch>()
                            .is_some()
                    );
                }
            }
            let inputs = Inputs {
                merge_target: None,
                merge_target_revision: None,
                ..inputs.clone()
            };
            plan.validate_history(&inputs).unwrap();
            plan.merge_target = Some("parent".into());
            assert!(
                plan.validate_history(&inputs)
                    .unwrap_err()
                    .find_source::<PlanHistoryMismatch>()
                    .is_some()
            );
            plan.schema_version = SCHEMA_VERSION + 1;
            assert!(
                plan.validate_history(&inputs)
                    .unwrap_err()
                    .find_source::<UnsupportedPlanSchemaError>()
                    .is_some()
            );
        }
    }

    fn v(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn nm_groups() -> Groups {
        Groups::from_edges(
            ["nm", "nm_impl"].map(str::to_string),
            [("nm".to_string(), "nm_impl".to_string())],
        )
    }

    fn current() -> BTreeMap<String, Version> {
        // Synthetic versions; tests assert relative increment arithmetic, not
        // workspace pins.
        BTreeMap::from([
            ("nm".to_string(), v("0.1.0")),
            ("nm_impl".to_string(), v("0.1.0")),
            ("events".to_string(), v("0.2.0")),
        ])
    }

    #[test]
    fn only_the_three_semver_bumps_are_accepted() {
        assert_eq!("patch".parse::<VersionBump>(), Ok(VersionBump::Patch));
        assert_eq!("minor".parse::<VersionBump>(), Ok(VersionBump::Minor));
        assert_eq!("major".parse::<VersionBump>(), Ok(VersionBump::Major));
        "Patch".parse::<VersionBump>().unwrap_err();
        "build".parse::<VersionBump>().unwrap_err();
    }

    #[test]
    fn mechanical_bumps_and_explicit_versions_round_trip_without_semantic_fields() {
        for entry in [
            json!({"name": "nm", "bump": "major"}),
            json!({"name": "nm", "bump": "minor"}),
            json!({"name": "nm", "bump": "patch"}),
            json!({"name": "nm", "version": "1.2.3"}),
        ] {
            let increment: PlanIncrement = serde_json::from_value(entry.clone()).unwrap();
            _ = increment.spec().unwrap();
            assert_eq!(serde_json::to_value(increment).unwrap(), entry);
        }
    }

    #[test]
    fn plan_entries_reject_retired_fields_even_beside_a_valid_version() {
        for entry in [
            json!({"name": "nm", "level": "patch"}),
            json!({"name": "nm", "level": "patch", "version": "1.2.3"}),
            json!({"name": "nm", "bump": "patch", "level": "patch"}),
            json!({"name": "nm", "impact": "patch"}),
        ] {
            _ = serde_json::from_value::<PlanIncrement>(entry).unwrap_err();
        }
        let increment: PlanIncrement =
            serde_json::from_value(json!({"name": "nm", "bump": "breaking"})).unwrap();
        let error = increment.spec().err().unwrap();
        assert!(error.find_source::<UnknownVersionBumpError>().is_some());
    }

    #[test]
    fn increment_descriptions_preserve_the_requested_decision() {
        for bump in [VersionBump::Patch, VersionBump::Minor, VersionBump::Major] {
            let description = IncrementSpec::Bump(bump).describe();
            assert!(description.contains("bump"));
            assert!(description.ends_with(&bump.to_string()));
        }
        // Prerelease and build metadata are part of an explicit version choice.
        for version in [v("2.4.6"), v("3.0.0-rc.2+build.7")] {
            let description = IncrementSpec::Version(version.clone()).describe();
            assert!(description.contains("version"));
            assert!(description.ends_with(&version.to_string()));
        }
    }

    #[test]
    fn expands_group_when_one_member_is_listed() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm_impl".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm"), Some(&v("0.1.1")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.1.1")));
        assert!(!expanded.packages.contains_key("events"));
    }

    /// An expanded plan is rejected once its group gained a member.
    ///
    /// The expanded document records the complete set, so reaching a package it does
    /// not name means the derived group moved underneath it. Applying it
    /// would edit a package the plan did not record and that the publication check never
    /// saw.
    #[test]
    fn an_expanded_plan_rejects_a_member_added_after_it_was_written() {
        // Names only `nm`, as an expansion written while the group held it alone.
        let plan = PlanFile::new(
            PlanStage::Expanded,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: None,
                version: Some("0.1.1".to_string()),
            }],
        );
        // `nm_groups` has since gained `nm_impl`.
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        let drift = error
            .find_source::<ExpandedPlanDriftError>()
            .expect("a widened expanded plan reports drift");
        assert_eq!(drift.unnamed(), ["nm_impl".to_string()]);
    }

    /// An expanded plan naming every member still applies.
    ///
    /// The guard must reject only a widened set, not the ordinary case where the
    /// document already names everything expansion reaches.
    #[test]
    fn an_expanded_plan_naming_every_member_is_accepted() {
        let plan = PlanFile::new(
            PlanStage::Expanded,
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: None,
                    version: Some("0.1.1".to_string()),
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: None,
                    version: Some("0.1.1".to_string()),
                },
            ],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm"), Some(&v("0.1.1")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.1.1")));
    }

    /// A proposed plan may still widen through its group.
    ///
    /// Naming a group, or one member of it, and letting expansion reach the rest
    /// is a proposed plan's whole purpose, so the drift guard must not apply to a
    /// document preview did not produce.
    #[test]
    fn a_proposed_plan_may_still_widen_through_its_group() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert!(expanded.packages.contains_key("nm_impl"));
    }

    /// An expanded plan carrying a bump is rejected.
    ///
    /// A bump is resolved against the manifests as they stand when it is
    /// applied, so an expanded plan carrying one would let the same captured
    /// document apply a version other than the recorded one.
    #[test]
    fn an_expanded_plan_rejects_an_unresolved_version_bump() {
        let plan = PlanFile::new(
            PlanStage::Expanded,
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: None,
                    version: Some("0.1.1".to_string()),
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: Some("patch".to_string()),
                    version: None,
                },
            ],
        );
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        let unresolved = error
            .find_source::<UnresolvedExpandedPlanError>()
            .expect("an expanded plan carrying a bump reports it as unresolved");
        assert_eq!(unresolved.unresolved(), ["nm_impl".to_string()]);
    }

    #[test]
    fn highest_bump_wins_inside_a_group() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: Some("patch".to_string()),
                    version: None,
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: Some("minor".to_string()),
                    version: None,
                },
            ],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm"), Some(&v("0.2.0")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.2.0")));
    }

    #[test]
    fn explicit_version_is_applied_to_the_group() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: None,
                version: Some("0.2.0".to_string()),
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm"), Some(&v("0.2.0")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.2.0")));
    }

    #[test]
    fn rejects_older_and_future_schemas() {
        for schema_version in [SCHEMA_VERSION - 1, SCHEMA_VERSION + 1] {
            let plan = PlanFile::with_schema_version(schema_version);
            let error = resolve_plan(
                &plan,
                &nm_groups(),
                &current(),
                Verbose::new(false, &crp_diag::Discard),
            )
            .unwrap_err();
            assert!(error.find_source::<UnsupportedPlanSchemaError>().is_some());
        }
    }

    #[test]
    fn rejects_unknown_target() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "ghost".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        assert!(error.find_source::<UnknownPlanTargetError>().is_some());
    }

    #[test]
    fn rejects_missing_bump_and_version() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "events".to_string(),
                bump: None,
                version: None,
            }],
        );
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        assert!(error.find_source::<PlanIncrementSpecError>().is_some());
    }

    #[test]
    fn max_declared_version_is_the_increment_base() {
        let mut versions = current();
        versions.insert("nm_impl".to_string(), v("0.1.50"));
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &versions,
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm"), Some(&v("0.1.51")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.1.51")));
    }

    #[test]
    fn incrementing_a_non_plain_highest_version_produces_a_higher_plain_version() {
        let mut versions = current();
        versions.insert("nm_impl".to_string(), v("0.1.50-alpha.1"));
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );

        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &versions,
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();

        assert_eq!(expanded.packages.get("nm"), Some(&v("0.1.51")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.1.51")));
    }

    #[test]
    fn rejects_conflicting_explicit_versions() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: None,
                    version: Some("0.2.0".to_string()),
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: None,
                    version: Some("0.3.0".to_string()),
                },
            ],
        );
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        assert!(error.find_source::<ConflictingPlanVersionError>().is_some());
    }

    #[test]
    fn matching_explicit_versions_merge() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: None,
                    version: Some("0.2.0".to_string()),
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: None,
                    version: Some("0.2.0".to_string()),
                },
            ],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm"), Some(&v("0.2.0")));
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.2.0")));
    }

    #[test]
    fn explicit_version_and_bump_conflict_in_either_order() {
        for increments in [
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: Some("patch".to_string()),
                    version: None,
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: None,
                    version: Some("0.3.0".to_string()),
                },
            ],
            vec![
                PlanIncrement {
                    name: "nm".to_string(),
                    bump: None,
                    version: Some("0.3.0".to_string()),
                },
                PlanIncrement {
                    name: "nm_impl".to_string(),
                    bump: Some("patch".to_string()),
                    version: None,
                },
            ],
        ] {
            let plan = PlanFile::new(PlanStage::Proposed, increments);
            let error = resolve_plan(
                &plan,
                &nm_groups(),
                &current(),
                Verbose::new(false, &crp_diag::Discard),
            )
            .unwrap_err();
            assert!(
                error
                    .find_source::<ConflictingPlanIncrementKindError>()
                    .is_some()
            );
        }
    }

    #[test]
    fn an_unknown_decision_key_has_no_members() {
        assert_eq!(
            members_for_key("ghost", &nm_groups(), &current()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn ungrouped_package_is_incremented_alone() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "events".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("events"), Some(&v("0.2.1")));
        assert!(!expanded.packages.contains_key("nm"));
    }

    #[test]
    fn major_bump_increments_the_major_component() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "events".to_string(),
                bump: Some("major".to_string()),
                version: None,
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("events"), Some(&v("1.0.0")));
    }

    #[test]
    fn increment_version_errors_when_a_component_overflows() {
        let max = Version::new(0, 0, u64::MAX);
        let error = increment_version(&max, VersionBump::Patch).unwrap_err();
        assert!(error.find_source::<VersionOverflowError>().is_some());
    }

    #[test]
    fn explicit_version_below_the_declared_version_is_rejected() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "events".to_string(),
                bump: None,
                version: Some("0.1.0".to_string()),
            }],
        );
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        let regression = error.find_source::<PlanVersionRegressionError>().unwrap();
        assert_eq!(regression.target(), "events");
    }

    #[test]
    fn explicit_version_equal_to_the_declared_version_is_accepted() {
        // Equality is how a lagging group member is raised into alignment.
        let mut current = current();
        current.insert("nm_impl".to_string(), v("0.0.9"));
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: None,
                version: Some("0.1.0".to_string()),
            }],
        );
        let expanded = resolve_plan(
            &plan,
            &nm_groups(),
            &current,
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(expanded.packages.get("nm_impl"), Some(&v("0.1.0")));
    }

    #[test]
    fn a_helper_only_group_can_be_targeted() {
        let targets = BTreeMap::from([
            ("nm".to_string(), v("0.1.0")),
            ("nm_impl".to_string(), v("0.1.0")),
        ]);
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm_impl".to_string(),
                bump: Some("patch".to_string()),
                version: None,
            }],
        );
        let resolved = resolve_plan(
            &plan,
            &nm_groups(),
            &targets,
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap();
        assert_eq!(resolved.packages.get("nm"), Some(&v("0.1.1")));
        assert_eq!(resolved.packages.get("nm_impl"), Some(&v("0.1.1")));
    }

    #[test]
    fn an_explicit_non_plain_group_target_is_rejected() {
        let plan = PlanFile::new(
            PlanStage::Proposed,
            vec![PlanIncrement {
                name: "nm".to_string(),
                bump: None,
                version: Some("0.2.0-alpha.1".to_string()),
            }],
        );
        let error = resolve_plan(
            &plan,
            &nm_groups(),
            &current(),
            Verbose::new(false, &crp_diag::Discard),
        )
        .unwrap_err();
        assert!(error.find_source::<NonPlainGroupVersionError>().is_some());
    }
}

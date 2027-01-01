//! Captured-source binding and checker failures without production registry access.
//!
//! Fixture versions are ordinary valid releases; exact dependency fixtures retain matching
//! declarations to exercise group propagation, while `private_library` supports patch planning.

#![cfg_attr(coverage_nightly, coverage(off))]

#[cfg(test)]
use std::assert_matches;
use std::collections::BTreeMap;
use std::env::consts::EXE_SUFFIX;
use std::fmt::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;
use std::{env, fs, iter};

use cargo_release_plan::{RunInput, RunOutcome, run};
use crp_versioning::plan::SCHEMA_VERSION;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::fixture::{Fixture, write_package};
use crate::harness::{prepare, resolved_plan, seeded_package};

// Git/Cargo startup and checker-fixture compilation normally finish in seconds. This deliberately
// conservative budget protects infrastructure hangs, never determines an expected failure.
pub(crate) const CHECKER_WATCHDOG: Duration = Duration::from_mins(5);

#[test]
#[cfg_attr(
    miri,
    ignore = "writes compatibility evidence for acquired source modes"
)]
fn compatibility_uses_caller_output_for_original_and_candidate_inputs() {
    for mode in [
        "source",
        "prepared",
        "preview-original",
        "preview-candidate",
    ] {
        let fixture = seeded_package();
        let proposal = fixture.path().join("proposal.json");
        fs::write(
            &proposal,
            json!({"schema_version": SCHEMA_VERSION, "increments": []}).to_string(),
        )
        .unwrap();
        let (prepared, plan, root) = match mode {
            "source" => (None, None, fixture.path().to_path_buf()),
            "prepared" => (Some(prepare(&fixture)), None, fixture.path().to_path_buf()),
            _ => (
                None,
                Some(resolved_plan(&fixture, &proposal)),
                if mode == "preview-candidate" {
                    fixture.path().join("preview/workspace")
                } else {
                    fixture.path().to_path_buf()
                },
            ),
        };
        let output = root.join("packages/demo/src/evidence");
        let result = run(&RunInput::CheckCompatibility {
            manifest_path: fixture.manifest(),
            prepared,
            plan,
            release_history: (mode == "source").then(|| "HEAD".to_owned()),
            merge_target: None,
            output: output.clone(),
            deny_findings: true,
            exclude_comparison: Vec::new(),
            verbose: false,
        })
        .unwrap();
        assert_matches!(result, RunOutcome::Check { passed: true, .. });
        let outcome: Value =
            serde_json::from_slice(&fs::read(output.join("compatibility.json")).unwrap()).unwrap();
        assert_eq!(outcome.get("completed").unwrap(), true);
        assert!(output.join("report.json").is_file());
    }
}

#[test]
#[cfg_attr(miri, ignore = "Reads real captured source and runs Cargo metadata")]
fn unchanged_workspace_needs_no_checker_or_registry_and_keeps_fresh_report() {
    let fixture = Fixture::new("");
    // The version is representative: this case exercises empty selection, not semver boundaries.
    write_package(&fixture, "library", "1.0.0", "");
    fixture.commit("unchanged source");
    let output = TempDir::new().unwrap();
    let path = output.path().join("evidence");
    let result = run(&RunInput::CheckCompatibility {
        manifest_path: fixture.manifest(),
        prepared: None,
        plan: None,
        release_history: Some(fixture.sha("HEAD")),
        merge_target: None,
        output: path.clone(),
        deny_findings: true,
        exclude_comparison: Vec::new(),
        verbose: false,
    })
    .unwrap();
    assert_matches!(result, RunOutcome::Check { passed: true, .. });
    let evidence: Value =
        serde_json::from_slice(&fs::read(path.join("compatibility.json")).unwrap()).unwrap();
    assert_eq!(evidence.get("completed").unwrap(), true);
    assert_eq!(evidence.get("findings").unwrap(), false);
    assert_eq!(
        evidence.get("packages").unwrap().as_array().unwrap(),
        &Vec::<Value>::new()
    );
    assert!(path.join("report.json").is_file());
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Compares real Cargo dependency graphs across captured report modes"
)]
fn compatibility_reports_preserve_workspace_dependency_graphs() {
    let fixture = Fixture::new("");
    write_package(
        &fixture,
        "dependency",
        "1.0.0",
        "[package.metadata.release-plan]\nprivate-api = true\n",
    );
    write_package(
        &fixture,
        "consumer",
        "1.0.0",
        "[dependencies]\ndep_alias = { package = 'dependency', path = '../dependency', version = '=1.0.0' }\n\
         [package.metadata.release-plan]\nprivate-api = true\n\
         [package.metadata.cargo_check_external_types]\nallowed_external_types = ['dependency::*']\n",
    );
    fixture.commit("workspace dependency graph");
    let output = TempDir::new().unwrap();
    let prepared = output.path().join("prepared");
    run(&RunInput::Prepare {
        output: prepared.clone(),
        release_history: Some(fixture.sha("HEAD")),
        merge_target: None,
        manifest_path: fixture.manifest(),
        verbose: false,
    })
    .unwrap();
    let expected: Value =
        serde_json::from_slice(&fs::read(prepared.join("report.json")).unwrap()).unwrap();
    let packages = expected.get("packages").unwrap().as_array().unwrap();
    let consumer = packages
        .iter()
        .find(|package| package.get("name").unwrap() == "consumer")
        .unwrap();
    assert_eq!(
        consumer.pointer("/dependencies/0/name").unwrap(),
        "dependency"
    );
    assert_eq!(
        consumer.get("public_origins").unwrap(),
        &json!(["dependency"])
    );
    let dependency = packages
        .iter()
        .find(|package| package.get("name").unwrap() == "dependency")
        .unwrap();
    assert_eq!(dependency.get("dependents").unwrap(), &json!(["consumer"]));
    assert_eq!(consumer.get("group").unwrap(), "consumer");
    assert_eq!(
        expected.pointer("/groups/consumer/members").unwrap(),
        &json!(["consumer", "dependency"])
    );

    for (label, prepared_path, release_history) in [
        ("fresh", None, Some(fixture.sha("HEAD"))),
        ("prepared", Some(prepared.join("prepared.json")), None),
    ] {
        let evidence = output.path().join(label).join("compatibility");
        assert_matches!(
            run(&RunInput::CheckCompatibility {
                manifest_path: fixture.manifest(),
                prepared: prepared_path,
                plan: None,
                release_history,
                merge_target: None,
                output: evidence.clone(),
                deny_findings: true,
                exclude_comparison: Vec::new(),
                verbose: false,
            })
            .unwrap(),
            RunOutcome::Check { passed: true, .. }
        );
        let report: Value =
            serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap()).unwrap();
        assert_eq!(report, expected);
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("packages").unwrap(), &json!([]));
    }
}

/// Macro-only work remains assessable in every source mode without checker or registry access.
#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires Cargo/Git metadata and executes the release tool"
)]
fn procedural_macros_are_reported_but_never_compared_in_any_source_mode() {
    let fixture = Fixture::new("");
    for (name, privacy) in [
        ("public", None),
        ("explicit_public", Some(false)),
        ("private", Some(true)),
    ] {
        write_macro(&fixture, name, "1.0.0", privacy);
    }
    fixture.commit("macro baseline");
    let history = fixture.sha("HEAD");
    for name in ["public", "explicit_public", "private"] {
        fixture.write(
            &format!("packages/{name}/src/lib.rs"),
            "extern crate proc_macro;\n#[proc_macro]\npub fn changed(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }\n",
        );
    }
    let output = TempDir::new().unwrap();
    let prepared = output.path().join("prepared");
    run(&RunInput::Prepare {
        manifest_path: fixture.manifest(),
        output: prepared.clone(),
        release_history: Some(history.clone()),
        merge_target: None,
        verbose: false,
    })
    .unwrap();
    let proposal = output.path().join("proposal.json");
    fs::write(&proposal, json!({
        "schema_version": SCHEMA_VERSION,
        "increments": (["public", "explicit_public", "private"].map(|name| json!({"name":name, "bump":"patch"})))
    }).to_string()).unwrap();
    let preview = output.path().join("preview");
    run(&RunInput::Preview {
        manifest_path: fixture.manifest(),
        prepared: prepared.join("prepared.json"),
        plan: proposal,
        output: preview.clone(),
        verbose: false,
    })
    .unwrap();

    for mode in ["source", "prepared", "preview-original", "preview-applied"] {
        let evidence = output.path().join(format!("evidence-{mode}"));
        let calls = output.path().join(format!("{mode}.calls"));
        if mode == "preview-applied" {
            run(&RunInput::Apply {
                plan: preview.join("plan.json"),
                manifest_path: fixture.manifest(),
                dry_run: false,
                verbose: false,
            })
            .unwrap();
        }
        let mut command = checker_command();
        command
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .arg("--output")
            .arg(&evidence)
            .arg("--deny-findings")
            .env("CRP_FIXTURE_SCENARIO", "identity-failure")
            .env("CRP_FIXTURE_CALLS", &calls);
        match mode {
            "source" => {
                command.args(["--release-history", &history]);
            }
            "prepared" => {
                command
                    .arg("--prepared")
                    .arg(prepared.join("prepared.json"));
            }
            _ => {
                command.arg("--plan").arg(preview.join("plan.json"));
            }
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!calls.exists());
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), true);
        assert_eq!(outcome.get("findings").unwrap(), false);
        assert_eq!(
            outcome.get("packages").unwrap(),
            &json!((["explicit_public", "private", "public"].map(unsupported_macro)))
        );
        let report: Value =
            serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap()).unwrap();
        for package in report.get("packages").unwrap().as_array().unwrap() {
            assert_eq!(package.get("proc_macro").unwrap(), true);
            assert_eq!(
                package.get("declared_version").unwrap(),
                if mode.starts_with("preview") {
                    "1.0.1"
                } else {
                    "1.0.0"
                }
            );
            assert_eq!(
                package.get("consumer_contract").unwrap(),
                package.get("name").unwrap() != "private"
            );
        }
        let targets = Command::new(env!("CARGO_BIN_EXE_cargo-release-plan"))
            .arg("semver-targets")
            .arg("--report")
            .arg(evidence.join("report.json"))
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(targets.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&targets.stdout).unwrap(),
            json!([])
        );
    }
    let inspected = Command::new(env!("CARGO_BIN_EXE_cargo-release-plan"))
        .args(["inspect-plan", "--plan"])
        .arg(preview.join("plan.json"))
        .arg("--manifest-path")
        .arg(fixture.manifest())
        .output()
        .unwrap();
    assert!(inspected.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&inspected.stdout)
            .unwrap()
            .get("publication_targets")
            .unwrap(),
        &json!(["explicit_public", "private", "public"])
    );
}

/// Group membership selects the facade before target capability excludes the macro.
#[test]
#[cfg_attr(
    miri,
    ignore = "Uses real parent worktrees and a controlled checker executable"
)]
fn macro_changes_select_unchanged_facades_and_preserve_skips_on_failure() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        for privacy in [false, true] {
            let (fixture, history, _) = anticipated_parent();
            // Install the macro and exact edge in the parent's final source, so only the macro
            // changes in the child and every comparison uses local parent source, not crates.io.
            fixture.git(&["checkout", "anticipated-parent"]);
            write_macro(&fixture, "macros", "1.1.0", Some(privacy));
            write_package(
                &fixture,
                "library",
                "1.1.0",
                "[dependencies]\nmacros = { path = '../macros', version = '=1.1.0' }\n",
            );
            fixture.write(
                "packages/library/src/lib.rs",
                "pub fn existing() {}\npub fn parent_added() {}\n",
            );
            resolve_lock(&fixture);
            fixture.commit("parent includes macro group");
            let parent = fixture.sha("HEAD");
            fixture.git(&["checkout", "-b", "macro-child"]);
            fixture.write("packages/macros/src/lib.rs",
                "extern crate proc_macro;\n#[proc_macro]\npub fn changed(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }\n");
            let output = TempDir::new().unwrap();
            for scenario in ["parent-macro-compatible", "parent-comparison-failure"] {
                let evidence = output.path().join(scenario);
                let calls = output.path().join(format!("{scenario}.calls"));
                let result = parent_check(&fixture, &history, &evidence, &calls)
                    .env("CRP_FIXTURE_SCENARIO", scenario)
                    .env("CRP_EXPECTED_PARENT", &parent)
                    .env("CRP_EXPECT_UNCHANGED_FACADE", "1")
                    .output()
                    .unwrap();
                let success = scenario == "parent-macro-compatible";
                assert_eq!(
                    result.status.success(),
                    success,
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                let outcome = read_outcome(&evidence);
                assert_eq!(outcome.get("completed").unwrap(), success);
                let packages = outcome.get("packages").unwrap().as_array().unwrap();
                assert!(packages.contains(&unsupported_macro("macros")));
                assert_eq!(packages.len(), if success { 2 } else { 1 });
                assert_eq!(
                    fs::read_to_string(calls).unwrap(),
                    "version\ncanary\ncomparison\n"
                );
                let report: Value =
                    serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap())
                        .unwrap();
                let facade = report
                    .get("packages")
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|package| package.get("name").unwrap() == "library")
                    .unwrap();
                assert_eq!(facade.get("status").unwrap(), "unchanged");
                assert_eq!(
                    report.pointer("/groups/library/members").unwrap(),
                    &json!(["library", "macros"])
                );
            }
        }
    });
}

/// Capturing metadata again must observe target changes, not reuse an old capability decision.
#[test]
#[cfg_attr(
    miri,
    ignore = "Reclassifies changing Cargo targets and executes the checker fixture"
)]
fn changing_library_kind_recomputes_direct_comparison_eligibility() {
    let fixture = Fixture::new("");
    write_package(&fixture, "library", "1.0.0", "");
    fixture.commit("ordinary library baseline");
    let output = TempDir::new().unwrap();
    for (label, procedural) in [("macro", true), ("ordinary", false)] {
        if procedural {
            write_macro(&fixture, "library", "1.0.0", None);
        } else {
            write_package(&fixture, "library", "1.0.0", "");
            fixture.write("packages/library/src/lib.rs", "pub fn changed() {}\n");
        }
        let evidence = output.path().join(label);
        let calls = output.path().join(format!("{label}.calls"));
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", "HEAD", "--output"])
            .arg(&evidence)
            .env("CRP_FIXTURE_SCENARIO", "identity-failure")
            .env("CRP_FIXTURE_CALLS", &calls)
            .output()
            .unwrap();
        assert_eq!(result.status.success(), procedural);
        assert_eq!(calls.exists(), !procedural);
        assert_eq!(
            read_outcome(&evidence).get("completed").unwrap(),
            procedural
        );
    }
}

/// A real proc-macro target supplies metadata without external dependencies.
fn write_macro(fixture: &Fixture, name: &str, version: &str, private: Option<bool>) {
    let policy = private.map_or(String::new(), |private| {
        format!("[package.metadata.release-plan]\nprivate-api = {private}\n")
    });
    write_package(
        fixture,
        name,
        version,
        &format!("[lib]\nproc-macro = true\n{policy}"),
    );
    fixture.write(&format!("packages/{name}/src/lib.rs"),
        "extern crate proc_macro;\n#[proc_macro]\npub fn original(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }\n");
}

fn unsupported_macro(name: &str) -> Value {
    json!({
        "name":name, "compared":false, "baseline_version":null, "required_impact":null,
        "not_compared_reason":"unsupported-proc-macro"
    })
}

#[test]
#[cfg_attr(miri, ignore = "Prepares and validates a real Cargo/Git workspace")]
fn prepared_compatibility_rejects_same_head_source_drift_before_comparison() {
    let fixture = Fixture::new("");
    // The version is representative; captured-source rejection precedes any baseline comparison.
    write_package(&fixture, "library", "1.0.0", "");
    fixture.commit("prepared source");
    let output = TempDir::new().unwrap();
    let prepared = output.path().join("prepared");
    run(&RunInput::Prepare {
        output: prepared.clone(),
        release_history: Some(fixture.sha("HEAD")),
        merge_target: None,
        manifest_path: fixture.manifest(),
        verbose: false,
    })
    .unwrap();
    fixture.write(
        "packages/library/src/lib.rs",
        "pub fn changed_without_commit() {}\n",
    );
    let evidence = output.path().join("compatibility");
    run(&RunInput::CheckCompatibility {
        manifest_path: fixture.manifest(),
        prepared: Some(prepared.join("prepared.json")),
        plan: None,
        release_history: None,
        merge_target: None,
        output: evidence.clone(),
        deny_findings: false,
        exclude_comparison: Vec::new(),
        verbose: false,
    })
    .unwrap_err();
    assert!(!evidence.join("compatibility.json").exists());
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Prepares and reclassifies real captured Cargo/Git source"
)]
fn prepared_check_reclassifies_bound_source_instead_of_trusting_adjacent_report() {
    let fixture = private_library();
    fixture.write(
        "packages/library/src/lib.rs",
        "pub fn implementation_change() {}\n",
    );
    let output = TempDir::new().unwrap();
    let prepared = output.path().join("prepared");
    run(&RunInput::Prepare {
        output: prepared.clone(),
        release_history: Some(fixture.sha("HEAD")),
        merge_target: None,
        manifest_path: fixture.manifest(),
        verbose: false,
    })
    .unwrap();
    let expected = fs::read(prepared.join("report.json")).unwrap();
    // The adjacent report is not the source identity carried by prepared.json.
    fs::write(prepared.join("report.json"), b"not a report").unwrap();
    let evidence = output.path().join("evidence");
    let input = RunInput::CheckCompatibility {
        manifest_path: fixture.manifest(),
        prepared: Some(prepared.join("prepared.json")),
        plan: None,
        release_history: None,
        merge_target: None,
        output: evidence.clone(),
        deny_findings: true,
        exclude_comparison: Vec::new(),
        verbose: true,
    };
    assert_matches!(run(&input).unwrap(), RunOutcome::Check { passed: true, .. });
    assert_eq!(fs::read(evidence.join("report.json")).unwrap(), expected);
    let outcome = read_outcome(&evidence);
    assert_eq!(outcome.get("completed").unwrap(), true);
    assert_eq!(outcome.get("findings").unwrap(), false);
    assert_eq!(outcome.get("packages").unwrap(), &json!([]));
    assert_eq!(
        outcome.get("report").unwrap(),
        &json!(evidence.join("report.json"))
    );
    let receipt = fs::read(evidence.join("compatibility.json")).unwrap();
    run(&input).unwrap_err();
    assert_eq!(
        fs::read(evidence.join("compatibility.json")).unwrap(),
        receipt
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Validates preparation schema and real source identities"
)]
fn prepared_check_rejects_unknown_schema_and_another_workspace() {
    let fixture = private_library();
    let other = Fixture::from_template(&fixture);
    let output = TempDir::new().unwrap();
    let prepared = output.path().join("prepared");
    run(&RunInput::Prepare {
        output: prepared.clone(),
        release_history: Some(fixture.sha("HEAD")),
        merge_target: None,
        manifest_path: fixture.manifest(),
        verbose: false,
    })
    .unwrap();
    let path = prepared.join("prepared.json");
    let mut artifact: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let current_schema = artifact.get("schema_version").unwrap().clone();
    *artifact.get_mut("schema_version").unwrap() = json!(u32::MAX);
    fs::write(&path, serde_json::to_vec(&artifact).unwrap()).unwrap();
    let invalid = output.path().join("invalid-schema");
    run(&RunInput::CheckCompatibility {
        manifest_path: fixture.manifest(),
        prepared: Some(path.clone()),
        plan: None,
        release_history: None,
        merge_target: None,
        output: invalid.clone(),
        deny_findings: false,
        exclude_comparison: Vec::new(),
        verbose: false,
    })
    .unwrap_err();
    assert!(!invalid.join("compatibility.json").exists());
    assert!(!invalid.join("report.json").exists());
    *artifact.get_mut("schema_version").unwrap() = current_schema;
    fs::write(&path, serde_json::to_vec(&artifact).unwrap()).unwrap();
    let wrong_source = output.path().join("wrong-source");
    run(&RunInput::CheckCompatibility {
        manifest_path: other.manifest(),
        prepared: Some(path),
        plan: None,
        release_history: None,
        merge_target: None,
        output: wrong_source.clone(),
        deny_findings: false,
        exclude_comparison: Vec::new(),
        verbose: false,
    })
    .unwrap_err();
    assert!(!wrong_source.join("compatibility.json").exists());
    assert!(!wrong_source.join("report.json").exists());
}

#[test]
#[cfg_attr(miri, ignore = "Previews and verifies retained Cargo/Git source")]
fn preview_check_uses_final_source_and_rejects_drift_in_either_workspace() {
    let fixture = private_library();
    fixture.write(
        "proposal.json",
        r#"{"schema_version":8,"increments":[{"name":"library","bump":"patch"}]}"#,
    );
    let plan = resolved_plan(&fixture, &fixture.path().join("proposal.json"));
    let output = TempDir::new().unwrap();
    let evidence = output.path().join("evidence");
    let input = |output: PathBuf| RunInput::CheckCompatibility {
        manifest_path: fixture.manifest(),
        prepared: None,
        plan: Some(plan.clone()),
        release_history: None,
        merge_target: None,
        output,
        deny_findings: true,
        exclude_comparison: Vec::new(),
        verbose: true,
    };
    let original_manifest = fixture.read("packages/library/Cargo.toml");
    assert_matches!(
        run(&input(evidence.clone())).unwrap(),
        RunOutcome::Check { passed: true, .. }
    );
    assert_eq!(read_outcome(&evidence).get("completed").unwrap(), true);
    let report: Value =
        serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap()).unwrap();
    assert_eq!(
        report.pointer("/packages/0/declared_version").unwrap(),
        "1.0.1"
    );
    assert_eq!(
        fixture.read("packages/library/Cargo.toml"),
        original_manifest
    );

    for source in [
        fixture
            .path()
            .join("preview/workspace/packages/library/src/lib.rs"),
        fixture.path().join("packages/library/src/lib.rs"),
    ] {
        let original = fs::read(&source).unwrap();
        fs::write(&source, "pub fn drift_after_preview() {}\n").unwrap();
        let rejected = output
            .path()
            .join(if source.starts_with(fixture.path().join("preview")) {
                "candidate-drift"
            } else {
                "source-drift"
            });
        run(&input(rejected.clone())).unwrap_err();
        assert!(!rejected.join("report.json").exists());
        assert!(!rejected.join("compatibility.json").exists());
        fs::write(source, original).unwrap();
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Validates an unresolved plan against a real Cargo/Git workspace"
)]
fn compatibility_requires_resolved_plan_evidence() {
    let fixture = private_library();
    fixture.write(
        "proposal.json",
        r#"{"schema_version":8,"increments":[{"name":"library","bump":"patch"}]}"#,
    );
    let output = TempDir::new().unwrap();
    let evidence = output.path().join("evidence");
    run(&RunInput::CheckCompatibility {
        manifest_path: fixture.manifest(),
        prepared: None,
        plan: Some(fixture.path().join("proposal.json")),
        release_history: None,
        merge_target: None,
        output: evidence.clone(),
        deny_findings: false,
        exclude_comparison: Vec::new(),
        verbose: false,
    })
    .unwrap_err();
    assert!(!evidence.join("report.json").exists());
    assert!(!evidence.join("compatibility.json").exists());
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Starts Cargo with a controlled external checker executable"
)]
fn checker_failures_leave_incomplete_evidence_and_preserve_diagnostics() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(&fixture, "library", "1.0.0", "");
        // A candidate's Cargo alias must not substitute the installed checker at any phase.
        fixture.write(
            ".cargo/config.toml",
            "[alias]\nsemver-checks = 'not-the-installed-checker'\n",
        );
        fixture.commit("released library");
        fixture.write(
            "packages/library/src/lib.rs",
            "pub fn pending_change() {}\n",
        );
        let output = TempDir::new().unwrap();
        let filename = format!("cargo-semver-checks{EXE_SUFFIX}");
        let directory = output.path().join("directory");
        fs::create_dir_all(directory.join(&filename)).unwrap();
        let mut search = vec![output.path().join("absent"), directory];
        #[cfg(unix)]
        {
            let nonexecutable = output.path().join("nonexecutable");
            fs::create_dir_all(&nonexecutable).unwrap();
            let path = nonexecutable.join(&filename);
            fs::write(&path, "not selected").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            search.push(nonexecutable);
        }
        search.push(CHECKER.path().to_path_buf());
        let path = env::join_paths(
            search
                .into_iter()
                .chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        for scenario in ["identity-failure", "canary-failure"] {
            let evidence = output.path().join(scenario);
            let invocations = output.path().join(format!("{scenario}.calls"));
            let original = fixture.read("packages/library/src/lib.rs");
            let mut command = checker_command();
            command
                .args(["check-compatibility", "--manifest-path"])
                .arg(fixture.manifest())
                .args(["--release-history", &fixture.sha("HEAD"), "--output"])
                .arg(&evidence)
                .arg("--deny-findings")
                .env("PATH", &path)
                .env(
                    "CARGO_REGISTRIES_PRIVATE_INDEX",
                    "https://registry.example.invalid/index",
                )
                .env(
                    "CRP_FIXTURE_EXPECT_INDEX",
                    "https://registry.example.invalid/index",
                )
                .env("CRP_FIXTURE_SCENARIO", scenario)
                .env("CRP_FIXTURE_CALLS", &invocations)
                .env(
                    "CRP_FIXTURE_SOURCE",
                    fixture.path().join("packages/library/src/lib.rs"),
                );
            for credential in [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "GIT_TOKEN",
                "INPUT_TOKEN",
                "DEFAULT_GITHUB_TOKEN",
                "CARGO_REGISTRY_TOKEN",
                "CARGO_REGISTRIES_CRATES_IO_TOKEN",
                "CARGO_REGISTRIES_PRIVATE_TOKEN",
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
            ] {
                command.env(credential, "must-not-reach-checker");
            }
            let result = command.output().unwrap();
            assert!(!result.status.success());
            assert_eq!(result.stdout, Vec::<u8>::new());
            let outcome = read_outcome(&evidence);
            assert_eq!(outcome.get("completed").unwrap(), false);
            assert_eq!(outcome.get("findings").unwrap(), false);
            assert_eq!(outcome.get("packages").unwrap(), &json!([]));
            assert!(evidence.join("report.json").is_file());
            if scenario == "identity-failure" {
                assert_eq!(
                    outcome.get("checker").unwrap(),
                    "selected: checker identity unavailable"
                );
                assert_eq!(fs::read_to_string(invocations).unwrap(), "version\n");
                assert_eq!(
                    fs::read(evidence.join("semver-checks.log")).unwrap(),
                    Vec::<u8>::new()
                );
            } else {
                assert_eq!(
                    fs::read_to_string(invocations).unwrap(),
                    "version\ncanary\n"
                );
                assert_eq!(
                    outcome.get("checker").unwrap(),
                    "cargo-semver-checks 0.50.0 (fixture)"
                );
                assert_eq!(
                    fs::read_to_string(evidence.join("semver-checks.log")).unwrap(),
                    "canary stdout\ncanary stderr\n"
                );
            }
            assert_eq!(fixture.read("packages/library/src/lib.rs"), original);
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires a baseline and persists mixed evidence after checker identity failure"
)]
fn checker_preflight_failure_preserves_explicit_exclusion_evidence() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        for name in ["excluded", "library"] {
            write_package(&fixture, name, "1.0.0", "");
        }
        resolve_lock(&fixture);
        fixture.commit("released libraries");
        for name in ["excluded", "library"] {
            fixture.write(
                &format!("packages/{name}/src/lib.rs"),
                "pub fn pending_change() {}\n",
            );
        }
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", &fixture.sha("HEAD"), "--output"])
            .arg(&evidence)
            .args([
                "--exclude-comparison",
                "excluded@1.0.0=reviewed predecessor without this contract",
            ])
            .env("CRP_FIXTURE_SCENARIO", "identity-failure")
            .env("CRP_FIXTURE_CALLS", &calls)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), false);
        assert_eq!(
            outcome
                .get("packages")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .find(|package| package.get("name").unwrap() == "excluded")
                .unwrap(),
            &json!({
                "name":"excluded", "baseline_version":"1.0.0", "compared":false,
                "required_impact":null, "not_compared_reason":"explicit-exclusion",
                "exclusion_reason":"reviewed predecessor without this contract"
            })
        );
        assert_eq!(fs::read_to_string(calls).unwrap(), "version\n");
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Runs the application with a non-executable checker fixture"
)]
fn checker_start_failure_retains_selected_but_unidentified_state() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(&fixture, "library", "1.0.0", "");
        fixture.commit("released library");
        fixture.write(
            "packages/library/src/lib.rs",
            "pub fn pending_change() {}\n",
        );
        let output = TempDir::new().unwrap();
        let tools = output.path().join("tools");
        fs::create_dir_all(&tools).unwrap();
        let checker = tools.join(format!("cargo-semver-checks{EXE_SUFFIX}"));
        #[cfg(windows)]
        let _checker_writer = {
            // An open writer prevents Windows from mapping an executable image, while lookup
            // can still inspect the file. Invalid image contents can display an OS error dialog.
            fs::copy(env!("CARGO_BIN_EXE_cargo-release-plan"), &checker).unwrap();
            fs::OpenOptions::new().write(true).open(&checker).unwrap()
        };
        #[cfg(unix)]
        {
            // A missing interpreter deterministically fails launch. Unrecognized executable
            // contents can instead trigger a shell fallback on some Unix process launchers.
            let interpreter = output.path().join("missing-interpreter");
            assert!(!interpreter.exists());
            fs::write(&checker, format!("#!{}\n", interpreter.display())).unwrap();
            fs::set_permissions(&checker, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = env::join_paths(
            iter::once(tools).chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let evidence = output.path().join("evidence");
        let result = Command::new(env!("CARGO_BIN_EXE_cargo-release-plan"))
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", &fixture.sha("HEAD"), "--output"])
            .arg(&evidence)
            .env("PATH", path)
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "{diagnostic}");
        assert_eq!(result.stdout, Vec::<u8>::new());
        assert!(
            diagnostic.contains("failed to start cargo-semver-checks"),
            "{diagnostic}"
        );
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), false);
        assert_eq!(outcome.get("findings").unwrap(), false);
        assert_eq!(
            outcome.get("checker").unwrap(),
            "selected: checker identity unavailable"
        );
        assert_eq!(outcome.get("packages").unwrap(), &json!([]));
        assert!(evidence.join("report.json").is_file());
        assert_eq!(
            fs::read(evidence.join("semver-checks.log")).unwrap(),
            Vec::<u8>::new()
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Observes independent source acquisitions and Git subprocess counts"
)]
fn compatibility_reuses_admitted_source_and_reacquires_on_the_next_command() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(
            &fixture,
            "library",
            "1.0.0",
            "[package.metadata.release-plan]\nprivate-api=true\n",
        );
        fixture.commit("captured source");
        let output = TempDir::new().unwrap();
        for changed in [false, true] {
            if changed {
                fixture.write("packages/library/src/lib.rs", "pub fn next_command() {}\n");
                fixture.write(
                    ".cargo/config.toml",
                    "[build]\ntarget-dir='another-target'\n",
                );
                fixture.git(&["add", "."]);
            }
            let evidence = output.path().join(changed.to_string());
            let trace = output.path().join(format!("{changed}.trace"));
            let result = Command::new(env!("CARGO_BIN_EXE_cargo-release-plan"))
                .args(["check-compatibility", "--manifest-path"])
                .arg(fixture.manifest())
                .args(["--release-history", "HEAD", "--output"])
                .arg(&evidence)
                .env("GIT_TRACE", &trace)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(read_outcome(&evidence).get("completed").unwrap(), true);
            let report: Value =
                serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap()).unwrap();
            assert_eq!(
                report.pointer("/packages/0/status").unwrap(),
                if changed {
                    "needs-increment"
                } else {
                    "unchanged"
                }
            );
            let trace = fs::read_to_string(trace).unwrap();
            assert_eq!(
                trace
                    .lines()
                    .filter(|line| line.ends_with("git ls-files -z -- ':(literal).'"))
                    .count(),
                1
            );
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires a historical Git worktree and runs the checker"
)]
fn historical_anchor_uses_a_detached_git_source_without_registry_versions() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(&fixture, "library", "1.0.0", "");
        resolve_lock(&fixture);
        fixture.commit("historical release");
        let anchor = fixture.sha("HEAD");
        fixture.write(
            "packages/library/src/lib.rs",
            "pub fn f() {}\npub fn changed() {}\n",
        );
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let baselines = output.path().join("baselines");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", &anchor, "--output"])
            .arg(&evidence)
            .arg("--verbose")
            .arg("--deny-findings")
            .env("CRP_FIXTURE_SCENARIO", "historical-compatible")
            .env("CRP_EXPECTED_PARENT", &anchor)
            .env("CRP_EXPECTED_PACKAGE", "library")
            .env("CRP_EXPECTED_BASELINE_SOURCE", "pub fn f()")
            .env("CRP_EXPECTED_BASELINE_VERSION", "1.0.0")
            .env(
                "CRP_FIXTURE_SOURCE",
                fixture.path().join("packages/library/src/lib.rs"),
            )
            .env("CRP_FIXTURE_CALLS", &calls)
            .env("CRP_FIXTURE_BASELINE_PATHS", &baselines)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), true);
        assert_eq!(
            outcome.pointer("/packages/0/baseline_version").unwrap(),
            "1.0.0"
        );
        assert_eq!(outcome.pointer("/packages/0/compared").unwrap(), true);
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "version\ncanary\ncomparison\n"
        );
        let baseline = fs::read_to_string(baselines).unwrap();
        let baseline = baseline.split('\t').nth(2).unwrap().trim();
        assert!(!Path::new(baseline).exists());
        assert_eq!(
            fixture
                .git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires historical metadata and runs a controlled checker executable"
)]
fn historical_comparison_uses_the_anchor_workspace_member_directory() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(&fixture, "library", "1.0.0", "");
        fixture.write(
            "fixtures/library/Cargo.toml",
            "[package]\nname='library'\nversion='9.9.9'\nedition='2021'\n",
        );
        fixture.write(
            "fixtures/library/src/lib.rs",
            "pub fn unrelated_fixture() {}\n",
        );
        resolve_lock(&fixture);
        fixture.commit("release and excluded duplicate package");
        let anchor = fixture.sha("HEAD");
        fixture.write(
            "packages/library/src/lib.rs",
            "pub fn f() {}\npub fn changed() {}\n",
        );
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", &anchor, "--output"])
            .arg(&evidence)
            .env("CRP_FIXTURE_SCENARIO", "historical-compatible")
            .env("CRP_EXPECTED_PARENT", &anchor)
            .env("CRP_EXPECTED_PACKAGE", "library")
            .env("CRP_EXPECTED_BASELINE_SOURCE", "pub fn f()")
            .env("CRP_EXPECTED_BASELINE_VERSION", "1.0.0")
            .env("CRP_FIXTURE_CALLS", &calls)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            read_outcome(&evidence)
                .pointer("/packages/0/baseline_version")
                .unwrap(),
            "1.0.0"
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Validates historical exclusions without invoking the native checker"
)]
fn historical_anchor_exclusions_validate_without_creating_a_worktree() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(&fixture, "library", "1.0.0", "");
        resolve_lock(&fixture);
        fixture.commit("historical release");
        let anchor = fixture.sha("HEAD");
        fixture.write(
            "packages/library/src/lib.rs",
            "pub fn f() {}\npub fn changed() {}\n",
        );
        let output = TempDir::new().unwrap();
        for (label, version, completed) in
            [("matching", "1.0.0", true), ("mismatched", "1.0.1", false)]
        {
            let evidence = output.path().join(label);
            let calls = output.path().join(format!("{label}.calls"));
            let worktree_attempt = output.path().join(format!("{label}.worktree"));
            let mut command = checker_command();
            configure_git_shim(&mut command, output.path());
            let result = command
                .args(["check-compatibility", "--manifest-path"])
                .arg(fixture.manifest())
                .args(["--release-history", &anchor, "--output"])
                .arg(&evidence)
                .args([
                    "--exclude-comparison",
                    &format!("library@{version}=historical predecessor has no target"),
                ])
                .env("CRP_FIXTURE_SCENARIO", "identity-failure")
                .env("CRP_FIXTURE_CALLS", &calls)
                .env("CRP_PARENT_ADD_FAILURE", &worktree_attempt)
                .output()
                .unwrap();
            assert_eq!(result.status.success(), completed);
            assert!(!calls.exists());
            assert!(!worktree_attempt.exists());
            let outcome = read_outcome(&evidence);
            assert_eq!(outcome.get("completed").unwrap(), completed);
            if completed {
                assert_eq!(
                    outcome.pointer("/packages/0/not_compared_reason").unwrap(),
                    "explicit-exclusion"
                );
            } else {
                assert!(
                    String::from_utf8_lossy(&result.stderr).contains("selected baseline is 1.0.0")
                );
                assert_eq!(outcome.get("packages").unwrap(), &json!([]));
            }
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Admits every selected target before persisting an invalid-exclusion error"
)]
fn invalid_exclusion_preserves_other_valid_known_target_evidence() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        for name in ["excluded", "mismatched"] {
            write_package(&fixture, name, "1.0.0", "");
        }
        resolve_lock(&fixture);
        fixture.commit("released libraries");
        let anchor = fixture.sha("HEAD");
        for name in ["excluded", "mismatched"] {
            fixture.write(
                &format!("packages/{name}/src/lib.rs"),
                "pub fn pending_change() {}\n",
            );
        }
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", &anchor, "--output"])
            .arg(&evidence)
            .args([
                "--exclude-comparison",
                "excluded@1.0.0=reviewed missing predecessor contract",
                "--exclude-comparison",
                "mismatched@1.0.1=requested a different predecessor",
            ])
            .env("CRP_FIXTURE_SCENARIO", "identity-failure")
            .env("CRP_FIXTURE_CALLS", &calls)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(!calls.exists());
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), false);
        assert_eq!(
            outcome.get("packages").unwrap(),
            &json!([{
                "name":"excluded", "baseline_version":"1.0.0", "compared":false,
                "required_impact":null, "not_compared_reason":"explicit-exclusion",
                "exclusion_reason":"reviewed missing predecessor contract"
            }])
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Compares an anchored group member while recording an unanchored new member"
)]
fn group_changes_reach_a_new_package_without_creating_a_source_for_it() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        write_package(&fixture, "library", "1.0.0", "");
        fixture.commit("historical library");
        let anchor = fixture.sha("HEAD");
        write_package(&fixture, "new-library", "1.0.0", "");
        write_package(
            &fixture,
            "library",
            "1.0.0",
            "[dependencies]\nnew-library = { path = '../new-library', version = '=1.0.0' }\n",
        );
        resolve_lock(&fixture);
        fixture.git(&["add", "."]);
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let baselines = output.path().join("baselines");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", &anchor, "--output"])
            .arg(&evidence)
            .arg("--verbose")
            .env("CRP_FIXTURE_SCENARIO", "historical-compatible")
            .env("CRP_EXPECTED_PARENT", &anchor)
            .env("CRP_EXPECTED_PACKAGE", "library")
            .env("CRP_EXPECTED_BASELINE_SOURCE", "pub fn f()")
            .env("CRP_EXPECTED_BASELINE_VERSION", "1.0.0")
            .env(
                "CRP_FIXTURE_SOURCE",
                fixture.path().join("packages/library/src/lib.rs"),
            )
            .env("CRP_FIXTURE_CALLS", &calls)
            .env("CRP_FIXTURE_BASELINE_PATHS", &baselines)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let outcome = read_outcome(&evidence);
        let packages = outcome.get("packages").unwrap().as_array().unwrap();
        assert_eq!(
            packages.len(),
            2,
            "{packages:?}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let library = packages
            .iter()
            .find(|package| package.get("name").unwrap() == "library")
            .unwrap();
        assert_eq!(library.get("compared").unwrap(), true);
        let new = packages
            .iter()
            .find(|package| package.get("name").unwrap() == "new-library")
            .unwrap();
        assert_eq!(new.get("compared").unwrap(), false);
        assert_eq!(new.get("not_compared_reason").unwrap(), "no-baseline");
        assert_eq!(new.get("baseline_version").unwrap(), &Value::Null);
        assert_eq!(fs::read_to_string(&baselines).unwrap().lines().count(), 1);
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires distinct anchor worktrees and runs multiple checker comparisons"
)]
fn comparisons_share_worktrees_by_commit_and_keep_distinct_anchors_separate() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let fixture = Fixture::new("");
        for name in ["alpha", "beta", "gamma"] {
            write_package(&fixture, name, "1.0.0", "");
        }
        resolve_lock(&fixture);
        fixture.commit("initial releases");
        write_package(&fixture, "alpha", "1.1.0", "");
        resolve_lock(&fixture);
        fixture.commit("alpha release");
        let alpha_anchor = fixture.sha("HEAD");
        for name in ["beta", "gamma"] {
            write_package(&fixture, name, "1.1.0", "");
        }
        resolve_lock(&fixture);
        fixture.commit("beta and gamma release");
        let shared_anchor = fixture.sha("HEAD");
        for name in ["alpha", "beta", "gamma"] {
            fixture.write(
                &format!("packages/{name}/src/lib.rs"),
                "pub fn f() {}\npub fn changed() {}\n",
            );
        }
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let baselines = output.path().join("baselines");
        let lifecycle = output.path().join("lifecycle");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(fixture.manifest())
            .args(["--release-history", "HEAD", "--output"])
            .arg(&evidence)
            .env("CRP_FIXTURE_SCENARIO", "historical-compatible")
            .env("CRP_FIXTURE_CALLS", &calls)
            .env("CRP_FIXTURE_BASELINE_PATHS", &baselines)
            .env("CRP_FIXTURE_WORKTREE_LIFECYCLE", &lifecycle)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let records: BTreeMap<_, _> = fs::read_to_string(&baselines)
            .unwrap()
            .lines()
            .map(|line| {
                let mut fields = line.split('\t');
                let name = fields.next().unwrap();
                let commit = fields.next().unwrap();
                let registered = fields.next().unwrap();
                let supplied = fields.next().unwrap();
                (
                    name.to_owned(),
                    (
                        commit.to_owned(),
                        PathBuf::from(registered),
                        PathBuf::from(supplied),
                    ),
                )
            })
            .collect();
        let alpha = records.get("alpha").unwrap();
        let beta = records.get("beta").unwrap();
        let gamma = records.get("gamma").unwrap();
        assert_eq!(alpha.0, alpha_anchor);
        assert_eq!(beta.0, shared_anchor);
        assert_eq!(gamma.0, shared_anchor);
        assert_ne!(alpha.1, beta.1);
        assert_eq!(beta.1, gamma.1);
        assert_ne!(beta.2, gamma.2);
        for (_, root, _) in records.values() {
            assert!(!root.exists());
        }
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "version\ncanary\ncomparison\ncomparison\ncomparison\n"
        );
        assert_eq!(
            fixture
                .git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Uses real Git snapshots and a local checker protocol executable"
)]
fn anticipated_parent_final_api_is_the_child_baseline_without_registry_access() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, parent) = anticipated_parent();
        let output = TempDir::new().unwrap();
        let unchanged = output.path().join("unchanged");
        let unchanged_calls = output.path().join("unchanged.calls");
        let result = parent_check(&fixture, &history, &unchanged, &unchanged_calls)
            .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
            .env("CRP_EXPECTED_PARENT", &parent)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            read_outcome(&unchanged).get("packages").unwrap(),
            &json!([])
        );
        assert!(!unchanged_calls.exists());

        // The parent added this API only after its version-edit commit. The child removes it;
        // comparing against the published history alone would miss the parent's new contract.
        write_package(&fixture, "library", "1.1.1", "");
        fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
        resolve_lock(&fixture);
        fixture.commit("child removes anticipated parent API");
        let evidence = output.path().join("removed");
        let calls = output.path().join("removed.calls");
        let result = parent_check(&fixture, &history, &evidence, &calls)
            .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
            .env("CRP_EXPECTED_PARENT", &parent)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), true);
        assert_eq!(outcome.get("findings").unwrap(), true);
        let comparison = outcome
            .get("packages")
            .unwrap()
            .as_array()
            .unwrap()
            .first()
            .unwrap();
        assert_eq!(comparison.get("baseline_version").unwrap(), "1.1.0");
        assert_eq!(comparison.get("required_impact").unwrap(), "breaking");
        assert_eq!(comparison.get("compared").unwrap(), true);
        assert_eq!(
            fs::read_to_string(&calls).unwrap(),
            "version\ncanary\ncomparison\n"
        );
        assert_eq!(
            fixture
                .git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
        assert_eq!(fixture.sha("anticipated-parent"), parent);
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires an anticipated baseline and writes explicit exception evidence"
)]
fn added_library_can_explicitly_exclude_its_binary_only_parent_without_claiming_compatibility() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, _) = anticipated_parent();
        fixture.git(&["checkout", "anticipated-parent"]);
        fs::remove_file(fixture.path().join("packages/library/src/lib.rs")).unwrap();
        fixture.write("packages/library/src/main.rs", "fn main() {}\n");
        resolve_lock(&fixture);
        fixture.commit("binary-only anticipated parent");
        fixture.git(&["checkout", "-b", "library-child"]);
        write_package(&fixture, "library", "1.1.1", "");
        fixture.write("packages/library/src/lib.rs", "pub fn execute() {}\n");
        resolve_lock(&fixture);
        fixture.commit("child adds a public library alongside the binary");
        let output = TempDir::new().unwrap();
        let temporary = TempDir::new().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
        let mut id = String::new();
        for byte in digest.iter().take(8) {
            write!(id, "{byte:02x}").unwrap();
        }
        let cache = temporary.path().join(format!("crp-semver-{id}"));
        fs::write(&cache, "cache path is deliberately not a directory").unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let worktree_attempt = output.path().join("worktree-attempt");
        let mut command = parent_check(&fixture, &history, &evidence, &calls);
        configure_git_shim(&mut command, output.path());
        let result = command
            .args([
                "--exclude-comparison",
                "library@1.1.0=anticipated parent is binary-only",
            ])
            .env("TMPDIR", temporary.path())
            .env("TMP", temporary.path())
            .env("TEMP", temporary.path())
            .env("CRP_FIXTURE_SCENARIO", "identity-failure")
            .env("CRP_PARENT_ADD_FAILURE", &worktree_attempt)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), true);
        assert_eq!(outcome.get("findings").unwrap(), false);
        assert_eq!(
            outcome.get("packages").unwrap(),
            &json!([{
                "name":"library", "baseline_version":"1.1.0", "compared":false,
                "required_impact":null, "not_compared_reason":"explicit-exclusion",
                "exclusion_reason":"anticipated parent is binary-only"
            }])
        );
        assert!(!calls.exists());
        assert!(!worktree_attempt.exists());
        assert!(cache.is_file());
        assert_eq!(
            outcome.get("checker").unwrap(),
            "not invoked: exclusions requested for all selected comparisons"
        );
        assert!(
            String::from_utf8_lossy(&result.stdout)
                .contains("Explicit exclusions require semantic assessment")
        );
        let report: Value =
            serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap()).unwrap();
        assert_eq!(
            report.pointer("/packages/0/consumer_contract").unwrap(),
            true
        );
        assert_eq!(
            fixture
                .git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Compares a relocated member against its original parent workspace"
)]
fn anticipated_parent_baseline_uses_workspace_root_for_a_moved_member_manifest() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, parent) = anticipated_parent();
        fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
        let moved = fixture.path().join("packages").join("relocated");
        fs::rename(fixture.path().join("packages").join("library"), &moved).unwrap();
        fixture.commit("child moves member and removes parent API");
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let result = checker_command()
            .args(["check-compatibility", "--manifest-path"])
            .arg(moved.join("Cargo.toml"))
            .args([
                "--release-history",
                &history,
                "--merge-target",
                "anticipated-parent",
                "--output",
            ])
            .arg(&evidence)
            .arg("--deny-findings")
            .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
            .env("CRP_EXPECTED_PARENT", &parent)
            .env("CRP_FIXTURE_CALLS", &calls)
            .env("CRP_FIXTURE_SOURCE", moved.join("src").join("lib.rs"))
            .output()
            .unwrap();
        assert!(!result.status.success());
        let outcome = read_outcome(&evidence);
        assert_eq!(outcome.get("completed").unwrap(), true);
        assert_eq!(
            outcome.pointer("/packages/0/baseline_version").unwrap(),
            "1.1.0"
        );
        assert_eq!(
            outcome.pointer("/packages/0/required_impact").unwrap(),
            "breaking"
        );
        assert_eq!(
            fs::read_to_string(calls).unwrap(),
            "version\ncanary\ncomparison\n"
        );
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires selected source and baseline identities through the CLI"
)]
fn explicit_exclusions_cannot_select_unknown_packages_or_a_different_baseline() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, _) = anticipated_parent();
        fixture.write("packages/library/src/lib.rs", "pub fn changed() {}\n");
        let output = TempDir::new().unwrap();
        // A valid historical version is not the selected anticipated parent's final version.
        for (label, exclusion, diagnostic) in [
            (
                "unknown",
                "other@1.1.0=reviewed exception",
                "invalid comparison exclusion",
            ),
            (
                "wrong-version",
                "library@1.0.0=reviewed exception",
                "selected baseline is",
            ),
        ] {
            let evidence = output.path().join(label);
            let calls = output.path().join(format!("{label}.calls"));
            let result = parent_check(&fixture, &history, &evidence, &calls)
                .args(["--exclude-comparison", exclusion])
                .env("CRP_FIXTURE_SCENARIO", "identity-failure")
                .output()
                .unwrap();
            assert!(!result.status.success());
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains(diagnostic), "{stderr}");
            let identity = exclusion.split('=').next().unwrap();
            for part in identity.split('@') {
                assert!(stderr.contains(part), "{stderr}");
            }
            assert!(!calls.exists());
            if label == "wrong-version" {
                let outcome = read_outcome(&evidence);
                assert_eq!(outcome.get("completed").unwrap(), false);
                assert_eq!(outcome.get("packages").unwrap(), &json!([]));
            }
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Moves an anticipated ref after captured preparation and preview"
)]
fn moved_anticipated_parent_invalidates_captured_compatibility_before_checker() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, parent) = anticipated_parent();
        fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
        let output = TempDir::new().unwrap();
        let prepared = output.path().join("prepared");
        run(&RunInput::Prepare {
            output: prepared.clone(),
            release_history: Some(history.clone()),
            merge_target: Some("anticipated-parent".to_owned()),
            manifest_path: fixture.manifest(),
            verbose: false,
        })
        .unwrap();
        let proposal = output.path().join("proposal.json");
        fs::write(
            &proposal,
            r#"{"schema_version":8,"increments":[{"name":"library","bump":"major"}]}"#,
        )
        .unwrap();
        let preview = output.path().join("preview");
        run(&RunInput::Preview {
            plan: proposal,
            prepared: prepared.join("prepared.json"),
            output: preview.clone(),
            manifest_path: fixture.manifest(),
            verbose: false,
        })
        .unwrap();
        fixture.git(&[
            "update-ref",
            "refs/heads/anticipated-parent",
            &history,
            &parent,
        ]);
        for (option, artifact) in [
            ("--prepared", prepared.join("prepared.json")),
            ("--plan", preview.join("plan.json")),
        ] {
            let evidence = output.path().join(option);
            let calls = output.path().join(format!("{option}.calls"));
            let result = checker_command()
                .args(["check-compatibility", "--manifest-path"])
                .arg(fixture.manifest())
                .arg(option)
                .arg(artifact)
                .arg("--output")
                .arg(&evidence)
                .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
                .env("CRP_EXPECTED_PARENT", &parent)
                .env("CRP_FIXTURE_CALLS", &calls)
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert!(!calls.exists());
            assert!(!evidence.join("compatibility.json").exists());
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Checks Cargo's lock assertion with a real workspace and checker fixture"
)]
fn compatibility_admits_lock_resolution_without_installing_changes() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, parent) = anticipated_parent();
        fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
        let output = TempDir::new().unwrap();
        let lock = fixture.read("Cargo.lock");
        for missing in [false, true] {
            if missing {
                fs::remove_file(fixture.path().join("Cargo.lock")).unwrap();
            } else {
                fixture.write("Cargo.lock", &lock.replace("1.1.0", "1.0.0"));
            }
            let original = fs::read(fixture.path().join("Cargo.lock")).ok();
            let evidence = output.path().join(missing.to_string());
            let calls = output.path().join(format!("{missing}.calls"));
            let result = parent_check(&fixture, &history, &evidence, &calls)
                .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
                .env("CRP_EXPECTED_PARENT", &parent)
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert_eq!(fs::read(fixture.path().join("Cargo.lock")).ok(), original);
            assert_eq!(read_outcome(&evidence).get("completed").unwrap(), false);
            assert_eq!(fs::read_to_string(&calls).unwrap(), "version\ncanary\n");
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Acquires successive named parent revisions through independent commands"
)]
fn independent_compatibility_commands_admit_the_current_anticipated_parent() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, history, parent) = anticipated_parent();
        fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
        fixture.commit("child removes anticipated API");
        let output = TempDir::new().unwrap();
        let mut parent = parent;
        for changed in [false, true] {
            if changed {
                fixture.write(
                    "packages/library/src/lib.rs",
                    "pub fn existing() {}\npub fn parent_added() {}\npub fn more() {}\n",
                );
                fixture.commit("next anticipated source");
                parent = fixture.sha("HEAD");
                fixture.git(&["update-ref", "refs/heads/anticipated-parent", &parent]);
                fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
            }
            let evidence = output.path().join(changed.to_string());
            let calls = output.path().join(format!("{changed}.calls"));
            let result = parent_check(&fixture, &history, &evidence, &calls)
                .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
                .env("CRP_EXPECTED_PARENT", &parent)
                .output()
                .unwrap();
            assert!(!result.status.success());
            let outcome = read_outcome(&evidence);
            assert_eq!(outcome.get("completed").unwrap(), true);
            let invocations = fs::read_to_string(&calls).unwrap();
            assert_eq!(invocations, "version\ncanary\ncomparison\n");
            assert_eq!(outcome.get("findings").unwrap(), true);
            let report: Value =
                serde_json::from_slice(&fs::read(evidence.join("report.json")).unwrap()).unwrap();
            assert_eq!(report.get("merge_target").unwrap(), &parent);
            assert_eq!(
                fixture
                    .git(&["worktree", "list", "--porcelain"])
                    .matches("worktree ")
                    .count(),
                1
            );
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Runs parent comparison failures and owned Git worktree cleanup"
)]
fn anticipated_parent_comparison_and_cleanup_failures_remain_explicit() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        // The checker consumes the nested Cargo workspace, but cleanup owns its enclosing
        // registered Git worktree. Those paths must not be conflated.
        let (fixture, history, parent) = anticipated_parent_in("nested-workspace/");
        fixture.write(
            "nested-workspace/packages/library/src/lib.rs",
            "pub fn existing() {}\n",
        );
        fixture.commit("child removes anticipated API");
        let output = TempDir::new().unwrap();
        #[cfg(windows)]
        let temporary = tempfile::Builder::new()
            .prefix("compatibility temporary alias ")
            .tempdir()
            .unwrap();
        #[cfg(windows)]
        let short_temporary = windows_short_directory(temporary.path());
        for scenario in [
            "parent-comparison-failure",
            "parent-comparison-and-cleanup-failure",
        ] {
            let evidence = output.path().join(scenario);
            let calls = output.path().join(format!("{scenario}.calls"));
            let baseline = output.path().join(format!("{scenario}.baseline"));
            let mut command = parent_check(&fixture, &history, &evidence, &calls);
            #[cfg(windows)]
            if let Some(path) = &short_temporary {
                // Only this child uses the alias; parallel tests retain their own environment.
                command.env("TEMP", path).env("TMP", path);
            }
            let result = command
                .env("CRP_FIXTURE_SCENARIO", scenario)
                .env("CRP_EXPECTED_PARENT", &parent)
                .env("CRP_FIXTURE_BASELINE_PATH", &baseline)
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert_eq!(read_outcome(&evidence).get("completed").unwrap(), false);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains("cargo-semver-checks failed"));
            if scenario == "parent-comparison-and-cleanup-failure" {
                assert!(stderr.contains("source cleanup also failed"));
                assert!(stderr.contains("comparison failure canary"));
                // The checker captured Git's registered root while it existed. TempDir cleanup
                // removes the source even when Git refuses removal of a locked registration.
                let registered = PathBuf::from(fs::read_to_string(&baseline).unwrap());
                let supplied =
                    PathBuf::from(fs::read_to_string(baseline.with_extension("supplied")).unwrap());
                assert!(!registered.exists());
                assert!(!registered.parent().unwrap().exists());
                fixture.git(&["worktree", "unlock", registered.to_str().unwrap()]);
                fixture.git(&["worktree", "prune"]);
                let supplied: PathBuf = supplied.components().collect();
                assert_eq!(
                    supplied,
                    registered.join("nested-workspace").join("packages/library")
                );
            }
            assert_eq!(
                fixture
                    .git(&["worktree", "list", "--porcelain"])
                    .matches("worktree ")
                    .count(),
                1
            );
        }
    });
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Injects a failed native Git result after worktree registration"
)]
fn failed_parent_worktree_add_still_cleans_its_registered_source() {
    testing::with_watchdog_timeout(CHECKER_WATCHDOG, || {
        let (fixture, release_history, parent) = anticipated_parent();
        fixture.write("packages/library/src/lib.rs", "pub fn existing() {}\n");
        fixture.commit("child removes anticipated API");
        let output = TempDir::new().unwrap();
        let evidence = output.path().join("evidence");
        let calls = output.path().join("calls");
        let marker = output.path().join("partial-add");
        let mut command = parent_check(&fixture, &release_history, &evidence, &calls);
        configure_git_shim(&mut command, output.path());
        let result = command
            .env("CRP_FIXTURE_SCENARIO", "anticipated-parent")
            .env("CRP_EXPECTED_PARENT", &parent)
            .env("CRP_PARENT_ADD_FAILURE", &marker)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(marker.is_file());
        assert!(marker.with_extension("removed").is_file());
        assert_eq!(fs::read_to_string(calls).unwrap(), "version\ncanary\n");
        assert_eq!(read_outcome(&evidence).get("completed").unwrap(), false);
        assert!(String::from_utf8_lossy(&result.stderr).contains("partial-add failure canary"));
        assert_eq!(
            fixture
                .git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1,
        );
    });
}

pub(crate) fn anticipated_parent() -> (Fixture, String, String) {
    anticipated_parent_in("")
}

fn anticipated_parent_in(prefix: &str) -> (Fixture, String, String) {
    let fixture = Fixture::with_workspace_manifest(
        &format!("{prefix}Cargo.toml"),
        "[workspace]\nmembers = ['packages/*']\nresolver = '2'\n",
    );
    let manifest = format!("{prefix}packages/library/Cargo.toml");
    let source = format!("{prefix}packages/library/src/lib.rs");
    fixture.write(
        &manifest,
        "[package]\nname = 'library'\nversion = '1.0.0'\nedition = '2021'\n",
    );
    fixture.write(&source, "pub fn existing() {}\n");
    fixture.commit("published history without parent API");
    let history = fixture.sha("HEAD");
    fixture.git(&["checkout", "-b", "anticipated-parent"]);
    fixture.write(
        &manifest,
        "[package]\nname = 'library'\nversion = '1.1.0'\nedition = '2021'\n",
    );
    fixture.commit("parent version edit");
    fixture.write(&source, "pub fn existing() {}\npub fn parent_added() {}\n");
    resolve_lock(&fixture);
    fixture.commit("parent final API");
    let parent = fixture.sha("HEAD");
    fixture.git(&["checkout", "-b", "child"]);
    (fixture, history, parent)
}

fn resolve_lock(fixture: &Fixture) {
    let resolved = Command::new("cargo")
        .args(["generate-lockfile", "--offline", "--manifest-path"])
        .arg(fixture.manifest())
        .output()
        .unwrap();
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
}

fn parent_check(fixture: &Fixture, history: &str, evidence: &Path, calls: &Path) -> Command {
    let mut command = checker_command();
    command
        .args(["check-compatibility", "--manifest-path"])
        .arg(fixture.manifest())
        .args([
            "--release-history",
            history,
            "--merge-target",
            "anticipated-parent",
            "--output",
        ])
        .arg(evidence)
        .arg("--deny-findings")
        .env(
            "CRP_FIXTURE_SOURCE",
            fixture
                .manifest()
                .parent()
                .unwrap()
                .join("packages/library/src/lib.rs"),
        )
        .env("CRP_EXPECTED_PACKAGE", "library")
        .env("CRP_FIXTURE_CALLS", calls);
    command
}

#[cfg(windows)]
fn windows_short_directory(path: &Path) -> Option<PathBuf> {
    // Probe the actual filesystem's short-name support using the existing fixture approach.
    // No volume setting, global environment or case-sensitivity assumption is changed.
    let script = path.join("short-path.ps1");
    fs::write(
        &script,
        "# Returns the actual short-name spelling for this fixture's owned temporary directory.\n\
         param([string] $Path)\n\
         Set-StrictMode -Version Latest\n\
         $ErrorActionPreference = 'Stop'\n\
         $PSNativeCommandUseErrorActionPreference = $true\n\
         $filesystem = New-Object -ComObject Scripting.FileSystemObject\n\
         $filesystem.GetFolder($Path).ShortPath\n",
    )
    .unwrap();
    let output = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(&script)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let short = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    assert_eq!(
        fs::canonicalize(&short).unwrap(),
        fs::canonicalize(path).unwrap()
    );
    if short == path {
        eprintln!("The fixture filesystem exposes no distinct short directory name.");
        None
    } else {
        Some(short)
    }
}

fn private_library() -> Fixture {
    let fixture = Fixture::new("");
    write_package(
        &fixture,
        "library",
        "1.0.0",
        "[package.metadata.release-plan]\nprivate-api = true\n",
    );
    fixture.commit("released implementation");
    fixture
}

pub(crate) fn read_outcome(output: &Path) -> Value {
    let outcome: Value =
        serde_json::from_slice(&fs::read(output.join("compatibility.json")).unwrap()).unwrap();
    assert_eq!(outcome.get("schema_version").unwrap(), 4);
    outcome
}

fn configure_git_shim(command: &mut Command, output: &Path) {
    let tools = output.join("git-shim");
    fs::create_dir_all(&tools).unwrap();
    let real_git = env::split_paths(&env::var_os("PATH").unwrap())
        .map(|directory| directory.join(format!("git{EXE_SUFFIX}")))
        .find(|candidate| candidate.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    fs::copy(
        CHECKER
            .path()
            .join(format!("cargo-semver-checks{EXE_SUFFIX}")),
        tools.join(format!("git{EXE_SUFFIX}")),
    )
    .unwrap();
    let path = env::join_paths(
        [tools, CHECKER.path().to_path_buf()]
            .into_iter()
            .chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    command.env("PATH", path).env("CRP_REAL_GIT", real_git);
}

pub(crate) fn checker_command() -> Command {
    let path = env::join_paths(
        iter::once(CHECKER.path().to_path_buf())
            .chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-release-plan"));
    command.env("PATH", path);
    command
}

/// A Cargo subcommand fixture supplies deterministic failures or parent-source API evidence.
///
/// It exercises the actual process arguments, environment and canary files. Comparison
/// decisions over acquired checker output remain in the implementation's unit tests.
static CHECKER: LazyLock<TempDir> = LazyLock::new(|| {
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("checker.rs");
    fs::write(&source, r#"
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process;

fn git() -> process::Command {
    let mut command = process::Command::new("git");
    command.args(["-c", "user.name=Compatibility Fixture", "-c", "user.email=compatibility@example.invalid",
        "-c", "commit.gpgsign=false", "-c", "gc.auto=0"]);
    command
}

fn main() {
    let os_args: Vec<_> = env::args_os().collect();
    if Path::new(&os_args[0]).file_stem().is_some_and(|name| name == "git") {
        // Forward actual Git output while exposing partial worktree-creation failures.
        let status = process::Command::new(env::var_os("CRP_REAL_GIT").unwrap())
            .args(&os_args[1..]).status().unwrap();
        if status.success() {
            if let Some(marker) = env::var_os("CRP_PARENT_ADD_FAILURE") {
                if os_args.windows(2).any(|pair| pair[0] == "worktree" && pair[1] == "add") {
                    fs::write(&marker, "registered").unwrap();
                    eprintln!("partial-add failure canary");
                    process::exit(1);
                }
                if os_args.windows(2).any(|pair| pair[0] == "worktree" && pair[1] == "remove") {
                    fs::write(Path::new(&marker).with_extension("removed"), "removed").unwrap();
                }
            }
        }
        process::exit(status.code().unwrap_or(1));
    }
    let args: Vec<_> = env::args().collect();
    if env::var_os("CRP_FIXTURE_PROBE").is_some() {
        println!("cargo-semver-checks 0.50.0 (fixture)");
        return;
    }
    for name in ["GH_TOKEN", "GITHUB_TOKEN", "GIT_TOKEN", "INPUT_TOKEN", "DEFAULT_GITHUB_TOKEN",
        "CARGO_REGISTRY_TOKEN", "CARGO_REGISTRIES_CRATES_IO_TOKEN", "CARGO_REGISTRIES_PRIVATE_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"] {
        assert!(env::var_os(name).is_none());
    }
    assert_eq!(env::var("CARGO_TERM_COLOR").unwrap(), "never");
    assert!(Path::new(&env::var_os("CARGO_TARGET_DIR").unwrap()).is_dir());
    let scenario = env::var("CRP_FIXTURE_SCENARIO").unwrap();
    if let Some(expected) = env::var_os("CRP_FIXTURE_EXPECT_INDEX") {
        assert_eq!(env::var_os("CARGO_REGISTRIES_PRIVATE_INDEX"), Some(expected));
    }
    let mut calls = OpenOptions::new().create(true).append(true)
        .open(env::var_os("CRP_FIXTURE_CALLS").unwrap()).unwrap();
    if args.iter().any(|arg| arg == "--version") {
        writeln!(calls, "version").unwrap();
        if scenario == "identity-failure" {
            process::exit(1);
        }
        println!("cargo-semver-checks 0.50.0 (fixture)");
        return;
    }
    let value = |option| args.windows(2).find(|pair| pair[0] == option).unwrap()[1].clone();
    let manifest = value("--manifest-path");
    let baseline = value("--baseline-root");
    if args.iter().any(|arg| arg == "-p") {
        writeln!(calls, "comparison").unwrap();
        if let Some(expected) = env::var_os("CRP_EXPECTED_MANIFEST") {
            assert_eq!(fs::canonicalize(&manifest).unwrap(), fs::canonicalize(expected).unwrap());
        }
        let package = value("-p");
        if let Some(expected) = env::var("CRP_EXPECTED_PACKAGE").ok() {
            assert_eq!(package, expected);
        }
        assert!(!args.iter().any(|arg| arg == "--baseline-version"));
        assert!(args.iter().any(|arg| arg == "--all-features"));
        let parent = git().args(["-C", &baseline, "rev-parse", "HEAD"]).output().unwrap();
        assert!(parent.status.success());
        let parent = String::from_utf8(parent.stdout).unwrap();
        if let Ok(expected) = env::var("CRP_EXPECTED_PARENT") {
            assert_eq!(parent.trim(), expected);
        }
        if let Some(record) = env::var_os("CRP_FIXTURE_BASELINE_PATHS") {
            let mut record = OpenOptions::new().create(true).append(true).open(record).unwrap();
            let root = git().args(["-C", &baseline, "rev-parse", "--show-toplevel"]).output().unwrap();
            assert!(root.status.success());
            let root = String::from_utf8(root.stdout).unwrap();
            let root = root.trim();
            writeln!(
                record,
                "{package}\t{}\t{root}\t{baseline}",
                parent.trim()
            ).unwrap();
        }
        if let Some(lifecycle) = env::var_os("CRP_FIXTURE_WORKTREE_LIFECYCLE") {
            let root = git().args(["-C", &baseline, "rev-parse", "--show-toplevel"]).output().unwrap();
            assert!(root.status.success());
            let root = String::from_utf8(root.stdout).unwrap();
            let root = root.trim().to_owned();
            if let Ok(previous) = fs::read_to_string(&lifecycle) {
                let previous = previous.trim();
                if previous == root {
                    assert!(Path::new(previous).exists());
                } else {
                    assert!(!Path::new(previous).exists());
                }
            }
            fs::write(lifecycle, root).unwrap();
        }
        if env::var_os("CRP_EXPECTED_PARENT").is_some()
            || env::var_os("CRP_EXPECTED_BASELINE_SOURCE").is_some()
            || env::var_os("CRP_EXPECTED_BASELINE_VERSION").is_some()
        {
            let expected_source =
                env::var("CRP_EXPECTED_BASELINE_SOURCE").unwrap_or_else(|_| "pub fn parent_added()".to_owned());
            let parent_source =
                fs::read_to_string(Path::new(&baseline).join("src/lib.rs")).unwrap();
            assert!(parent_source.contains(&expected_source));
            let expected_version =
                env::var("CRP_EXPECTED_BASELINE_VERSION").unwrap_or_else(|_| "1.1.0".to_owned());
            let parent_manifest =
                fs::read_to_string(Path::new(&baseline).join("Cargo.toml")).unwrap();
            assert!(parent_manifest.contains(&expected_version));
        }
        if let Some(current_source) = env::var_os("CRP_FIXTURE_SOURCE") {
            let current = fs::read_to_string(current_source).unwrap();
            assert_eq!(current.contains("pub fn parent_added()"), env::var_os("CRP_EXPECT_UNCHANGED_FACADE").is_some());
        }
        if scenario == "parent-comparison-and-cleanup-failure" {
            let root = git().args(["-C", &baseline, "rev-parse", "--show-toplevel"]).output().unwrap();
            assert!(root.status.success());
            let root = String::from_utf8(root.stdout).unwrap();
            let root = root.trim();
            let record = env::var_os("CRP_FIXTURE_BASELINE_PATH").unwrap();
            fs::write(&record, root).unwrap();
            fs::write(Path::new(&record).with_extension("supplied"), &baseline).unwrap();
            let status = git()
                .args(["-C", root, "worktree", "lock", "--reason", "cleanup fixture", root])
                .status().unwrap();
            assert!(status.success());
        }
        if scenario.starts_with("parent-comparison-") {
            eprintln!("comparison failure canary");
            process::exit(1);
        }
        if scenario == "parent-compatible"
            || scenario == "parent-macro-compatible"
            || scenario == "historical-compatible"
        {
            println!("Summary no semver update required");
            return;
        }
        println!("Summary semver requires new major version");
        process::exit(100);
    }
    assert_eq!(Path::new(&manifest).parent().unwrap(), Path::new(&baseline));
    assert!(Path::new(&manifest).is_file());
    assert!(Path::new(&baseline).join("lib.rs").is_file());
    assert!(args.iter().any(|arg| arg == "--all-features"));
    writeln!(calls, "canary").unwrap();
    if scenario == "anticipated-parent"
        || scenario.starts_with("parent-")
        || scenario.starts_with("historical-")
    {
        println!("Summary no semver update required");
        return;
    }
    println!("canary stdout");
    eprintln!("canary stderr");
    process::exit(1);
}
"#).unwrap();
    let result = Command::new("rustc")
        .arg("--edition=2024")
        .arg(&source)
        .arg("-o")
        .arg(
            directory
                .path()
                .join(format!("cargo-semver-checks{EXE_SUFFIX}")),
        )
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let path = env::join_paths(
        iter::once(directory.path().to_path_buf())
            .chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let result = Command::new(
        directory
            .path()
            .join(format!("cargo-semver-checks{EXE_SUFFIX}")),
    )
    .arg("--version")
    .env("PATH", path)
    .env("CRP_FIXTURE_PROBE", "1")
    .output()
    .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        "cargo-semver-checks 0.50.0 (fixture)"
    );
    directory
});

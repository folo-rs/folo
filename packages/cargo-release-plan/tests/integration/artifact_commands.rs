//! Artifact commands work outside a checkout without Cargo, Git, or registry access.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use cargo_release_plan::{RunInput, RunOutcome, run};
use serde_json::{Value, json};
use tempfile::tempdir;

#[test]
#[cfg_attr(
    miri,
    ignore = "reads report files and directories on the real filesystem"
)]
fn reads_file_or_directory_and_rejects_unsupported_schema() {
    let directory = tempdir().unwrap();
    write_report(directory.path());
    let path = directory.path().join("report.json");
    for report in [&path, directory.path()] {
        let RunOutcome::ArtifactQuery { message } = run(&RunInput::AnalysisOrder {
            report: report.to_path_buf(),
            verbose: false,
        })
        .unwrap() else {
            panic!("analysis order returns a query");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&message).unwrap(),
            json!([{"order": 1, "packages": ["api"], "cyclic": false}])
        );
    }
    let mut report: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let schema = report.get("schema_version").unwrap().as_u64().unwrap();
    // Header rejection does not require a body from the unsupported protocol.
    report = json!({"schema_version": schema + 1});
    fs::write(&path, report.to_string()).unwrap();
    run(&RunInput::AnalysisOrder {
        report: path.clone(),
        verbose: false,
    })
    .unwrap_err();
    fs::remove_file(&path).unwrap();
    run(&RunInput::AnalysisOrder {
        report: path,
        verbose: false,
    })
    .unwrap_err();
}

#[test]
#[cfg_attr(
    miri,
    ignore = "executes proposal generation against report state combinations"
)]
fn pending_reports_require_version_increases_but_not_extra_decisions() {
    let directory = tempdir().unwrap();
    write_report(directory.path());
    let path = directory.path().join("report.json");
    let mut report: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    *report.pointer_mut("/packages/0/status").unwrap() = json!("pending-release");
    fs::write(
        directory.path().join("decisions.json"),
        r#"{"schema_version":2,"changes":[]}"#,
    )
    .unwrap();
    for (version, accepted) in [("1.0.0", false), ("0.9.0", false), ("1.0.1", true)] {
        *report.pointer_mut("/packages/0/declared_version").unwrap() = json!(version);
        fs::write(&path, report.to_string()).unwrap();
        let output_path = directory.path().join("proposal.json");
        fs::write(&output_path, "stale").unwrap();
        let output = command(
            directory.path(),
            &[
                "propose",
                "--report",
                "report.json",
                "--decisions",
                "decisions.json",
                "--out",
                "proposal.json",
            ],
        );
        assert_eq!(output.status.success(), accepted);
        if accepted {
            let plan: Value = serde_json::from_slice(&fs::read(output_path).unwrap()).unwrap();
            assert_eq!(plan.get("increments").unwrap(), &json!([]));
        } else {
            assert_eq!(output.stdout, Vec::<u8>::new());
            assert!(!output_path.exists());
        }
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "executes artifact commands on inconsistent report identities"
)]
fn dangling_workspace_dependencies_fail_every_report_consumer() {
    let directory = tempdir().unwrap();
    write_report(directory.path());
    let path = directory.path().join("report.json");
    let mut report: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    *report.pointer_mut("/packages/0/dependencies").unwrap() = json!([
        {"name": "missing", "req": "1.0.0", "exact_pin": false}
    ]);
    fs::write(&path, report.to_string()).unwrap();
    for subcommand in ["analysis-order", "semver-targets"] {
        let output = command(directory.path(), &[subcommand, "--report", "report.json"]);
        assert!(!output.status.success());
        assert_eq!(output.stdout, Vec::<u8>::new());
    }
    fs::write(
        directory.path().join("decisions.json"),
        r#"{"schema_version":2,"changes":[]}"#,
    )
    .unwrap();
    let output_path = directory.path().join("proposal.json");
    fs::write(&output_path, "stale proposal").unwrap();
    let output = command(
        directory.path(),
        &[
            "propose",
            "--report",
            "report.json",
            "--decisions",
            "decisions.json",
            "--out",
            "proposal.json",
        ],
    );
    assert!(!output.status.success());
    assert_eq!(output.stdout, Vec::<u8>::new());
    assert!(!output_path.exists());
}

fn command(directory: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-release-plan"))
        .args(args)
        .current_dir(directory)
        // No subprocess tool can be resolved; the report is the complete planning input.
        .env("PATH", "")
        .output()
        .unwrap()
}

fn write_report(directory: &Path) {
    fs::write(
        directory.join("report.json"),
        json!({
            "schema_version": 8, "head": "captured", "release_history": "released",
            "packages": [{
                "name": "api", "declared_version": "1.0.0", "status": "needs-increment",
                "anchor": {"commit": "anchor", "version": "1.0.0"},
                "changed": [{"source": "package", "path": "src/lib.rs", "change": "modified"}],
                "stat": {"files": 1, "insertions": 1, "deletions": 1},
                "dependencies": [], "public_origins": [], "dependents": [],
                "consumer_contract": true, "proc_macro": false
            }],
            "non_publishable_packages": [], "groups": {}
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
#[cfg_attr(
    miri,
    ignore = "executes the native binary against filesystem artifacts"
)]
fn queries_emit_only_json_to_stdout_without_workspace_discovery() {
    let directory = tempdir().unwrap();
    write_report(directory.path());
    let before = fs::read(directory.path().join("report.json")).unwrap();
    for (subcommand, expected) in [
        (
            "analysis-order",
            json!([{"order": 1, "packages": ["api"], "cyclic": false}]),
        ),
        ("semver-targets", json!(["api"])),
    ] {
        let output = command(
            directory.path(),
            &[subcommand, "--report", ".", "--verbose"],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
        assert_ne!(output.stderr, Vec::<u8>::new());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        assert_eq!(
            fs::read(directory.path().join("report.json")).unwrap(),
            before
        );
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "executes the native binary against filesystem artifacts"
)]
fn proposal_writes_a_usable_plan_without_workspace_discovery() {
    let directory = tempdir().unwrap();
    write_report(directory.path());
    fs::write(
        directory.path().join("decisions.json"),
        json!({
            "schema_version": 2, "changes": [{"name": "api", "impact": "nonbreaking"}]
        })
        .to_string(),
    )
    .unwrap();
    let output = command(
        directory.path(),
        &[
            "propose",
            "--report",
            "report.json",
            "--decisions",
            "decisions.json",
            "--out",
            "proposal.json",
            "--verbose",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value =
        serde_json::from_slice(&fs::read(directory.path().join("proposal.json")).unwrap()).unwrap();
    assert_eq!(plan.get("schema_version").unwrap(), 8);
    assert_eq!(plan.get("increments").unwrap().as_array().unwrap().len(), 1);
    assert_eq!(plan.pointer("/increments/0/name").unwrap(), "api");
    assert!(plan.get("resolved").is_none());
    assert_ne!(output.stdout, Vec::<u8>::new());
    assert_ne!(output.stderr, Vec::<u8>::new());
}

#[test]
#[cfg_attr(
    miri,
    ignore = "executes the native binary against malformed artifacts"
)]
fn incompatible_artifacts_fail_without_success_output() {
    let directory = tempdir().unwrap();
    fs::write(
        directory.path().join("report.json"),
        r#"{"schema_version":3}"#,
    )
    .unwrap();
    for subcommand in ["analysis-order", "semver-targets"] {
        let output = command(directory.path(), &[subcommand, "--report", "report.json"]);
        assert!(!output.status.success());
        assert_eq!(output.stdout, Vec::<u8>::new());
        assert_ne!(output.stderr, Vec::<u8>::new());
    }
}

#[test]
#[cfg_attr(miri, ignore = "executes artifact commands against BOM-prefixed files")]
fn utf8_bom_does_not_change_report_commands_or_path_forms() {
    let directory = tempdir().unwrap();
    write_report(directory.path());
    fs::write(
        directory.path().join("decisions.json"),
        json!({
            "schema_version": 2, "changes": [{"name": "api", "impact": "patch"}]
        })
        .to_string(),
    )
    .unwrap();
    let path = directory.path().join("report.json");
    let report = fs::read_to_string(&path).unwrap();
    let mut expected = Vec::new();
    for bom in ["", "\u{feff}"] {
        fs::write(&path, format!("{bom}{report}")).unwrap();
        let mut outcomes = Vec::new();
        for input in ["report.json", "."] {
            for subcommand in ["analysis-order", "semver-targets"] {
                let output = command(directory.path(), &[subcommand, "--report", input]);
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                outcomes.push(serde_json::from_slice::<Value>(&output.stdout).unwrap());
            }
            let output = command(
                directory.path(),
                &[
                    "propose",
                    "--report",
                    input,
                    "--decisions",
                    "decisions.json",
                    "--out",
                    "proposal.json",
                ],
            );
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            outcomes.push(
                serde_json::from_slice::<Value>(
                    &fs::read(directory.path().join("proposal.json")).unwrap(),
                )
                .unwrap(),
            );
        }
        if bom.is_empty() {
            expected = outcomes;
        } else {
            assert_eq!(outcomes, expected);
        }
    }
}

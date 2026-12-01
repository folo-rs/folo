//! In-process reconciliation decisions over acquired forge and source observations.

use std::cell::{Cell, RefCell};
use std::slice;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::*;
use crate::publication::binaries::model::Asset;
use crate::publication::github::candidate::tests::candidate;
use crate::publication::github::client::{Release, WriteRetry};
use crate::publication::github::outcome::tests::record;

/// Records forge calls and injects transient creation failures without network access.
#[derive(Default)]
struct FakeForge {
    tags: RefCell<BTreeMap<String, String>>,
    calls: RefCell<Vec<String>>,
    release_sources: RefCell<Vec<String>>,
    failures: Cell<usize>,
    release_exists: bool,
    created_source: Option<String>,
    hide_created_tag: bool,
    fail_tag_read: bool,
    retry_writes: Option<Duration>,
    minimum_before_tag: Option<Duration>,
    assets: Vec<Value>,
}

impl Forge for FakeForge {
    fn tag(&self, tag: &str) -> Result<Option<String>, AppError> {
        if let Some(minimum) = self.minimum_before_tag {
            assert_eq!(*RECORDED_PAUSES.lock().unwrap(), [minimum]);
        }
        self.calls.borrow_mut().push(format!("tag:{tag}"));
        if self.fail_tag_read {
            return Err(FakeTagReadFailure::new().into());
        }
        Ok(self.tags.borrow().get(tag).cloned())
    }

    fn create_tag(&self, tag: &str, source: &str) -> Result<(), AppError> {
        self.calls.borrow_mut().push(format!("create:{tag}"));
        if self.failures.get() > 0 {
            self.failures
                .set(self.failures.get().checked_sub(1).unwrap());
            return Err(FakeFailure::new().into());
        }
        if self.hide_created_tag {
            return Ok(());
        }
        self.tags.borrow_mut().insert(
            tag.to_owned(),
            self.created_source.as_deref().unwrap_or(source).to_owned(),
        );
        Ok(())
    }

    fn write_retry(&self, error: &AppError) -> WriteRetry {
        if error.find_source::<FakeFailure>().is_some() {
            self.retry_writes.map_or(WriteRetry::None, WriteRetry::Wait)
        } else {
            WriteRetry::None
        }
    }

    fn ensure_release(
        &self,
        tag: &str,
        version: &str,
        source: &str,
        dry_run: bool,
    ) -> Result<Option<Release>, AppError> {
        self.calls.borrow_mut().push(format!("release:{tag}"));
        self.release_sources.borrow_mut().push(source.to_owned());
        if dry_run && !self.release_exists {
            return Ok(None);
        }
        Ok(Some(Release::parse(
            json!({"id":1,"tag_name":tag,"draft":false,"prerelease":false}),
            tag,
            version,
        )?))
    }

    fn assets(&self, _release: &Release) -> Result<Vec<Asset>, AppError> {
        self.calls.borrow_mut().push("assets".to_owned());
        Ok(self
            .assets
            .iter()
            .map(|asset| serde_json::from_value(asset.clone()).unwrap())
            .collect())
    }
}

#[ohno::error]
#[display("GitHub POST returned a permanent status and its body was incomplete")]
struct FakeFailure;

#[ohno::error]
struct FakeTagReadFailure;

static RECORDED_PAUSES: Mutex<Vec<Duration>> = Mutex::new(Vec::new());

fn record_pause(delay: Duration) {
    RECORDED_PAUSES.lock().unwrap().push(delay);
}

#[test]
fn competing_tag_creation_does_not_authorize_release_or_binary_publication() {
    let publication = publication();
    let forge = FakeForge {
        created_source: Some("c".repeat(40)),
        ..FakeForge::default()
    };
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || Ok(candidate("1.0.0", true)),
        retry_pause: |_| {},
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new(
            "1.2.3",
            false,
            std::sync::Arc::new(crp_diag::Discard),
        ),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        forge.tag(&result.tag).unwrap(),
        &mut result,
    )
    .unwrap_err();
    assert_eq!(result.source, Some("c".repeat(40)));
    assert!(result.recovery_source.is_none());
    assert!(work.batches.is_empty());
    assert_eq!(
        forge.tags.borrow().get("tool-v1.0.0"),
        Some(&"c".repeat(40))
    );
    assert_eq!(
        *forge.calls.borrow(),
        ["tag:tool-v1.0.0", "create:tool-v1.0.0", "tag:tool-v1.0.0"]
    );
}

#[test]
fn failed_tag_creation_and_failed_confirmation_keep_both_causes() {
    let publication = publication();
    let forge = FakeForge {
        failures: Cell::new(1),
        fail_tag_read: true,
        ..FakeForge::default()
    };
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || Ok(candidate("1.0.0", true)),
        retry_pause: |_| panic!("an unavailable confirmation must not retry blindly"),
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new(
            "1.0.0",
            false,
            std::sync::Arc::new(crp_diag::Discard),
        ),
    };
    let error = work
        .package(
            publication.publication.packages.first().unwrap(),
            None,
            &mut record(GithubState::Pending),
        )
        .unwrap_err();
    assert!(error.find_source::<FakeFailure>().is_some());
    assert!(
        error
            .find_source::<TagConfirmationFailed>()
            .unwrap()
            .confirmation
            .find_source::<FakeTagReadFailure>()
            .is_some()
    );
}

#[test]
fn tag_replay_observes_the_server_minimum_before_confirmation() {
    RECORDED_PAUSES.lock().unwrap().clear();
    let publication = publication();
    let forge = FakeForge {
        failures: Cell::new(1),
        retry_writes: Some(Duration::from_secs(30)),
        minimum_before_tag: Some(Duration::from_secs(30)),
        ..FakeForge::default()
    };
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || Ok(candidate("1.0.0", true)),
        retry_pause: record_pause,
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new("1.2.3", true, std::sync::Arc::new(crp_diag::Discard)),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        None,
        &mut result,
    )
    .unwrap();
    assert_eq!(*RECORDED_PAUSES.lock().unwrap(), [Duration::from_secs(30)]);
    assert_eq!(
        forge.calls.borrow().as_slice(),
        [
            "create:tool-v1.0.0",
            "tag:tool-v1.0.0",
            "create:tool-v1.0.0",
            "tag:tool-v1.0.0",
            "release:tool-v1.0.0",
            "assets",
        ]
    );
}

#[test]
fn permanent_post_with_truncated_body_is_not_replayed() {
    let publication = publication();
    let forge = FakeForge {
        failures: Cell::new(1),
        ..FakeForge::default()
    };
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || Ok(candidate("1.0.0", true)),
        retry_pause: |_| panic!("a semantic write failure must not be retried"),
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new("1.2.3", true, std::sync::Arc::new(crp_diag::Discard)),
    };
    let mut result = record(GithubState::Pending);
    let error = work
        .package(
            publication.publication.packages.first().unwrap(),
            None,
            &mut result,
        )
        .unwrap_err();
    assert!(error.find_source::<FakeFailure>().is_some());
    assert_eq!(
        forge.calls.borrow().as_slice(),
        ["create:tool-v1.0.0", "tag:tool-v1.0.0"]
    );
}

fn publication() -> PublicationManifest {
    PublicationManifest::new(
        serde_json::from_value(json!({
            "schema_version":1,"tool_version":"1.0.0","source":"a".repeat(40),
            "workspace_manifest":"Cargo.toml","config_path":".cargo/release_plan.toml",
            "configuration":{"schema-version":1,"repository":"example/tool","release-branch":"main",
                "targets":["x86_64-unknown-linux-gnu"]},
            "packages":[{"name":"tool","version":"1.0.0","manifest":"Cargo.toml",
                "binary":{"name":"tool-bin","targets":["x86_64-unknown-linux-gnu"]}}]
        }))
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn missing_tag_uses_equivalent_candidate_and_emits_linked_binary_work() {
    let publication = publication();
    let forge = FakeForge::default();
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || Ok(candidate("1.0.0", true)),
        retry_pause: |_| {},
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new(
            "1.2.3",
            false,
            std::sync::Arc::new(crp_diag::Discard),
        ),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        forge.tag(&result.tag).unwrap(),
        &mut result,
    )
    .unwrap();
    assert_eq!(result.state, GithubState::Complete);
    assert_eq!(result.source, Some("b".repeat(40)));
    assert!(result.recovery_source.is_none());
    assert_eq!(result.observed_version.as_deref(), Some("1.0.0"));
    let batch = work.batches.values().next().unwrap();
    assert_eq!(batch.publication_id, publication.id);
    assert_eq!(batch.binaries.first().unwrap().source_sha, "b".repeat(40));
    assert_eq!(
        *forge.calls.borrow(),
        [
            "tag:tool-v1.0.0",
            "create:tool-v1.0.0",
            "tag:tool-v1.0.0",
            "release:tool-v1.0.0",
            "assets"
        ]
    );
}

#[test]
fn existing_tag_bypasses_current_candidate_and_records_only_consulted_evidence() {
    let publication = publication();
    let forge = FakeForge::default();
    forge
        .tags
        .borrow_mut()
        .insert("tool-v1.0.0".to_owned(), "a".repeat(40));
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || -> Result<Candidate, AppError> {
            panic!("existing tags do not select a new candidate")
        },
        retry_pause: |_| {},
        candidate: Some(candidate("2.0.0", true)),
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new(
            "1.2.3",
            false,
            std::sync::Arc::new(crp_diag::Discard),
        ),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        forge.tag(&result.tag).unwrap(),
        &mut result,
    )
    .unwrap();
    assert_eq!(result.state, GithubState::Complete);
    assert_eq!(result.source, Some("a".repeat(40)));
    assert!(result.observed_version.is_none());
    assert!(result.recovery_source.is_none());
    assert!(
        !forge
            .calls
            .borrow()
            .iter()
            .any(|call| call.starts_with("create:"))
    );
}

#[test]
fn incompatible_candidate_retains_manual_recovery_without_writes() {
    let publication = publication();
    for (version, unchanged) in [("1.0.1", true), ("1.0.0", false)] {
        let forge = FakeForge::default();
        let mut work = Reconciliation {
            github: &forge,
            publication: &publication,
            load_candidate: || Ok(candidate(version, unchanged)),
            retry_pause: |_| {},
            candidate: None,
            batches: BTreeMap::new(),
            dry_run: false,
            diagnostics: &PublicationOutput::new(
                "1.2.3",
                false,
                std::sync::Arc::new(crp_diag::Discard),
            ),
        };
        let mut result = record(GithubState::Pending);
        work.package(
            publication.publication.packages.first().unwrap(),
            forge.tag(&result.tag).unwrap(),
            &mut result,
        )
        .unwrap_err();
        assert_eq!(result.recovery_source, Some("a".repeat(40)));
        assert_eq!(result.observed_version.as_deref(), Some(version));
        assert_eq!(*forge.calls.borrow(), ["tag:tool-v1.0.0"]);
        assert!(work.batches.is_empty());
    }
}

#[test]
fn dry_run_never_creates_missing_tags_or_releases() {
    let publication = publication();
    for tagged in [false, true] {
        let forge = FakeForge::default();
        if tagged {
            forge
                .tags
                .borrow_mut()
                .insert("tool-v1.0.0".to_owned(), "a".repeat(40));
        }
        let mut work = Reconciliation {
            github: &forge,
            publication: &publication,
            load_candidate: || Ok(candidate("1.0.0", true)),
            retry_pause: |_| {},
            candidate: None,
            batches: BTreeMap::new(),
            dry_run: true,
            diagnostics: &PublicationOutput::new(
                "1.2.3",
                false,
                std::sync::Arc::new(crp_diag::Discard),
            ),
        };
        let mut result = record(GithubState::Pending);
        work.package(
            publication.publication.packages.first().unwrap(),
            forge.tag(&result.tag).unwrap(),
            &mut result,
        )
        .unwrap();
        assert_eq!(
            result.state,
            if tagged {
                GithubState::WouldCreateRelease
            } else {
                GithubState::WouldCreateTag
            }
        );
        assert!(
            !forge
                .calls
                .borrow()
                .iter()
                .any(|call| call.starts_with("create:"))
        );
        assert_eq!(work.batches.is_empty(), !tagged);
        assert!(result.recovery_source.is_none());
    }
}

#[test]
fn tag_retries_refresh_source_and_stop_at_the_bounded_attempt_count() {
    let publication = publication();
    for failures in [1, 3] {
        let forge = FakeForge {
            failures: Cell::new(failures),
            retry_writes: Some(Duration::from_secs(5)),
            ..FakeForge::default()
        };
        let loads = Cell::new(0);
        let mut work = Reconciliation {
            github: &forge,
            publication: &publication,
            load_candidate: || {
                loads.set(loads.get() + 1);
                Ok(candidate("1.0.0", true))
            },
            retry_pause: |_| {},
            candidate: None,
            batches: BTreeMap::new(),
            dry_run: false,
            diagnostics: &PublicationOutput::new(
                "1.2.3",
                false,
                std::sync::Arc::new(crp_diag::Discard),
            ),
        };
        let mut result = record(GithubState::Pending);
        let attempted = work.package(
            publication.publication.packages.first().unwrap(),
            forge.tag(&result.tag).unwrap(),
            &mut result,
        );
        assert_eq!(attempted.is_ok(), failures == 1);
        assert_eq!(loads.get(), if failures == 1 { 2 } else { 3 });
    }
}

#[test]
fn moved_tag_does_not_replace_verified_release_or_batch_source() {
    let publication = publication();
    let forge = FakeForge::default();
    // The caller verified one commit before the externally owned ref moved.
    let verified_source = "a".repeat(40);
    forge
        .tags
        .borrow_mut()
        .insert("tool-v1.0.0".to_owned(), "c".repeat(40));
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || -> Result<Candidate, AppError> {
            panic!("verified existing tags do not select a candidate")
        },
        retry_pause: |_| {},
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new(
            "1.2.3",
            false,
            std::sync::Arc::new(crp_diag::Discard),
        ),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        Some(verified_source.clone()),
        &mut result,
    )
    .unwrap();
    assert_eq!(result.source.as_ref(), Some(&verified_source));
    assert_eq!(
        forge.release_sources.borrow().as_slice(),
        slice::from_ref(&verified_source)
    );
    let batch = work.batches.values().next().unwrap();
    assert_eq!(batch.binaries.first().unwrap().source_sha, verified_source);
}

#[test]
fn an_accepted_but_unobserved_tag_remains_failed_after_bounded_revalidation() {
    let publication = publication();
    let forge = FakeForge {
        hide_created_tag: true,
        ..FakeForge::default()
    };
    let loads = Cell::new(0);
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || {
            loads.set(loads.get() + 1);
            Ok(candidate("1.0.0", true))
        },
        retry_pause: |_| {},
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new("1.2.3", true, std::sync::Arc::new(crp_diag::Discard)),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        None,
        &mut result,
    )
    .unwrap_err();
    assert_eq!(loads.get(), 3);
    assert!(result.source.is_none());
    assert_eq!(
        result.recovery_source,
        Some(publication.publication.source.clone())
    );
    assert!(work.batches.is_empty());
    assert!(forge.release_sources.borrow().is_empty());
}

#[test]
fn native_batches_preserve_every_selected_incomplete_package_target_pair() {
    let targets = [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
    ];
    let [first_target, second_target, ..] = targets;
    for restricted in [false, true] {
        let packages: Vec<_> = ["alpha", "beta", "gamma"]
            .into_iter()
            .map(|name| {
                let selected: &[&str] = if restricted && name == "alpha" {
                    slice::from_ref(&first_target)
                } else {
                    &targets
                };
                json!({
                    "name":name,"version":"1.0.0","manifest":format!("{name}/Cargo.toml"),
                    "binary":{"name":format!("{name}-bin"),"targets":selected},
                })
            })
            .collect();
        let publication = PublicationManifest::new(serde_json::from_value(json!({
                "schema_version":1,"tool_version":"1.0.0","source":"a".repeat(40),
                "workspace_manifest":"Cargo.toml","config_path":".cargo/release_plan.toml",
                "configuration":{"schema-version":1,"repository":"example/tools","release-branch":"main","targets":targets},
                "packages":packages,
            })).unwrap()).unwrap();
        let mut forge = FakeForge::default();
        for (name, source) in [("alpha", "a"), ("beta", "b"), ("gamma", "c")] {
            forge
                .tags
                .borrow_mut()
                .insert(format!("{name}-v1.0.0"), source.repeat(40));
            if restricted {
                // Complete pairs remove only this target; a lone archive never removes work.
                for extension in ["zip", "sha256"] {
                    forge.assets.push(json!({
                            "name":format!("{name}-v1.0.0-{second_target}.{extension}"),"state":"uploaded",
                        }));
                }
            }
        }
        forge.assets.push(json!({
            "name":format!("gamma-v1.0.0-{first_target}.zip"),"state":"uploaded",
        }));
        let mut work = Reconciliation {
            github: &forge,
            publication: &publication,
            load_candidate: || -> Result<Candidate, AppError> {
                panic!("existing tags retain their own sources")
            },
            retry_pause: |_| {},
            candidate: None,
            batches: BTreeMap::new(),
            dry_run: false,
            diagnostics: &PublicationOutput::new(
                "1.2.3",
                false,
                std::sync::Arc::new(crp_diag::Discard),
            ),
        };
        let mut expected = BTreeMap::<String, Vec<(String, String)>>::new();
        for (package, source) in publication.publication.packages.iter().zip(["a", "b", "c"]) {
            let mut result = record(GithubState::Pending);
            result.name.clone_from(&package.name);
            result.tag = format!("{}-v{}", package.name, package.version);
            work.package(package, forge.tag(&result.tag).unwrap(), &mut result)
                .unwrap();
            assert_eq!(result.state, GithubState::Complete);
            for target in &targets {
                if restricted
                    && (*target == second_target
                        || (package.name == "alpha" && *target != first_target))
                {
                    continue;
                }
                expected
                    .entry((*target).to_owned())
                    .or_default()
                    .push((package.name.clone(), source.repeat(40)));
            }
        }
        let actual: BTreeMap<_, _> = work
            .batches
            .iter()
            .map(|(target, batch)| {
                assert_eq!(batch.publication_id, publication.id);
                assert_eq!(batch.target, *target);
                (
                    target.clone(),
                    batch
                        .binaries
                        .iter()
                        .map(|binary| (binary.name.clone(), binary.source_sha.clone()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

#[test]
fn complete_assets_produce_no_native_batches() {
    let publication = publication();
    let forge = FakeForge {
            assets: ["zip", "sha256"].map(|extension| json!({
                "name":format!("tool-v1.0.0-x86_64-unknown-linux-gnu.{extension}"),"state":"uploaded",
            })).into(),
            ..FakeForge::default()
        };
    forge
        .tags
        .borrow_mut()
        .insert("tool-v1.0.0".to_owned(), "a".repeat(40));
    let mut work = Reconciliation {
        github: &forge,
        publication: &publication,
        load_candidate: || -> Result<Candidate, AppError> {
            panic!("existing tags do not select a candidate")
        },
        retry_pause: |_| {},
        candidate: None,
        batches: BTreeMap::new(),
        dry_run: false,
        diagnostics: &PublicationOutput::new(
            "1.2.3",
            false,
            std::sync::Arc::new(crp_diag::Discard),
        ),
    };
    let mut result = record(GithubState::Pending);
    work.package(
        publication.publication.packages.first().unwrap(),
        forge.tag(&result.tag).unwrap(),
        &mut result,
    )
    .unwrap();
    assert_eq!(result.state, GithubState::Complete);
    assert!(work.batches.is_empty());
}

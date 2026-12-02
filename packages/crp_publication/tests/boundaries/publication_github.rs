//! Real Git snapshots and loopback forge calls for tag failure and operator recovery.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::{fs, thread};

use crp_publication::publication::context::WorkflowRun;
use crp_publication::publication::github::{Github, GithubOutcome, GithubState, reconcile_with};
use crp_publication::publication::manifest::PublicationManifest;
use crp_publication::publication::registry::RegistryClient;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Response, StatusCode};

use crate::git_fixture::Repository;
use crate::http_fixture::HttpService;

/// A failed HTTP response may follow successful creation, or creation may truly be rejected.
#[derive(Clone, Copy, Eq, PartialEq)]
enum ReleaseCreation {
    Success,
    LostResponse,
    AbsentTransient,
    ExhaustedTransient,
    ExcessiveRetryAfter,
    FailedConfirmation,
    Rejected,
}

#[test]
#[cfg_attr(miri, ignore = "Uses Git, Cargo and loopback registry/forge services")]
fn failed_tag_does_not_suppress_other_releases_and_manual_tag_allows_retry() {
    let repository = Repository::new();
    repository.write(
        "Cargo.toml",
        b"[workspace]\nmembers=['alpha','beta']\nresolver='3'\n",
    );
    for name in ["alpha", "beta"] {
        repository.write(
            &format!("{name}/Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='1.0.0'\nedition='2024'\n").as_bytes(),
        );
        repository.write(&format!("{name}/src/lib.rs"), b"pub fn ready() {}\n");
    }
    repository.write(
        ".cargo/release_plan.toml",
        b"schema-version=1\nrepository='example/releases'\nrelease-branch='stable'\ntargets=[]\n",
    );
    repository.command(&["add", "."]);
    repository.command(&["commit", "--quiet", "-m", "publication source"]);
    let source = repository.command(&["rev-parse", "HEAD"]).trim().to_owned();
    // Only alpha is superseded; beta remains release-equivalent at the later branch snapshot.
    repository.write(
        "alpha/Cargo.toml",
        b"[package]\nname='alpha'\nversion='1.0.1'\nedition='2024'\n",
    );
    repository.command(&["add", "."]);
    repository.command(&["commit", "--quiet", "-m", "next alpha version"]);
    let candidate = repository.command(&["rev-parse", "HEAD"]).trim().to_owned();
    repository.command(&["branch", "stable", "HEAD"]);
    repository.command(&["checkout", "--detach", &source]);
    repository.command(&[
        "config",
        &format!("url.{}.insteadOf", repository.path().display()),
        "https://github.com/example/releases.git",
    ]);
    let publication: PublicationManifest = PublicationManifest::new(serde_json::from_value(json!({
        "schema_version":1,"tool_version":"1.0.0","source":source,
        "workspace_manifest":"Cargo.toml","config_path":".cargo/release_plan.toml",
        "configuration":{"schema-version":1,"repository":"example/releases","release-branch":"stable","targets":[]},
        "packages":[
            {"name":"alpha","version":"1.0.0","manifest":"alpha/Cargo.toml","binary":null},
            {"name":"beta","version":"1.0.0","manifest":"beta/Cargo.toml","binary":null}
        ]
    })).unwrap()).unwrap();
    let tags = Arc::new(Mutex::new(
        std::collections::BTreeMap::<String, String>::new(),
    ));
    let registry_ready = Arc::new(Mutex::new(false));
    let service = HttpService::new({
        let tags = Arc::clone(&tags);
        let registry_ready = Arc::clone(&registry_ready);
        move |_, mut request| {
            let path = request.url().to_owned();
            let (status, body) = if path.starts_with("/index/") {
                let name = path.rsplit('/').next().unwrap();
                if *registry_ready.lock().unwrap() {
                    (200, json!({"name":name,"vers":"1.0.0"}))
                } else {
                    (404, json!({}))
                }
            } else if path == "/repos/example/releases" {
                (200, json!({"full_name":"example/releases"}))
            } else if let Some(tag) = path.strip_prefix("/repos/example/releases/git/ref/tags/") {
                match tags.lock().unwrap().get(tag) {
                    Some(source) => (200, json!({"object":{"type":"commit","sha":source}})),
                    None => (404, json!({})),
                }
            } else if path == "/repos/example/releases/git/refs" {
                assert_eq!(request.method(), &Method::Post);
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let body: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(body.get("ref").unwrap(), "refs/tags/beta-v1.0.0");
                assert_eq!(body.get("sha").unwrap(), &candidate);
                tags.lock()
                    .unwrap()
                    .insert("beta-v1.0.0".to_owned(), candidate.clone());
                (201, json!({"ref":"refs/tags/beta-v1.0.0"}))
            } else {
                panic!("Unexpected request: {path}")
            };
            request
                .respond(
                    Response::from_string(body.to_string()).with_status_code(StatusCode(status)),
                )
                .unwrap();
        }
    });
    let registry = RegistryClient::with_endpoint(
        &format!("{}/index", service.url()),
        crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    let github = Github::with_endpoint(
        service.url(),
        "example/releases",
        Some("fixture-token".to_owned()),
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    let output = tempfile::tempdir().unwrap();
    let mut unavailable = outcome(&publication);
    reconcile_with(
        &publication,
        &repository.path().join("Cargo.toml"),
        &output.path().join("unavailable"),
        &mut unavailable,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        &registry,
        &github,
    )
    .unwrap_err();
    assert!(tags.lock().unwrap().is_empty());
    assert!(unavailable.packages.is_empty());
    *registry_ready.lock().unwrap() = true;
    let mut first = outcome(&publication);
    reconcile_with(
        &publication,
        &repository.path().join("Cargo.toml"),
        &output.path().join("first"),
        &mut first,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        &registry,
        &github,
    )
    .unwrap();
    assert_eq!(first.packages.first().unwrap().state, GithubState::Failed);
    assert_eq!(
        first.packages.first().unwrap().observed_version.as_deref(),
        Some("1.0.1")
    );
    assert_eq!(
        first.packages.first().unwrap().recovery_source.as_deref(),
        Some(source.as_str())
    );
    assert_eq!(first.packages.last().unwrap().state, GithubState::Complete);
    assert!(tags.lock().unwrap().contains_key("beta-v1.0.0"));
    assert_ne!(first.errors, Vec::<String>::new());
    tags.lock()
        .unwrap()
        .insert("alpha-v1.0.0".to_owned(), source.clone());
    let mut retry = outcome(&publication);
    reconcile_with(
        &publication,
        &repository.path().join("Cargo.toml"),
        &output.path().join("retry"),
        &mut retry,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        &registry,
        &github,
    )
    .unwrap();
    assert_eq!(retry.errors, Vec::<String>::new());
    assert!(
        retry
            .packages
            .iter()
            .all(|package| package.state == GithubState::Complete)
    );
    assert_eq!(
        retry.packages.first().unwrap().source.as_deref(),
        Some(source.as_str())
    );
    assert_eq!(
        repository
            .command(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
#[cfg_attr(miri, ignore = "Uses Git, Cargo and loopback registry/forge services")]
fn existing_binary_tag_emits_only_incomplete_native_pairs_and_dry_run_never_creates_release() {
    for creation in [
        ReleaseCreation::Success,
        ReleaseCreation::LostResponse,
        ReleaseCreation::AbsentTransient,
        ReleaseCreation::ExhaustedTransient,
        ReleaseCreation::ExcessiveRetryAfter,
        ReleaseCreation::FailedConfirmation,
        ReleaseCreation::Rejected,
    ] {
        let repository = Repository::new();
        repository.write(
            "Cargo.toml",
            br#"[package]
name="tool"
version="1.0.0"
edition="2024"
repository="https://github.com/example/releases"
[[bin]]
name="tool-command"
path="src/main.rs"
[package.metadata.binstall]
pkg-url="{ repo }/releases/download/{ name }-v{ version }/{ name }-v{ version }-{ target }.zip"
bin-dir="{ bin }{ binary-ext }"
pkg-fmt="zip"
"#,
        );
        repository.write("src/main.rs", b"fn main() {}\n");
        repository.write(
            ".cargo/release_plan.toml",
            b"schema-version=1\nrepository='example/releases'\nrelease-branch='stable'\n\
          targets=['x86_64-pc-windows-msvc','x86_64-unknown-linux-gnu']\n",
        );
        repository.command(&["add", "."]);
        repository.command(&["commit", "--quiet", "-m", "binary source"]);
        let source = repository.command(&["rev-parse", "HEAD"]).trim().to_owned();
        let publication = PublicationManifest::new(serde_json::from_value(json!({
        "schema_version":1,"tool_version":"1.0.0","source":source,
        "workspace_manifest":"Cargo.toml","config_path":".cargo/release_plan.toml",
        "configuration":{"schema-version":1,"repository":"example/releases","release-branch":"stable",
            "targets":["x86_64-pc-windows-msvc","x86_64-unknown-linux-gnu"]},
        "packages":[{"name":"tool","version":"1.0.0","manifest":"Cargo.toml",
            "binary":{"name":"tool-command","targets":["x86_64-pc-windows-msvc","x86_64-unknown-linux-gnu"]}}]
    })).unwrap()).unwrap();
        let created = Arc::new(Mutex::new(false));
        let release_posts = Arc::new(Mutex::new(0));
        let tag_reads = Arc::new(Mutex::new(0));
        let service = HttpService::new({
            let created = Arc::clone(&created);
            let release_posts = Arc::clone(&release_posts);
            let tag_reads = Arc::clone(&tag_reads);
            let source = source.clone();
            move |_, mut request| {
                let mut retry_after = None;
                let (status, body) = match request.url() {
                    "/index/to/ol/tool" => (200, json!({"name":"tool","vers":"1.0.0"})),
                    "/repos/example/releases" => (200, json!({"full_name":"example/releases"})),
                    "/repos/example/releases/git/ref/tags/tool-v1.0.0" => {
                        let mut reads = tag_reads.lock().unwrap();
                        // A second lookup observes a moved ref rather than the verified commit.
                        let source = if *reads == 0 {
                            source.clone()
                        } else {
                            "c".repeat(40)
                        };
                        *reads += 1;
                        (200, json!({"object":{"type":"commit","sha":source}}))
                    }
                    "/repos/example/releases/releases/tags/tool-v1.0.0"
                        if !*created.lock().unwrap() =>
                    {
                        let status = if creation == ReleaseCreation::FailedConfirmation
                            && *release_posts.lock().unwrap() > 0
                        {
                            401
                        } else {
                            404
                        };
                        (status, json!({}))
                    }
                    "/repos/example/releases/releases/tags/tool-v1.0.0" => (
                        200,
                        json!({"id":7,"tag_name":"tool-v1.0.0","draft":false,"prerelease":false}),
                    ),
                    "/repos/example/releases/releases" => {
                        assert_eq!(request.method(), &Method::Post);
                        let mut posts = release_posts.lock().unwrap();
                        *posts += 1;
                        let mut body = String::new();
                        request.as_reader().read_to_string(&mut body).unwrap();
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body.get("tag_name").unwrap(), "tool-v1.0.0");
                        assert_eq!(body.get("target_commitish").unwrap(), &source);
                        let status = match creation {
                            ReleaseCreation::AbsentTransient if *posts == 1 => {
                                retry_after = Some("0");
                                503
                            }
                            ReleaseCreation::Success | ReleaseCreation::AbsentTransient => {
                                *created.lock().unwrap() = true;
                                201
                            }
                            ReleaseCreation::LostResponse => {
                                *created.lock().unwrap() = true;
                                502
                            }
                            ReleaseCreation::ExhaustedTransient
                            | ReleaseCreation::FailedConfirmation => {
                                retry_after = Some("0");
                                503
                            }
                            ReleaseCreation::ExcessiveRetryAfter => {
                                retry_after = Some("61");
                                503
                            }
                            ReleaseCreation::Rejected => 403,
                        };
                        (
                            status,
                            json!({"id":7,"tag_name":"tool-v1.0.0","draft":false,"prerelease":false}),
                        )
                    }
                    "/repos/example/releases/releases/7/assets?per_page=100&page=1" => (
                        200,
                        Value::Array(
                            // Fill the requested capacity so the relevant assets require page two.
                            (0..100)
                                .map(|index| {
                                    json!({
                                        "name":format!("operator-asset-{index}"),"state":"uploaded"
                                    })
                                })
                                .collect(),
                        ),
                    ),
                    "/repos/example/releases/releases/7/assets?per_page=100&page=2" => (
                        200,
                        json!([
                            {"name":"tool-v1.0.0-x86_64-pc-windows-msvc.zip","state":"uploaded"},
                            {"name":"tool-v1.0.0-x86_64-pc-windows-msvc.sha256","state":"uploaded"},
                            {"name":"tool-v1.0.0-x86_64-unknown-linux-gnu.zip","state":"uploaded"}
                        ]),
                    ),
                    path => panic!("Unexpected forge request: {path}"),
                };
                let mut response =
                    Response::from_string(body.to_string()).with_status_code(StatusCode(status));
                if let Some(retry_after) = retry_after {
                    response.add_header(Header::from_bytes("Retry-After", retry_after).unwrap());
                }
                request.respond(response).unwrap();
            }
        });
        let registry = RegistryClient::with_endpoint(
            &format!("{}/index", service.url()),
            crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        )
        .unwrap();
        let github = Github::with_endpoint(
            service.url(),
            "example/releases",
            Some("fixture-token".to_owned()),
            &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        )
        .unwrap();
        let output = tempfile::tempdir().unwrap();
        if creation == ReleaseCreation::Success {
            // The dry run never sends the POST controlled by this outcome matrix.
            let mut dry = outcome(&publication);
            dry.dry_run = true;
            reconcile_with(
                &publication,
                &repository.path().join("Cargo.toml"),
                &output.path().join("dry"),
                &mut dry,
                &crp_publication::PublicationOutput::new(
                    "1.2.3",
                    false,
                    Arc::new(crp_diag::Discard),
                ),
                &registry,
                &github,
            )
            .unwrap();
            assert_eq!(
                dry.packages.first().unwrap().state,
                GithubState::WouldCreateRelease
            );
            assert_eq!(dry.packages.first().unwrap().source.as_ref(), Some(&source));
            assert_eq!(
                dry.planned_targets,
                ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"]
            );
            assert!(!*created.lock().unwrap());
            assert!(!output.path().join("dry").exists());
        }
        *tag_reads.lock().unwrap() = 0;
        let mut result = outcome(&publication);
        reconcile_with(
            &publication,
            &repository.path().join("Cargo.toml"),
            &output.path().join("batches"),
            &mut result,
            &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
            &registry,
            &github,
        )
        .unwrap();
        let expected_posts = match creation {
            ReleaseCreation::AbsentTransient => 2,
            ReleaseCreation::ExhaustedTransient => 3,
            _ => 1,
        };
        assert_eq!(*release_posts.lock().unwrap(), expected_posts);
        if matches!(
            creation,
            ReleaseCreation::ExhaustedTransient
                | ReleaseCreation::ExcessiveRetryAfter
                | ReleaseCreation::FailedConfirmation
                | ReleaseCreation::Rejected
        ) {
            assert_ne!(result.errors, Vec::<String>::new());
            assert!(result.batches.is_empty());
            assert_eq!(result.packages.first().unwrap().state, GithubState::Failed);
            assert!(result.packages.first().unwrap().recovery_source.is_none());
            continue;
        }
        assert_eq!(result.errors, Vec::<String>::new());
        assert_eq!(result.batches.len(), 1);
        let batch = result.batches.first().unwrap();
        assert_eq!(batch.target, "x86_64-unknown-linux-gnu");
        let body: Value = serde_json::from_slice(
            &fs::read(output.path().join("batches").join(&batch.path)).unwrap(),
        )
        .unwrap();
        assert_eq!(body.get("publication_id").unwrap(), &publication.id);
        assert_eq!(body.pointer("/binaries/0/source_sha").unwrap(), &source);
        assert_eq!(body.pointer("/binaries/0/bin").unwrap(), "tool-command");
        *tag_reads.lock().unwrap() = 0;
        let mut repeated = outcome(&publication);
        reconcile_with(
            &publication,
            &repository.path().join("Cargo.toml"),
            &output.path().join("existing-release"),
            &mut repeated,
            &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
            &registry,
            &github,
        )
        .unwrap();
        assert_eq!(repeated.errors, Vec::<String>::new());
        assert_eq!(repeated.batches.len(), 1);
        assert_eq!(repeated.batches.first().unwrap().batch_id, batch.batch_id);
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Uses the GitHub client against a loopback issue service"
)]
fn installation_token_failure_issue_is_run_qualified_and_reused_after_retry() {
    let issue = Arc::new(Mutex::new(None::<Value>));
    let methods = Arc::new(Mutex::new(Vec::new()));
    let service = HttpService::new({
        let issue = Arc::clone(&issue);
        let methods = Arc::clone(&methods);
        move |_, mut request| {
            let path = request.url().to_owned();
            let body = match (request.method(), path.as_str()) {
                (&Method::Get, "/user") => {
                    request
                        .respond(
                            Response::from_string(
                                json!({"message":"Resource not accessible by integration"})
                                    .to_string(),
                            )
                            .with_status_code(StatusCode(403)),
                        )
                        .unwrap();
                    return;
                }
                (&Method::Get, "/repos/example/releases") => {
                    json!({"full_name":"example/releases"})
                }
                (
                    &Method::Get,
                    "/repos/example/releases/issues?state=all&creator=github-actions[bot]&per_page=100&page=1",
                ) => {
                    // Fill the first page to require pagination; otherwise matching author,
                    // title and marker still cannot make pull-request records reusable issues.
                    json!(
                        (0..100)
                            .map(|index| json!({
                                "number":index,"title":"Release failed: workflow run 123",
                                "body":"<!-- cargo-release-plan:123:1 -->","pull_request":{},
                                "user":{"login":"github-actions[bot]"}
                            }))
                            .collect::<Vec<_>>()
                    )
                }
                (
                    &Method::Get,
                    "/repos/example/releases/issues?state=all&creator=github-actions[bot]&per_page=100&page=2",
                ) => {
                    // Matching text from another creator never becomes this bot's report.
                    let mut candidates = vec![json!({
                        "number":42,"title":"Release failed: workflow run 123",
                        "body":"<!-- cargo-release-plan:123:1 -->",
                        "user":{"login":"somebody-else"}
                    })];
                    candidates.extend(issue.lock().unwrap().iter().cloned());
                    json!(candidates)
                }
                (&Method::Post, "/repos/example/releases/issues")
                | (&Method::Patch, "/repos/example/releases/issues/7") => {
                    methods.lock().unwrap().push(request.method().clone());
                    let mut body = String::new();
                    request.as_reader().read_to_string(&mut body).unwrap();
                    let mut body: Value = serde_json::from_str(&body).unwrap();
                    if body.get("title").is_none() {
                        let title = issue
                            .lock()
                            .unwrap()
                            .as_ref()
                            .unwrap()
                            .get("title")
                            .unwrap()
                            .clone();
                        body.as_object_mut()
                            .unwrap()
                            .insert("title".to_owned(), title);
                    }
                    body.as_object_mut()
                        .unwrap()
                        .insert("number".to_owned(), json!(7));
                    body.as_object_mut()
                        .unwrap()
                        .insert("user".to_owned(), json!({"login":"github-actions[bot]"}));
                    *issue.lock().unwrap() = Some(body.clone());
                    body
                }
                (_, path) => panic!("Unexpected issue request: {path}"),
            };
            request
                .respond(Response::from_string(body.to_string()))
                .unwrap();
        }
    });
    let github = Github::with_endpoint(
        service.url(),
        "example/releases",
        Some("fixture".to_owned()),
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    for attempt in [1, 2] {
        let context: WorkflowRun =
            serde_json::from_value(json!({"run_id":123,"run_attempt":attempt})).unwrap();
        github.report_failure(context,"[Copilot speaking]\nCreate tool-v1.0.0 at the recorded immutable source, then retry.").unwrap();
    }
    assert_eq!(*methods.lock().unwrap(), [Method::Post, Method::Patch]);
    let issue = issue.lock().unwrap();
    let issue = issue.as_ref().unwrap();
    assert_eq!(
        issue.get("title").unwrap(),
        "Release failed: workflow run 123"
    );
    assert_eq!(issue.get("state").unwrap(), "open");
    assert!(
        issue
            .get("body")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("cargo-release-plan:123:2")
    );
}

#[test]
#[cfg_attr(miri, ignore = "Uses loopback GitHub object and repository responses")]
fn github_tag_resolution_rejects_cycles_missing_objects_and_invalid_identities() {
    let service = HttpService::new(|_, request| {
        assert_eq!(request.method(), &Method::Get);
        let path = request.url();
        let (status, body) = match path {
            "/repos/example/releases" | "/repos/example/other" => {
                (200, json!({"full_name":"example/releases"}))
            }
            "/repos/example/releases/git/ref/tags/missing" => (404, json!({})),
            "/repos/example/releases/git/ref/tags/annotated" => {
                (200, json!({"object":{"type":"tag","sha":"a".repeat(40)}}))
            }
            "/repos/example/releases/git/ref/tags/cycle" => {
                (200, json!({"object":{"type":"tag","sha":"b".repeat(40)}}))
            }
            "/repos/example/releases/git/ref/tags/missing-object" => {
                (200, json!({"object":{"type":"tag","sha":"c".repeat(40)}}))
            }
            "/repos/example/releases/git/ref/tags/tree" => {
                (200, json!({"object":{"type":"tree","sha":"d".repeat(40)}}))
            }
            "/repos/example/releases/git/ref/tags/invalid-commit" => (
                200,
                json!({"object":{"type":"commit","sha":"not-a-commit"}}),
            ),
            "/repos/example/releases/issues?state=all&per_page=100&page=1" => (200, json!([])),
            path if path.ends_with(&"a".repeat(40)) => (
                200,
                json!({"object":{"type":"commit","sha":"e".repeat(40)}}),
            ),
            path if path.ends_with(&"b".repeat(40)) => {
                (200, json!({"object":{"type":"tag","sha":"b".repeat(40)}}))
            }
            path if path.ends_with(&"c".repeat(40)) => (404, json!({})),
            path => panic!("Unexpected forge request: {path}"),
        };
        request
            .respond(Response::from_string(body.to_string()).with_status_code(StatusCode(status)))
            .unwrap();
    });
    let github = Github::with_endpoint(
        service.url(),
        "example/releases",
        None,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    assert_eq!(github.tag("annotated").unwrap(), Some("e".repeat(40)));
    assert_eq!(github.tag("missing").unwrap(), None);
    for tag in ["cycle", "missing-object", "tree", "invalid-commit"] {
        github.tag(tag).unwrap_err();
    }
    Github::with_endpoint(
        service.url(),
        "example/other",
        None,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap_err();
    let privileged = Github::with_endpoint(
        service.url(),
        "example/releases",
        Some("github-credential-canary".to_owned()),
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    assert!(!format!("{privileged:?}").contains("credential-canary"));
    let context = serde_json::from_value(json!({"run_id":123,"run_attempt":1})).unwrap();
    github.report_failure(context, "failure").unwrap_err();
}

#[test]
#[cfg_attr(miri, ignore = "Uses a loopback HTTP service")]
fn lost_tag_observation_is_retried_without_any_write() {
    let reads = Arc::new(Mutex::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn({
        let reads = Arc::clone(&reads);
        move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    assert_ne!(read, 0, "tag request closed before CRLF CRLF");
                    request.extend_from_slice(buffer.get(..read).unwrap());
                    if request.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(request).unwrap();
                let request_line = request.lines().next().unwrap();
                assert!(
                    request_line.starts_with("GET "),
                    "an observation retry must not write: {request_line}"
                );
                if request_line.starts_with("GET /repos/example/releases/git/ref/tags/") {
                    let mut reads = reads.lock().unwrap();
                    *reads += 1;
                    if *reads == 1 {
                        stream.shutdown(std::net::Shutdown::Both).unwrap();
                        continue;
                    }
                    let body = json!({
                        "object":{"type":"commit","sha":"a".repeat(40)}
                    })
                    .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                } else if request_line.starts_with("GET /repos/example/releases ") {
                    let body = json!({"full_name":"example/releases"}).to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                } else {
                    panic!("Unexpected forge operation: {request_line}");
                }
            }
        }
    });
    let github = Github::with_endpoint(
        &endpoint,
        "example/releases",
        Some("fixture".to_owned()),
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();

    assert_eq!(github.tag("tool-v1.0.0").unwrap(), Some("a".repeat(40)));
    assert_eq!(*reads.lock().unwrap(), 2);
    server.join().unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "Uses a loopback HTTP service")]
fn exhausted_user_rate_limit_is_not_an_installation_token() {
    let user_reads = Arc::new(Mutex::new(0));
    let service = HttpService::new({
        let user_reads = Arc::clone(&user_reads);
        move |_, request| {
            let response = match request.url() {
                "/repos/example/releases" => {
                    Response::from_string(json!({"full_name":"example/releases"}).to_string())
                }
                "/user" => {
                    *user_reads.lock().unwrap() += 1;
                    Response::from_string(json!({"message":"API rate limit exceeded"}).to_string())
                        .with_status_code(StatusCode(403))
                        .with_header(Header::from_bytes("x-ratelimit-remaining", "0").unwrap())
                }
                path => panic!("Rate limit failure must stop before {path}"),
            };
            request.respond(response).unwrap();
        }
    });
    let github = Github::with_endpoint(
        service.url(),
        "example/releases",
        Some("fixture".to_owned()),
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    let context = serde_json::from_value(json!({"run_id":123,"run_attempt":1})).unwrap();

    github.report_failure(context, "failure").unwrap_err();
    assert_eq!(*user_reads.lock().unwrap(), 1);
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Uses independent Git repositories and loopback registry/forge services"
)]
fn existing_tags_fetch_their_exact_source_and_reject_wrong_package_identity() {
    let remote = Repository::new();
    remote.write(
        "Cargo.toml",
        b"[package]\nname='library'\nversion='1.0.0'\nedition='2024'\n",
    );
    remote.write("src/lib.rs", b"pub fn original() {}\n");
    remote.write(
        ".cargo/release_plan.toml",
        b"schema-version=1\nrepository='example/releases'\nrelease-branch='main'\ntargets=[]\n",
    );
    remote.command(&["add", "."]);
    remote.command(&["commit", "--quiet", "-m", "publication source"]);
    let source = remote.command(&["rev-parse", "HEAD"]).trim().to_owned();
    let repository = Repository::new();
    // The same fixture configuration is tracked in the fetched snapshot.
    repository.command(&["add", "."]);
    repository.command(&["fetch", &remote.path().to_string_lossy(), &source]);
    repository.command(&["checkout", "--detach", &source]);
    repository.command(&[
        "config",
        &format!("url.{}.insteadOf", remote.path().display()),
        "https://github.com/example/releases.git",
    ]);
    assert_eq!(repository.command(&["remote"]).trim(), "");

    remote.write("src/lib.rs", b"pub fn historical() {}\n");
    remote.command(&["add", "."]);
    remote.command(&["commit", "--quiet", "-m", "existing tag source"]);
    let tagged = remote.command(&["rev-parse", "HEAD"]).trim().to_owned();
    let current_tag = Arc::new(Mutex::new(tagged.clone()));
    let service = HttpService::new({
        let current_tag = Arc::clone(&current_tag);
        move |_, request| {
            let body = match request.url() {
                "/repos/example/releases" => json!({"full_name":"example/releases"}),
                "/index/li/br/library" => json!({"name":"library","vers":"1.0.0"}),
                "/repos/example/releases/git/ref/tags/library-v1.0.0" => {
                    json!({"object":{"type":"commit","sha":*current_tag.lock().unwrap()}})
                }
                path => panic!("Unexpected forge operation: {path}"),
            };
            assert_eq!(request.method(), &Method::Get);
            request
                .respond(Response::from_string(body.to_string()))
                .unwrap();
        }
    });
    let publication = PublicationManifest::new(serde_json::from_value(json!({
        "schema_version":1,"tool_version":"1.0.0","source":source,
        "workspace_manifest":"Cargo.toml","config_path":".cargo/release_plan.toml",
        "configuration":{"schema-version":1,"repository":"example/releases","release-branch":"main","targets":[]},
        "packages":[{"name":"library","version":"1.0.0","manifest":"Cargo.toml","binary":null}]
    })).unwrap()).unwrap();
    let registry = RegistryClient::with_endpoint(
        &format!("{}/index", service.url()),
        crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    let github = Github::with_endpoint(
        service.url(),
        "example/releases",
        None,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
    )
    .unwrap();
    let output = tempfile::tempdir().unwrap();
    let mut accepted = outcome(&publication);
    reconcile_with(
        &publication,
        &repository.path().join("Cargo.toml"),
        &output.path().join("accepted"),
        &mut accepted,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        &registry,
        &github,
    )
    .unwrap();
    assert_eq!(accepted.errors, Vec::<String>::new());
    assert_eq!(
        accepted.packages.first().unwrap().source.as_ref(),
        Some(&tagged)
    );
    assert_eq!(repository.command(&["rev-parse", &tagged]).trim(), tagged);

    remote.write(
        "Cargo.toml",
        b"[package]\nname='library'\nversion='2.0.0'\nedition='2024'\n",
    );
    remote.command(&["add", "."]);
    remote.command(&["commit", "--quiet", "-m", "different package identity"]);
    let wrong = remote.command(&["rev-parse", "HEAD"]).trim().to_owned();
    *current_tag.lock().unwrap() = wrong.clone();
    let mut rejected = outcome(&publication);
    reconcile_with(
        &publication,
        &repository.path().join("Cargo.toml"),
        &output.path().join("rejected"),
        &mut rejected,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        &registry,
        &github,
    )
    .unwrap();
    assert_eq!(
        rejected.packages.first().unwrap().state,
        GithubState::Failed
    );
    assert_eq!(
        rejected.packages.first().unwrap().source.as_ref(),
        Some(&wrong)
    );
    assert_ne!(rejected.errors, Vec::<String>::new());
    assert!(rejected.batches.is_empty());
    *current_tag.lock().unwrap() = String::new();
    let mut invalid = outcome(&publication);
    reconcile_with(
        &publication,
        &repository.path().join("Cargo.toml"),
        &output.path().join("invalid-tag-response"),
        &mut invalid,
        &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        &registry,
        &github,
    )
    .unwrap();
    assert_eq!(invalid.packages.first().unwrap().state, GithubState::Failed);
    assert!(invalid.packages.first().unwrap().source.is_none());
    assert_ne!(invalid.errors, Vec::<String>::new());
    assert_eq!(repository.command(&["rev-parse", "HEAD"]).trim(), source);
    assert_eq!(
        repository
            .command(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Exercises missing and malformed forge metadata through HTTP"
)]
fn unavailable_or_incomplete_github_metadata_never_authorizes_issue_writes() {
    for (status, body) in [
        (404, json!({})),
        (200, json!({"not":"an issue list"})),
        (
            200,
            json!([{
                "title":"Release failed: workflow run 123",
                "body":"<!-- cargo-release-plan:123:1 -->",
                "user":{"login":"fixture-owner"}
            }]),
        ),
    ] {
        let service = HttpService::new(move |_, request| {
            assert_eq!(request.method(), &Method::Get);
            let (status, body) = match request.url() {
                "/user" => (200, json!({"login":"fixture-owner"})),
                "/repos/example/missing" => (404, json!({})),
                "/repos/example/releases" => (200, json!({"full_name":"example/releases"})),
                "/repos/example/releases/issues?state=all&creator=fixture-owner&per_page=100&page=1" => {
                    (status, body.clone())
                }
                path => panic!("Unexpected forge write or lookup: {path}"),
            };
            request
                .respond(
                    Response::from_string(body.to_string()).with_status_code(StatusCode(status)),
                )
                .unwrap();
        });
        Github::with_endpoint(
            service.url(),
            "example/missing",
            None,
            &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        )
        .unwrap_err();
        let github = Github::with_endpoint(
            service.url(),
            "example/releases",
            Some("fixture-token".to_owned()),
            &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        )
        .unwrap();
        let context = serde_json::from_value(json!({"run_id":123,"run_attempt":1})).unwrap();
        github.report_failure(context, "failure").unwrap_err();
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "Exercises bounded issue discovery against a loopback service"
)]
fn issue_discovery_refuses_ambiguous_or_unbounded_owned_results() {
    for full_pages in [false, true] {
        let requests = Arc::new(Mutex::new(0));
        let service = HttpService::new({
            let requests = Arc::clone(&requests);
            move |_, request| {
                assert_eq!(request.method(), &Method::Get);
                let body = match request.url() {
                    "/repos/example/releases" => json!({"full_name":"example/releases"}),
                    "/user" => json!({"login":"fixture-owner"}),
                    path if path.starts_with(
                        "/repos/example/releases/issues?state=all&creator=fixture-owner&",
                    ) =>
                    {
                        *requests.lock().unwrap() += 1;
                        // Full unrelated pages exhaust discovery; a short page with multiple
                        // owned matches proves ambiguity without reaching the page budget.
                        let count = if full_pages { 100 } else { 2 };
                        json!((0..count).map(|number| json!({
                            "number":number,"title":if full_pages {"unrelated"} else {"Release failed: workflow run 123"},
                            "body":"<!-- cargo-release-plan:123:1 -->","user":{"login":"fixture-owner"}
                        })).collect::<Vec<_>>())
                    }
                    path => panic!("Unexpected write or lookup: {path}"),
                };
                request
                    .respond(Response::from_string(body.to_string()))
                    .unwrap();
            }
        });
        let github = Github::with_endpoint(
            service.url(),
            "example/releases",
            Some("fixture".into()),
            &crp_publication::PublicationOutput::new("1.2.3", false, Arc::new(crp_diag::Discard)),
        )
        .unwrap();
        let context = serde_json::from_value(json!({"run_id":123,"run_attempt":1})).unwrap();
        github.report_failure(context, "failure").unwrap_err();
        let count = *requests.lock().unwrap();
        assert_eq!(count, if full_pages { 10 } else { 1 });
    }
}

fn outcome(publication: &PublicationManifest) -> GithubOutcome {
    GithubOutcome {
        schema_version: 1,
        publication_id: publication.id.clone(),
        phase: "github".to_owned(),
        dry_run: false,
        complete: false,
        packages: Vec::new(),
        batches: Vec::new(),
        planned_targets: Vec::new(),
        errors: Vec::new(),
        github: None,
    }
}

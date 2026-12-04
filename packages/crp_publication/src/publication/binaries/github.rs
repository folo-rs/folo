use std::any::type_name;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fmt, thread};

use crp_native::command::{cancelled, capture, captured_output};
use crp_native::{Native, SourceProvider};
use ohno::AppError;
use reqwest::StatusCode;

use crate::PublicationOutput;
use crate::publication::binaries::model::Release;
use crate::publication::binaries::{Asset, Binary};

// Retry transient failures from idempotent GitHub commands briefly within their caller's
// deadline. Tag reconciliation separately refreshes candidate source evidence between writes.
const GITHUB_ATTEMPTS: usize = 3;
const RETRY_DELAY: Duration = Duration::from_secs(5);
// Initial discovery is a short operation with a conservative allowance for slow native startup.
const QUERY_BUDGET: Duration = Duration::from_secs(300);
/// Observes and delivers GitHub assets and acquires exact release-source commits.
///
/// Upload credentials are scoped to forge and repository acquisition operations, not builds.
#[derive(Clone)]
pub struct Github {
    repository: String,
    executable: PathBuf,
    token: Option<OsString>,
    pub(crate) output: PublicationOutput,
}

impl fmt::Debug for Github {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Credential material has no diagnostic representation.
        f.debug_struct(type_name::<Self>())
            .field("repository", &self.repository)
            .field("executable", &self.executable)
            .finish_non_exhaustive()
    }
}

impl Github {
    #[must_use]
    pub fn new(repository: String, output: PublicationOutput) -> Self {
        Self::with_executable(
            repository,
            PathBuf::from("gh"),
            Self::upload_token(env::var_os("GH_TOKEN"), env::var_os("GITHUB_TOKEN")),
            output,
        )
    }

    fn upload_token(primary: Option<OsString>, fallback: Option<OsString>) -> Option<OsString> {
        primary.into_iter().chain(fallback).find(|token| {
            token
                .as_encoded_bytes()
                .iter()
                .any(|byte| !byte.is_ascii_whitespace())
        })
    }

    /// Supplies an explicit process boundary without changing the calling process environment.
    #[must_use]
    pub fn with_executable(
        repository: String,
        executable: PathBuf,
        token: Option<OsString>,
        output: PublicationOutput,
    ) -> Self {
        Self {
            repository,
            executable,
            token,
            output,
        }
    }

    // Delivery names the configured repository rather than inferring it from the checkout's remote.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn invoke(
        &self,
        arguments: &[OsString],
        cwd: &Path,
        deadline: Instant,
    ) -> Result<String, AppError> {
        let mut arguments = arguments.to_vec();
        arguments.extend([OsString::from("--repo"), OsString::from(&self.repository)]);
        self.invoke_command(&arguments, cwd, deadline)
    }

    #[cfg_attr(test, mutants::skip)] // Supervised GitHub process execution uses native boundary tests.
    fn invoke_command(
        &self,
        arguments: &[OsString],
        cwd: &Path,
        deadline: Instant,
    ) -> Result<String, AppError> {
        let environment = self
            .token
            .as_deref()
            .map(|token| ("GH_TOKEN", token))
            .into_iter()
            .collect::<Vec<_>>();
        for attempt in 1..=GITHUB_ATTEMPTS {
            match capture(
                self.executable.as_os_str(),
                arguments,
                cwd,
                &environment,
                self.output.diagnostics(),
                deadline,
            ) {
                Ok(output) => return Ok(output),
                Err(error)
                    if !cancelled()
                        && attempt < GITHUB_ATTEMPTS
                        && transient_process_error(&error)
                        && Native::deadline_after(RETRY_DELAY) < deadline =>
                {
                    self.output.line(format_args!(
                        "GitHub operation attempt {attempt} failed; retrying idempotent request: {error}"
                    ));
                    thread::sleep(RETRY_DELAY);
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the final attempt always returns")
    }

    // A missing release is an error: reconciliation must create it before binary planning.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn assets(&self, binary: &Binary, cwd: &Path) -> Result<Vec<Asset>, AppError> {
        self.assets_until(binary, cwd, Native::deadline_after(QUERY_BUDGET))
    }

    #[cfg_attr(test, mutants::skip)] // Native query deadline belongs to its caller's operation budget.
    pub(crate) fn assets_until(
        &self,
        binary: &Binary,
        cwd: &Path,
        deadline: Instant,
    ) -> Result<Vec<Asset>, AppError> {
        let output = self.invoke(
            &crp_native::command::strings(&["release", "view", &binary.tag, "--json", "assets"]),
            cwd,
            deadline,
        )?;
        Ok(serde_json::from_str::<Release>(&output)?.assets)
    }
}

impl SourceProvider for Github {
    // Real Git acquisition is covered by the exact-missing-source executable integration test.
    #[cfg_attr(test, mutants::skip)]
    fn fetch(&self, controller: &Path, commit: &str, deadline: Instant) -> Result<(), AppError> {
        // Fetch only the requested immutable commit from the configured repository, not
        // unrelated tag refs. Reset persistent credential helpers before installing the
        // invocation helper, and scope its token to this command rather than build children.
        // The LFS setting prevents incidental smudge activity in acquisition tooling; fetch
        // itself does not populate a working tree and this flag is not process isolation.
        let mut environment = vec![("GIT_LFS_SKIP_SMUDGE", OsStr::new("1"))];
        if let Some(token) = self.token.as_deref() {
            environment.push(("GH_TOKEN", token));
        }

        let arguments = crp_native::command::strings(&[
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
            "fetch",
            "--no-tags",
            &format!("https://github.com/{}.git", self.repository),
            commit,
        ]);
        for attempt in 1..=GITHUB_ATTEMPTS {
            match capture(
                OsStr::new("git"),
                &arguments,
                controller,
                &environment,
                self.output.diagnostics(),
                deadline,
            ) {
                Ok(_) => return Ok(()),
                Err(error)
                    if !cancelled()
                        && attempt < GITHUB_ATTEMPTS
                        && transient_process_error(&error)
                        && Native::deadline_after(RETRY_DELAY) < deadline =>
                {
                    self.output.line(format_args!(
                        "Git source fetch attempt {attempt} failed; retrying transient request: {error}"
                    ));
                    thread::sleep(RETRY_DELAY);
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the final fetch attempt returns")
    }
}

fn transient_process_error(error: &AppError) -> bool {
    if let Some((stdout, stderr)) = captured_output(error) {
        return transient_process_diagnostics(&format!("{stdout}\n{stderr}"));
    }
    error.find_source::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            ErrorKind::TimedOut
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
                | ErrorKind::BrokenPipe
        )
    })
}

fn transient_process_diagnostics(diagnostics: &str) -> bool {
    let text = diagnostics.to_ascii_lowercase();
    if let Some(status) = process_http_status(&text) {
        return status == StatusCode::REQUEST_TIMEOUT.as_u16()
            || StatusCode::from_u16(status).is_ok_and(|status| status.is_server_error());
    }
    [
        "timed out",
        "service unavailable",
        "bad gateway",
        "gateway time-out",
        "gateway timeout",
        "temporarily unavailable",
        "connection reset",
        "connection refused",
        "could not resolve host",
        "temporary failure in name resolution",
        "network is unreachable",
        "tls handshake",
        "unexpected eof",
        "early eof",
        "transfer closed with outstanding read data remaining",
        "input/output error",
        "i/o error",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// Extracts an explicit status from process diagnostics before considering fallback phrases.
fn process_http_status(text: &str) -> Option<u16> {
    const MARKER: &str = "the requested url returned error:";
    if let Some((_, suffix)) = text.split_once(MARKER) {
        return process_status_token(suffix.split_whitespace().next()?);
    }
    if let Some((_, suffix)) = text.split_once("http ") {
        return process_status_token(suffix.split_whitespace().next()?);
    }
    if let Some((_, suffix)) = text.split_once("http/") {
        let mut fields = suffix.split_whitespace();
        let version = fields.next()?;
        if version
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
        {
            return process_status_token(fields.next()?);
        }
    }
    None
}

fn process_status_token(value: &str) -> Option<u16> {
    value
        .trim_end_matches(|character: char| !character.is_ascii_digit())
        .parse()
        .ok()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::io;

    use serde_json::json;

    use super::*;
    use crate::publication::github::peel_tag;

    #[test]
    fn canonical_peeling_follows_nested_annotations_without_substituting_their_ids() {
        let outer = "a".repeat(40);
        let inner = "b".repeat(40);
        let commit = "c".repeat(40);
        let mut visited = Vec::new();
        let resolved = peel_tag(
            "release",
            json!({"object":{"type":"tag","sha":outer}}),
            |suffix| {
                visited.push(suffix.to_owned());
                if suffix == format!("/git/tags/{outer}") {
                    Ok(Some(json!({"object":{"type":"tag","sha":inner}})))
                } else {
                    assert_eq!(suffix, format!("/git/tags/{inner}"));
                    Ok(Some(json!({"object":{"type":"commit","sha":commit}})))
                }
            },
        )
        .unwrap();
        assert_eq!(resolved, commit);
        assert_eq!(
            visited,
            [format!("/git/tags/{outer}"), format!("/git/tags/{inner}")]
        );
    }

    #[test]
    fn canonical_peeling_preserves_query_failure_and_rejects_malformed_observations() {
        let error = peel_tag(
            "release",
            json!({"object":{"type":"tag","sha":"a".repeat(40)}}),
            |_| Err(io::Error::from(ErrorKind::ConnectionRefused).into()),
        )
        .unwrap_err();
        assert_eq!(
            error.find_source::<io::Error>().unwrap().kind(),
            ErrorKind::ConnectionRefused
        );
        peel_tag("release", json!({}), |_| panic!()).unwrap_err();
    }

    #[test]
    fn github_debug_retains_context_without_credential_material() {
        let github = Github::with_executable(
            "A/B".to_owned(),
            PathBuf::from("X"),
            Some(OsString::from("SECRET")),
            PublicationOutput::new("1.2.3", false, std::sync::Arc::new(crp_diag::Discard)),
        );
        let rendered = format!("{github:?}");
        assert!(rendered.contains("A/B"));
        assert!(rendered.contains("\"X\""));
        assert!(!rendered.contains("SECRET"));
    }

    #[test]
    fn blank_primary_tokens_do_not_hide_a_usable_fallback() {
        for primary in [None, Some(OsString::new()), Some(" \t\n".into())] {
            assert_eq!(
                Github::upload_token(primary, Some("fallback".into())),
                Some("fallback".into())
            );
        }
        assert_eq!(
            Github::upload_token(Some("primary".into()), Some("fallback".into())),
            Some("primary".into()),
        );
        assert!(Github::upload_token(Some(" ".into()), Some("\t".into())).is_none());
        assert!(Github::upload_token(None, None).is_none());
    }

    #[test]
    fn process_retries_preserve_permanent_command_failures() {
        for message in [
            "HTTP 503 Service Unavailable",
            "HTTP 503: Service Unavailable",
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/2 408 Request Timeout",
            "The requested URL returned error: 503",
            "early EOF",
            "transfer closed with outstanding read data remaining",
            "connection reset by peer",
            "unexpected EOF",
            "Input/output error (os error 5)",
        ] {
            assert!(transient_process_diagnostics(message));
        }
        for message in [
            "HTTP 401 Bad credentials",
            "gh: failure (HTTP 404)",
            "The requested URL returned error: 429",
            "HTTP 404 Not Found",
            "The requested URL returned error: 404",
            "RPC failed; HTTP 403",
            "HTTP 403 Forbidden: https://github.com/example/timeout",
            "HTTP 422 Validation Failed",
            "HTTP/1.1 403 Forbidden: service unavailable",
            "HTTP/2 404 Not Found: bad gateway",
            "release already exists",
        ] {
            assert!(!transient_process_diagnostics(message));
        }
        assert!(transient_process_error(
            &io::Error::from(ErrorKind::ConnectionReset).into()
        ));
        for kind in [ErrorKind::PermissionDenied, ErrorKind::NotFound] {
            assert!(!transient_process_error(&io::Error::from(kind).into()));
        }
    }
}

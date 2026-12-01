use std::any::type_name;
use std::collections::BTreeSet;
use std::fmt::{self, Debug, Formatter};
use std::time::Duration;
use std::{env, thread};

use crp_workspace::identity::immutable_commit;
use ohno::AppError;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Method, StatusCode, redirect, retry};
use semver::Version;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::PublicationOutput;
use crate::publication::binaries::model::Asset;
use crate::publication::context::WorkflowRun;
use crate::publication::manifest::InvalidManifest;

/// The GitHub REST boundary is independent of source/version policy.
pub struct Github {
    client: Client,
    repository: String,
    endpoint: String,
    token: Option<String>,
    retry_pause: fn(Duration),
}

impl Github {
    // The run is the issue identity; attempts replace and reopen its latest recovery handoff.
    #[cfg_attr(test, mutants::skip)] // Issue transport is exercised by a loopback boundary test.
    pub fn report_failure(&self, context: WorkflowRun, body: &str) -> Result<(), AppError> {
        // This deliberately chosen allowance balances useful discovery with quota consumption;
        // it is not derived from a guaranteed issue count or the caller's job timeout.
        // Exceeding the budget is an error,
        // never permission to create a duplicate report after incomplete discovery.
        const MAX_PAGES: usize = 10;
        let title = format!("Release failed: workflow run {}", context.run_id);
        let marker = format!("<!-- cargo-release-plan:{}:", context.run_id);
        let creator = self.report_creator()?;
        let mut issue = None;
        for page in 1..=MAX_PAGES {
            let issues = self
                .get(&format!(
                    "/issues?state=all&creator={creator}&per_page={PAGE_SIZE}&page={page}"
                ))?
                .ok_or_else(|| GithubResourceMissing::new("repository issues".to_owned()))?;
            let issues: Vec<Value> = decode(issues, &format!("failure issue page {page}"))?;
            for candidate in &issues {
                if let Some(number) = report_issue(candidate, &creator, &title, &marker)?
                    && issue.replace(number).is_some()
                {
                    return Err(AmbiguousFailureReport::new(context.run_id.get()).into());
                }
            }
            if issues.len() < PAGE_SIZE {
                break;
            }
            if page == MAX_PAGES {
                return Err(FailureReportSearchIncomplete::new().into());
            }
        }
        let marker = format!(
            "<!-- cargo-release-plan:{}:{} -->",
            context.run_id, context.run_attempt
        );
        let body = issue_body(
            body,
            &marker,
            &format!(
                "https://github.com/{}/actions/runs/{}",
                self.repository, context.run_id,
            ),
        )?;
        match issue {
            Some(number) => {
                self.request(
                    &Method::PATCH,
                    &format!("/issues/{number}"),
                    Some(&json!({"body":body,"state":"open"})),
                )?;
            }
            None => {
                self.request(
                    &Method::POST,
                    "/issues",
                    Some(&json!({"title":title,"body":body})),
                )?;
            }
        }
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)] // Token ownership is acquired from the authenticated API.
    fn report_creator(&self) -> Result<String, AppError> {
        let token = self.token.as_ref().ok_or_else(GithubTokenMissing::new)?;
        let url = format!("{}/user", self.endpoint);
        let response = self.exchange(&Method::GET, &url, "/user", Some(token), None)?;
        // Installation tokens have no user endpoint. Only the provider-owned Actions bot is
        // eligible in that case; arbitrary issue text or another bot cannot claim ownership.
        if response.status == StatusCode::FORBIDDEN && !github_rate_limited(&response) {
            return Ok("github-actions[bot]".to_owned());
        }
        if !response.status.is_success() {
            return Err(GithubHttpStatus::new(
                Method::GET.to_string(),
                "/user".to_owned(),
                response.status,
                write_retry(&response),
            )
            .into());
        }
        let identity: ReportCreator = decode_json(&response.body, "authenticated issue creator")?;
        Ok(identity.login)
    }

    #[cfg_attr(test, mutants::skip)] // Environment and HTTP setup are integration boundaries.
    pub fn new(repository: &str, output: &PublicationOutput) -> Result<Self, AppError> {
        Self::with_endpoint(
            "https://api.github.com",
            repository,
            select_token(env::var("GH_TOKEN").ok(), env::var("GITHUB_TOKEN").ok()),
            output,
        )
    }

    /// Internal transport injection used by loopback integration tests.
    #[cfg_attr(test, mutants::skip)] // Real client setup and repository response validation.
    pub fn with_endpoint(
        endpoint: &str,
        repository: &str,
        token: Option<String>,
        output: &PublicationOutput,
    ) -> Result<Self, AppError> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(output.user_agent())
            // Redirect and retry decisions belong to this method-aware policy. A redirect
            // must not turn a write into a different request, and reqwest must not stack an
            // independent retry budget below the semantic policy.
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .build()
            .map_err(GithubTransportError::caused_by)?;
        let github = Self {
            client,
            repository: repository.to_owned(),
            endpoint: endpoint.to_owned(),
            token: token.filter(|value| !value.trim().is_empty()),
            retry_pause: thread::sleep,
        };
        let identity: RepositoryIdentity = decode(
            github
                .get("")?
                .ok_or_else(|| GithubResourceMissing::new("repository".to_owned()))?,
            "configured repository",
        )?;
        if !identity.full_name.eq_ignore_ascii_case(repository) {
            return Err(InvalidManifest::new(
                "GitHub repository identity differs from publication configuration".to_owned(),
            )
            .into());
        }
        Ok(github)
    }

    #[cfg_attr(test, mutants::skip)] // Pass-through to the real HTTP boundary.
    pub(crate) fn get(&self, suffix: &str) -> Result<Option<Value>, AppError> {
        self.request(&Method::GET, suffix, None)
    }

    #[cfg_attr(test, mutants::skip)] // HTTP behavior is covered by loopback integration tests.
    fn request(
        &self,
        method: &Method,
        suffix: &str,
        body: Option<&Value>,
    ) -> Result<Option<Value>, AppError> {
        let url = format!("{}/repos/{}{}", self.endpoint, self.repository, suffix);
        if self.token.is_none() && method != Method::GET {
            return Err(GithubTokenMissing::new().into());
        }
        let response = self.exchange(method, &url, suffix, self.token.as_deref(), body)?;
        if response.status == StatusCode::NOT_FOUND && method == Method::GET {
            return Ok(None);
        }
        if !response.status.is_success() {
            return Err(GithubHttpStatus::new(
                method.to_string(),
                suffix.to_owned(),
                response.status,
                write_retry(&response),
            )
            .into());
        }
        decode_json(&response.body, suffix).map(Some)
    }

    /// Executes one REST operation with retries restricted to replay-safe methods.
    #[cfg_attr(test, mutants::skip)] // Real exchanges are loopback integration boundaries.
    fn exchange(
        &self,
        method: &Method,
        url: &str,
        resource: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Result<HttpResponse, AppError> {
        let retry_safe = matches!(*method, Method::GET | Method::PATCH);
        let mut delays = RETRY_DELAYS.into_iter();
        let mut previous_delay = None;
        loop {
            let fallback = retry_safe.then(|| delays.next()).flatten();
            let mut request = self
                .client
                .request(method.clone(), url)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = match request.send() {
                Ok(response) => response,
                Err(error) => {
                    if let Some(delay) = fallback.filter(|_| retryable_transport_error(&error)) {
                        (self.retry_pause)(delay);
                        previous_delay = Some(delay);
                        continue;
                    }
                    return Err(GithubRequestError::caused_by(
                        method.to_string(),
                        resource.to_owned(),
                        error,
                    )
                    .into());
                }
            };
            let status = response.status();
            let headers = response.headers().clone();
            let body = match response.bytes() {
                Ok(body) => body.to_vec(),
                Err(error) => {
                    let metadata = HttpResponse {
                        status,
                        headers,
                        body: Vec::new(),
                    };
                    let retry = body_retry_delay(
                        &metadata,
                        fallback,
                        previous_delay,
                        retryable_transport_error(&error),
                    );
                    if let Some(delay) = retry {
                        (self.retry_pause)(delay);
                        previous_delay = Some(delay);
                        continue;
                    }
                    return Err(GithubResponseError::caused_by(
                        method.to_string(),
                        resource.to_owned(),
                        write_body_retry(&metadata, &error),
                        error,
                    )
                    .into());
                }
            };
            let response = HttpResponse {
                status,
                headers,
                body,
            };
            if let Some(delay) =
                fallback.and_then(|delay| retry_delay(&response, delay, previous_delay))
            {
                (self.retry_pause)(delay);
                previous_delay = Some(delay);
                continue;
            }
            return Ok(response);
        }
    }

    #[cfg_attr(test, mutants::skip)] // Resolves actual forge objects; orchestration uses the Forge fake.
    pub fn tag(&self, tag: &str) -> Result<Option<String>, AppError> {
        let Some(value) = self.get(&format!("/git/ref/tags/{tag}"))? else {
            return Ok(None);
        };
        peel_tag(tag, value, |suffix| self.get(suffix)).map(Some)
    }

    #[cfg_attr(test, mutants::skip)] // REST acquisition; the release guard has in-process tests.
    fn ensure_release(
        &self,
        tag: &str,
        version: &str,
        source: &str,
        dry_run: bool,
    ) -> Result<Option<Release>, AppError> {
        const ATTEMPTS: usize = 3;
        if let Some(value) = self.get(&format!("/releases/tags/{tag}"))? {
            return Ok(Some(Release::parse(value, tag, version)?));
        }
        if dry_run {
            return Ok(None);
        }
        // If the established tag disappears, the API must not choose a moving default-branch
        // commit as an implicit replacement source.
        for attempt in 1..=ATTEMPTS {
            let result = self.request(
                &Method::POST,
                "/releases",
                Some(&json!({
                    "tag_name": tag, "target_commitish": source, "name": tag, "draft": false,
                    "prerelease": !Version::parse(version)?.pre.is_empty()
                })),
            );
            let retry = result
                .as_ref()
                .err()
                .map_or(WriteRetry::None, write_retry_error);
            let result = match (result, retry) {
                (Err(error), WriteRetry::Blocked) => return Err(error),
                (result, _) => result,
            };
            if let WriteRetry::Wait(delay) = retry {
                (self.retry_pause)(delay);
            }
            // Creation can succeed despite a lost response, or another writer can create the
            // release. Only a validated observation recovers success; failed confirmation must
            // retain the original write failure as well as its own cause.
            match confirm_release(result, tag, version, || {
                self.get(&format!("/releases/tags/{tag}"))
            }) {
                Ok(release) => return Ok(Some(release)),
                Err(error)
                    if matches!(retry, WriteRetry::Wait(_))
                        && attempt < ATTEMPTS
                        && error.find_source::<ReleaseConfirmationFailed>().is_none() => {}
                Err(error) => return Err(error),
            }
        }
        unreachable!("the final release attempt returns")
    }

    #[cfg_attr(test, mutants::skip)] // HTTP pagination is exercised with a full first-page fixture.
    fn assets(&self, release: &Release) -> Result<Vec<Asset>, AppError> {
        // GitHub's asset-list endpoint is paginated; unrelated manually uploaded assets
        // must not hide one of the archive/checksum pairs this process owns.
        let mut assets = Vec::new();
        let mut page = 1_usize;
        loop {
            let value = self
                .get(&format!(
                    "/releases/{}/assets?per_page={PAGE_SIZE}&page={page}",
                    release.id
                ))?
                .ok_or_else(|| GithubResourceMissing::new("release assets".to_owned()))?;
            let entries: Vec<Asset> =
                decode(value, &format!("release {} asset page {page}", release.id))?;
            let complete = entries.len() < PAGE_SIZE;
            assets.extend(entries);
            if complete {
                return Ok(assets);
            }
            page = page
                .checked_add(1)
                .ok_or_else(GithubPaginationOverflow::new)?;
        }
    }
}

impl Debug for Github {
    #[cfg_attr(test, mutants::skip)] // Redaction is checked on the loopback client fixture.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("repository", &self.repository)
            .finish_non_exhaustive()
    }
}

impl Forge for Github {
    #[cfg_attr(test, mutants::skip)] // Native forwarding; the reconciliation sequence uses FakeForge.
    fn tag(&self, tag: &str) -> Result<Option<String>, AppError> {
        Self::tag(self, tag)
    }

    #[cfg_attr(test, mutants::skip)]
    fn create_tag(&self, tag: &str, source: &str) -> Result<(), AppError> {
        self.request(
            &Method::POST,
            "/git/refs",
            Some(&json!({
                "ref":format!("refs/tags/{tag}"),"sha":source
            })),
        )?;
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    fn write_retry(&self, error: &AppError) -> WriteRetry {
        write_retry_error(error)
    }

    #[cfg_attr(test, mutants::skip)]
    fn ensure_release(
        &self,
        tag: &str,
        version: &str,
        source: &str,
        dry_run: bool,
    ) -> Result<Option<Release>, AppError> {
        Self::ensure_release(self, tag, version, source, dry_run)
    }

    #[cfg_attr(test, mutants::skip)]
    fn assets(&self, release: &Release) -> Result<Vec<Asset>, AppError> {
        Self::assets(self, release)
    }
}

/// Supplies forge observations and writes to the in-process reconciliation sequence.
pub(crate) trait Forge {
    fn tag(&self, tag: &str) -> Result<Option<String>, AppError>;
    fn create_tag(&self, tag: &str, source: &str) -> Result<(), AppError>;
    fn write_retry(&self, error: &AppError) -> WriteRetry;
    fn ensure_release(
        &self,
        tag: &str,
        version: &str,
        source: &str,
        dry_run: bool,
    ) -> Result<Option<Release>, AppError>;
    fn assets(&self, release: &Release) -> Result<Vec<Asset>, AppError>;
}

/// A forge release validated against the requested tag before its assets are inspected.
#[derive(Debug, Deserialize)]
pub(crate) struct Release {
    id: u64,
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

impl Release {
    pub(crate) fn parse(value: Value, tag: &str, version: &str) -> Result<Self, AppError> {
        let release: Self = decode(value, &format!("release for {tag}"))?;
        if release.tag_name != tag
            || release.draft
            || release.prerelease != !Version::parse(version)?.pre.is_empty()
        {
            return Err(ReleaseMismatch::new(tag.to_owned(), version.to_owned()).into());
        }
        Ok(release)
    }
}

/// Resolves acquired lightweight or annotated tag evidence identically for both forge adapters.
pub(crate) fn peel_tag(
    tag: &str,
    reference: Value,
    mut get: impl FnMut(&str) -> Result<Option<Value>, AppError>,
) -> Result<String, AppError> {
    let reference: GitReference = decode(reference, &format!("tag reference {tag}"))?;
    let mut object = reference.object;
    let mut seen = BTreeSet::new();
    while object.kind == "tag" {
        if !immutable_commit(&object.sha) {
            return Err(InvalidTagIdentity::new(tag.to_owned(), "invalid tag object").into());
        }
        let previous = seen.len();
        if !seen.insert(object.sha.clone()) {
            return Err(InvalidTagIdentity::new(tag.to_owned(), "repeated tag object").into());
        }
        debug_assert!(
            seen.len() > previous,
            "another lookup requires a newly visited tag object"
        );
        let value = get(&format!("/git/tags/{}", object.sha))?
            .ok_or_else(|| GithubResourceMissing::new(tag.to_owned()))?;
        object =
            decode::<GitReference>(value, &format!("annotated tag object {}", object.sha))?.object;
    }
    if object.kind != "commit" || !immutable_commit(&object.sha) {
        return Err(
            InvalidTagIdentity::new(tag.to_owned(), "expected a full commit identity").into(),
        );
    }
    Ok(object.sha)
}

// Use the REST maximum to minimize requests; full pages require a subsequent observation.
const PAGE_SIZE: usize = 100;
// An operational allowance for control-plane reads and writes, not native asset uploads.
// This is a deliberately chosen latency allowance, not a guaranteed total job-time reserve:
// sequential requests can consume multiple allowances.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Bounded backoff for replay-safe GitHub requests.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(200), Duration::from_millis(800)];

/// GitHub's documented maximum for a bounded secondary-limit retry wait.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

// A write response with no server minimum receives a short bounded delay before its
// confirming read. GitHub's explicit Retry-After minimum replaces this fallback.
const WRITE_RETRY_DELAY: Duration = Duration::from_secs(5);

// GitHub limits issue bodies by character count. A UTF-8 byte limit is conservative for
// non-ASCII diagnostics and leaves the exact full report in the workflow artifact.
const ISSUE_BODY_BYTES: usize = 65_536;

fn issue_body(body: &str, marker: &str, run: &str) -> Result<String, AppError> {
    let suffix = format!("\n{marker}");
    if body
        .len()
        .checked_add(suffix.len())
        .is_some_and(|length| length <= ISSUE_BODY_BYTES)
    {
        return Ok(format!("{body}{suffix}"));
    }
    let notice = format!(
        "\n\nFurther report details were omitted from this issue. Keep the original publication artifacts, correct the observed blocker and retry the original run. The complete publication report is retained with the workflow artifacts: {run}\n{marker}",
    );
    let available = ISSUE_BODY_BYTES
        .checked_sub(notice.len())
        .ok_or_else(IssueSummaryTooLarge::new)?;
    let end = body.floor_char_boundary(available.min(body.len()));
    let prefix = body
        .get(..end)
        .expect("the prefix ends at a UTF-8 boundary within the body");
    Ok(format!("{prefix}{notice}"))
}

fn confirm_release(
    operation: Result<Option<Value>, AppError>,
    tag: &str,
    version: &str,
    observe: impl FnOnce() -> Result<Option<Value>, AppError>,
) -> Result<Release, AppError> {
    match operation {
        Ok(value) => Release::parse(
            value.ok_or_else(|| GithubResourceMissing::new(tag.to_owned()))?,
            tag,
            version,
        ),
        Err(operation) => match observe().and_then(|value| {
            value
                .map(|value| Release::parse(value, tag, version))
                .transpose()
        }) {
            Ok(Some(release)) => Ok(release),
            Ok(None) => Err(operation),
            Err(confirmation) => {
                Err(
                    ReleaseConfirmationFailed::caused_by(tag.to_owned(), confirmation, operation)
                        .into(),
                )
            }
        },
    }
}

/// A failed write has an unknown result when its validating read-back also fails.
#[ohno::error]
#[display("release {tag} confirmation also failed: {confirmation}")]
struct ReleaseConfirmationFailed {
    tag: String,
    confirmation: AppError,
}

#[ohno::error]
#[display("publication issue identity and omission notice exceed GitHub's body limit")]
struct IssueSummaryTooLarge;

fn select_token(primary: Option<String>, fallback: Option<String>) -> Option<String> {
    primary
        .filter(|value| !value.trim().is_empty())
        .or_else(|| fallback.filter(|value| !value.trim().is_empty()))
}

fn decode<T: DeserializeOwned>(value: Value, resource: &str) -> Result<T, AppError> {
    serde_json::from_value(value)
        .map_err(|error| GithubDecodeError::caused_by(resource.to_owned(), error).into())
}

fn decode_json<T: DeserializeOwned>(value: &[u8], resource: &str) -> Result<T, AppError> {
    serde_json::from_slice(value)
        .map_err(|error| GithubDecodeError::caused_by(resource.to_owned(), error).into())
}

/// Selects a bounded wait for transient responses after the complete body is available.
fn retry_delay(
    response: &HttpResponse,
    fallback: Duration,
    previous_delay: Option<Duration>,
) -> Option<Duration> {
    if github_primary_limit_exhausted(response) {
        return None;
    }
    let rate_limited = github_rate_limited(response);
    let transient = rate_limited
        || response.status == StatusCode::REQUEST_TIMEOUT
        || response.status.is_server_error();
    if !transient {
        return None;
    }
    let delay = if let Some(value) = response.headers.get(RETRY_AFTER) {
        let seconds = value.to_str().ok()?.parse::<u64>().ok()?;
        Duration::from_secs(seconds)
    } else if rate_limited {
        MAX_RETRY_AFTER
    } else {
        fallback
    };
    let delay = if let Some(previous) = previous_delay.filter(|_| rate_limited) {
        const BACKOFF_MULTIPLIER: u32 = 2;
        delay.max(previous.checked_mul(BACKOFF_MULTIPLIER)?)
    } else {
        delay
    };
    (delay <= MAX_RETRY_AFTER).then_some(delay)
}

fn secondary_rate_limit(body: &[u8]) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    body.get("message")
        .and_then(Value::as_str)
        .is_some_and(|message| message.contains("secondary rate limit"))
}

fn github_primary_limit_exhausted(response: &HttpResponse) -> bool {
    response
        .headers
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value == "0")
}

fn github_rate_limited(response: &HttpResponse) -> bool {
    github_primary_limit_exhausted(response)
        || response.status == StatusCode::TOO_MANY_REQUESTS
        || (response.status == StatusCode::FORBIDDEN
            && (response.headers.contains_key(RETRY_AFTER) || secondary_rate_limit(&response.body)))
}

fn write_retry(response: &HttpResponse) -> WriteRetry {
    let transient = github_rate_limited(response)
        || response.status == StatusCode::REQUEST_TIMEOUT
        || response.status.is_server_error();
    if !transient {
        return WriteRetry::None;
    }
    retry_delay(response, WRITE_RETRY_DELAY, None).map_or(WriteRetry::Blocked, WriteRetry::Wait)
}

/// Selects a complete-request retry delay while retaining the response's server minimum.
fn body_retry_delay(
    response: &HttpResponse,
    fallback: Option<Duration>,
    previous_delay: Option<Duration>,
    transport_retryable: bool,
) -> Option<Duration> {
    let fallback = fallback?;
    if !transport_retryable || github_primary_limit_exhausted(response) {
        return None;
    }
    if github_rate_limited(response)
        || response.status == StatusCode::REQUEST_TIMEOUT
        || response.status.is_server_error()
    {
        retry_delay(response, fallback, previous_delay)
    } else {
        Some(fallback)
    }
}

/// Carries response-aware replay policy into uncertain-write reconciliation.
fn write_body_retry(response: &HttpResponse, error: &reqwest::Error) -> WriteRetry {
    if !retryable_transport_error(error) {
        return WriteRetry::None;
    }
    if github_primary_limit_exhausted(response) {
        return WriteRetry::Blocked;
    }
    if github_rate_limited(response)
        || response.status == StatusCode::REQUEST_TIMEOUT
        || response.status.is_server_error()
    {
        write_retry(response)
    } else {
        WriteRetry::Wait(WRITE_RETRY_DELAY)
    }
}

fn retryable_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout()
        || error.is_connect()
        || error.is_request()
        || error.is_body()
        || error.is_decode()
}

/// Selects the minimum delay before confirming or replaying an uncertain write.
pub(crate) fn write_retry_error(error: &AppError) -> WriteRetry {
    if let Some(response) = error.find_source::<GithubResponseError>() {
        return response.write_retry;
    }
    if let Some(status) = error.find_source::<GithubHttpStatus>() {
        return status.write_retry;
    }
    if error
        .find_source::<reqwest::Error>()
        .is_some_and(retryable_transport_error)
    {
        return WriteRetry::Wait(WRITE_RETRY_DELAY);
    }
    WriteRetry::None
}

fn report_issue(
    value: &Value,
    creator: &str,
    title: &str,
    marker: &str,
) -> Result<Option<u64>, AppError> {
    if value.get("title").and_then(Value::as_str) != Some(title)
        || value.get("pull_request").is_some()
        || value.pointer("/user/login").and_then(Value::as_str) != Some(creator)
        || !value
            .get("body")
            .and_then(Value::as_str)
            .is_some_and(|body| body.contains(marker))
    {
        return Ok(None);
    }
    value
        .get("number")
        .and_then(Value::as_u64)
        .map(Some)
        .ok_or_else(|| GithubResourceMissing::new("failure issue number".to_owned()).into())
}

/// The API-controlled owner of reports written with a user credential.
#[derive(Deserialize)]
struct ReportCreator {
    login: String,
}

#[ohno::error]
#[display("GitHub release for {tag} must be public and match version {version} prerelease status")]
struct ReleaseMismatch {
    tag: String,
    version: String,
}

#[ohno::error]
#[display("cannot decode GitHub resource {resource}")]
struct GithubDecodeError {
    resource: String,
}

/// Carries safe operation identity while the original transport error remains its cause.
#[ohno::error]
#[display("GitHub {method} {resource} could not complete")]
struct GithubRequestError {
    method: String,
    resource: String,
}

/// Retains response metadata when a complete body cannot be acquired.
#[ohno::error]
#[display("GitHub {method} {resource} response body could not complete")]
struct GithubResponseError {
    method: String,
    resource: String,
    write_retry: WriteRetry,
}

/// Carries an HTTP failure without retaining a server body that might contain credentials.
#[ohno::error]
#[display("GitHub {method} {resource} returned HTTP {status}")]
struct GithubHttpStatus {
    method: String,
    resource: String,
    status: StatusCode,
    write_retry: WriteRetry,
}

/// Governs whether an uncertain write may reach confirmation or replay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteRetry {
    None,
    Wait(Duration),
    Blocked,
}

/// Remote ref evidence is not a valid peeled release commit.
#[ohno::error]
#[display("cannot verify GitHub tag {tag}: {reason}")]
struct InvalidTagIdentity {
    tag: String,
    reason: &'static str,
}

#[ohno::error]
#[display("GitHub release asset pagination overflow")]
struct GithubPaginationOverflow;

#[ohno::error]
#[display("multiple owned failure issues identify workflow run {run}")]
struct AmbiguousFailureReport {
    run: u64,
}

#[ohno::error]
#[display("failure issue discovery exceeded its request budget; no issue was changed")]
struct FailureReportSearchIncomplete;

/// Confirms that the REST endpoint identifies the configured publication repository.
#[derive(Deserialize)]
struct RepositoryIdentity {
    full_name: String,
}

/// Carries the object reached through a tag reference or an annotated tag.
#[derive(Deserialize)]
struct GitReference {
    object: GitObject,
}

/// Identifies the next tag object to peel or the final commit to validate.
#[derive(Deserialize)]
struct GitObject {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

#[ohno::error]
#[display("GitHub request could not complete")]
struct GithubTransportError;

struct HttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

#[ohno::error]
#[display("required GitHub resource is missing: {resource}")]
pub(crate) struct GithubResourceMissing {
    resource: String,
}

#[ohno::error]
#[display("GitHub writes require the invocation's GH_TOKEN or GITHUB_TOKEN")]
struct GithubTokenMissing;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::io;

    use reqwest::header::{HeaderName, HeaderValue};

    use super::*;

    fn response(status: StatusCode) -> HttpResponse {
        HttpResponse {
            status,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }
    }

    #[test]
    fn retries_transient_reads_but_preserves_semantic_statuses() {
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert_eq!(
                retry_delay(&response(status), Duration::from_millis(200), None),
                if status == StatusCode::TOO_MANY_REQUESTS {
                    Some(MAX_RETRY_AFTER)
                } else {
                    Some(Duration::from_millis(200))
                }
            );
        }
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert_eq!(
                retry_delay(&response(status), Duration::from_millis(200), None),
                None
            );
            let error: AppError = GithubHttpStatus::new(
                Method::POST.to_string(),
                "/write".to_owned(),
                status,
                WriteRetry::None,
            )
            .into();
            assert_eq!(write_retry_error(&error), WriteRetry::None);
        }
    }

    #[test]
    fn secondary_rate_limit_policy_uses_bounded_server_guidance() {
        let mut response = HttpResponse {
            status: StatusCode::FORBIDDEN,
            headers: HeaderMap::new(),
            body: br#"{"message":"You have exceeded a secondary rate limit."}"#.to_vec(),
        };
        response
            .headers
            .insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(
            retry_delay(&response, Duration::from_millis(200), None),
            Some(Duration::from_secs(5))
        );
        response.headers.insert(
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("0"),
        );
        assert_eq!(
            retry_delay(&response, Duration::from_millis(200), None),
            None
        );
    }

    #[test]
    fn write_replay_preserves_server_minimum_and_blocks_excessive_waits() {
        let mut throttled = response(StatusCode::TOO_MANY_REQUESTS);
        throttled
            .headers
            .insert(RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(
            write_retry(&throttled),
            WriteRetry::Wait(Duration::from_secs(30))
        );
        throttled
            .headers
            .insert(RETRY_AFTER, HeaderValue::from_static("61"));
        assert_eq!(write_retry(&throttled), WriteRetry::Blocked);

        let mut exhausted = response(StatusCode::FORBIDDEN);
        exhausted.headers.insert(
            HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("0"),
        );
        assert!(github_rate_limited(&exhausted));
        assert_eq!(write_retry(&exhausted), WriteRetry::Blocked);
    }

    #[test]
    fn response_body_failure_reuses_response_status_and_delay() {
        let fallback = Some(Duration::from_millis(200));
        let mut throttled = response(StatusCode::SERVICE_UNAVAILABLE);
        throttled
            .headers
            .insert(RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(
            body_retry_delay(&throttled, fallback, None, true),
            Some(Duration::from_secs(30))
        );

        let successful = response(StatusCode::OK);
        assert_eq!(
            body_retry_delay(&successful, fallback, None, true),
            fallback
        );
        throttled
            .headers
            .insert(RETRY_AFTER, HeaderValue::from_static("61"));
        assert_eq!(body_retry_delay(&throttled, fallback, None, true), None);

        let error: AppError = GithubResponseError::caused_by(
            Method::POST.to_string(),
            "/git/refs".to_owned(),
            WriteRetry::Wait(Duration::from_secs(30)),
            io::Error::from(io::ErrorKind::ConnectionReset),
        )
        .into();
        assert_eq!(
            write_retry_error(&error),
            WriteRetry::Wait(Duration::from_secs(30))
        );
    }

    #[test]
    fn issue_summary_preserves_identity_and_bounds_many_or_large_unicode_details() {
        let marker = "<!-- cargo-release-plan:123:1 -->";
        let run = "https://github.com/example/tools/actions/runs/123";
        let small = "failure details";
        assert_eq!(
            issue_body(small, marker, run).unwrap(),
            format!("{small}\n{marker}")
        );
        for body in [
            "- package failure\n".repeat(10_000),
            format!("Important failure: {}", "é".repeat(ISSUE_BODY_BYTES)),
        ] {
            let result = issue_body(&body, marker, run).unwrap();
            assert!(result.len() <= ISSUE_BODY_BYTES);
            assert!(result.starts_with(body.lines().next().unwrap().get(..16).unwrap()));
            assert!(result.ends_with(marker));
            assert!(result.contains(run));
            assert!(result.contains("omitted"));
        }
    }

    #[test]
    fn failed_release_creation_keeps_both_causes_unless_observation_proves_success() {
        let operation = || Err(GithubResourceMissing::new("write".to_owned()).into());
        let error = confirm_release(operation(), "tag", "1.0.0", || {
            Err(IssueSummaryTooLarge::new().into())
        })
        .unwrap_err();
        assert!(error.find_source::<GithubResourceMissing>().is_some());
        assert!(
            error
                .find_source::<ReleaseConfirmationFailed>()
                .unwrap()
                .confirmation
                .find_source::<IssueSummaryTooLarge>()
                .is_some()
        );
        confirm_release(operation(), "tag", "1.0.0", || {
            Ok(Some(json!({
                "id":1,"tag_name":"tag","draft":false,"prerelease":false,
            })))
        })
        .unwrap();
        assert!(
            confirm_release(operation(), "tag", "1.0.0", || Ok(None))
                .unwrap_err()
                .find_source::<GithubResourceMissing>()
                .is_some()
        );
    }

    #[test]
    fn tag_peeling_requires_a_commit_and_rejects_cycles_and_missing_objects() {
        let direct = json!({"object":{"type":"commit","sha":"a".repeat(40)}});
        assert_eq!(
            peel_tag("tag", direct, |_| panic!("a commit needs no lookup")).unwrap(),
            "a".repeat(40)
        );
        let annotated = json!({"object":{"type":"tag","sha":"b".repeat(40)}});
        let mut lookups = Vec::new();
        let commit = peel_tag("tag", annotated.clone(), |suffix| {
            lookups.push(suffix.to_owned());
            Ok(Some(
                json!({"object":{"type":"commit","sha":"a".repeat(40)}}),
            ))
        })
        .unwrap();
        assert_eq!(commit, "a".repeat(40));
        assert_eq!(lookups, [format!("/git/tags/{}", "b".repeat(40))]);
        peel_tag("tag", annotated.clone(), |_| Ok(None)).unwrap_err();
        peel_tag("tag", annotated.clone(), |_| Ok(Some(annotated.clone()))).unwrap_err();
        for (kind, sha) in [
            ("tree", "a".repeat(40)),
            ("commit", "short".to_owned()),
            ("tag", "short".to_owned()),
        ] {
            peel_tag("tag", json!({"object":{"type":kind,"sha":sha}}), |_| {
                panic!("invalid objects need no lookup")
            })
            .unwrap_err();
        }
    }

    #[test]
    fn existing_release_must_be_public_and_attached_to_the_requested_tag() {
        Release::parse(
            json!({"id":1,"tag_name":"expected","draft":false,"prerelease":false}),
            "expected",
            "1.0.0",
        )
        .unwrap();
        for (tag, draft) in [
            ("different", false),
            ("expected", true),
            ("different", true),
        ] {
            Release::parse(
                json!({"id":1,"tag_name":tag,"draft":draft,"prerelease":false}),
                "expected",
                "1.0.0",
            )
            .unwrap_err();
        }
    }

    #[test]
    fn release_classification_matches_the_requested_version() {
        for version in ["1.0.0", "1.0.0-beta.1"] {
            for prerelease in [false, true] {
                let result = Release::parse(
                    json!({"id":1,"tag_name":"tag","draft":false,"prerelease":prerelease}),
                    "tag",
                    version,
                );
                assert_eq!(result.is_ok(), prerelease == version.contains('-'));
            }
        }
    }

    #[test]
    fn blank_tokens_do_not_suppress_fallback() {
        for blank in ["", " \t"] {
            assert_eq!(
                select_token(Some(blank.into()), Some("fallback".into())).as_deref(),
                Some("fallback")
            );
            assert!(select_token(Some(blank.into()), Some(blank.into())).is_none());
        }
        assert_eq!(
            select_token(Some("primary".into()), Some("fallback".into())).as_deref(),
            Some("primary")
        );
    }

    #[test]
    fn issue_markers_do_not_establish_ownership() {
        let title = "Release failed";
        let marker = "<!-- run:1:";
        for creator in ["owner", "other"] {
            let issue = json!({"number":7,"title":title,"body":marker,"user":{"login":creator}});
            assert_eq!(
                report_issue(&issue, "owner", title, marker).unwrap(),
                (creator == "owner").then_some(7)
            );
        }
        let issue = json!({"number":7,"title":title,"body":marker,"user":{"login":"owner"},"pull_request":{}});
        assert!(
            report_issue(&issue, "owner", title, marker)
                .unwrap()
                .is_none()
        );
    }
}

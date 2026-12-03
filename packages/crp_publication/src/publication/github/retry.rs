use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::Value;

/// Bounded decisions shared by GitHub REST and OIDC response policies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RetryDecision {
    None,
    Wait(Duration),
    Blocked,
}

/// GitHub's bounded maximum for a secondary-limit or explicit retry wait.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Classifies one complete or body-failed response without hiding permanent statuses.
pub(crate) fn response_retry(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    fallback: Duration,
    previous_delay: Option<Duration>,
    body_failed: bool,
) -> RetryDecision {
    if primary_limit_exhausted(headers) {
        return RetryDecision::Blocked;
    }
    let rate_limited = rate_limited(status, headers, body);
    let transient =
        rate_limited || status == StatusCode::REQUEST_TIMEOUT || status.is_server_error();
    if !transient {
        return if status.is_success() && body_failed {
            RetryDecision::Wait(fallback)
        } else {
            RetryDecision::None
        };
    }
    let delay = if let Some(value) = headers.get(RETRY_AFTER) {
        let Some(seconds) = value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return RetryDecision::Blocked;
        };
        Duration::from_secs(seconds)
    } else if rate_limited {
        MAX_RETRY_AFTER
    } else {
        fallback
    };
    let delay = if let Some(previous) = previous_delay.filter(|_| rate_limited) {
        const BACKOFF_MULTIPLIER: u32 = 2;
        let Some(backoff) = previous.checked_mul(BACKOFF_MULTIPLIER) else {
            return RetryDecision::Blocked;
        };
        delay.max(backoff)
    } else {
        delay
    };
    if delay <= MAX_RETRY_AFTER {
        RetryDecision::Wait(delay)
    } else {
        RetryDecision::Blocked
    }
}

/// Classifies a transport failure that has no response metadata.
pub(crate) fn transport_retry(error: &reqwest::Error, fallback: Duration) -> RetryDecision {
    if io_transport_error(error) || error.is_decode() {
        RetryDecision::Wait(fallback)
    } else {
        RetryDecision::None
    }
}

/// Reports an exhausted primary quota regardless of the operation's HTTP status.
pub(crate) fn primary_limit_exhausted(headers: &HeaderMap) -> bool {
    headers
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value == "0")
}

/// Reports GitHub primary or secondary throttling independently of the endpoint.
pub(crate) fn rate_limited(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> bool {
    primary_limit_exhausted(headers)
        || status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (headers.contains_key(RETRY_AFTER) || secondary_rate_limit(body)))
}

/// Isolates opaque reqwest causes that need real I/O to construct.
// HTTP boundary tests own these predicates; decode classification and retry decisions
// remain in library mutation testing. See docs/implementation.md, testing boundaries.
#[cfg_attr(test, mutants::skip)]
fn io_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
}

fn secondary_rate_limit(body: &[u8]) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    body.get("message")
        .and_then(Value::as_str)
        .is_some_and(|message| message.contains("secondary rate limit"))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn complete_timeout_and_server_responses_request_another_attempt() {
        // Distinct from the rate-limit wait so a misclassified response cannot pass.
        let fallback = Duration::from_secs(5);
        for status in [StatusCode::REQUEST_TIMEOUT, StatusCode::SERVICE_UNAVAILABLE] {
            assert_eq!(
                response_retry(status, &HeaderMap::new(), &[], fallback, None, false),
                RetryDecision::Wait(fallback)
            );
        }
    }

    #[test]
    fn forbidden_requires_a_rate_limit_signal_before_retrying() {
        let headers = HeaderMap::new();
        let secondary = br#"{"message":"You have exceeded a secondary rate limit."}"#;
        assert!(rate_limited(StatusCode::FORBIDDEN, &headers, secondary));
        assert_eq!(
            response_retry(
                StatusCode::FORBIDDEN,
                &headers,
                secondary,
                Duration::ZERO,
                None,
                false,
            ),
            RetryDecision::Wait(MAX_RETRY_AFTER)
        );

        for body in [
            br#"{"message":"Resource not accessible"}"#.as_slice(),
            br#"{"message":null}"#,
            b"not JSON",
        ] {
            assert!(!rate_limited(StatusCode::FORBIDDEN, &headers, body));
            assert_eq!(
                response_retry(
                    StatusCode::FORBIDDEN,
                    &headers,
                    body,
                    Duration::ZERO,
                    None,
                    false
                ),
                RetryDecision::None
            );
        }

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("0"));
        assert!(rate_limited(StatusCode::FORBIDDEN, &headers, &[]));
        assert_eq!(
            response_retry(
                StatusCode::FORBIDDEN,
                &headers,
                &[],
                Duration::ZERO,
                None,
                false
            ),
            RetryDecision::Wait(Duration::ZERO)
        );

        // Rate-limit hints do not turn other semantic failures into replayable responses.
        assert!(!rate_limited(StatusCode::UNAUTHORIZED, &headers, secondary));
        assert_eq!(
            response_retry(
                StatusCode::UNAUTHORIZED,
                &headers,
                secondary,
                Duration::ZERO,
                None,
                false,
            ),
            RetryDecision::None
        );
    }

    #[test]
    fn permanent_status_precedes_body_transport_failure() {
        let headers = HeaderMap::new();
        assert_eq!(
            response_retry(
                StatusCode::UNPROCESSABLE_ENTITY,
                &headers,
                &[],
                Duration::from_secs(5),
                None,
                true,
            ),
            RetryDecision::None
        );
        assert_eq!(
            response_retry(
                StatusCode::OK,
                &headers,
                &[],
                Duration::from_secs(5),
                None,
                true,
            ),
            RetryDecision::Wait(Duration::from_secs(5))
        );
    }

    #[test]
    fn retry_after_is_bounded_and_primary_exhaustion_is_blocked() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(
            response_retry(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                &[],
                Duration::from_secs(5),
                None,
                false,
            ),
            RetryDecision::Wait(Duration::from_secs(30))
        );
        headers.insert(RETRY_AFTER, HeaderValue::from_static("61"));
        assert_eq!(
            response_retry(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                &[],
                Duration::from_secs(5),
                None,
                false,
            ),
            RetryDecision::Blocked
        );
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        assert_eq!(
            response_retry(
                StatusCode::FORBIDDEN,
                &headers,
                &[],
                Duration::from_secs(5),
                None,
                false,
            ),
            RetryDecision::Blocked
        );
    }

    #[test]
    fn repeated_headerless_rate_limits_reach_the_wait_ceiling_once() {
        let headers = HeaderMap::new();
        assert_eq!(
            response_retry(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                &[],
                Duration::from_secs(5),
                Some(MAX_RETRY_AFTER),
                false,
            ),
            RetryDecision::Blocked
        );
    }
}

//! Base-URL wire overrides for endpoints that require client-specific handling (ADR 0039).

use harutal_core::ids::{BaseUrl, SessionId};

/// Header carrying the stable per-conversation routing id `OpenCode` inference requires.
pub(crate) const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// `User-Agent` value identifying Harutal as the client instead of a generic HTTP library.
pub(crate) const HARUTAL_USER_AGENT: &str = concat!("harutal/", env!("CARGO_PKG_VERSION"));

/// Prefix `OpenCode` documents for `x-opencode-session` values.
const OPENCODE_SESSION_PREFIX: &str = "ses_";

/// Returns whether `base_url` targets an `OpenCode` inference endpoint.
///
/// Only the documented Console inference base URLs match: `https://opencode.ai/inference` and
/// `https://opencode.ai/inference/go`, with or without an API-family suffix such as
/// `/openai/v1`. Look-alike hosts, plain-HTTP URLs, and other paths are never overridden.
pub(crate) fn is_opencode_inference_url(base_url: &BaseUrl) -> bool {
    let url = base_url.as_url();
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if !host.eq_ignore_ascii_case("opencode.ai") {
        return false;
    }
    let path = url.path().trim_end_matches('/');
    path == "/inference" || path.starts_with("/inference/")
}

/// Returns the `x-opencode-session` value for one Harutal session.
///
/// `OpenCode` routes and prompt-caches by this id, so every request in one conversation shares it
/// while separate sessions never collide.
pub(crate) fn opencode_session_id(session_id: &SessionId) -> String {
    format!("{OPENCODE_SESSION_PREFIX}{session_id}")
}

/// Applies the base-URL override headers to one request builder.
///
/// Non-overridden base URLs are returned unchanged, so unrelated providers never receive the
/// extra headers.
pub(crate) fn apply(
    mut builder: reqwest::RequestBuilder,
    base_url: &BaseUrl,
    session_id: Option<&SessionId>,
) -> reqwest::RequestBuilder {
    if !is_opencode_inference_url(base_url) {
        return builder;
    }
    builder = builder.header(reqwest::header::USER_AGENT, HARUTAL_USER_AGENT);
    if let Some(session_id) = session_id {
        builder = builder.header(OPENCODE_SESSION_HEADER, opencode_session_id(session_id));
    }
    builder
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderMap;

    use super::*;

    fn base(url: &str) -> BaseUrl {
        BaseUrl::parse(url).unwrap()
    }

    fn session() -> SessionId {
        SessionId::from_u128(0x0190_f3a0_7c1e_7b2a_9d55_2f7a_5f0b_6c11)
    }

    fn built_headers(base_url: &str, session_id: Option<&SessionId>) -> HeaderMap {
        let client = reqwest::Client::new();
        let builder = client.post("https://opencode.ai/inference/go/openai/v1/responses");
        apply(builder, &base(base_url), session_id)
            .build()
            .unwrap()
            .headers()
            .clone()
    }

    #[test]
    fn opencode_inference_urls_are_detected() {
        for url in [
            "https://opencode.ai/inference",
            "https://opencode.ai/inference/",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference/openai/v1",
            "https://opencode.ai/inference/go/openai/v1",
        ] {
            assert!(is_opencode_inference_url(&base(url)), "{url}");
        }
        for url in [
            "https://opencode.ai/v1",
            "https://opencode.ai/inferencex",
            "https://example.com/inference",
            "https://opencode.ai.example.com/inference",
            "http://opencode.ai/inference",
            "http://127.0.0.1:8080/v1",
        ] {
            assert!(!is_opencode_inference_url(&base(url)), "{url}");
        }
    }

    #[test]
    fn opencode_inference_requests_carry_session_and_user_agent() {
        let session_id = session();
        let headers = built_headers(
            "https://opencode.ai/inference/go/openai/v1",
            Some(&session_id),
        );
        assert_eq!(
            headers
                .get(OPENCODE_SESSION_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(format!("ses_{session_id}").as_str())
        );
        assert_eq!(
            headers
                .get(reqwest::header::USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some(HARUTAL_USER_AGENT)
        );
    }

    #[test]
    fn opencode_inference_without_session_still_identifies_harutal() {
        let headers = built_headers("https://opencode.ai/inference/openai/v1", None);
        assert!(!headers.contains_key(OPENCODE_SESSION_HEADER));
        assert_eq!(
            headers
                .get(reqwest::header::USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some(HARUTAL_USER_AGENT)
        );
    }

    #[test]
    fn other_base_urls_get_no_override_headers() {
        let session_id = session();
        let headers = built_headers("https://example.com/v1", Some(&session_id));
        assert!(!headers.contains_key(OPENCODE_SESSION_HEADER));
        assert!(!headers.contains_key(reqwest::header::USER_AGENT));
    }
}

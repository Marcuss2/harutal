//! V1 OpenAI-compatible Chat Completions and Responses wire crate.
//!
//! Harutal's own API layer using `reqwest` + `serde_json` (ADRs 0004/0019):
//! stateless full-history requests, SSE parsing, reasoning replay, error mapping,
//! and explicit model discovery. API handling only: no bundled catalog, no provider
//! modules, and no Anthropic API/SDK support. Canonical types live in `harutal-core`.

/// Validate an OpenAI-compatible API base URL before a provider is configured.
///
/// # Errors
///
/// Returns an error if `base_url` is not a valid URL, does not use `http` or
/// `https`, or has no host component.
pub fn validate_base_url(base_url: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(base_url).map_err(|err| format!("invalid base URL: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("base URL must use http or https".to_owned());
    }
    if url.host_str().is_none() {
        return Err("base URL must include a host".to_owned());
    }
    Ok(())
}

/// Parse a JSON wire payload (non-streaming response bodies, model lists, error bodies).
///
/// # Errors
///
/// Returns a [`serde_json::Error`] if `body` is not valid JSON.
pub fn parse_json_value(body: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str(body)
}

#[cfg(test)]
mod tests {
    use super::{parse_json_value, validate_base_url};

    #[test]
    fn own_wire_dependencies_are_available() {
        validate_base_url("http://127.0.0.1:9/v1").expect("valid base URL");
        assert!(
            validate_base_url("ftp://example.invalid/v1").is_err(),
            "non-HTTP(S) schemes must be rejected"
        );
        let value = parse_json_value(r#"{"object":"list","data":[]}"#).expect("valid JSON");
        assert_eq!(
            value["object"], "list",
            "parsed JSON payload must expose object field"
        );
    }
}

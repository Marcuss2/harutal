//! Rebuildable provider Responses-state detection cache (ADR 0026).
//!
//! `response_state = "autodetect"` starts stateful. A preflight probe, an explicit rejection of
//! stateful Responses parameters, or repeated chain-expiry failures resolve the provider's
//! capability here so later turns — and later sessions — go straight to the resolved mode instead
//! of repeating the detection. The cache is rebuildable and never authoritative: deleting the file
//! only costs one extra detection per provider.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use harutal_core::ids::{ApiProtocol, BaseUrl, ProviderId};
use serde_json::{Value, json};

use crate::discovery::{
    MAX_DISCOVERY_BODY_BYTES, api_name, read_bounded_utf8, read_cached_providers,
};

/// Rebuildable cache file name inside the supplied Harutal cache directory.
pub const RESPONSE_STATE_CACHE_FILE: &str = "response_state.json";
/// Cache document version written by this crate.
pub const RESPONSE_STATE_CACHE_VERSION: u32 = 1;
/// Canonical recorded value for "stateful continuation is unsupported; use stateless".
pub const RESOLVED_STATELESS: &str = "stateless";
/// Canonical recorded value for "the provider validated stateful continuation; keep stateful".
pub const RESOLVED_STATEFUL: &str = "stateful";

/// Reads and writes per-provider Responses state detection results.
///
/// The caller supplies the Harutal cache directory (normally `$XDG_CACHE_HOME/harutal`); this
/// type never reads the global home directory itself.
#[derive(Debug, Clone)]
pub struct ResponseStateCache {
    cache_dir: PathBuf,
}

impl ResponseStateCache {
    /// Creates a cache reader/writer using the supplied Harutal cache directory.
    #[must_use]
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
        }
    }

    /// Returns the cache file path (`<cache_dir>/response_state.json`).
    #[must_use]
    pub fn cache_file(&self) -> PathBuf {
        self.cache_dir.join(RESPONSE_STATE_CACHE_FILE)
    }

    /// Returns whether a previous session detected that this provider rejects stateful
    /// `previous_response_id` continuation while stateless Responses requests succeed.
    ///
    /// Returns `false` when the cache is missing, corrupt, written for a different provider,
    /// base URL, or protocol, or records any other resolved state.
    #[must_use]
    pub fn stateful_unsupported(
        &self,
        provider: &ProviderId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> bool {
        self.resolved_response_state(provider, base_url, api) == Some(RESOLVED_STATELESS)
    }

    /// Returns whether a previous session validated that this provider checks stateful
    /// `previous_response_id` continuation.
    ///
    /// Returns `false` when the cache is missing, corrupt, written for a different provider,
    /// base URL, or protocol, or records any other resolved state.
    #[must_use]
    pub fn stateful_supported(
        &self,
        provider: &ProviderId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> bool {
        self.resolved_response_state(provider, base_url, api) == Some(RESOLVED_STATEFUL)
    }

    fn resolved_response_state(
        &self,
        provider: &ProviderId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> Option<&'static str> {
        let providers = read_cached_providers(&self.cache_file())?;
        let entry = providers
            .get(provider.as_ref())
            .and_then(Value::as_object)?;
        let matches_origin = entry.get("base_url").and_then(Value::as_str)
            == Some(base_url.as_str())
            && entry.get("api").and_then(Value::as_str) == Some(api_name(api));
        if !matches_origin {
            return None;
        }
        match entry.get("resolved_response_state").and_then(Value::as_str) {
            Some(RESOLVED_STATELESS) => Some(RESOLVED_STATELESS),
            Some(RESOLVED_STATEFUL) => Some(RESOLVED_STATEFUL),
            _ => None,
        }
    }

    /// Records that stateful chain continuation is unsupported for one provider and returns the
    /// written cache file path.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the cache directory or file cannot be written. Callers treat a
    /// failed cache write as non-fatal: the detection still applies to the running session.
    pub fn record_stateful_unsupported(
        &self,
        provider: &ProviderId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> std::io::Result<PathBuf> {
        self.record_resolved_response_state(provider, base_url, api, RESOLVED_STATELESS)
    }

    /// Records that stateful chain continuation was validated for one provider and returns the
    /// written cache file path.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the cache directory or file cannot be written. Callers treat a
    /// failed cache write as non-fatal: the detection still applies to the running session.
    pub fn record_stateful_supported(
        &self,
        provider: &ProviderId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> std::io::Result<PathBuf> {
        self.record_resolved_response_state(provider, base_url, api, RESOLVED_STATEFUL)
    }

    fn record_resolved_response_state(
        &self,
        provider: &ProviderId,
        base_url: &BaseUrl,
        api: ApiProtocol,
        resolved_response_state: &'static str,
    ) -> std::io::Result<PathBuf> {
        fs::create_dir_all(&self.cache_dir)?;
        let path = self.cache_file();
        let mut providers = read_cached_providers(&path).unwrap_or_default();
        let detected_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        providers.insert(
            provider.as_ref().to_owned(),
            json!({
                "base_url": base_url.as_str(),
                "api": api_name(api),
                "resolved_response_state": resolved_response_state,
                "detected_at_unix_secs": detected_at,
            }),
        );
        let document = json!({
            "version": RESPONSE_STATE_CACHE_VERSION,
            "providers": Value::Object(providers),
        });
        let text = serde_json::to_string_pretty(&document).map_err(std::io::Error::other)?;
        let temp = self.cache_dir.join(format!(
            ".{RESPONSE_STATE_CACHE_FILE}.{}.tmp",
            std::process::id()
        ));
        fs::write(&temp, text)?;
        if let Err(error) = fs::rename(&temp, &path) {
            if let Err(cleanup_error) = fs::remove_file(&temp) {
                tracing::warn!(%cleanup_error, "failed to clean up response state cache temp file");
            }
            return Err(error);
        }
        Ok(path)
    }
}

/// Reads one cache entry for display: the resolved state recorded for a provider, if any.
///
/// Returns `None` when the cache is missing, corrupt, or has no matching entry.
#[must_use]
pub fn cached_resolved_response_state(
    cache_file: &std::path::Path,
    provider: &ProviderId,
    base_url: &BaseUrl,
    api: ApiProtocol,
) -> Option<String> {
    let raw = read_bounded_utf8(cache_file, MAX_DISCOVERY_BODY_BYTES)?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let entry = value
        .get("providers")?
        .as_object()?
        .get(provider.as_ref())?
        .as_object()?;
    if entry.get("base_url").and_then(Value::as_str) != Some(base_url.as_str())
        || entry.get("api").and_then(Value::as_str) != Some(api_name(api))
    {
        return None;
    }
    entry
        .get("resolved_response_state")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "harutal-llm-response-state-{}-{}-{label}",
                std::process::id(),
                id
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.path) {
                tracing::warn!(%error, "failed to remove response state test temp directory");
            }
        }
    }

    fn provider() -> ProviderId {
        ProviderId::try_new("mock".to_owned()).unwrap()
    }

    fn other_provider() -> ProviderId {
        ProviderId::try_new("other".to_owned()).unwrap()
    }

    fn base_url() -> BaseUrl {
        BaseUrl::parse("https://example.com/v1").unwrap()
    }

    #[test]
    fn missing_cache_reports_no_detection() {
        let temp = TempDir::new("missing");
        let cache = ResponseStateCache::new(temp.path());
        assert!(!cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
        assert_eq!(
            cache.cache_file(),
            temp.path().join(RESPONSE_STATE_CACHE_FILE)
        );
    }

    #[test]
    fn recorded_detection_round_trips_and_is_scoped_to_origin() {
        let temp = TempDir::new("round-trip");
        let cache = ResponseStateCache::new(temp.path());
        let path = cache
            .record_stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert_eq!(path, cache.cache_file());
        assert!(cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
        assert!(
            !cache.stateful_unsupported(&other_provider(), &base_url(), ApiProtocol::Responses),
            "another provider has no detection"
        );
        assert!(
            !cache.stateful_unsupported(
                &provider(),
                &BaseUrl::parse("https://elsewhere.example/v1").unwrap(),
                ApiProtocol::Responses,
            ),
            "a different base URL invalidates the detection"
        );
        assert!(
            !cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::ChatCompletions),
            "a different protocol invalidates the detection"
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("resolved_response_state"));
        assert!(!text.contains("secret"));
        assert_eq!(
            cached_resolved_response_state(&path, &provider(), &base_url(), ApiProtocol::Responses)
                .as_deref(),
            Some(RESOLVED_STATELESS)
        );
    }

    #[test]
    fn recording_preserves_other_provider_entries() {
        let temp = TempDir::new("preserve");
        let cache = ResponseStateCache::new(temp.path());
        cache
            .record_stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        cache
            .record_stateful_unsupported(
                &other_provider(),
                &BaseUrl::parse("https://other.example/v1").unwrap(),
                ApiProtocol::Responses,
            )
            .unwrap();
        assert!(cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
        assert!(cache.stateful_unsupported(
            &other_provider(),
            &BaseUrl::parse("https://other.example/v1").unwrap(),
            ApiProtocol::Responses,
        ));
    }

    #[test]
    fn recorded_stateful_support_round_trips_and_is_scoped_to_origin() {
        let temp = TempDir::new("stateful-round-trip");
        let cache = ResponseStateCache::new(temp.path());
        let path = cache
            .record_stateful_supported(&provider(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert!(cache.stateful_supported(&provider(), &base_url(), ApiProtocol::Responses));
        assert!(!cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
        assert!(
            !cache.stateful_supported(&other_provider(), &base_url(), ApiProtocol::Responses),
            "another provider has no detection"
        );
        assert!(
            !cache.stateful_supported(
                &provider(),
                &BaseUrl::parse("https://elsewhere.example/v1").unwrap(),
                ApiProtocol::Responses,
            ),
            "a different base URL invalidates the detection"
        );
        assert!(
            !cache.stateful_supported(&provider(), &base_url(), ApiProtocol::ChatCompletions),
            "a different protocol invalidates the detection"
        );
        assert_eq!(
            cached_resolved_response_state(&path, &provider(), &base_url(), ApiProtocol::Responses)
                .as_deref(),
            Some(RESOLVED_STATEFUL)
        );
    }

    #[test]
    fn recording_stateful_support_replaces_a_stateless_detection() {
        let temp = TempDir::new("replace-detection");
        let cache = ResponseStateCache::new(temp.path());
        cache
            .record_stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        cache
            .record_stateful_supported(&provider(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert!(cache.stateful_supported(&provider(), &base_url(), ApiProtocol::Responses));
        assert!(!cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
    }

    #[test]
    fn corrupt_and_oversized_cache_files_degrade_to_no_detection() {
        let temp = TempDir::new("corrupt");
        let cache = ResponseStateCache::new(temp.path());
        fs::write(cache.cache_file(), "not json").unwrap();
        assert!(!cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
        let mut document = String::from("{\"version\":1,\"providers\":{\"mock\":{\"pad\":\"");
        document.push_str(&"x".repeat(MAX_DISCOVERY_BODY_BYTES + 1));
        fs::write(cache.cache_file(), document).unwrap();
        assert!(!cache.stateful_unsupported(&provider(), &base_url(), ApiProtocol::Responses));
        assert_eq!(
            cached_resolved_response_state(
                &cache.cache_file(),
                &provider(),
                &base_url(),
                ApiProtocol::Responses
            ),
            None
        );
    }
}

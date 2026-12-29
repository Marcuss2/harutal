//! Rebuildable Responses-state detection cache (ADR 0026, ADR 0038, ADR 0043).
//!
//! `response_state = "autodetect"` starts stateful. A preflight probe, an explicit rejection of
//! stateful Responses parameters, or repeated chain-expiry failures resolve the route's capability
//! here so later turns — and later sessions — go straight to the resolved mode instead of
//! repeating the detection. The cache is rebuildable and never authoritative: deleting the file
//! only costs one extra detection per route.
//!
//! One endpoint can serve several models with different `previous_response_id` behavior, so a
//! resolution is scoped to the provider, base URL, protocol, and model. A positive `stateful`
//! resolution also expires after [`RESPONSE_STATE_STATEFUL_TTL_SECS`]: it is the only resolution
//! that can silently lose context when a route changes behavior, and re-verifying it costs one
//! minimal probe.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId};
use serde_json::{Map, Value, json};

use crate::discovery::{MAX_DISCOVERY_BODY_BYTES, api_name, read_bounded_utf8};

/// Rebuildable cache file name inside the supplied Harutal cache directory.
pub const RESPONSE_STATE_CACHE_FILE: &str = "response_state.json";
/// Cache document version written by this crate.
///
/// Version 2 scopes every detection to one model inside its provider entry. Version 1 entries are
/// provider-wide and cannot be attributed to a model, so they are ignored: the cache is
/// rebuildable, and a legacy entry costs at most one extra probe instead of applying one model's
/// resolution to every route behind the endpoint.
pub const RESPONSE_STATE_CACHE_VERSION: u32 = 2;
/// Canonical recorded value for "stateful continuation is unsupported; use stateless".
pub const RESOLVED_STATELESS: &str = "stateless";
/// Canonical recorded value for "the provider validated stateful continuation; keep stateful".
pub const RESOLVED_STATEFUL: &str = "stateful";
/// How long a positive `stateful` resolution stays valid before the preflight probe runs again.
///
/// A `stateless` resolution never expires: it is the safe direction, and re-probing it could
/// return an inconclusive outcome that leaves the next real request stateful.
pub const RESPONSE_STATE_STATEFUL_TTL_SECS: u64 = 14 * 24 * 60 * 60;

/// Process-local counter that keeps two concurrent cache writers off the same temporary path.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Reads and writes per-route Responses state detection results.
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

    /// Returns whether a previous session detected that this route rejects stateful
    /// `previous_response_id` continuation while stateless Responses requests succeed.
    ///
    /// Returns `false` when the cache is missing, corrupt, written for a different provider, base
    /// URL, protocol, or model, or records any other resolved state.
    #[must_use]
    pub fn stateful_unsupported(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> bool {
        self.resolved_response_state(provider, model, base_url, api) == Some(RESOLVED_STATELESS)
    }

    /// Returns whether a previous session validated that this route checks stateful
    /// `previous_response_id` continuation and the resolution is still fresh.
    ///
    /// Returns `false` when the cache is missing, corrupt, written for a different provider, base
    /// URL, protocol, or model, records any other resolved state, or holds a `stateful` resolution
    /// older than [`RESPONSE_STATE_STATEFUL_TTL_SECS`].
    #[must_use]
    pub fn stateful_supported(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> bool {
        self.resolved_response_state(provider, model, base_url, api) == Some(RESOLVED_STATEFUL)
    }

    fn resolved_response_state(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> Option<&'static str> {
        let (version, providers) = read_document(&self.cache_file())?;
        if version != RESPONSE_STATE_CACHE_VERSION {
            return None;
        }
        resolved_state(&providers, provider, model, base_url, api, now_unix_secs())
    }
}

impl ResponseStateCache {
    /// Records that stateful chain continuation is unsupported for one route and returns the
    /// written cache file path.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the cache directory or file cannot be written. Callers treat a
    /// failed cache write as non-fatal: the detection still applies to the running session.
    pub fn record_stateful_unsupported(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> std::io::Result<PathBuf> {
        self.record_resolved_response_state(provider, model, base_url, api, RESOLVED_STATELESS)
    }

    /// Records that stateful chain continuation was validated for one route and returns the
    /// written cache file path.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the cache directory or file cannot be written. Callers treat a
    /// failed cache write as non-fatal: the detection still applies to the running session.
    pub fn record_stateful_supported(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        base_url: &BaseUrl,
        api: ApiProtocol,
    ) -> std::io::Result<PathBuf> {
        self.record_resolved_response_state(provider, model, base_url, api, RESOLVED_STATEFUL)
    }

    fn record_resolved_response_state(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        base_url: &BaseUrl,
        api: ApiProtocol,
        resolved_response_state: &'static str,
    ) -> std::io::Result<PathBuf> {
        fs::create_dir_all(&self.cache_dir)?;
        let path = self.cache_file();
        // A legacy or corrupt document is replaced rather than merged: version 1 entries are
        // provider-wide and cannot be attributed to a model.
        let mut providers = match read_document(&path) {
            Some((version, providers)) if version == RESPONSE_STATE_CACHE_VERSION => providers,
            _ => Map::new(),
        };
        let mut models = providers
            .get(provider.as_ref())
            .and_then(Value::as_object)
            .filter(|entry| {
                entry.get("base_url").and_then(Value::as_str) == Some(base_url.as_str())
                    && entry.get("api").and_then(Value::as_str) == Some(api_name(api))
            })
            .and_then(|entry| entry.get("models"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        models.insert(
            model.as_ref().to_owned(),
            json!({
                "resolved_response_state": resolved_response_state,
                "detected_at_unix_secs": now_unix_secs(),
            }),
        );
        providers.insert(
            provider.as_ref().to_owned(),
            json!({
                "base_url": base_url.as_str(),
                "api": api_name(api),
                "models": Value::Object(models),
            }),
        );
        let document = json!({
            "version": RESPONSE_STATE_CACHE_VERSION,
            "providers": Value::Object(providers),
        });
        let text = serde_json::to_string_pretty(&document).map_err(std::io::Error::other)?;
        let temp = self.cache_dir.join(format!(
            ".{RESPONSE_STATE_CACHE_FILE}.{}.{}.tmp",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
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

/// Reads one cache entry for display: the resolved state recorded for a route, if any.
///
/// Returns `None` when the cache is missing, corrupt, written for another origin or model, or
/// holds a positive `stateful` resolution that has expired.
#[must_use]
pub fn cached_resolved_response_state(
    cache_file: &Path,
    provider: &ProviderId,
    model: &ModelId,
    base_url: &BaseUrl,
    api: ApiProtocol,
) -> Option<String> {
    let (version, providers) = read_document(cache_file)?;
    if version != RESPONSE_STATE_CACHE_VERSION {
        return None;
    }
    resolved_state(&providers, provider, model, base_url, api, now_unix_secs()).map(str::to_owned)
}

/// Reads the cache document once and resolves every requested route for display.
///
/// The cache file is parsed a single time regardless of how many configured models are
/// inspected, and routes with no current resolution are omitted.
#[must_use]
pub fn cached_resolved_response_states(
    cache_file: &Path,
    routes: &[(ProviderId, ModelId, BaseUrl, ApiProtocol)],
) -> BTreeMap<(ProviderId, ModelId), String> {
    let mut resolved = BTreeMap::new();
    let Some((version, providers)) = read_document(cache_file) else {
        return resolved;
    };
    if version != RESPONSE_STATE_CACHE_VERSION {
        return resolved;
    }
    let now_secs = now_unix_secs();
    for (provider, model, base_url, api) in routes {
        if let Some(state) = resolved_state(&providers, provider, model, base_url, *api, now_secs) {
            resolved.insert((provider.clone(), model.clone()), state.to_owned());
        }
    }
    resolved
}

/// Returns the resolved state recorded for one route, applying the positive-resolution expiry.
fn resolved_state(
    providers: &Map<String, Value>,
    provider: &ProviderId,
    model: &ModelId,
    base_url: &BaseUrl,
    api: ApiProtocol,
    now_secs: u64,
) -> Option<&'static str> {
    let entry = providers.get(provider.as_ref())?.as_object()?;
    let matches_origin = entry.get("base_url").and_then(Value::as_str) == Some(base_url.as_str())
        && entry.get("api").and_then(Value::as_str) == Some(api_name(api));
    if !matches_origin {
        return None;
    }
    let recorded = entry
        .get("models")?
        .as_object()?
        .get(model.as_ref())?
        .as_object()?;
    match recorded
        .get("resolved_response_state")
        .and_then(Value::as_str)
    {
        Some(RESOLVED_STATELESS) => Some(RESOLVED_STATELESS),
        Some(RESOLVED_STATEFUL) => {
            let detected_at = recorded
                .get("detected_at_unix_secs")
                .and_then(Value::as_u64)?;
            let fresh = now_secs.saturating_sub(detected_at) <= RESPONSE_STATE_STATEFUL_TTL_SECS;
            fresh.then_some(RESOLVED_STATEFUL)
        }
        _ => None,
    }
}

/// Reads a cache document as its version and provider entries.
///
/// Returns `None` when the file is missing, oversized, corrupt, or has no integer `version`.
fn read_document(path: &Path) -> Option<(u32, Map<String, Value>)> {
    let raw = read_bounded_utf8(path, MAX_DISCOVERY_BODY_BYTES)?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let object = value.as_object()?;
    let version = object
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())?;
    let providers = object.get("providers")?.as_object()?.clone();
    Some((version, providers))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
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

    fn model() -> ModelId {
        ModelId::try_new("model-a".to_owned()).unwrap()
    }

    fn other_model() -> ModelId {
        ModelId::try_new("model-b".to_owned()).unwrap()
    }

    fn base_url() -> BaseUrl {
        BaseUrl::parse("https://example.com/v1").unwrap()
    }

    fn elsewhere() -> BaseUrl {
        BaseUrl::parse("https://elsewhere.example/v1").unwrap()
    }

    /// Writes a raw cache document so tests can control its version and timestamps.
    fn write_document(cache: &ResponseStateCache, text: &str) {
        fs::create_dir_all(cache.cache_file().parent().unwrap()).unwrap();
        fs::write(cache.cache_file(), text).unwrap();
    }

    #[test]
    fn missing_cache_reports_no_detection() {
        let temp = TempDir::new("missing");
        let cache = ResponseStateCache::new(temp.path());
        assert!(!cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert_eq!(
            cache.cache_file(),
            temp.path().join(RESPONSE_STATE_CACHE_FILE)
        );
    }

    #[test]
    fn recorded_detection_round_trips_and_is_scoped_to_origin_and_model() {
        let temp = TempDir::new("round-trip");
        let cache = ResponseStateCache::new(temp.path());
        let path = cache
            .record_stateful_unsupported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert_eq!(path, cache.cache_file());
        assert!(cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(
            !cache.stateful_unsupported(
                &other_provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            "another provider has no detection"
        );
        assert!(
            !cache.stateful_unsupported(
                &provider(),
                &other_model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            "another model on the same endpoint has no detection"
        );
        assert!(
            !cache.stateful_unsupported(
                &provider(),
                &model(),
                &elsewhere(),
                ApiProtocol::Responses
            ),
            "a different base URL invalidates the detection"
        );
        assert!(
            !cache.stateful_unsupported(
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::ChatCompletions
            ),
            "a different protocol invalidates the detection"
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("resolved_response_state"));
        assert!(text.contains("\"version\": 2"));
        assert!(!text.contains("secret"));
        assert_eq!(
            cached_resolved_response_state(
                &path,
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            )
            .as_deref(),
            Some(RESOLVED_STATELESS)
        );
    }

    #[test]
    fn batch_resolution_matches_single_route_lookup_for_every_configured_route() {
        let temp = TempDir::new("batch");
        let cache = ResponseStateCache::new(temp.path());
        let path = cache
            .record_stateful_unsupported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        cache
            .record_stateful_supported(
                &provider(),
                &other_model(),
                &base_url(),
                ApiProtocol::Responses,
            )
            .unwrap();
        cache
            .record_stateful_unsupported(
                &other_provider(),
                &model(),
                &elsewhere(),
                ApiProtocol::Responses,
            )
            .unwrap();
        let routes = vec![
            (provider(), model(), base_url(), ApiProtocol::Responses),
            (
                provider(),
                other_model(),
                base_url(),
                ApiProtocol::Responses,
            ),
            (
                other_provider(),
                model(),
                elsewhere(),
                ApiProtocol::Responses,
            ),
            (
                provider(),
                ModelId::try_new("unknown".to_owned()).unwrap(),
                base_url(),
                ApiProtocol::Responses,
            ),
        ];
        let resolved = cached_resolved_response_states(&path, &routes);
        assert_eq!(
            resolved.len(),
            3,
            "unknown routes are omitted: {resolved:?}"
        );
        for (provider_id, model_id, route_url, api) in &routes {
            let single =
                cached_resolved_response_state(&path, provider_id, model_id, route_url, *api);
            assert_eq!(
                resolved
                    .get(&(provider_id.clone(), model_id.clone()))
                    .cloned(),
                single,
                "batch resolution must match the single-route lookup"
            );
        }
    }

    #[test]
    fn recording_preserves_other_model_and_provider_entries() {
        let temp = TempDir::new("preserve");
        let cache = ResponseStateCache::new(temp.path());
        cache
            .record_stateful_unsupported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        cache
            .record_stateful_supported(
                &provider(),
                &other_model(),
                &base_url(),
                ApiProtocol::Responses,
            )
            .unwrap();
        cache
            .record_stateful_unsupported(
                &other_provider(),
                &model(),
                &elsewhere(),
                ApiProtocol::Responses,
            )
            .unwrap();
        assert!(cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(cache.stateful_supported(
            &provider(),
            &other_model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(cache.stateful_unsupported(
            &other_provider(),
            &model(),
            &elsewhere(),
            ApiProtocol::Responses
        ));
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a successful write leaves no temporary file behind"
        );
    }

    #[test]
    fn recorded_stateful_support_round_trips_and_is_scoped_to_origin() {
        let temp = TempDir::new("stateful-round-trip");
        let cache = ResponseStateCache::new(temp.path());
        let path = cache
            .record_stateful_supported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert!(cache.stateful_supported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(!cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(
            !cache.stateful_supported(
                &other_provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            "another provider has no detection"
        );
        assert!(
            !cache.stateful_supported(
                &provider(),
                &other_model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            "another model has no detection"
        );
        assert!(
            !cache.stateful_supported(&provider(), &model(), &elsewhere(), ApiProtocol::Responses),
            "a different base URL invalidates the detection"
        );
        assert!(
            !cache.stateful_supported(
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::ChatCompletions
            ),
            "a different protocol invalidates the detection"
        );
        assert_eq!(
            cached_resolved_response_state(
                &path,
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            )
            .as_deref(),
            Some(RESOLVED_STATEFUL)
        );
    }

    #[test]
    fn recording_stateful_support_replaces_a_stateless_detection() {
        let temp = TempDir::new("replace-detection");
        let cache = ResponseStateCache::new(temp.path());
        cache
            .record_stateful_unsupported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        cache
            .record_stateful_supported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert!(cache.stateful_supported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(!cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
    }

    #[test]
    fn legacy_version_one_entries_are_ignored_and_replaced() {
        let temp = TempDir::new("legacy");
        let cache = ResponseStateCache::new(temp.path());
        // A version 1 entry is provider-wide: it cannot be attributed to one model behind a
        // shared endpoint, so every route starts cold and the next write upgrades the file.
        write_document(
            &cache,
            r#"{"version":1,"providers":{"mock":{"base_url":"https://example.com/v1","api":"responses","resolved_response_state":"stateful","detected_at_unix_secs":1}}}"#,
        );
        assert!(!cache.stateful_supported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert!(!cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert_eq!(
            cached_resolved_response_state(
                &cache.cache_file(),
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            None
        );
        cache
            .record_stateful_unsupported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        let text = fs::read_to_string(cache.cache_file()).unwrap();
        assert!(
            text.contains("\"version\": 2"),
            "the write upgrades the file"
        );
        assert!(text.contains("\"models\""));
        assert!(cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
    }

    #[test]
    fn expired_stateful_resolution_reprobes_but_stateless_is_kept() {
        let temp = TempDir::new("expiry");
        let cache = ResponseStateCache::new(temp.path());
        let now = now_unix_secs();
        let stale = now.saturating_sub(RESPONSE_STATE_STATEFUL_TTL_SECS + 60);
        write_document(
            &cache,
            &format!(
                r#"{{"version":2,"providers":{{"mock":{{"base_url":"https://example.com/v1","api":"responses","models":{{"model-a":{{"resolved_response_state":"stateful","detected_at_unix_secs":{stale}}},"model-b":{{"resolved_response_state":"stateless","detected_at_unix_secs":{stale}}}}}}}}}}}"#
            ),
        );
        assert!(
            !cache.stateful_supported(&provider(), &model(), &base_url(), ApiProtocol::Responses),
            "a stale positive resolution is re-probed"
        );
        assert_eq!(
            cached_resolved_response_state(
                &cache.cache_file(),
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            None
        );
        assert!(
            cache.stateful_unsupported(
                &provider(),
                &other_model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            "a stateless resolution never expires"
        );
        // A fresh positive resolution is still honoured.
        cache
            .record_stateful_supported(&provider(), &model(), &base_url(), ApiProtocol::Responses)
            .unwrap();
        assert!(cache.stateful_supported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
    }

    #[test]
    fn corrupt_and_oversized_cache_files_degrade_to_no_detection() {
        let temp = TempDir::new("corrupt");
        let cache = ResponseStateCache::new(temp.path());
        fs::write(cache.cache_file(), "not json").unwrap();
        assert!(!cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        let mut document = String::from("{\"version\":2,\"providers\":{\"mock\":{\"pad\":\"");
        document.push_str(&"x".repeat(MAX_DISCOVERY_BODY_BYTES + 1));
        fs::write(cache.cache_file(), document).unwrap();
        assert!(!cache.stateful_unsupported(
            &provider(),
            &model(),
            &base_url(),
            ApiProtocol::Responses
        ));
        assert_eq!(
            cached_resolved_response_state(
                &cache.cache_file(),
                &provider(),
                &model(),
                &base_url(),
                ApiProtocol::Responses
            ),
            None
        );
    }
}

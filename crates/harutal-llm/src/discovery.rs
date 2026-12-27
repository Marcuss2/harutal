//! Explicit bounded model discovery and rebuildable capability cache.

use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harutal_core::SecretString;
use harutal_core::compaction::{CompactionPolicy, CompactionWarning};
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ReasoningLevel};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, ModelDiscoveryRequest, Provenance, ProviderError,
    ReasoningCapability, Resolved,
};
use harutal_core::traits::CancelToken;
use secrecy::ExposeSecret as _;
use serde_json::{Map, Value, json};

/// Default discovery request timeout (15 s).
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum accepted discovery response size (4 MiB).
pub const MAX_DISCOVERY_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of discovered models retained (5,000).
pub const MAX_DISCOVERED_MODELS: usize = 5_000;
/// Maximum number of `has_more` pages followed for one discovery refresh.
pub const MAX_DISCOVERY_PAGES: usize = 50;
/// Rebuildable cache file name inside the supplied Harutal cache directory.
pub const MODELS_CACHE_FILE: &str = "models.json";

/// Explicit `GET /models` transport plus rebuildable cache under a supplied cache directory.
///
/// The caller supplies the Harutal cache directory (normally `$XDG_CACHE_HOME/harutal`); this
/// type never reads the global home directory itself. The cache is rebuildable and never
/// authoritative.
#[derive(Debug, Clone)]
pub struct ModelDiscovery {
    http: reqwest::Client,
    cache_dir: PathBuf,
    timeout: Duration,
    max_body_bytes: usize,
    max_models: usize,
}

impl ModelDiscovery {
    /// Creates discovery using the default limits and the supplied Harutal cache directory.
    #[must_use]
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            http: reqwest::Client::new(),
            cache_dir: cache_dir.into(),
            timeout: DISCOVERY_TIMEOUT,
            max_body_bytes: MAX_DISCOVERY_BODY_BYTES,
            max_models: MAX_DISCOVERED_MODELS,
        }
    }

    /// Replaces the HTTP client used for discovery requests.
    #[must_use]
    pub(crate) fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// Replaces the discovery timeout (default 15 s).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Returns the cache file path (`<cache_dir>/models.json`).
    #[must_use]
    pub fn cache_file(&self) -> PathBuf {
        self.cache_dir.join(MODELS_CACHE_FILE)
    }

    /// Performs one explicit `GET {base_url}/models` request and updates the cache on success.
    ///
    /// The request is cancellable by Stop, bounded by the timeout and 4 MiB body cap, and
    /// retains at most 5,000 models. Credential values are never logged or included in errors.
    ///
    /// # Errors
    ///
    /// Returns a normalized, redacted `ProviderError` when the request fails, is cancelled,
    /// times out, or the response cannot be parsed or exceeds the discovery caps.
    pub async fn fetch(
        &self,
        request: &ModelDiscoveryRequest,
        credential: &SecretString,
        cancel: CancelToken,
    ) -> Result<Vec<DiscoveredModel>, ProviderError> {
        if cancel.is_cancelled() {
            return Err(crate::error::cancelled());
        }
        let secret = credential.expose_secret();
        let secrets = [secret];
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(crate::error::cancelled()),
            result = tokio::time::timeout(
                self.timeout,
                self.fetch_inner(&request.base_url, secret, &secrets),
            ) => result,
        };
        let models = if let Ok(inner) = result {
            inner?
        } else {
            let message = format!(
                "model discovery timed out after {} ms",
                self.timeout.as_millis()
            );
            return Err(crate::error::timeout(&message, &secrets));
        };
        self.write_cache(request, &models);
        Ok(models)
    }

    /// Reads cached models for a matching provider, base URL, and protocol.
    ///
    /// Returns `None` when the cache is missing, corrupt, or was written for a different
    /// provider/base URL/protocol. Malformed model entries are skipped tolerantly.
    #[must_use]
    pub fn cached(&self, request: &ModelDiscoveryRequest) -> Option<Vec<DiscoveredModel>> {
        let raw = read_bounded_utf8(&self.cache_file(), self.max_body_bytes)?;
        let value: Value = serde_json::from_str(&raw).ok()?;
        let providers = value.get("providers")?.as_object()?;
        let entry = providers.get(request.provider.as_ref())?;
        let base_url = entry.get("base_url")?.as_str()?;
        if base_url != request.base_url.as_str() {
            return None;
        }
        let api = entry.get("api")?.as_str()?;
        if api != api_name(request.api) {
            return None;
        }
        let entries = entry.get("models")?.as_array()?;
        let mut models = Vec::new();
        let mut seen = HashSet::new();
        for item in entries {
            let Ok(model) = serde_json::from_value::<DiscoveredModel>(item.clone()) else {
                continue;
            };
            if seen.insert(model.id.clone()) {
                models.push(model);
                if models.len() >= self.max_models {
                    break;
                }
            }
        }
        Some(models)
    }

    async fn fetch_inner(
        &self,
        base_url: &BaseUrl,
        secret: &str,
        secrets: &[&str],
    ) -> Result<Vec<DiscoveredModel>, ProviderError> {
        let mut models = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut after: Option<String> = None;
        let mut remaining_bytes = self.max_body_bytes;
        for page_index in 0..MAX_DISCOVERY_PAGES {
            let endpoint = models_endpoint(base_url, after.as_deref());
            let page = self
                .fetch_page(&endpoint, secret, secrets, &mut remaining_bytes)
                .await?;
            for model in page.models {
                if seen.insert(model.id.clone()) {
                    if models.len() >= self.max_models {
                        break;
                    }
                    models.push(model);
                }
            }
            if models.len() >= self.max_models {
                tracing::warn!(
                    max = self.max_models,
                    "model discovery reached the model cap; truncating"
                );
                break;
            }
            let Some(cursor) = page.next_cursor else {
                break;
            };
            if !seen_cursors.insert(cursor.clone()) {
                tracing::warn!("model discovery returned a repeated pagination cursor; stopping");
                break;
            }
            if page_index + 1 == MAX_DISCOVERY_PAGES {
                tracing::warn!(
                    pages = MAX_DISCOVERY_PAGES,
                    "model discovery reached the pagination page cap; truncating"
                );
                break;
            }
            after = Some(cursor);
        }
        Ok(models)
    }

    async fn fetch_page(
        &self,
        endpoint: &str,
        secret: &str,
        secrets: &[&str],
        remaining_bytes: &mut usize,
    ) -> Result<ModelsPage, ProviderError> {
        let mut response = self
            .http
            .get(endpoint)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {secret}"))
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| map_transport_error(&error, secrets))?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = header_string(&response, "retry-after");
            let provider_request_id = header_string(&response, "x-request-id");
            let body = self
                .read_bounded_body(&mut response, secrets, remaining_bytes)
                .await
                .unwrap_or_default();
            return Err(crate::error::normalize_http_error(
                status.as_u16(),
                &body,
                retry_after.as_deref(),
                provider_request_id.as_deref(),
                secrets,
            ));
        }
        if let Some(length) = response.content_length()
            && length > u64::try_from(*remaining_bytes).unwrap_or(u64::MAX)
        {
            let message = format!(
                "model discovery response exceeds the {} byte cap",
                self.max_body_bytes
            );
            return Err(crate::error::parse_error(&message, secrets));
        }
        let body = self
            .read_bounded_body(&mut response, secrets, remaining_bytes)
            .await?;
        parse_models_page(body.as_bytes(), self.max_models)
    }

    async fn read_bounded_body(
        &self,
        response: &mut reqwest::Response,
        secrets: &[&str],
        remaining_bytes: &mut usize,
    ) -> Result<String, ProviderError> {
        let mut bytes = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|error| map_transport_error(&error, secrets))?;
            let Some(chunk) = chunk else {
                break;
            };
            if bytes.len().saturating_add(chunk.len()) > *remaining_bytes {
                let message = format!(
                    "model discovery response exceeds the {} byte cap",
                    self.max_body_bytes
                );
                return Err(crate::error::parse_error(&message, secrets));
            }
            bytes.extend_from_slice(&chunk);
        }
        *remaining_bytes = remaining_bytes.saturating_sub(bytes.len());
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn write_cache(&self, request: &ModelDiscoveryRequest, models: &[DiscoveredModel]) {
        if let Err(error) = self.write_cache_inner(request, models) {
            tracing::warn!(%error, "failed to write model discovery cache");
        }
    }

    fn write_cache_inner(
        &self,
        request: &ModelDiscoveryRequest,
        models: &[DiscoveredModel],
    ) -> std::io::Result<()> {
        fs::create_dir_all(&self.cache_dir)?;
        let path = self.cache_file();
        let mut providers = read_cached_providers(&path).unwrap_or_default();
        let fetched_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        providers.insert(
            request.provider.as_ref().to_owned(),
            json!({
                "base_url": request.base_url.as_str(),
                "api": api_name(request.api),
                "fetched_at_unix_secs": fetched_at,
                "models": models,
            }),
        );
        let document = json!({
            "version": 1,
            "providers": Value::Object(providers),
        });
        let text = serde_json::to_string_pretty(&document).map_err(std::io::Error::other)?;
        let temp = self
            .cache_dir
            .join(format!(".{MODELS_CACHE_FILE}.{}.tmp", std::process::id()));
        fs::write(&temp, text)?;
        if let Err(error) = fs::rename(&temp, &path) {
            if let Err(cleanup_error) = fs::remove_file(&temp) {
                tracing::warn!(%cleanup_error, "failed to clean up model cache temp file");
            }
            return Err(error);
        }
        Ok(())
    }
}

pub(crate) fn read_cached_providers(path: &Path) -> Option<Map<String, Value>> {
    let raw = read_bounded_utf8(path, MAX_DISCOVERY_BODY_BYTES)?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let Value::Object(mut object) = value else {
        return None;
    };
    match object.remove("providers") {
        Some(Value::Object(providers)) => Some(providers),
        _ => None,
    }
}

/// Reads a UTF-8 cache file, returning `None` when it is missing, not a regular file, or
/// larger than `max_bytes`.
///
/// The metadata length is checked before any allocation and the reader is additionally
/// limited to `max_bytes + 1` bytes so a file that grows between the check and the read
/// still cannot force a larger allocation.
pub(crate) fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > u64::try_from(max_bytes).ok()? {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > u64::try_from(max_bytes).ok()? {
        return None;
    }
    let limit = u64::try_from(max_bytes).ok()?.checked_add(1)?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

pub(crate) fn api_name(api: ApiProtocol) -> &'static str {
    match api {
        ApiProtocol::ChatCompletions => "chat_completions",
        ApiProtocol::Responses => "responses",
    }
}

fn header_string(response: &reqwest::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn map_transport_error(error: &reqwest::Error, secrets: &[&str]) -> ProviderError {
    if error.is_timeout() {
        return crate::error::timeout("model discovery request timed out", secrets);
    }
    let detail = if error.is_connect() {
        "connection failed"
    } else if error.is_body() {
        "response body failed"
    } else {
        "transport failed"
    };
    crate::error::network_error(&format!("model discovery request {detail}"), secrets)
}

fn models_endpoint(base_url: &BaseUrl, after: Option<&str>) -> String {
    let mut url = base_url.as_url().clone();
    let path = format!("{}/models", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    if let Some(cursor) = after {
        url.query_pairs_mut().append_pair("after", cursor);
    }
    let query = url
        .query()
        .map_or_else(String::new, |value| format!("?{value}"));
    format!(
        "{}{}{query}",
        url.origin().ascii_serialization(),
        url.path()
    )
}

/// One parsed `GET /models` page plus the next cursor when the provider paginates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsPage {
    /// Models parsed from this page, deduplicated and capped at `max_models`.
    pub models: Vec<DiscoveredModel>,
    /// Opaque `after` cursor for the next page when the response reported `has_more: true`.
    pub next_cursor: Option<String>,
}

/// Parses a models response body tolerantly, retaining at most `max_models` unique models.
///
/// Accepts the standard `{"data": [{"id": ...}]}` shape and a `models` array or map gateway
/// shape. Unknown fields are ignored and malformed entries are skipped.
///
/// # Errors
///
/// Returns `ProviderErrorKind::Parse` when the body is not JSON or has no model list.
pub fn parse_models_response(
    body: &[u8],
    max_models: usize,
) -> Result<Vec<DiscoveredModel>, ProviderError> {
    parse_models_page(body, max_models).map(|page| page.models)
}

/// Parses one models response page, retaining the standard `has_more`/`last_id` cursor.
///
/// Pagination is followed only when the provider explicitly reports `has_more: true`; a page
/// without that flag is terminal. `last_id` is preferred, falling back to the last parsed model
/// id when the provider omits it. A page with `has_more: true` but no usable cursor ends
/// pagination rather than looping.
///
/// # Errors
///
/// Returns `ProviderErrorKind::Parse` when the body is not JSON or has no model list.
pub fn parse_models_page(body: &[u8], max_models: usize) -> Result<ModelsPage, ProviderError> {
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        let message = format!("model discovery response is not valid JSON: {error}");
        crate::error::parse_error(&message, &[])
    })?;
    let entries = model_entries(&value).ok_or_else(|| {
        crate::error::parse_error("model discovery response has no model list", &[])
    })?;
    let total = entries.len();
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for (key, entry) in entries {
        let Some(model) = parse_model_entry(key, entry) else {
            continue;
        };
        if !seen.insert(model.id.clone()) {
            continue;
        }
        if models.len() >= max_models {
            break;
        }
        models.push(model);
    }
    if total > max_models {
        tracing::warn!(
            total,
            max = max_models,
            "model discovery response exceeded the model cap; truncating"
        );
    }
    let has_more = value.get("has_more").and_then(Value::as_bool) == Some(true);
    let next_cursor = if has_more {
        value
            .get("last_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_owned)
            .or_else(|| models.last().map(|model| model.id.to_string()))
    } else {
        None
    };
    Ok(ModelsPage {
        models,
        next_cursor,
    })
}

fn model_entries(value: &Value) -> Option<Vec<(Option<&str>, &Value)>> {
    if let Some(data) = value.get("data").and_then(Value::as_array) {
        return Some(data.iter().map(|entry| (None, entry)).collect());
    }
    let models = value.get("models")?;
    if let Some(array) = models.as_array() {
        return Some(array.iter().map(|entry| (None, entry)).collect());
    }
    let map = models.as_object()?;
    Some(
        map.iter()
            .map(|(key, entry)| (Some(key.as_str()), entry))
            .collect(),
    )
}

fn parse_model_entry(key: Option<&str>, entry: &Value) -> Option<DiscoveredModel> {
    let object = entry.as_object();
    let id = object
        .and_then(|map| map.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or_else(|| key.map(str::trim).filter(|id| !id.is_empty()))
        .or_else(|| {
            object
                .and_then(|map| map.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
        })?;
    let id = ModelId::try_new(id.to_owned()).ok()?;
    let capabilities = object
        .and_then(|map| map.get("capabilities"))
        .and_then(Value::as_object);
    let context_window = positive_u64(lookup(
        object,
        &[
            "context_window",
            "context_length",
            "max_context_length",
            "context_size",
            "max_model_len",
            "max_input_tokens",
        ],
    ))
    .or_else(|| {
        positive_u64(lookup(
            capabilities,
            &["context_window", "context_length", "max_context_length"],
        ))
    });
    let max_output_tokens = positive_u64(lookup(
        object,
        &[
            "max_output_tokens",
            "max_output_length",
            "max_completion_tokens",
            "output_token_limit",
        ],
    ))
    .or_else(|| {
        positive_u64(lookup(
            capabilities,
            &["max_output_tokens", "max_output_length"],
        ))
    });
    let tool_calling = lookup(
        object,
        &[
            "tool_calling",
            "supports_tools",
            "supports_tool_calling",
            "function_calling",
        ],
    )
    .and_then(Value::as_bool)
    .or_else(|| {
        lookup(
            capabilities,
            &["tool_calling", "supports_tools", "function_calling"],
        )
        .and_then(Value::as_bool)
    });
    let image_input = parse_image_input(object, capabilities);
    let reasoning = parse_reasoning(object, capabilities);
    let reasoning_replay = parse_reasoning_replay(object, capabilities);
    Some(DiscoveredModel {
        id,
        context_window,
        max_output_tokens,
        tool_calling,
        image_input,
        reasoning,
        reasoning_replay,
    })
}

fn lookup<'a>(object: Option<&'a Map<String, Value>>, keys: &[&str]) -> Option<&'a Value> {
    let object = object?;
    keys.iter().find_map(|key| object.get(*key))
}

fn positive_u64(value: Option<&Value>) -> Option<NonZeroU64> {
    let value = value?;
    let number = match value {
        Value::Number(_) => value.as_u64()?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    NonZeroU64::new(number)
}

fn parse_image_input(
    object: Option<&Map<String, Value>>,
    capabilities: Option<&Map<String, Value>>,
) -> Option<bool> {
    if let Some(flag) = lookup(
        object,
        &[
            "image_input",
            "supports_images",
            "supports_image_input",
            "vision",
        ],
    )
    .or_else(|| lookup(capabilities, &["image_input", "vision"]))
    .and_then(Value::as_bool)
    {
        return Some(flag);
    }
    let modalities = lookup(object, &["modalities", "input_modalities"])
        .or_else(|| lookup(capabilities, &["modalities"]))?;
    let items = match modalities {
        Value::Array(items) => items,
        Value::Object(map) => map.get("input")?.as_array()?,
        _ => return None,
    };
    Some(items.iter().any(|item| {
        item.as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("image"))
    }))
}

fn parse_reasoning(
    object: Option<&Map<String, Value>>,
    capabilities: Option<&Map<String, Value>>,
) -> Option<ReasoningCapability> {
    if let Some(value) =
        lookup(object, &["reasoning"]).or_else(|| lookup(capabilities, &["reasoning"]))
    {
        match value {
            Value::Bool(false) => return Some(ReasoningCapability::Unsupported),
            Value::Object(map) => {
                let supported = map
                    .get("supported")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !supported {
                    return Some(ReasoningCapability::Unsupported);
                }
                let levels = parse_reasoning_levels(
                    map.get("levels")
                        .or_else(|| map.get("efforts"))
                        .or_else(|| map.get("reasoning_levels")),
                )?;
                let default = map
                    .get("default")
                    .and_then(Value::as_str)
                    .and_then(|name| ReasoningLevel::try_new(name.to_owned()).ok())
                    .filter(|level| levels.contains(level));
                return ReasoningCapability::supported(levels, default).ok();
            }
            _ => {}
        }
    }
    if let Some(levels_value) = lookup(object, &["reasoning_levels", "reasoning_efforts"])
        .or_else(|| lookup(capabilities, &["reasoning_levels"]))
    {
        let levels = parse_reasoning_levels(Some(levels_value))?;
        let default = lookup(object, &["reasoning_default", "default_reasoning_level"])
            .and_then(Value::as_str)
            .and_then(|name| ReasoningLevel::try_new(name.to_owned()).ok())
            .filter(|level| levels.contains(level));
        return ReasoningCapability::supported(levels, default).ok();
    }
    match lookup(object, &["supports_reasoning"])
        .or_else(|| lookup(capabilities, &["supports_reasoning"]))
    {
        Some(Value::Bool(false)) => Some(ReasoningCapability::Unsupported),
        _ => None,
    }
}

fn parse_reasoning_levels(value: Option<&Value>) -> Option<Vec<ReasoningLevel>> {
    let array = value?.as_array()?;
    let mut levels = Vec::new();
    for item in array {
        let Some(name) = item.as_str() else {
            continue;
        };
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(level) = ReasoningLevel::try_new(trimmed.to_owned()) else {
            continue;
        };
        if !levels.contains(&level) {
            levels.push(level);
        }
    }
    if levels.is_empty() {
        None
    } else {
        Some(levels)
    }
}

/// Parses an explicit provider-reported reasoning-replay requirement.
///
/// Only explicit response fields are honored; provider, base URL, and model names are never
/// inspected.
fn parse_reasoning_replay(
    object: Option<&Map<String, Value>>,
    capabilities: Option<&Map<String, Value>>,
) -> Option<bool> {
    let keys = [
        "reasoning_replay",
        "requires_reasoning_replay",
        "reasoning_content_required",
    ];
    let reasoning_object = lookup(object, &["reasoning"]).and_then(Value::as_object);
    lookup(object, &keys)
        .or_else(|| lookup(capabilities, &keys))
        .or_else(|| lookup(reasoning_object, &keys))
        .and_then(Value::as_bool)
}

/// Returns the conservative fallback capabilities for an unknown model.
#[must_use]
pub fn fallback_capabilities() -> ModelCapabilities {
    ModelCapabilities::conservative_fallback()
}

/// Layers discovered metadata over conservative fallbacks (`default < discovered`).
///
/// User overrides are applied by `harutal-config` on top of this result to preserve the full
/// `default < discovered < user` precedence.
#[must_use]
pub fn discovered_capabilities(discovered: Option<&DiscoveredModel>) -> ModelCapabilities {
    let fallback = ModelCapabilities::conservative_fallback();
    let Some(discovered) = discovered else {
        return fallback;
    };
    let context_window = match discovered.context_window {
        Some(value) => Resolved::new(value, Provenance::Discovered),
        None => fallback.context_window,
    };
    let max_output_tokens = match discovered.max_output_tokens {
        Some(value) => Resolved::new(value, Provenance::Discovered),
        None => fallback.max_output_tokens,
    };
    let tool_calling = match discovered.tool_calling {
        Some(value) => Resolved::new(value, Provenance::Discovered),
        None => fallback.tool_calling,
    };
    let image_input = match discovered.image_input {
        Some(value) => Resolved::new(value, Provenance::Discovered),
        None => fallback.image_input,
    };
    let reasoning = match &discovered.reasoning {
        Some(value) => Resolved::new(value.clone(), Provenance::Discovered),
        None => fallback.reasoning,
    };
    let reasoning_replay = match discovered.reasoning_replay {
        Some(value) => Resolved::new(value, Provenance::Discovered),
        None => fallback.reasoning_replay,
    };
    ModelCapabilities {
        context_window,
        max_output_tokens,
        tool_calling,
        image_input,
        reasoning,
        reasoning_replay,
    }
}

/// Reports the exact sub-1M and `O >= W - B` warnings for resolved capabilities.
#[must_use]
pub fn capability_warnings(
    capabilities: &ModelCapabilities,
    requested_output_limit: NonZeroU64,
) -> Vec<CompactionWarning> {
    let policy = CompactionPolicy::default();
    let output_limit = capabilities.effective_output_limit(requested_output_limit);
    policy.warnings(capabilities.context_window.value, output_limit)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use harutal_core::SecretString;
    use harutal_core::compaction::CompactionWarning;
    use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId};
    use harutal_core::llm::{
        DiscoveredModel, ModelDiscoveryRequest, Provenance, ProviderErrorKind, ReasoningCapability,
    };
    use harutal_core::traits::CancelToken;
    use serde_json::json;

    use super::*;
    use crate::test_support::{MockOpenAiServer, MockResponse};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "harutal-llm-discovery-{}-{}-{label}",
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
                tracing::warn!(%error, "failed to remove discovery test temp directory");
            }
        }
    }

    fn request_for(server: &MockOpenAiServer) -> ModelDiscoveryRequest {
        ModelDiscoveryRequest {
            provider: ProviderId::try_new("mock".to_owned()).unwrap(),
            base_url: BaseUrl::parse(&server.base_url()).unwrap(),
            api: ApiProtocol::Responses,
        }
    }

    fn secret() -> SecretString {
        SecretString::from("discovery-secret-canary".to_owned())
    }

    #[test]
    fn parses_standard_models_list_and_skips_malformed_entries() {
        let body = json!({
            "object": "list",
            "data": [
                {
                    "id": "model-a",
                    "context_length": 2_000_000,
                    "max_output_tokens": 64_000,
                    "supports_tools": true,
                    "supports_images": true,
                    "reasoning": {
                        "supported": true,
                        "levels": ["low", "high", "low"],
                        "default": "high"
                    },
                    "owned_by": "mock",
                    "unknown": {"nested": 1}
                },
                {"id": "model-b"},
                {"no_id": true},
                "junk",
                {"id": "  "}
            ]
        });
        let models =
            parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id.as_ref(), "model-a");
        assert_eq!(models[0].context_window.unwrap().get(), 2_000_000);
        assert_eq!(models[0].max_output_tokens.unwrap().get(), 64_000);
        assert_eq!(models[0].tool_calling, Some(true));
        assert_eq!(models[0].image_input, Some(true));
        match models[0].reasoning.as_ref().unwrap() {
            ReasoningCapability::Supported { levels, default } => {
                assert_eq!(levels.len(), 2);
                assert_eq!(levels[0].as_ref(), "low");
                assert_eq!(levels[1].as_ref(), "high");
                assert_eq!(default.as_ref().map(AsRef::as_ref), Some("high"));
            }
            ReasoningCapability::Unsupported => panic!("expected supported reasoning"),
        }
        assert_eq!(models[1].id.as_ref(), "model-b");
        assert!(models[1].context_window.is_none());
        assert!(models[1].reasoning.is_none());
    }

    #[test]
    fn parses_tolerant_gateway_shapes_and_capability_aliases() {
        let body = json!({
            "models": {
                "gw-model": {
                    "capabilities": {
                        "context_window": "1000000",
                        "max_output_tokens": 32000,
                        "tool_calling": true
                    },
                    "modalities": {"input": ["text", "image"]}
                }
            }
        });
        let models =
            parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id.as_ref(), "gw-model");
        assert_eq!(models[0].context_window.unwrap().get(), 1_000_000);
        assert_eq!(models[0].max_output_tokens.unwrap().get(), 32_000);
        assert_eq!(models[0].tool_calling, Some(true));
        assert_eq!(models[0].image_input, Some(true));

        let array_body = json!({
            "models": [{
                "id": "array-model",
                "reasoning_levels": ["medium", "high"],
                "default_reasoning_level": "medium",
                "vision": false
            }]
        });
        let models =
            parse_models_response(array_body.to_string().as_bytes(), MAX_DISCOVERED_MODELS)
                .unwrap();
        assert_eq!(models[0].id.as_ref(), "array-model");
        assert_eq!(models[0].image_input, Some(false));
        match models[0].reasoning.as_ref().unwrap() {
            ReasoningCapability::Supported { levels, default } => {
                assert_eq!(levels.len(), 2);
                assert_eq!(default.as_ref().unwrap().as_ref(), "medium");
            }
            ReasoningCapability::Unsupported => panic!("expected supported reasoning"),
        }
    }

    #[test]
    fn reasoning_replay_is_parsed_only_from_explicit_response_fields() {
        let body = json!({
            "data": [
                {"id": "deepseek-reasoner"},
                {"id": "explicit", "reasoning_replay": true},
                {"id": "requires", "requires_reasoning_replay": true},
                {"id": "content-required", "reasoning_content_required": true},
                {
                    "id": "capability-alias",
                    "capabilities": {"reasoning_content_required": true}
                },
                {
                    "id": "nested-reasoning",
                    "reasoning": {
                        "supported": true,
                        "levels": ["high"],
                        "requires_reasoning_replay": true
                    }
                },
                {"id": "explicit-false", "reasoning_replay": false},
                {"id": "string-not-bool", "reasoning_replay": "true"}
            ]
        });
        let models =
            parse_models_response(body.to_string().as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
        let by_id = |id: &str| {
            models
                .iter()
                .find(|model| model.id.as_ref() == id)
                .unwrap_or_else(|| panic!("missing model {id}"))
        };
        assert_eq!(
            by_id("deepseek-reasoner").reasoning_replay,
            None,
            "model names must never imply reasoning_replay"
        );
        assert_eq!(by_id("explicit").reasoning_replay, Some(true));
        assert_eq!(by_id("requires").reasoning_replay, Some(true));
        assert_eq!(by_id("content-required").reasoning_replay, Some(true));
        assert_eq!(by_id("capability-alias").reasoning_replay, Some(true));
        assert_eq!(by_id("nested-reasoning").reasoning_replay, Some(true));
        assert_eq!(by_id("explicit-false").reasoning_replay, Some(false));
        assert_eq!(by_id("string-not-bool").reasoning_replay, None);
    }

    #[test]
    fn rejects_malformed_or_listless_models_responses() {
        let error = parse_models_response(b"not json", MAX_DISCOVERED_MODELS).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Parse);
        let error =
            parse_models_response(br#"{"object":"list"}"#, MAX_DISCOVERED_MODELS).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Parse);
        let error =
            parse_models_response(br#"{"data":"nope"}"#, MAX_DISCOVERED_MODELS).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Parse);
    }

    #[test]
    fn caps_retained_models_at_five_thousand() {
        let data: Vec<Value> = (0..5_001)
            .map(|index| json!({"id": format!("model-{index}")}))
            .collect();
        let body = json!({"data": data}).to_string();
        let models = parse_models_response(body.as_bytes(), MAX_DISCOVERED_MODELS).unwrap();
        assert_eq!(models.len(), 5_000);
        assert_eq!(models[0].id.as_ref(), "model-0");
        assert_eq!(models[4_999].id.as_ref(), "model-4999");
    }

    #[test]
    fn parse_models_page_reports_cursor_only_for_explicit_has_more() {
        let page = parse_models_page(
            br#"{"object":"list","data":[{"id":"m1"},{"id":"m2"}],"has_more":false,"last_id":"m2"}"#,
            MAX_DISCOVERED_MODELS,
        )
        .unwrap();
        assert_eq!(page.models.len(), 2);
        assert_eq!(page.next_cursor, None);

        let page = parse_models_page(
            br#"{"object":"list","data":[{"id":"m1"},{"id":"m2"}],"has_more":true,"last_id":"m2"}"#,
            MAX_DISCOVERED_MODELS,
        )
        .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("m2"));

        let page = parse_models_page(
            br#"{"data":[{"id":"m1"},{"id":"m2"}],"has_more":true}"#,
            MAX_DISCOVERED_MODELS,
        )
        .unwrap();
        assert_eq!(
            page.next_cursor.as_deref(),
            Some("m2"),
            "missing last_id falls back to the last parsed model id"
        );

        let page =
            parse_models_page(br#"{"data":[],"has_more":true}"#, MAX_DISCOVERED_MODELS).unwrap();
        assert_eq!(page.next_cursor, None, "an empty page has no next cursor");
    }

    #[tokio::test]
    async fn discovery_follows_has_more_pagination_with_after_cursor() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/models",
            MockResponse::json(
                200,
                json!({
                    "object": "list",
                    "data": [{"id": "model-a"}, {"id": "model-b"}],
                    "first_id": "model-a",
                    "last_id": "model-b",
                    "has_more": true
                }),
            ),
        );
        server.push(
            "/v1/models?after=model-b",
            MockResponse::json(
                200,
                json!({
                    "object": "list",
                    "data": [{"id": "model-c", "context_length": 1000000}],
                    "first_id": "model-c",
                    "last_id": "model-c",
                    "has_more": false
                }),
            ),
        );
        let temp = TempDir::new("pagination");
        let discovery = ModelDiscovery::new(temp.path());
        let request = request_for(&server);
        let models = discovery
            .fetch(&request, &secret(), CancelToken::new())
            .await
            .unwrap();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_ref()).collect();
        assert_eq!(ids, ["model-a", "model-b", "model-c"]);
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].path, "/v1/models");
        assert_eq!(captured[1].path, "/v1/models?after=model-b");
        assert_eq!(
            discovery.cached(&request).unwrap(),
            models,
            "all followed pages are cached together"
        );
    }

    #[tokio::test]
    async fn discovery_stops_when_a_provider_repeats_the_pagination_cursor() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let repeated = || {
            MockResponse::json(
                200,
                json!({
                    "object": "list",
                    "data": [{"id": "model-a"}],
                    "last_id": "model-a",
                    "has_more": true
                }),
            )
        };
        server.push("/v1/models", repeated());
        server.push("/v1/models?after=model-a", repeated());
        let temp = TempDir::new("repeat-cursor");
        let discovery = ModelDiscovery::new(temp.path());
        let models = discovery
            .fetch(&request_for(&server), &secret(), CancelToken::new())
            .await
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id.as_ref(), "model-a");
        assert_eq!(
            server.captured_requests().len(),
            2,
            "a repeated cursor stops pagination instead of looping"
        );
    }

    #[tokio::test]
    async fn discovery_page_budget_is_shared_across_pages() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/models",
            MockResponse::json(
                200,
                json!({
                    "data": [{"id": "model-a"}],
                    "last_id": "model-a",
                    "has_more": true
                }),
            ),
        );
        let padding = "x".repeat(MAX_DISCOVERY_BODY_BYTES);
        server.push(
            "/v1/models?after=model-a",
            MockResponse::json(200, json!({"data": [], "padding": padding})),
        );
        let temp = TempDir::new("page-budget");
        let discovery = ModelDiscovery::new(temp.path());
        let error = discovery
            .fetch(&request_for(&server), &secret(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Parse);
        assert!(error.message.contains("cap") || error.message.contains('4'));
    }

    #[tokio::test]
    async fn discovery_gets_models_with_bearer_and_caches_without_secret() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/models",
            MockResponse::json(
                200,
                json!({"object": "list", "data": [{"id": "cached-model", "context_length": 1000000}]}),
            ),
        );
        let temp = TempDir::new("cache");
        let discovery = ModelDiscovery::new(temp.path());
        let request = request_for(&server);
        let credential = secret();
        let models = discovery
            .fetch(&request, &credential, CancelToken::new())
            .await
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id.as_ref(), "cached-model");
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].path, "/v1/models");
        assert!(captured[0].body.is_empty());
        assert_eq!(
            captured[0].headers.get("authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert!(discovery.cache_file().exists());
        let cache_text = fs::read_to_string(discovery.cache_file()).unwrap();
        assert!(
            !cache_text.contains("discovery-secret-canary"),
            "cache must never contain credentials"
        );
        let cached = discovery.cached(&request).unwrap();
        assert_eq!(cached, models);
        let other_base = ModelDiscoveryRequest {
            provider: request.provider.clone(),
            base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
            api: ApiProtocol::Responses,
        };
        assert!(discovery.cached(&other_base).is_none());
        let other_api = ModelDiscoveryRequest {
            provider: request.provider.clone(),
            base_url: request.base_url.clone(),
            api: ApiProtocol::ChatCompletions,
        };
        assert!(discovery.cached(&other_api).is_none());
    }

    #[tokio::test]
    async fn cache_ignores_corrupt_files_and_skips_malformed_entries() {
        let temp = TempDir::new("corrupt");
        let discovery = ModelDiscovery::new(temp.path());
        let request = ModelDiscoveryRequest {
            provider: ProviderId::try_new("mock".to_owned()).unwrap(),
            base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
            api: ApiProtocol::Responses,
        };
        fs::write(discovery.cache_file(), "not json").unwrap();
        assert!(discovery.cached(&request).is_none());
        let document = json!({
            "version": 1,
            "providers": {
                "mock": {
                    "base_url": "http://127.0.0.1:9/v1",
                    "api": "responses",
                    "models": [
                        {"id": "ok"},
                        {"id": ""},
                        "junk",
                        {"id": "also-ok", "unknown": true}
                    ]
                }
            }
        });
        fs::write(discovery.cache_file(), document.to_string()).unwrap();
        let cached = discovery.cached(&request).unwrap();
        assert_eq!(cached.len(), 2);
        assert_eq!(cached[0].id.as_ref(), "ok");
        assert_eq!(cached[1].id.as_ref(), "also-ok");
    }

    #[tokio::test]
    async fn oversized_cache_file_degrades_to_none_without_parsing() {
        let temp = TempDir::new("oversized-cache");
        let discovery = ModelDiscovery::new(temp.path());
        let request = ModelDiscoveryRequest {
            provider: ProviderId::try_new("mock".to_owned()).unwrap(),
            base_url: BaseUrl::parse("http://127.0.0.1:9/v1").unwrap(),
            api: ApiProtocol::Responses,
        };
        // Valid JSON cache document whose padding pushes it past the 4 MiB cap; without a
        // bounded read this would parse and return the cached model.
        let mut document = String::from(
            r#"{"version":1,"providers":{"mock":{"base_url":"http://127.0.0.1:9/v1","api":"responses","models":[{"id":"oversized"}]}}}"#,
        );
        document.push_str(&" ".repeat(MAX_DISCOVERY_BODY_BYTES));
        assert!(document.len() > MAX_DISCOVERY_BODY_BYTES);
        fs::write(discovery.cache_file(), &document).unwrap();
        assert!(
            discovery.cached(&request).is_none(),
            "an oversized cache file must degrade to no cached models"
        );
        assert!(read_cached_providers(&discovery.cache_file()).is_none());
    }

    #[tokio::test]
    async fn discovery_rejects_responses_over_four_mib() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let padding = "x".repeat(MAX_DISCOVERY_BODY_BYTES + 1);
        server.push(
            "/v1/models",
            MockResponse::json(200, json!({"data": [], "padding": padding})),
        );
        let temp = TempDir::new("oversize");
        let discovery = ModelDiscovery::new(temp.path());
        let error = discovery
            .fetch(&request_for(&server), &secret(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Parse);
        assert!(error.message.contains("cap") || error.message.contains('4'));
    }

    #[tokio::test]
    async fn discovery_times_out_after_configured_timeout() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut response = MockResponse::json(200, json!({"data": [{"id": "slow"}]}));
        response.chunk_delay = Duration::from_millis(250);
        server.push("/v1/models", response);
        let temp = TempDir::new("timeout");
        let discovery = ModelDiscovery::new(temp.path()).with_timeout(Duration::from_millis(40));
        let started = std::time::Instant::now();
        let error = discovery
            .fetch(&request_for(&server), &secret(), CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Timeout);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "timeout must fire promptly"
        );
    }

    #[tokio::test]
    async fn discovery_cancel_stops_promptly_and_pre_cancel_makes_no_request() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let mut response = MockResponse::json(200, json!({"data": [{"id": "slow"}]}));
        response.chunk_delay = Duration::from_millis(500);
        server.push("/v1/models", response);
        let temp = TempDir::new("cancel");
        let discovery = ModelDiscovery::new(temp.path());
        let request = request_for(&server);

        let pre_cancelled = CancelToken::new();
        pre_cancelled.cancel();
        let error = discovery
            .fetch(&request, &secret(), pre_cancelled)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Cancelled);
        assert!(
            server.captured_requests().is_empty(),
            "pre-cancelled discovery must not contact the provider"
        );

        let cancel = CancelToken::new();
        let task_cancel = cancel.clone();
        let task_discovery = discovery.clone();
        let task_request = request.clone();
        let discovery_task =
            tokio::spawn(
                async move { task_discovery.fetch(&task_request, &secret(), cancel).await },
            );
        tokio::time::sleep(Duration::from_millis(30)).await;
        task_cancel.cancel();
        let result = tokio::time::timeout(Duration::from_millis(500), discovery_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Cancelled);
    }

    #[tokio::test]
    async fn discovery_redacts_secret_and_normalizes_http_errors() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let canary = "discovery-secret-canary";
        server.push(
            "/v1/models",
            MockResponse::json(
                401,
                json!({"error": {"type": "authentication_error", "message": format!("bad key {canary}")}}),
            ),
        );
        server.push(
            "/v1/models",
            MockResponse::json(
                404,
                json!({"error": {"type": "not_found", "message": "missing"}}),
            ),
        );
        let mut rate_limit = MockResponse::json(
            429,
            json!({"error": {"type": "rate_limit", "message": "slow down"}}),
        );
        rate_limit
            .headers
            .push(("Retry-After".to_owned(), "7".to_owned()));
        server.push("/v1/models", rate_limit);
        server.push(
            "/v1/models",
            MockResponse::json(
                500,
                json!({"error": {"type": "server_error", "message": format!("boom {canary}")}}),
            ),
        );
        let temp = TempDir::new("errors");
        let discovery = ModelDiscovery::new(temp.path());
        let request = request_for(&server);
        let credential = secret();

        let auth = discovery
            .fetch(&request, &credential, CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(auth.kind, ProviderErrorKind::Auth);
        assert!(
            !auth.message.contains(canary),
            "error message must redact the credential"
        );
        assert!(!format!("{auth:?}").contains(canary));
        let not_found = discovery
            .fetch(&request, &credential, CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(not_found.kind, ProviderErrorKind::NotFound);
        let rate_limit = discovery
            .fetch(&request, &credential, CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(
            rate_limit.kind,
            ProviderErrorKind::RateLimit {
                retry_after: Some(Duration::from_secs(7))
            }
        );
        let server_error = discovery
            .fetch(&request, &credential, CancelToken::new())
            .await
            .unwrap_err();
        assert_eq!(server_error.kind, ProviderErrorKind::Server);
        assert!(!server_error.message.contains(canary));
        assert_eq!(server.captured_requests().len(), 4);
    }

    #[test]
    fn fallback_discovered_precedence_and_warnings() {
        let fallback = fallback_capabilities();
        assert_eq!(fallback.context_window.value.get(), 1_000_000);
        assert_eq!(fallback.context_window.provenance, Provenance::Default);
        assert_eq!(fallback.max_output_tokens.value.get(), 128_000);
        assert_eq!(fallback.max_output_tokens.provenance, Provenance::Default);
        assert!(fallback.tool_calling.value);
        assert!(!fallback.image_input.value);
        assert_eq!(fallback.reasoning.value, ReasoningCapability::Unsupported);
        assert!(!fallback.reasoning_replay.value);
        assert_eq!(fallback.reasoning_replay.provenance, Provenance::Default);

        let discovered = DiscoveredModel {
            id: ModelId::try_new("small".to_owned()).unwrap(),
            context_window: NonZeroU64::new(200_000),
            max_output_tokens: NonZeroU64::new(250_000),
            tool_calling: None,
            image_input: Some(true),
            reasoning: None,
            reasoning_replay: Some(true),
        };
        let resolved = discovered_capabilities(Some(&discovered));
        assert_eq!(resolved.context_window.value.get(), 200_000);
        assert_eq!(resolved.context_window.provenance, Provenance::Discovered);
        assert_eq!(resolved.max_output_tokens.value.get(), 250_000);
        assert_eq!(
            resolved.max_output_tokens.provenance,
            Provenance::Discovered
        );
        assert!(resolved.image_input.value);
        assert_eq!(resolved.image_input.provenance, Provenance::Discovered);
        assert!(resolved.tool_calling.value);
        assert_eq!(resolved.tool_calling.provenance, Provenance::Default);
        assert_eq!(resolved.reasoning.provenance, Provenance::Default);
        assert!(resolved.reasoning_replay.value);
        assert_eq!(resolved.reasoning_replay.provenance, Provenance::Discovered);

        let warnings = capability_warnings(&resolved, NonZeroU64::new(200_000).unwrap());
        assert!(warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::ContextWindowBelowBaseline { .. }
        )));
        assert!(warnings.iter().any(|warning| matches!(
            warning,
            CompactionWarning::OutputLimitExceedsInputBudget { output_limit, .. }
            if output_limit.get() == 200_000
        )));
        let wide = discovered_capabilities(None);
        let warnings = capability_warnings(&wide, NonZeroU64::new(128_000).unwrap());
        assert!(warnings.is_empty(), "1M/128k fallback must not warn");
    }
}

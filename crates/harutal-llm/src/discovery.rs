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
    ReasoningCapability, ReasoningReplayRequirement, Resolved,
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
                .fetch_page(&endpoint, base_url, secret, secrets, &mut remaining_bytes)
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
        base_url: &BaseUrl,
        secret: &str,
        secrets: &[&str],
        remaining_bytes: &mut usize,
    ) -> Result<ModelsPage, ProviderError> {
        let builder = self
            .http
            .get(endpoint)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {secret}"))
            .header(reqwest::header::ACCEPT, "application/json");
        let mut response = crate::overrides::apply(builder, base_url, None)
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
        item.as_str().is_some_and(|name| {
            let name = name.trim();
            name.eq_ignore_ascii_case("image") || name.to_ascii_lowercase().starts_with("image/")
        })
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
/// inspected. A legacy boolean maps `true` to `reasoning_content` (the historical meaning) and
/// `false` to `none`; string values are parsed as the explicit enum.
fn parse_reasoning_replay(
    object: Option<&Map<String, Value>>,
    capabilities: Option<&Map<String, Value>>,
) -> Option<ReasoningReplayRequirement> {
    let keys = [
        "reasoning_replay",
        "requires_reasoning_replay",
        "reasoning_content_required",
    ];
    let reasoning_object = lookup(object, &["reasoning"]).and_then(Value::as_object);
    lookup(object, &keys)
        .or_else(|| lookup(capabilities, &keys))
        .or_else(|| lookup(reasoning_object, &keys))
        .and_then(parse_replay_requirement_value)
}

fn parse_replay_requirement_value(value: &Value) -> Option<ReasoningReplayRequirement> {
    match value {
        Value::Bool(true) => Some(ReasoningReplayRequirement::ReasoningContent),
        Value::Bool(false) => Some(ReasoningReplayRequirement::None),
        Value::String(text) => match text.as_str() {
            "none" => Some(ReasoningReplayRequirement::None),
            "reasoning_content" => Some(ReasoningReplayRequirement::ReasoningContent),
            "tool_call_signature" => Some(ReasoningReplayRequirement::ToolCallSignature),
            _ => None,
        },
        _ => None,
    }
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
mod tests;

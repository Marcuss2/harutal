//! Reusable [`ProviderResolver`] and Monty worker binary locator owned by `harutal-host`.

use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

use harutal_agent::SecretRedactor;
use harutal_config::credentials::CredentialStore;
use harutal_config::schema::ConfigV1;
use harutal_core::ids::{ModelId, ProviderId};
use harutal_core::llm::{
    DiscoveredModel, ModelCapabilities, ModelDiscoveryRequest, ProviderError, ProviderErrorKind,
};
use harutal_host_proto::HostError;
use harutal_llm::ProviderResolver;
use harutal_llm::discovery::ModelDiscovery;
use secrecy::{ExposeSecret as _, SecretString};

/// Resolves per-provider credentials, capabilities, retries, and timeouts from live config.
pub struct HostProviderResolver {
    config: RwLock<ConfigV1>,
    credentials: CredentialStore,
    discovery: ModelDiscovery,
}

impl HostProviderResolver {
    /// Creates a new resolver rooted at `cache_dir` for cached `models.json` discovery.
    #[must_use]
    pub fn new(config: ConfigV1, credentials: CredentialStore, cache_dir: PathBuf) -> Self {
        Self {
            config: RwLock::new(config),
            credentials,
            discovery: ModelDiscovery::new(cache_dir),
        }
    }

    /// Replaces the live configuration snapshot read by subsequent resolutions.
    pub fn set_config(&self, config: ConfigV1) {
        let mut guard = self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = config;
    }

    /// Clones the current configuration snapshot.
    #[must_use]
    pub fn config_snapshot(&self) -> ConfigV1 {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the underlying [`ModelDiscovery`] handle.
    #[must_use]
    pub const fn discovery(&self) -> &ModelDiscovery {
        &self.discovery
    }

    /// Looks up cached discovery metadata for `(provider_id, model_id)`.
    #[must_use]
    pub fn discovered_for(
        &self,
        config: &ConfigV1,
        provider_id: &ProviderId,
        model_id: &ModelId,
    ) -> Option<DiscoveredModel> {
        let provider = config.providers.get(provider_id)?;
        let request = ModelDiscoveryRequest {
            provider: provider_id.clone(),
            base_url: provider.base_url.clone(),
            api: provider.api,
        };
        self.discovery
            .cached(&request)?
            .into_iter()
            .find(|entry| entry.id == *model_id)
    }

    /// Builds a [`SecretRedactor`] loaded with every currently resolvable provider credential.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Internal`] if initializing the redactor fails.
    pub fn resolved_redactor(&self) -> Result<SecretRedactor, HostError> {
        let config = self.config_snapshot();
        let mut redactor = SecretRedactor::empty();
        for provider_id in config.providers.keys() {
            if let Ok(secret) = ProviderResolver::credential(self, provider_id) {
                let value = secret.expose_secret();
                if !value.is_empty() {
                    redactor
                        .add_secret(value)
                        .map_err(|error| HostError::Internal(format!("redactor error: {error}")))?;
                }
            }
        }
        Ok(redactor)
    }

    /// Resolves capabilities for `(provider_id, model_id)` using `default < discovered < user`.
    #[must_use]
    pub fn capabilities_for(
        &self,
        config: &ConfigV1,
        provider_id: &ProviderId,
        model_id: &ModelId,
    ) -> ModelCapabilities {
        let discovered = self.discovered_for(config, provider_id, model_id);
        config
            .resolve_model_capabilities(provider_id, model_id, discovered.as_ref())
            .unwrap_or_else(|_| ModelCapabilities::conservative_fallback())
    }
}

impl ProviderResolver for HostProviderResolver {
    fn credential(&self, provider: &ProviderId) -> Result<SecretString, ProviderError> {
        let config = self.config_snapshot();
        let Some(provider_config) = config.providers.get(provider) else {
            return Err(ProviderError::new(
                ProviderErrorKind::Auth,
                format!("provider `{}` is not configured", provider.as_ref()),
            ));
        };
        self.credentials
            .resolve_with_source(&provider_config.credential)
            .map(harutal_config::credentials::ResolvedCredential::into_secret)
            .map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Auth,
                    format!("credential unavailable: {error}"),
                )
            })
    }

    fn capabilities(&self, provider: &ProviderId, model: &ModelId) -> ModelCapabilities {
        let config = self.config_snapshot();
        self.capabilities_for(&config, provider, model)
    }

    fn max_retries(&self, provider: &ProviderId) -> u32 {
        self.config_snapshot()
            .providers
            .get(provider)
            .map_or(0, |entry| entry.max_retries)
    }

    fn timeout(&self, provider: &ProviderId) -> Duration {
        let ms = self.config_snapshot().providers.get(provider).map_or(
            harutal_config::schema::DEFAULT_PROVIDER_TIMEOUT_MS,
            |entry| entry.timeout_ms,
        );
        Duration::from_millis(ms)
    }
}

/// Locates the `harutal-monty-worker` executable from `HARUTAL_MONTY_WORKER_BIN` or sibling
/// `debug`/`release` target directories.
///
/// # Errors
///
/// Returns [`HostError::Internal`] if the executable cannot be located.
pub fn resolve_worker_binary() -> Result<PathBuf, HostError> {
    if let Some(path) = std::env::var_os("HARUTAL_MONTY_WORKER_BIN") {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let executable = std::env::current_exe()
        .map_err(|error| HostError::Internal(format!("current_exe failed: {error}")))?;
    if let Some(parent) = executable.parent() {
        let candidate = parent.join("harutal-monty-worker");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let mut directory = executable.parent();
    while let Some(path) = directory {
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("debug" | "release")
        ) {
            let candidate = path.join("harutal-monty-worker");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        directory = path.parent();
    }
    Err(HostError::Internal(format!(
        "Monty worker binary not found near {}; build harutal-monty-worker or set HARUTAL_MONTY_WORKER_BIN",
        executable.display()
    )))
}

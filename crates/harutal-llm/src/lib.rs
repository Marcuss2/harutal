//! V1 OpenAI-compatible Chat Completions and Responses wire crate.
//!
//! Harutal's own API layer using `reqwest` + `serde_json` (ADRs 0004/0019):
//! stateless full-history requests, SSE parsing, reasoning replay, error mapping,
//! and explicit model discovery. API handling only: no bundled catalog, no provider
//! modules, and no Anthropic API/SDK support. Canonical types live in `harutal-core`.

pub mod chat;
pub mod client;
pub mod concurrency;
pub mod discovery;
pub mod error;
mod overrides;
pub mod response_state;
pub mod responses;
pub mod retry;
pub mod sse;
pub mod wire_mapper;

pub use client::{HttpLlmClient, ProviderResolver};
pub use concurrency::{
    AcquireError, ConcurrencyLimitedLlmClient, ModelConcurrencyGate, ModelPermit,
};
pub use discovery::ModelDiscovery;
pub use response_state::{
    RESPONSE_STATE_CACHE_FILE, RESPONSE_STATE_CACHE_VERSION, ResponseStateCache,
    cached_resolved_response_state, cached_resolved_response_states,
};
pub use retry::{
    DeterministicJitter, Jitter, NoJitter, RetryPolicy, RetrySleeper, TokioRetrySleeper,
};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

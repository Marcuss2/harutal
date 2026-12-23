//! V1 OpenAI-compatible Chat Completions and Responses clients: stateless full-history requests, streaming normalization, reasoning replay, bounded retries, and explicit model discovery/capabilities.
//!
//! The wire layer wraps `rig-core` 0.47.2 behind Harutal's own canonical types (ADRs 0004/0010/0017). Only this crate imports rig types; `harutal-core` and `harutal-agent` never see them. No automatic protocol fallback, raw wire capture, cost analytics, or provider-specific discovery adapters in v1.

#[cfg(test)]
mod tests {
    use rig_core::completion::{CompletionRequest, ToolDefinition};
    use rig_core::message::{ToolChoice, ToolName};
    use rig_core::providers::openai::OpenAIConfig;
    use rig_core::providers::openai::extension::{OpenAiOptions, OpenAiResponsesOptions};

    #[test]
    fn rig_core_wire_api_is_available() {
        let client = OpenAIConfig::new("test-key")
            .with_base_url("http://127.0.0.1:9/v1")
            .client();
        let _chat = client.chat("some-model");
        let _responses = client.responses("some-model");
        let tool = ToolDefinition::new(
            ToolName::new("run_code").expect("valid tool name"),
            "Run Python",
            serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        );
        let options = OpenAiOptions::new()
            .store(false)
            .responses(OpenAiResponsesOptions::default().input(Vec::new()));
        let request = CompletionRequest::new("hi")
            .tools(vec![tool])
            .tool_choice(ToolChoice::Auto)
            .provider_option(options);
        assert_eq!(request.tools.len(), 1);
    }
}

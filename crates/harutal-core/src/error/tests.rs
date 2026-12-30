//! Unit tests for `error`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::ids::{BlockId, ModelId, ProviderId};
use crate::llm::ProviderErrorKind;

fn tool_name() -> ToolName {
    ToolName::try_new("fs.read".to_owned()).unwrap()
}

fn sample_compaction_errors() -> Vec<CompactionError> {
    vec![
        CompactionError::Noop {
            reason: "nothing to drop".to_owned(),
        },
        CompactionError::UnknownBlock {
            block_id: "block 99".to_owned(),
        },
        CompactionError::InvalidRange {
            reason: "reversed range".to_owned(),
        },
        CompactionError::PartialSummaryOverlap {
            conflict: BlockRange::new(BlockId::new(2), BlockId::new(4)).unwrap(),
        },
        CompactionError::ProtectedBoundary {
            protected_seq: Seq(17),
        },
        CompactionError::SummaryNotSmaller {
            summary_chars: 200,
            span_chars: 100,
        },
        CompactionError::SummaryTooLarge {
            summary_chars: 130_000,
            limit: NonZeroU64::new(128_000).unwrap(),
        },
    ]
}

fn sample_image_errors() -> Vec<ImageError> {
    vec![
        ImageError::UnsupportedFormat,
        ImageError::TooLarge {
            bytes: 20_000_000,
            max_bytes: 10_485_760,
        },
        ImageError::TooMany {
            count: 9,
            max_count: 8,
        },
        ImageError::MessageTooLarge {
            bytes: 30_000_000,
            max_bytes: 20_971_520,
        },
        ImageError::Invalid {
            reason: "malformed PNG header".to_owned(),
        },
        ImageError::MissingBlob {
            digest: Sha256Digest::from_bytes(b"missing"),
        },
    ]
}

fn sample_tool_errors() -> Vec<ToolError> {
    vec![
        ToolError::NotText {
            path: PathBuf::from("/workspace/blob.bin"),
            reason: NotTextReason::Binary,
        },
        ToolError::NotText {
            path: PathBuf::from("/workspace/latin1.txt"),
            reason: NotTextReason::InvalidUtf8,
        },
        ToolError::PermissionDenied {
            tool: tool_name(),
            reason: "read-only mode".to_owned(),
        },
        ToolError::ApprovalDenied { tool: tool_name() },
        ToolError::PathEscape {
            path: PathBuf::from("../outside"),
        },
        ToolError::ToolCallLimit { limit: 64 },
        ToolError::Cancelled,
        ToolError::Interrupted,
        ToolError::Validation {
            message: "missing required argument: path".to_owned(),
        },
        ToolError::Io {
            message: "disk full".to_owned(),
        },
        ToolError::Compaction(CompactionError::Noop {
            reason: "nothing to drop".to_owned(),
        }),
        ToolError::Compaction(CompactionError::UnknownBlock {
            block_id: "block 99".to_owned(),
        }),
        ToolError::Compaction(CompactionError::InvalidRange {
            reason: "reversed range".to_owned(),
        }),
        ToolError::Compaction(CompactionError::PartialSummaryOverlap {
            conflict: BlockRange::new(BlockId::new(2), BlockId::new(4)).unwrap(),
        }),
        ToolError::Compaction(CompactionError::ProtectedBoundary {
            protected_seq: Seq(17),
        }),
        ToolError::Compaction(CompactionError::SummaryNotSmaller {
            summary_chars: 200,
            span_chars: 100,
        }),
        ToolError::Compaction(CompactionError::SummaryTooLarge {
            summary_chars: 130_000,
            limit: NonZeroU64::new(128_000).unwrap(),
        }),
        ToolError::BudgetExceeded {
            used: 1_500,
            limit: 1_000,
        },
    ]
}

#[test]
fn core_error_displays_reasons() {
    let error = CoreError::InvalidBlockRange {
        reason: "reversed".to_owned(),
    };
    assert_eq!(error.to_string(), "invalid block range: reversed");
    assert_eq!(
        CoreError::InvalidDigest {
            reason: "too short".to_owned()
        }
        .to_string(),
        "invalid SHA-256 digest: too short"
    );
    assert_eq!(
        CoreError::InvalidCompactionThresholds {
            reason: "not ascending".to_owned()
        }
        .to_string(),
        "invalid compaction thresholds: not ascending"
    );
    assert_eq!(
        CoreError::InvalidReasoningCapability {
            reason: "default missing".to_owned()
        }
        .to_string(),
        "invalid reasoning capability: default missing"
    );
}

#[test]
fn compaction_error_serde_round_trips_every_variant() {
    for error in sample_compaction_errors() {
        let encoded = serde_json::to_string(&error).unwrap();
        let decoded: CompactionError = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, error);
        assert!(!error.to_string().is_empty());
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert!(value.get("kind").is_some());
    }
    assert_eq!(
        serde_json::to_value(CompactionError::Noop {
            reason: "nothing".to_owned()
        })
        .unwrap(),
        json!({ "kind": "noop", "reason": "nothing" })
    );
}

#[test]
fn image_error_serde_round_trips_every_variant_and_codes_match_adr() {
    let expected_codes = [
        "IMAGE_UNSUPPORTED_FORMAT",
        "IMAGE_TOO_LARGE",
        "IMAGE_TOO_MANY",
        "IMAGE_MESSAGE_TOO_LARGE",
        "IMAGE_INVALID",
        "IMAGE_MISSING",
    ];
    for (error, expected_code) in sample_image_errors().into_iter().zip(expected_codes) {
        let encoded = serde_json::to_string(&error).unwrap();
        let decoded: ImageError = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, error);
        assert_eq!(error.code(), expected_code);
        assert!(!error.to_string().is_empty());
    }
    assert_eq!(
        serde_json::to_value(ImageError::MissingBlob {
            digest: Sha256Digest::from_bytes(b"missing")
        })
        .unwrap()["kind"],
        json!("missing_blob")
    );
}

#[test]
fn tool_error_serde_round_trips_every_variant() {
    for error in sample_tool_errors() {
        let encoded = serde_json::to_string(&error).unwrap();
        let decoded: ToolError = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, error);
        let record = error.to_wire_record();
        assert_eq!(ToolError::from_wire_record(record.clone()).unwrap(), error);
        let record_json = serde_json::to_string(&record).unwrap();
        let decoded_record: ToolErrorRecord = serde_json::from_str(&record_json).unwrap();
        assert_eq!(decoded_record, record);
    }
}

#[test]
fn tool_error_cancelled_and_validation_wire_records_match_contract() {
    assert_eq!(
        serde_json::to_value(ToolError::Cancelled).unwrap(),
        json!({ "code": "CANCELLED", "message": "cancelled" })
    );
    assert_eq!(
        serde_json::to_value(ToolError::Validation {
            message: "bad input".to_owned()
        })
        .unwrap(),
        json!({ "code": "VALIDATION", "message": "bad input" })
    );
    assert_eq!(
        serde_json::to_value(ToolError::Interrupted).unwrap(),
        json!({ "code": "INTERRUPTED", "message": "interrupted" })
    );
    assert_eq!(
        serde_json::from_value::<ToolError>(json!({
            "code": "CANCELLED",
            "message": "cancelled"
        }))
        .unwrap(),
        ToolError::Cancelled
    );
}

#[test]
fn tool_error_not_text_details_carry_reason_and_path() {
    let error = ToolError::NotText {
        path: PathBuf::from("/workspace/blob.bin"),
        reason: NotTextReason::Binary,
    };
    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(value["code"], json!("NOT_TEXT"));
    assert_eq!(value["details"]["kind"], json!("not_text"));
    assert_eq!(value["details"]["reason"], json!("binary"));
    assert_eq!(value["details"]["path"], json!("/workspace/blob.bin"));
    assert_eq!(NotTextReason::InvalidUtf8.as_str(), "invalid_utf8");
    assert_eq!(
        serde_json::to_string(&NotTextReason::InvalidUtf8).unwrap(),
        "\"invalid_utf8\""
    );
}

#[test]
fn tool_error_compaction_maps_to_specific_codes_and_details() {
    let cases = [
        (
            CompactionError::Noop {
                reason: "nothing to drop".to_owned(),
            },
            "NOOP_COMPACTION",
            "compaction_noop",
        ),
        (
            CompactionError::UnknownBlock {
                block_id: "block 99".to_owned(),
            },
            "UNKNOWN_BLOCK",
            "compaction_unknown_block",
        ),
        (
            CompactionError::InvalidRange {
                reason: "reversed".to_owned(),
            },
            "INVALID_RANGE",
            "compaction_invalid_range",
        ),
        (
            CompactionError::PartialSummaryOverlap {
                conflict: BlockRange::new(BlockId::new(2), BlockId::new(4)).unwrap(),
            },
            "PARTIAL_SUMMARY_OVERLAP",
            "compaction_partial_summary_overlap",
        ),
        (
            CompactionError::ProtectedBoundary {
                protected_seq: Seq(17),
            },
            "PROTECTED_BOUNDARY",
            "compaction_protected_boundary",
        ),
        (
            CompactionError::SummaryNotSmaller {
                summary_chars: 200,
                span_chars: 100,
            },
            "SUMMARY_NOT_SMALLER",
            "compaction_summary_not_smaller",
        ),
        (
            CompactionError::SummaryTooLarge {
                summary_chars: 130_000,
                limit: NonZeroU64::new(128_000).unwrap(),
            },
            "SUMMARY_TOO_LARGE",
            "compaction_summary_too_large",
        ),
    ];
    for (compaction, expected_code, expected_details_kind) in cases {
        let error = ToolError::Compaction(compaction);
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["code"], json!(expected_code));
        assert_eq!(value["details"]["kind"], json!(expected_details_kind));
        let decoded: ToolError = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, error);
    }
}

#[test]
fn tool_error_catchability_is_false_only_for_tool_call_limit() {
    for error in sample_tool_errors() {
        let expected = !matches!(error, ToolError::ToolCallLimit { .. });
        assert_eq!(
            error.is_catchable(),
            expected,
            "unexpected catchability for {error:?}"
        );
    }
    assert!(!ToolError::ToolCallLimit { limit: 1 }.is_catchable());
    assert!(ToolError::Cancelled.is_catchable());
    assert!(ToolError::Interrupted.is_catchable());
    assert!(
        ToolError::Compaction(CompactionError::Noop {
            reason: "noop".to_owned()
        })
        .is_catchable()
    );
}

#[test]
fn tool_error_record_rejects_mismatched_or_missing_details() {
    let bad_code = ToolErrorRecord {
        code: ToolErrorCode::Cancelled,
        message: "cancelled".to_owned(),
        details: Some(ToolErrorDetails::PathEscape {
            path: PathBuf::from("/tmp/x"),
        }),
    };
    assert!(matches!(
        ToolError::from_wire_record(bad_code),
        Err(CoreError::InvalidToolErrorRecord { .. })
    ));
    let missing_details = ToolErrorRecord {
        code: ToolErrorCode::NotText,
        message: "not text".to_owned(),
        details: None,
    };
    assert!(ToolError::from_wire_record(missing_details).is_err());
    let wrong_details = ToolErrorRecord {
        code: ToolErrorCode::NoopCompaction,
        message: "noop".to_owned(),
        details: Some(ToolErrorDetails::CompactionInvalidRange {
            reason: "wrong".to_owned(),
        }),
    };
    assert!(ToolError::from_wire_record(wrong_details).is_err());
    assert!(
        serde_json::from_value::<ToolError>(json!({
            "code": "NOT_TEXT",
            "message": "not text"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ToolError>(json!({
            "code": "NOT_A_REAL_CODE",
            "message": "x"
        }))
        .is_err()
    );
}

#[test]
fn tool_error_code_display_and_serde_agree() {
    let codes = [
        (ToolErrorCode::NotText, "NOT_TEXT"),
        (ToolErrorCode::PermissionDenied, "PERMISSION_DENIED"),
        (ToolErrorCode::ApprovalDenied, "APPROVAL_DENIED"),
        (ToolErrorCode::PathEscape, "PATH_ESCAPE"),
        (ToolErrorCode::ToolCallLimit, "TOOL_CALL_LIMIT"),
        (ToolErrorCode::Cancelled, "CANCELLED"),
        (ToolErrorCode::Interrupted, "INTERRUPTED"),
        (ToolErrorCode::Validation, "VALIDATION"),
        (ToolErrorCode::Io, "IO"),
        (ToolErrorCode::NoopCompaction, "NOOP_COMPACTION"),
        (ToolErrorCode::UnknownBlock, "UNKNOWN_BLOCK"),
        (ToolErrorCode::InvalidRange, "INVALID_RANGE"),
        (
            ToolErrorCode::PartialSummaryOverlap,
            "PARTIAL_SUMMARY_OVERLAP",
        ),
        (ToolErrorCode::ProtectedBoundary, "PROTECTED_BOUNDARY"),
        (ToolErrorCode::SummaryNotSmaller, "SUMMARY_NOT_SMALLER"),
        (ToolErrorCode::SummaryTooLarge, "SUMMARY_TOO_LARGE"),
    ];
    for (code, expected) in codes {
        assert_eq!(code.to_string(), expected);
        assert_eq!(
            serde_json::to_string(&code).unwrap(),
            format!("\"{expected}\"")
        );
    }
}

fn sample_provider_error() -> ProviderError {
    ProviderError {
        kind: ProviderErrorKind::RateLimit {
            retry_after: Some(Duration::from_millis(1500)),
        },
        message: "rate limited".to_owned(),
        status_code: Some(429),
        provider_request_id: Some("req_123".to_owned()),
    }
}

#[test]
fn diagnostic_error_serde_round_trips_every_variant() {
    let errors = vec![
        DiagnosticError::Image {
            error: ImageError::UnsupportedFormat,
        },
        DiagnosticError::Provider {
            error: sample_provider_error(),
        },
        DiagnosticError::Store {
            message: "disk full".to_owned(),
        },
        DiagnosticError::Config {
            message: "bad version".to_owned(),
        },
        DiagnosticError::Runtime {
            message: "worker exited".to_owned(),
        },
    ];
    for error in errors {
        let encoded = serde_json::to_string(&error).unwrap();
        let decoded: DiagnosticError = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, error);
    }
    assert_eq!(
        serde_json::to_value(DiagnosticError::Store {
            message: "disk full".to_owned()
        })
        .unwrap(),
        json!({ "kind": "store", "message": "disk full" })
    );
    assert_eq!(
        serde_json::to_value(DiagnosticError::Image {
            error: ImageError::UnsupportedFormat
        })
        .unwrap(),
        json!({ "kind": "image", "error": { "kind": "unsupported_format" } })
    );
    let provider = serde_json::to_value(DiagnosticError::Provider {
        error: sample_provider_error(),
    })
    .unwrap();
    assert_eq!(provider["kind"], json!("provider"));
    assert_eq!(provider["error"]["kind"]["kind"], json!("rate_limit"));
    assert_eq!(provider["error"]["kind"]["retry_after_ms"], json!(1500));
    assert_eq!(provider["error"]["status_code"], json!(429));
}

#[test]
fn provider_drop_warning_text_explains_common_reasons() {
    assert_eq!(
        provider_items_dropped_text(1, "shadowed"),
        "1 provider replay item was omitted from the request because the containing block was replaced by a compaction summary."
    );
    assert_eq!(
        provider_items_dropped_text(2, "origin_mismatch"),
        "2 provider replay items were omitted from the request because the provider/model/prompt origin no longer matches the current request."
    );
    assert!(provider_items_dropped_text(1, "custom").contains("no longer replayable (custom)"));
}

#[test]
fn diagnostic_warning_serde_round_trips_every_variant() {
    let warnings = vec![
        DiagnosticWarning::ContextWindowBelowBaseline {
            context_window: 500_000,
            baseline: 1_000_000,
        },
        DiagnosticWarning::OutputLimitExceedsBudget {
            output_limit_tokens: 128_000,
            context_window: 100_000,
            safety_margin_tokens: 2_048,
        },
        DiagnosticWarning::AgentsMdTruncated {
            file: PathBuf::from("/workspace/AGENTS.md"),
            kept_bytes: 65_536,
            original_bytes: 80_000,
        },
        DiagnosticWarning::AgentsMdInvalidUtf8 {
            file: PathBuf::from("/workspace/AGENTS.local.md"),
        },
        DiagnosticWarning::ProviderItemsDropped {
            count: 3,
            reason: "origin_mismatch".to_owned(),
            details: vec![ProviderItemDropDetail {
                seq: Seq(7),
                block_id: Some(BlockId(4)),
                count: 3,
                kinds: BTreeMap::from([("reasoning".to_owned(), 2), ("message".to_owned(), 1)]),
            }],
        },
        DiagnosticWarning::CrashRecoveredBlock {
            block_id: BlockId(4),
        },
        DiagnosticWarning::CredentialFallback {
            name: "deepseek".to_owned(),
            message: "using fallback file".to_owned(),
        },
        DiagnosticWarning::CredentialCleanupFailed {
            name: "deepseek".to_owned(),
            message: "could not remove fallback entry".to_owned(),
        },
        DiagnosticWarning::RuntimeNotice {
            message: "runtime reset".to_owned(),
        },
    ];
    for warning in warnings {
        let encoded = serde_json::to_string(&warning).unwrap();
        let decoded: DiagnosticWarning = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, warning);
    }
    assert_eq!(
        serde_json::to_value(DiagnosticWarning::ContextWindowBelowBaseline {
            context_window: 500_000,
            baseline: 1_000_000,
        })
        .unwrap(),
        json!({
            "kind": "context_window_below_baseline",
            "context_window": 500_000,
            "baseline": 1_000_000
        })
    );
}

#[test]
fn session_diagnostic_is_untagged_and_reports_event_type() {
    let error = SessionDiagnostic::from(DiagnosticError::Store {
        message: "disk full".to_owned(),
    });
    assert_eq!(error.event_type(), "diagnostic/error");
    assert_eq!(error.kind(), "error");
    assert_eq!(
        serde_json::to_value(&error).unwrap(),
        json!({ "kind": "store", "message": "disk full" })
    );
    let decoded: SessionDiagnostic =
        serde_json::from_value(json!({ "kind": "store", "message": "disk full" })).unwrap();
    assert_eq!(decoded, error);

    let warning = SessionDiagnostic::from(DiagnosticWarning::RuntimeNotice {
        message: "reset".to_owned(),
    });
    assert_eq!(warning.event_type(), "diagnostic/warning");
    assert_eq!(warning.kind(), "warning");
    let decoded_warning: SessionDiagnostic =
        serde_json::from_value(serde_json::to_value(&warning).unwrap()).unwrap();
    assert_eq!(decoded_warning, warning);
}

#[test]
fn diagnostic_error_from_conversions() {
    let from_image = DiagnosticError::from(ImageError::Invalid {
        reason: "bad".to_owned(),
    });
    assert!(matches!(
        from_image,
        DiagnosticError::Image {
            error: ImageError::Invalid { .. }
        }
    ));
    let from_provider = DiagnosticError::from(sample_provider_error());
    assert!(matches!(from_provider, DiagnosticError::Provider { .. }));
}

#[test]
fn unused_imports_are_exercised() {
    let _provider = ProviderId::try_new("p".to_owned()).unwrap();
    let _model = ModelId::try_new("m".to_owned()).unwrap();
}

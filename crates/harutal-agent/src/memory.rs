//! Session memory commit validation, redaction, notices, and reminders (ADR 0042).

use harutal_core::memory::{
    MemoryCapture, MemoryEntry, MemoryKey, MemoryKeyError, MemoryLimit, MemoryLimits, MemoryOp,
    MemoryRejectReason, MemoryReminder, MemoryReminderLevel, MemoryState, MemoryValueError,
    memory_reminder_level, total_bytes, validate_memory_caps, validate_memory_keys,
};
use harutal_core::redactor::SecretRedactor;
use harutal_store::projection::ProjectedHistory;
use serde_json::Value;

/// Outcome of processing one program's captured final `memory.session`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MemoryCommitDecision {
    /// The runtime did not report a capture (test doubles without memory support).
    NoCapture,
    /// The captured state was rejected; the previous state is unchanged.
    Rejected {
        /// Structured audit reason (already redacted).
        reason: MemoryRejectReason,
    },
    /// The captured state equals the authoritative state; no commit event is needed.
    Unchanged {
        /// Redacted key labels affected by redaction, if any.
        affected: Vec<MemoryKey>,
    },
    /// The captured state produced ordered ops to append.
    Committed {
        /// Ordered ops transforming the previous state into the new state.
        ops: Vec<MemoryOp>,
        /// Post-commit key count.
        keys: u32,
        /// Post-commit exact byte size.
        bytes: u64,
        /// Redacted key labels affected by redaction, if any.
        affected: Vec<MemoryKey>,
    },
}

/// Decides what to append for one program's captured memory state.
pub(crate) fn decide_commit(
    state: &MemoryState,
    capture: Option<MemoryCapture>,
    limits: &MemoryLimits,
    redactor: &SecretRedactor,
) -> MemoryCommitDecision {
    let Some(capture) = capture else {
        return MemoryCommitDecision::NoCapture;
    };
    match capture {
        MemoryCapture::NotADict => MemoryCommitDecision::Rejected {
            reason: MemoryRejectReason::NotADict,
        },
        MemoryCapture::InvalidKey { label, error } => MemoryCommitDecision::Rejected {
            reason: MemoryRejectReason::InvalidKey {
                label: label.map(|label| redactor.redact(&label)),
                error,
            },
        },
        MemoryCapture::InvalidValue { key, error } => MemoryCommitDecision::Rejected {
            reason: MemoryRejectReason::InvalidValue {
                key: redact_key(redactor, &key),
                error,
            },
        },
        MemoryCapture::LimitExceeded {
            limit,
            key,
            actual,
            max,
        } => MemoryCommitDecision::Rejected {
            reason: MemoryRejectReason::LimitExceeded {
                limit,
                key: key.as_ref().map(|key| redact_key(redactor, key)),
                actual,
                max,
            },
        },
        MemoryCapture::Entries(entries) => {
            if let Err(reason) = validate_memory_keys(&entries, limits) {
                return MemoryCommitDecision::Rejected {
                    reason: redact_reason(redactor, reason),
                };
            }
            let (redacted, affected) = redact_entries(redactor, entries);
            if let Err(reason) = validate_memory_caps(&redacted, limits) {
                return MemoryCommitDecision::Rejected {
                    reason: redact_reason(redactor, reason),
                };
            }
            let ops = state.diff_ops(&redacted);
            if ops.is_empty() {
                return MemoryCommitDecision::Unchanged { affected };
            }
            let keys = u32::try_from(redacted.len()).unwrap_or(u32::MAX);
            let bytes = total_bytes(&redacted);
            MemoryCommitDecision::Committed {
                ops,
                keys,
                bytes,
                affected,
            }
        }
    }
}

/// Redacts memory entries in order; redaction key collisions keep the later value in the
/// first key's position (matching Python dict assignment semantics).
pub(crate) fn redact_entries(
    redactor: &SecretRedactor,
    entries: Vec<MemoryEntry>,
) -> (Vec<MemoryEntry>, Vec<MemoryKey>) {
    let mut result: Vec<MemoryEntry> = Vec::with_capacity(entries.len());
    let mut affected: Vec<MemoryKey> = Vec::new();
    for mut entry in entries {
        let old_key = entry.key.clone();
        let old_value = entry.value.clone();
        let new_key_text = redactor.redact(old_key.as_str());
        let new_key = MemoryKey::try_new(new_key_text).unwrap_or_else(|_| old_key.clone());
        redact_memory_value(redactor, &mut entry.value);
        let changed = new_key != old_key || entry.value != old_value;
        if changed {
            affected.push(new_key.clone());
        }
        entry.key = new_key;
        if let Some(existing) = result.iter_mut().find(|item| item.key == entry.key) {
            existing.value = entry.value;
        } else {
            result.push(entry);
        }
    }
    (result, affected)
}

fn redact_memory_value(redactor: &SecretRedactor, value: &mut Value) {
    match value {
        Value::String(text) => redactor.redact_in_place(text),
        Value::Array(items) => {
            for item in items {
                redact_memory_value(redactor, item);
            }
        }
        Value::Object(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                redactor.redact_in_place(&mut key);
                redact_memory_value(redactor, &mut item);
                map.insert(key, item);
            }
        }
        _ => {}
    }
}

fn redact_key(redactor: &SecretRedactor, key: &MemoryKey) -> MemoryKey {
    let redacted = redactor.redact(key.as_str());
    MemoryKey::try_new(redacted).unwrap_or_else(|_| key.clone())
}

fn redact_reason(redactor: &SecretRedactor, reason: MemoryRejectReason) -> MemoryRejectReason {
    match reason {
        MemoryRejectReason::NotADict => MemoryRejectReason::NotADict,
        MemoryRejectReason::InvalidKey { label, error } => MemoryRejectReason::InvalidKey {
            label: label.map(|label| redactor.redact(&label)),
            error,
        },
        MemoryRejectReason::InvalidValue { key, error } => MemoryRejectReason::InvalidValue {
            key: redact_key(redactor, &key),
            error,
        },
        MemoryRejectReason::LimitExceeded {
            limit,
            key,
            actual,
            max,
        } => MemoryRejectReason::LimitExceeded {
            limit,
            key: key.as_ref().map(|key| redact_key(redactor, key)),
            actual,
            max,
        },
    }
}

/// Renders the `<harutal-memory>` rejection notice appended to a successful program result.
pub(crate) fn rejection_notice(reason: &MemoryRejectReason) -> String {
    let detail = match reason {
        MemoryRejectReason::NotADict => {
            "`memory.session` was not a dict (or the `memory` global was replaced)".to_owned()
        }
        MemoryRejectReason::InvalidKey { label, error } => {
            let error = match error {
                MemoryKeyError::NotAString => "top-level key was not a str",
                MemoryKeyError::Empty => "top-level key was empty",
                MemoryKeyError::TooLong => "top-level key was too long",
            };
            match label {
                Some(label) => format!("{error} (key `{label}`)"),
                None => error.to_owned(),
            }
        }
        MemoryRejectReason::InvalidValue { key, error } => {
            let error = match error {
                MemoryValueError::Cycle => "cyclic reference",
                MemoryValueError::NonFiniteNumber => "NaN or infinity",
                MemoryValueError::NonStringKey => "nested dict key was not a str",
                MemoryValueError::UnsupportedType => {
                    "unsupported Python type (tuples, sets, bytes have no JSON identity)"
                }
            };
            format!("value for key `{key}` was outside the JSON data model ({error})")
        }
        MemoryRejectReason::LimitExceeded {
            limit,
            key,
            actual,
            max,
        } => {
            let cap = match limit {
                MemoryLimit::ValueBytes => "max_value_bytes",
                MemoryLimit::TotalBytes => "max_total_bytes",
                MemoryLimit::Depth => "max_depth",
                MemoryLimit::Keys => "max_keys",
            };
            match key {
                Some(key) => format!("key `{key}` exceeded {cap} (actual {actual}, max {max})"),
                None => format!("memory.session exceeded {cap} (actual {actual}, max {max})"),
            }
        }
    };
    format!(
        "<harutal-memory>\nMemory change discarded: {detail}; previous memory.session is unchanged.\n</harutal-memory>"
    )
}

/// Renders the notice appended when redaction changed committed memory keys or values.
pub(crate) fn redaction_notice(affected: &[MemoryKey]) -> Option<String> {
    if affected.is_empty() {
        return None;
    }
    let labels: Vec<&str> = affected.iter().map(MemoryKey::as_str).take(20).collect();
    let remaining = affected.len().saturating_sub(labels.len());
    let mut listed = labels.join(", ");
    if remaining > 0 {
        listed.push_str(&format!(" (+{remaining} more)"));
    }
    Some(format!(
        "<harutal-memory>\nSecrets were redacted in memory.session for keys: {listed}. The stored values are `[REDACTED]`.\n</harutal-memory>"
    ))
}

/// Renders the notice appended when a failed program's memory writes were discarded.
pub(crate) fn failed_program_notice() -> String {
    "<harutal-memory>\nMemory writes were reverted because the program failed; memory.session is unchanged.\n</harutal-memory>".to_owned()
}

/// Renders a failed-program notice only when the program source references session memory.
pub(crate) fn failed_program_notice_for_code(code: &str) -> Option<String> {
    code.contains("memory").then(failed_program_notice)
}

/// Appends one `<harutal-memory>` notice to a successful result text.
pub(crate) fn append_notice(text: &mut String, notice: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(notice);
}

/// Builds the `memory/reminder` message and payload fields.
pub(crate) fn build_memory_reminder(
    state: &MemoryState,
    limits: &MemoryLimits,
    level: MemoryReminderLevel,
    input_tokens: Option<u64>,
) -> MemoryReminder {
    let bytes = state.bytes();
    let keys = state.key_count();
    let largest = state.largest_keys(harutal_core::memory::MEMORY_REMINDER_MAX_KEYS);
    let oldest = state.oldest_keys(harutal_core::memory::MEMORY_REMINDER_MAX_KEYS);
    let level_label = match level {
        MemoryReminderLevel::Soft => "soft",
        MemoryReminderLevel::Hard => "hard",
    };
    let largest_list = largest
        .iter()
        .map(MemoryKey::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let oldest_list = oldest
        .iter()
        .map(MemoryKey::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let message = format!(
        "Session memory is {bytes} of {} bytes and {keys} of {} keys ({level_label} limit reached). Delete low-value entries with `memory.session.pop(key)` or `memory.session.clear()`. Largest keys (names only): {largest_list}. Oldest keys by last update (names only): {oldest_list}.",
        limits.max_total_bytes.get(),
        limits.max_keys.get()
    );
    MemoryReminder {
        level,
        bytes,
        max_bytes: limits.max_total_bytes,
        keys,
        max_keys: limits.max_keys,
        largest,
        oldest,
        input_tokens,
        message,
    }
}

/// Returns the reminder level due for `state` under `limits`.
pub(crate) fn reminder_level(
    state: &MemoryState,
    limits: &MemoryLimits,
) -> Option<MemoryReminderLevel> {
    memory_reminder_level(state.bytes(), state.key_count(), limits)
}

/// Independent per-session memory size reminder delivery state (ADR 0042 / ADR 0034).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MemoryReminderState {
    delivered_level: Option<MemoryReminderLevel>,
    last_delivered_input_tokens: Option<u64>,
    delivered_chain: Option<harutal_core::ids::ChainId>,
    new_chain_delivered: bool,
    /// Last usage sequence present when settings changed; usage at or before it is stale.
    usage_floor: Option<harutal_core::ids::Seq>,
}

impl MemoryReminderState {
    /// Records a settings change; usage tokens at or before `last_usage_seq` are treated as
    /// stale until a new provider response reports usage.
    pub(crate) fn settings_changed(&mut self, last_usage_seq: Option<harutal_core::ids::Seq>) {
        self.usage_floor = last_usage_seq.or(Some(harutal_core::ids::Seq(0)));
        self.last_delivered_input_tokens = None;
    }

    /// Evaluates and updates delivery state, returning the reminder payload when one is due.
    pub(crate) fn evaluate(
        &mut self,
        projected: &ProjectedHistory,
        limits: &MemoryLimits,
        stateful: bool,
        interval_tokens: u64,
        current_usage_seq: Option<harutal_core::ids::Seq>,
    ) -> Option<MemoryReminder> {
        let level = reminder_level(&projected.memory, limits)?;
        let input_tokens = match self.usage_floor {
            Some(floor) if current_usage_seq.is_none_or(|seq| seq.0 <= floor.0) => None,
            Some(_) => {
                self.usage_floor = None;
                projected.last_input_tokens
            }
            None => projected.last_input_tokens,
        };
        let deliver = if stateful {
            let continuation = projected
                .chain_tip
                .as_ref()
                .filter(|_| projected.chain_reset_needed.is_none())
                .map(|tip| tip.chain_id);
            if let Some(chain_id) = continuation {
                if self.delivered_chain != Some(chain_id) {
                    if self.new_chain_delivered {
                        self.delivered_chain = Some(chain_id);
                        self.new_chain_delivered = false;
                    } else {
                        self.delivered_chain = Some(chain_id);
                        self.delivered_level = None;
                    }
                }
                let deliver = self
                    .delivered_level
                    .is_none_or(|delivered| level > delivered);
                if deliver {
                    self.delivered_level = Some(level);
                }
                deliver
            } else {
                let deliver = if self.new_chain_delivered {
                    self.delivered_level
                        .is_none_or(|delivered| level > delivered)
                } else {
                    true
                };
                if deliver {
                    self.new_chain_delivered = true;
                    self.delivered_chain = None;
                    self.delivered_level = Some(level);
                }
                deliver
            }
        } else {
            let repeat = match (self.delivered_level, self.last_delivered_input_tokens) {
                (Some(delivered), Some(last)) => {
                    level > delivered
                        || input_tokens
                            .is_some_and(|now| now >= last.saturating_add(interval_tokens))
                }
                (Some(delivered), None) => level > delivered || input_tokens.is_some(),
                _ => true,
            };
            if repeat {
                self.delivered_level = Some(level);
                self.last_delivered_input_tokens = input_tokens;
            }
            repeat
        };
        if !deliver {
            return None;
        }
        if stateful {
            self.last_delivered_input_tokens = input_tokens;
        }
        Some(build_memory_reminder(
            &projected.memory,
            limits,
            level,
            input_tokens,
        ))
    }
}

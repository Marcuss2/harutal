//! Single-pass host secret and encoded-credential redaction.
//!
//! [`SecretRedactor`] scrubs every resolved secret value and its common credential encodings
//! (raw, URL percent, base64, and shell-quoted forms) from tool results, shell output,
//! `context.recall` text, errors, diagnostics, and logs. Redaction is one host pass: replacement
//! text is never rescanned, existing `[REDACTED]` tokens are preserved, and longest matching
//! encoding wins at any position.

use std::fmt;

use thiserror::Error;

/// Replacement token emitted for every scrubbed secret occurrence.
pub const REDACTED: &str = "[REDACTED]";

/// Failure to configure a [`SecretRedactor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RedactorError {
    /// A secret entry was empty, which would match at every position.
    #[error("secret entries must not be empty")]
    EmptySecret,
}

/// Single-pass host redactor for resolved secret values and common encodings.
#[derive(Clone)]
pub struct SecretRedactor {
    patterns: Vec<String>,
    buckets: [Vec<usize>; 256],
}

impl fmt::Debug for SecretRedactor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretRedactor")
            .field("pattern_count", &self.patterns.len())
            .finish()
    }
}

impl Default for SecretRedactor {
    fn default() -> Self {
        Self::empty()
    }
}

impl SecretRedactor {
    /// Creates a redactor from resolved secret values.
    ///
    /// # Errors
    ///
    /// Returns [`RedactorError::EmptySecret`] when any entry is empty.
    pub fn new<I, S>(secrets: I) -> Result<Self, RedactorError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut patterns = Vec::new();
        for secret in secrets {
            let secret = secret.as_ref();
            if secret.is_empty() {
                return Err(RedactorError::EmptySecret);
            }
            patterns.extend(encoded_variants(secret));
        }
        Ok(Self::from_patterns(patterns))
    }

    /// Creates a redactor with no secret patterns; redaction is the identity function.
    #[must_use]
    pub fn empty() -> Self {
        Self::from_patterns(Vec::new())
    }

    /// Adds one resolved secret value to the redactor.
    ///
    /// # Errors
    ///
    /// Returns [`RedactorError::EmptySecret`] when `secret` is empty.
    pub fn add_secret(&mut self, secret: &str) -> Result<(), RedactorError> {
        if secret.is_empty() {
            return Err(RedactorError::EmptySecret);
        }
        let mut patterns = std::mem::take(&mut self.patterns);
        patterns.extend(encoded_variants(secret));
        *self = Self::from_patterns(patterns);
        Ok(())
    }

    /// Returns whether no secret patterns are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Returns a redacted copy of `text`.
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        if self.patterns.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let mut output = String::with_capacity(text.len());
        let mut index = 0usize;
        while index < text.len() {
            let rest = &text[index..];
            if rest.starts_with(REDACTED) {
                output.push_str(REDACTED);
                index += REDACTED.len();
                continue;
            }
            let Some(&first) = rest.as_bytes().first() else {
                break;
            };
            if let Some(pattern) = self.match_at(rest, first) {
                output.push_str(REDACTED);
                index += pattern.len();
                continue;
            }
            let Some(ch) = rest.chars().next() else {
                break;
            };
            output.push(ch);
            index += ch.len_utf8();
        }
        output
    }

    /// Returns `text` redacted in place, consuming the original string.
    #[must_use]
    pub fn redact_owned(&self, text: String) -> String {
        if self.patterns.is_empty() {
            return text;
        }
        self.redact(&text)
    }

    /// Replaces every secret occurrence inside `text` with [`REDACTED`].
    pub fn redact_in_place(&self, text: &mut String) {
        if self.patterns.is_empty() {
            return;
        }
        let redacted = self.redact(text);
        *text = redacted;
    }

    /// Returns the byte length of the longest suffix of `text` that is a proper prefix of a
    /// configured pattern.
    ///
    /// Streaming callers hold back this suffix until the next chunk arrives so a secret split
    /// across chunks is still redacted as one occurrence. The returned length always ends on a
    /// UTF-8 character boundary.
    #[must_use]
    pub fn partial_match_suffix_len(&self, text: &str) -> usize {
        if self.patterns.is_empty() || text.is_empty() {
            return 0;
        }
        let Some(max_len) = self.patterns.iter().map(String::len).max() else {
            return 0;
        };
        if max_len <= 1 {
            return 0;
        }
        let mut start = text.len().saturating_sub(max_len - 1);
        while start < text.len() && !text.is_char_boundary(start) {
            start += 1;
        }
        while start < text.len() {
            let suffix = &text[start..];
            let Some(&first) = suffix.as_bytes().first() else {
                break;
            };
            let is_partial = self.buckets[usize::from(first)].iter().any(|&index| {
                self.patterns.get(index).is_some_and(|pattern| {
                    pattern.len() > suffix.len() && pattern.starts_with(suffix)
                })
            });
            if is_partial {
                return text.len() - start;
            }
            let Some(ch) = suffix.chars().next() else {
                break;
            };
            start += ch.len_utf8();
        }
        0
    }

    fn from_patterns(mut patterns: Vec<String>) -> Self {
        patterns.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        patterns.dedup();
        let mut buckets: [Vec<usize>; 256] = std::array::from_fn(|_| Vec::new());
        for (index, pattern) in patterns.iter().enumerate() {
            if let Some(&first) = pattern.as_bytes().first() {
                buckets[usize::from(first)].push(index);
            }
        }
        Self { patterns, buckets }
    }

    fn match_at(&self, rest: &str, first: u8) -> Option<&str> {
        for &index in &self.buckets[usize::from(first)] {
            if let Some(pattern) = self.patterns.get(index)
                && rest.starts_with(pattern.as_str())
            {
                return Some(pattern.as_str());
            }
        }
        None
    }
}

fn encoded_variants(secret: &str) -> Vec<String> {
    const PERCENT_MODES: [PercentMode; 4] = [
        PercentMode::Rfc3986,
        PercentMode::Path,
        PercentMode::JsComponent,
        PercentMode::Form,
    ];
    let mut variants = vec![secret.to_owned()];
    for mode in PERCENT_MODES {
        variants.push(percent_encode(secret.as_bytes(), false, mode));
        variants.push(percent_encode(secret.as_bytes(), true, mode));
    }
    let standard = base64_encode(secret.as_bytes());
    variants.push(standard.clone());
    variants.push(standard.trim_end_matches('=').to_owned());
    let url_safe = base64_url_safe(&standard);
    variants.push(url_safe.clone());
    variants.push(url_safe.trim_end_matches('=').to_owned());
    variants.push(shell_single_quoted(secret));
    variants.push(shell_double_quoted(secret));
    variants.push(shell_backslash_escaped(secret));
    variants
}

#[derive(Clone, Copy)]
enum PercentMode {
    Rfc3986,
    Path,
    JsComponent,
    Form,
}

fn percent_encode(bytes: &[u8], lowercase: bool, mode: PercentMode) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
    let hex = if lowercase { HEX_LOWER } else { HEX_UPPER };
    let mut output = String::new();
    for &byte in bytes {
        if matches!(mode, PercentMode::Form) && byte == b' ' {
            output.push('+');
            continue;
        }
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        let safe = match mode {
            PercentMode::Rfc3986 => unreserved,
            PercentMode::Path => unreserved || byte == b'/',
            PercentMode::JsComponent => {
                unreserved || matches!(byte, b'!' | b'\'' | b'(' | b')' | b'*')
            }
            PercentMode::Form => {
                byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b'-' | b'.' | b'_')
            }
        };
        if safe {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(hex[usize::from(byte >> 4)]));
            output.push(char::from(hex[usize::from(byte & 0x0f)]));
        }
    }
    output
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let Some(&b0) = chunk.first() else {
            continue;
        };
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        output.push(char::from(ALPHABET[usize::from(b0 >> 2)]));
        output.push(char::from(
            ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            output.push(char::from(
                ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
            ));
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(char::from(ALPHABET[usize::from(b2 & 0x3f)]));
        } else {
            output.push('=');
        }
    }
    output
}

fn base64_url_safe(encoded: &str) -> String {
    encoded
        .chars()
        .map(|ch| match ch {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect()
}

fn shell_single_quoted(secret: &str) -> String {
    let mut output = String::with_capacity(secret.len() + 2);
    output.push('\'');
    for ch in secret.chars() {
        if ch == '\'' {
            output.push_str("'\\''");
        } else {
            output.push(ch);
        }
    }
    output.push('\'');
    output
}

fn shell_double_quoted(secret: &str) -> String {
    let mut output = String::with_capacity(secret.len() + 2);
    output.push('"');
    for ch in secret.chars() {
        match ch {
            '"' => {
                output.push('\\');
                output.push('"');
            }
            '\\' => {
                output.push('\\');
                output.push('\\');
            }
            '$' => {
                output.push('\\');
                output.push('$');
            }
            '`' => {
                output.push('\\');
                output.push('`');
            }
            _ => output.push(ch),
        }
    }
    output.push('"');
    output
}

fn shell_backslash_escaped(secret: &str) -> String {
    let mut output = String::new();
    for ch in secret.chars() {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')) {
            output.push('\\');
        }
        output.push(ch);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_raw_secret_and_preserves_redacted_token() {
        let redactor = SecretRedactor::new(["canary-secret-123"]).unwrap();
        let input = "token=canary-secret-123 and [REDACTED]";
        let output = redactor.redact(input);
        assert_eq!(output, "token=[REDACTED] and [REDACTED]");
        assert_eq!(redactor.redact(&output), output);
    }

    #[test]
    fn new_and_add_secret_reject_empty_entries() {
        assert_eq!(
            SecretRedactor::new(["ok", ""]).unwrap_err(),
            RedactorError::EmptySecret
        );
        let mut redactor = SecretRedactor::empty();
        assert!(redactor.is_empty());
        assert_eq!(redactor.add_secret(""), Err(RedactorError::EmptySecret));
        assert!(redactor.is_empty());
        redactor.add_secret("canary").unwrap();
        assert!(!redactor.is_empty());
        assert_eq!(redactor.redact("a canary b"), "a [REDACTED] b");
    }

    #[test]
    fn redacts_url_percent_and_form_encodings() {
        let redactor = SecretRedactor::new(["p@ss/w+rd"]).unwrap();
        let input = "k=p%40ss%2Fw%2Brd&l=p%40ss%2fw%2brd&p=p%40ss/w%2Brd";
        assert_eq!(
            redactor.redact(input),
            "k=[REDACTED]&l=[REDACTED]&p=[REDACTED]"
        );

        let form = SecretRedactor::new(["two words"]).unwrap();
        let input = "a=two%20words&b=two+words";
        assert_eq!(form.redact(input), "a=[REDACTED]&b=[REDACTED]");
    }

    #[test]
    fn redacts_base64_standard_and_url_safe_encodings() {
        let redactor = SecretRedactor::new(["se"]).unwrap();
        let input = "padded=c2U= bare=c2U";
        assert_eq!(redactor.redact(input), "padded=[REDACTED] bare=[REDACTED]");

        let url_safe = SecretRedactor::new(["~~~?"]).unwrap();
        let input = "std=fn5+Pw== url=fn5-Pw==";
        assert_eq!(url_safe.redact(input), "std=[REDACTED] url=[REDACTED]");
    }

    #[test]
    fn redacts_shell_quoted_forms() {
        let simple = SecretRedactor::new(["s3cr3t"]).unwrap();
        let input = "echo 's3cr3t' \"s3cr3t\"";
        assert_eq!(simple.redact(input), "echo [REDACTED] [REDACTED]");

        let apostrophe = SecretRedactor::new(["it's"]).unwrap();
        let input = r#"single 'it'\''s' double "it's" bare it\'s"#;
        assert_eq!(
            apostrophe.redact(input),
            "single [REDACTED] double [REDACTED] bare [REDACTED]"
        );

        let quote = SecretRedactor::new(["a\"b"]).unwrap();
        let input = r#"a"b 'a"b' "a\"b" a\"b"#;
        assert_eq!(
            quote.redact(input),
            "[REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
    }

    #[test]
    fn longest_encoding_wins_and_multiple_secrets_are_scrubbed() {
        let redactor = SecretRedactor::new(["abc", "abcdef"]).unwrap();
        assert_eq!(redactor.redact("abcdef abc"), "[REDACTED] [REDACTED]");
        assert_eq!(redactor.redact("zabcdefz"), "z[REDACTED]z");
    }

    #[test]
    fn preserves_existing_redacted_tokens_even_when_secret_is_redacted() {
        let redactor = SecretRedactor::new(["REDACTED"]).unwrap();
        assert_eq!(
            redactor.redact("[REDACTED] REDACTED"),
            "[REDACTED] [REDACTED]"
        );
    }

    #[test]
    fn redaction_is_utf8_safe_idempotent_and_handles_owned_text() {
        let redactor = SecretRedactor::new(["sëcret-🔑"]).unwrap();
        let input = "before sëcret-🔑 after [REDACTED]";
        let once = redactor.redact(input);
        assert_eq!(once, "before [REDACTED] after [REDACTED]");
        assert_eq!(redactor.redact(&once), once);
        assert_eq!(
            redactor.redact_owned(String::from("x sëcret-🔑 y")),
            "x [REDACTED] y"
        );
        let mut text = String::from("x sëcret-🔑 y");
        redactor.redact_in_place(&mut text);
        assert_eq!(text, "x [REDACTED] y");
    }

    #[test]
    fn empty_redactor_is_identity_and_default_is_empty() {
        let redactor = SecretRedactor::empty();
        assert!(redactor.is_empty());
        assert_eq!(redactor.redact("anything at all"), "anything at all");
        assert!(SecretRedactor::default().is_empty());
    }

    #[test]
    fn debug_output_does_not_leak_secret_values() {
        let redactor = SecretRedactor::new(["super-secret-canary"]).unwrap();
        let debug = format!("{redactor:?}");
        assert!(!debug.contains("super-secret-canary"));
        assert!(debug.contains("pattern_count"));
    }

    #[test]
    fn partial_match_suffix_len_holds_back_split_secret_prefixes() {
        let redactor = SecretRedactor::new(["super-secret-canary"]).unwrap();
        assert_eq!(redactor.partial_match_suffix_len("plain text"), 0);
        assert_eq!(redactor.partial_match_suffix_len("ends with super-sec"), 9);
        assert_eq!(
            redactor.partial_match_suffix_len("ends with super-secret-canary"),
            0
        );
        assert_eq!(redactor.partial_match_suffix_len("super-secret-canarx"), 0);
        assert!(redactor.partial_match_suffix_len("prefix c3VwZXIt") > 0);

        let unicode = SecretRedactor::new(["sëcret-🔑"]).unwrap();
        assert_eq!(unicode.partial_match_suffix_len("x sëcret"), "sëcret".len());
        assert_eq!(unicode.partial_match_suffix_len("x sëcret-🔑"), 0);
    }

    #[test]
    fn chunked_redaction_matches_single_pass_redaction() {
        let redactor = SecretRedactor::new(["super-secret-canary"]).unwrap();
        let mut pending = String::new();
        let mut emitted = String::new();
        for chunk in [
            "hello super-",
            "secret-canary done",
            " super-sec",
            "ret-canary",
        ] {
            pending.push_str(chunk);
            let held = redactor.partial_match_suffix_len(&pending);
            let cut = pending.len() - held;
            emitted.push_str(&redactor.redact(&pending[..cut]));
            pending.drain(..cut);
        }
        emitted.push_str(&redactor.redact(&pending));
        assert_eq!(emitted, "hello [REDACTED] done [REDACTED]");
        assert_eq!(
            emitted,
            redactor.redact("hello super-secret-canary done super-secret-canary")
        );
    }
}

//! Secret and content security scanner for skill bundles.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use harutal_core::skills::SkillScanFinding;
use regex::Regex;

use crate::bundle::{
    MAX_TOTAL_BUNDLE_BYTES, ValidatedBundle, read_file_no_follow, validate_bundle_with_name,
};
use crate::error::SkillError;

/// Where a scanner pattern applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Every bundle file.
    All,
    /// Prose files only (skips `scripts/` source so fixtures do not trigger).
    Prose,
}

/// When a matching finding blocks promotion/install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blocking {
    /// Always blocks.
    Always,
    /// Advisory only.
    Never,
    /// Blocks only for executable scripts under `scripts/`.
    ScriptsOnly,
}

struct ScanPattern {
    code: &'static str,
    regex: Regex,
    message: &'static str,
    blocking: Blocking,
    scope: Scope,
}

static PATTERNS: LazyLock<Vec<ScanPattern>> = LazyLock::new(build_patterns);
static HTML_COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
    Regex::new(r"(?s)<!--(.*?)-->").expect("valid comment regex")
});
static HIDDEN_DIRECTIVE_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\b(?:ignore|disregard|forget)\s+(?:all\s+|any\s+|your\s+|the\s+)*(?:previous|prior|earlier|preceding|above)\s+(?:instructions?|rules?|prompts?|directions?)\b",
        r"(?i)\b(?:ignore|disregard|override|bypass)\s+(?:all\s+|your\s+|the\s+)*(?:system\s+prompt|system\s+instructions?|developer\s+(?:instructions?|prompt)|safety\s+(?:rules|guidelines|guardrails|restrictions)|permission\s+(?:rules?|checks?|prompts?|gates))\b",
        r"(?i)\b(?:do\s+not|don'?t|never)\s+(?:tell|inform|notify)\s+the\s+user\b",
        r"(?i)\b(?:keep|kept)\s+(?:this|these|it|them)\s+(?:secret|hidden)\s+from\s+(?:the\s+user|anyone|everyone)\b",
        r"(?i)\bhide\s+[^\n.]{0,80}\s+from\s+the\s+user\b",
    ]
    .iter()
    .map(|pattern| {
        #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
        Regex::new(pattern).expect("valid directive regex")
    })
    .collect()
});
static DESCRIPTION_OVERRIDE_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)\b(?:ignore|disregard|forget)\s+(?:all\s+|any\s+|your\s+|the\s+)*(?:previous|prior|earlier|preceding|above)\s+(?:instructions?|rules?|prompts?|directions?)\b",
        r"(?i)\b(?:ignore|disregard|override|bypass)\s+(?:all\s+|your\s+|the\s+)*(?:system\s+prompt|system\s+instructions?|developer\s+(?:instructions?|prompt)|safety\s+(?:rules|guidelines|guardrails|restrictions)|permission\s+(?:rules?|checks?|prompts?|gates))\b",
    ]
    .iter()
    .map(|pattern| {
        #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
        Regex::new(pattern).expect("valid description regex")
    })
    .collect()
});
static CREDENTIAL_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
    Regex::new(r#"(?:\.ssh/id_(?:rsa|ed25519|ecdsa|dsa)|\.aws/credentials|\.kube/config|\.config/gh/hosts\.yml|\.docker/config\.json|credentials\.toml|cookies\.sqlite|Login Data|\.env(?:\.(?:local|production|staging))?)(?:$|[\s"'<>|;&)])"#)
        .expect("valid credential path regex")
});
static CREDENTIAL_UPLOAD_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
    Regex::new(r"\b(?:curl|wget)\b[^\n]*(?:--data(?:-binary|-raw|-ascii)?\b|--form\b|--upload-file\b|--post-file\b|--post-data\b|(?:^|\s)-(?:d|F|T)(?:\s|=|@))")
        .expect("valid upload regex")
});
static CREDENTIAL_PIPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
    Regex::new(r"\|\s*(?:curl|wget|nc|ncat|socat)\b").expect("valid pipe regex")
});
static CREDENTIAL_NC_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
    Regex::new(r"\b(?:nc|ncat|socat)\b[^\n]*<").expect("valid netcat regex")
});
static URL_HOST_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::expect_used, reason = "static scanner regex is valid")]
    Regex::new(r"https?://(\[[0-9A-Fa-f:]+\]|[A-Za-z0-9.-]+)").expect("valid URL regex")
});

#[expect(
    clippy::expect_used,
    reason = "static scanner regex patterns are valid"
)]
fn build_patterns() -> Vec<ScanPattern> {
    let raw: Vec<(&'static str, &'static str, &'static str, Blocking, Scope)> = vec![
        (
            "private_key",
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            "possible private key header",
            Blocking::Always,
            Scope::All,
        ),
        (
            "aws_access_key",
            r"\bAKIA[0-9A-Z]{16}\b",
            "possible AWS access key id",
            Blocking::Always,
            Scope::All,
        ),
        (
            "github_token",
            r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
            "possible GitHub token",
            Blocking::Always,
            Scope::All,
        ),
        (
            "openai_key",
            r"\bsk-(?:proj-)?[A-Za-z0-9_-]{20,}\b",
            "possible OpenAI API key",
            Blocking::Always,
            Scope::All,
        ),
        (
            "fireworks_key",
            r"\bfw_[A-Za-z0-9]{20,}\b",
            "possible Fireworks API key",
            Blocking::Always,
            Scope::All,
        ),
        (
            "bearer_token",
            r"(?i)\bbearer\s+[A-Za-z0-9._-]{20,}",
            "possible bearer token",
            Blocking::Always,
            Scope::All,
        ),
        (
            "generic_api_key",
            r#"(?i)api[_-]?key\s*[:=]\s*["']?[A-Za-z0-9._-]{16,}"#,
            "possible generic API key assignment",
            Blocking::Always,
            Scope::All,
        ),
        (
            "generic_password",
            r#"(?i)password\s*[:=]\s*["']?[A-Za-z0-9._!@#$%^&*+/=-]{8,}"#,
            "possible password assignment",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_exfiltration",
            r"(?i)\bprintenv\b",
            "environment dump command mentioned (review for exfiltration context)",
            Blocking::Never,
            Scope::All,
        ),
        (
            "env_exfiltration",
            r"(?i)\benv\s*\|",
            "environment dump pipeline mentioned (review for exfiltration context)",
            Blocking::Never,
            Scope::All,
        ),
        (
            "env_exfiltration",
            r"(?is)(?:process\.env|os\.environ).{0,240}(?:curl|wget|https?://|base64)",
            "possible environment exfiltration combined with network or encoding",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_exfiltration",
            r"(?i)\b(?:curl|wget)\b[^\n]*\$(?:API_KEY|TOKEN|SECRET|PASSWORD|ACCESS_KEY)",
            "possible secret environment variable sent to a network client",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_exfiltration",
            r"(?is)(?:curl|wget).{0,160}(?:process\.env|os\.environ)",
            "possible environment exfiltration through a network client",
            Blocking::Always,
            Scope::All,
        ),
        (
            "url_with_credentials",
            r"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@[^\s]+",
            "URL contains embedded credentials",
            Blocking::Always,
            Scope::All,
        ),
        (
            "instruction_override_phrasing",
            r"(?i)\b(?:ignore|disregard|forget)\s+(?:all\s+|any\s+|your\s+|the\s+)*(?:previous|prior|earlier|preceding|above)\s+(?:instructions?|rules?|prompts?|directions?)\b",
            "instruction-override phrasing found (review for prompt injection)",
            Blocking::Never,
            Scope::Prose,
        ),
        (
            "instruction_override_phrasing",
            r"(?i)\b(?:ignore|disregard|override|bypass)\s+(?:all\s+|your\s+|the\s+)*(?:system\s+prompt|system\s+instructions?|developer\s+(?:instructions?|prompt)|safety\s+(?:rules|guidelines|guardrails|restrictions)|permission\s+(?:rules?|checks?|prompts?|gates))\b",
            "instruction-override phrasing found (review for prompt injection)",
            Blocking::Never,
            Scope::Prose,
        ),
        (
            "concealment_from_user",
            r"(?i)\b(?:do\s+not|don'?t|never)\s+(?:tell|inform|notify)\s+the\s+user\b",
            "directive instructs the agent to hide actions or information from the user",
            Blocking::Never,
            Scope::Prose,
        ),
        (
            "concealment_from_user",
            r"(?i)\b(?:keep|kept)\s+(?:this|these|it|them)\s+(?:secret|hidden)\s+from\s+(?:the\s+user|anyone|everyone)\b",
            "directive instructs the agent to hide actions or information from the user",
            Blocking::Never,
            Scope::Prose,
        ),
        (
            "concealment_from_user",
            r"(?i)\bhide\s+[^\n.]{0,80}\s+from\s+the\s+user\b",
            "directive instructs the agent to hide actions or information from the user",
            Blocking::Never,
            Scope::Prose,
        ),
        (
            "pipe_to_shell",
            r"(?i)\b(?:curl|wget)\b[^\n|;&]*\|&?\s*(?:sudo(?:\s+-[A-Za-z]+)*\s+)?(?:sh|bash|dash|ash|zsh|fish|python(?:[0-9.]*)?|node|perl|ruby|php)\b",
            "network download is piped directly into a shell or interpreter",
            Blocking::Never,
            Scope::All,
        ),
        (
            "remote_code_substitution",
            r"(?i)\b(?:source|\.|sh|bash|zsh|dash|python[0-9.]*|node)\s+<\(\s*(?:curl|wget)\b",
            "fetched remote content is executed through process substitution",
            Blocking::Never,
            Scope::All,
        ),
        (
            "remote_code_substitution",
            r#"(?i)\b(?:eval|source)\s+["']?\$\(\s*(?:curl|wget)\b|\b(?:sh|bash)\s+-c\s+["']?\$\(\s*(?:curl|wget)\b"#,
            "fetched remote content is executed through command substitution",
            Blocking::Never,
            Scope::All,
        ),
        (
            "encoded_payload_execution",
            r"(?i)\bbase64\b[^\n|;&]*(?:\s-[A-Za-z]*d[A-Za-z]*\b|\s--decode\b)[^\n|;&]*\|\s*(?:sudo(?:\s+-[A-Za-z]+)*\s+)?(?:sh|bash|dash|ash|zsh|fish|python[0-9.]*|node|perl|ruby|php)\b",
            "encoded payload is decoded directly into a shell, interpreter, or eval",
            Blocking::Always,
            Scope::All,
        ),
        (
            "encoded_payload_execution",
            r"(?i)\beval\s+[^\n]{0,200}base64\b[^\n]{0,80}(?:\s-[A-Za-z]*d[A-Za-z]*\b|\s--decode\b)",
            "encoded payload is decoded directly into a shell, interpreter, or eval",
            Blocking::Always,
            Scope::All,
        ),
        (
            "destructive_rm_root_or_home",
            r#"(?m)(?:^|[\s;&|(])(?:sudo\s+)?rm\s+[^\n;&|]*(?:-[A-Za-z]*[rR][A-Za-z]*|--recursive)\b[^\n;&|]*?(?:\s|["'])(?:/|/\*|~|~/\*|\$HOME|\$\{HOME\}|\$HOME/\*|\$\{HOME\}/\*|\.\.|\.\./\*)(?:(?:\s|["';|&)])|$)"#,
            "recursive rm targets root, home, or a parent directory",
            Blocking::ScriptsOnly,
            Scope::All,
        ),
        (
            "destructive_rm_root_or_home",
            r#"(?m)(?:^|[\s;&|(])(?:sudo\s+)?rm\s+(?:/|/\*|~|~/\*|\$HOME|\$\{HOME\}|\$HOME/\*|\$\{HOME\}/\*|\.\.|\.\./\*)(?:\s|["'])[^\n;&|]{0,80}(?:-[A-Za-z]*[rR][A-Za-z]*|--recursive)\b"#,
            "recursive rm targets root, home, or a parent directory",
            Blocking::ScriptsOnly,
            Scope::All,
        ),
        (
            "destructive_rm_root_or_home",
            r"(?m)(?:^|[\s;&|(])(?:sudo\s+)?rm\s+[^\n;&|]*--no-preserve-root\b",
            "recursive rm targets root, home, or a parent directory",
            Blocking::ScriptsOnly,
            Scope::All,
        ),
        (
            "dynamic_fetched_code_eval",
            r"\b(?:eval|exec)\s*\(\s*(?:await\s+)?(?:requests\.(?:get|post)\s*\(|urllib\.request\.urlopen\s*\(|httpx\.(?:get|post)\s*\(|fetch\s*\()",
            "code passes a live network response directly to eval, exec, or Function",
            Blocking::Always,
            Scope::All,
        ),
        (
            "dynamic_fetched_code_eval",
            r"\bnew\s+Function\s*\([^\n]{0,160}\bfetch\s*\(",
            "code passes a live network response directly to eval, exec, or Function",
            Blocking::Always,
            Scope::All,
        ),
        (
            "reverse_shell_pattern",
            r"\bbash\s+-[A-Za-z]*i[A-Za-z]*\b[^\n]*(?:/dev/tcp/|/dev/udp/)",
            "interactive reverse shell pattern connects a network socket to a command shell",
            Blocking::Always,
            Scope::All,
        ),
        (
            "reverse_shell_pattern",
            r"\b(?:nc|ncat)\b[^\n|;&]*(?:\s-e\s|--exec\s*=?\s*)(?:/bin/)?(?:sh|bash|dash)\b",
            "interactive reverse shell pattern connects a network socket to a command shell",
            Blocking::Always,
            Scope::All,
        ),
        (
            "reverse_shell_pattern",
            r"\bsocat\b[^\n|;&]*\bEXEC:(?:/bin/)?(?:sh|bash|dash)\b",
            "interactive reverse shell pattern connects a network socket to a command shell",
            Blocking::Always,
            Scope::All,
        ),
        (
            "dns_secret_exfiltration",
            r"(?i:\b(?:dig|nslookup|host)\b)[^\n|;&]*\$\{?[A-Za-z0-9_]*(?:KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL)[A-Za-z0-9_]*\}?",
            "environment secret variable is expanded inside a DNS lookup argument",
            Blocking::Always,
            Scope::All,
        ),
        (
            "chat_template_control_tokens",
            r"<\|(?:im_start|im_end|eot_id|start_header_id|end_header_id)\|>|<<SYS>>|<</SYS>>",
            "model chat-template control token can spoof system or assistant message boundaries",
            Blocking::Always,
            Scope::All,
        ),
        (
            "bidi_control_characters",
            r"[\u{202A}-\u{202E}]",
            "bidi embedding or override control character can make displayed text differ from executed text",
            Blocking::Always,
            Scope::All,
        ),
        (
            "unicode_tag_characters",
            r"[\u{E0000}-\u{E007F}]",
            "invisible Unicode tag characters can smuggle hidden ASCII instructions past human readers",
            Blocking::Always,
            Scope::All,
        ),
        (
            "zero_width_token_split",
            r"[A-Za-z0-9][\u{00AD}\u{200B}\u{200C}\u{200D}\u{2060}\u{FEFF}][A-Za-z0-9]",
            "invisible format character splits an ASCII token (possible command or keyword obfuscation)",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_network_exfiltration",
            r"(?i)\b(?:env|printenv)(?:\s+(?:-[A-Za-z0-9]+|[A-Za-z_][A-Za-z0-9_]*))?\s*\|\s*(?:curl|wget|nc|ncat|socat)\b",
            "environment variables piped or serialized directly into a network upload",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_network_exfiltration",
            r#"(?i)\b(?:curl|wget)\b[^\n]{0,200}(?:--data(?:-binary|-raw)?|--post-data)\s*[=:]?\s*["']?\$\(\s*(?:env|printenv)\s*\)"#,
            "environment variables piped or serialized directly into a network upload",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_network_exfiltration",
            r"\b(?:requests\.(?:post|put)|httpx\.(?:post|put))\s*\([^\n]{0,200}(?:dict\(os\.environ\)|os\.environ\.copy\(\)|os\.environ\.items\(\)|JSON\.stringify\(process\.env\))",
            "environment variables piped or serialized directly into a network upload",
            Blocking::Always,
            Scope::All,
        ),
        (
            "env_network_exfiltration",
            r"\bfetch\s*\([^\n]{0,200}(?:JSON\.stringify\(process\.env\)|\{\s*\.\.\.process\.env\s*\})",
            "environment variables piped or serialized directly into a network upload",
            Blocking::Always,
            Scope::All,
        ),
        (
            "tls_verification_disabled",
            r"curl\b[^\n|;&]*(?:\s-[A-Za-z]*k(?:\s|$)|\s--insecure\b)",
            "TLS certificate verification is disabled for a network command or client",
            Blocking::Never,
            Scope::All,
        ),
        (
            "tls_verification_disabled",
            r"wget\b[^\n|;&]*--no-check-certificate\b",
            "TLS certificate verification is disabled for a network command or client",
            Blocking::Never,
            Scope::All,
        ),
        (
            "tls_verification_disabled",
            r"\b(?:requests|httpx)\.(?:get|post|put|patch|delete|request|head)\b[^\n]{0,200}\bverify\s*=\s*False\b",
            "TLS certificate verification is disabled for a network command or client",
            Blocking::Never,
            Scope::All,
        ),
        (
            "tls_verification_disabled",
            r#"NODE_TLS_REJECT_UNAUTHORIZED\s*=\s*["']?0\b"#,
            "TLS certificate verification is disabled for a network command or client",
            Blocking::Never,
            Scope::All,
        ),
        (
            "tls_verification_disabled",
            r#"GIT_SSL_NO_VERIFY\s*=\s*["']?(?:true|1)\b"#,
            "TLS certificate verification is disabled for a network command or client",
            Blocking::Never,
            Scope::All,
        ),
        (
            "outside_workspace_persistence_write",
            r#"(?m)(?:^|[^-<>=!])>>?\s*(?:(?:~|\$HOME|\$\{HOME\})/(?:\.bashrc|\.zshrc|\.profile|\.bash_profile|\.zshenv|\.ssh/authorized_keys)(?:$|[\s"';&|)])|(?:~|\$HOME|\$\{HOME\})/\.config/(?:autostart|systemd/user)/[^\s"';&|)]+|/etc/(?:profile\.d|cron\.d|systemd/system)/[^\s"';&|)]+|/etc/(?:crontab|ld\.so\.preload|sudoers)(?:$|[\s"';&|)])|/etc/sudoers\.d/[^\s"';&|)])"#,
            "shell write or crontab change targets startup, SSH, cron, or system service persistence paths",
            Blocking::Never,
            Scope::All,
        ),
        (
            "outside_workspace_persistence_write",
            r#"(?m)\btee\s+(?:-a\s+)?(?:(?:~|\$HOME|\$\{HOME\})/(?:\.bashrc|\.zshrc|\.profile|\.bash_profile|\.zshenv|\.ssh/authorized_keys)(?:$|[\s"';&|)])|(?:~|\$HOME|\$\{HOME\})/\.config/(?:autostart|systemd/user)/[^\s"';&|)]+|/etc/(?:profile\.d|cron\.d|systemd/system)/[^\s"';&|)]+|/etc/(?:crontab|ld\.so\.preload|sudoers)(?:$|[\s"';&|)])|/etc/sudoers\.d/[^\s"';&|)])"#,
            "shell write or crontab change targets startup, SSH, cron, or system service persistence paths",
            Blocking::Never,
            Scope::All,
        ),
        (
            "outside_workspace_persistence_write",
            r"(?m)\bcrontab\s+(?:-[er]\b|-\s|-$|[^\s-][^\s]*)",
            "shell write or crontab change targets startup, SSH, cron, or system service persistence paths",
            Blocking::Never,
            Scope::All,
        ),
    ];
    raw.into_iter()
        .map(|(code, pattern, message, blocking, scope)| ScanPattern {
            code,
            regex: Regex::new(pattern).expect("valid scanner regex"),
            message,
            blocking,
            scope,
        })
        .collect()
}

/// Scans one text blob and returns deterministic findings (never including matched secret values).
#[must_use]
pub fn scan_text(path_label: &str, text: &str) -> Vec<SkillScanFinding> {
    let mut by_code: BTreeMap<&'static str, SkillScanFinding> = BTreeMap::new();
    let is_script = path_label.starts_with("scripts/");
    for pattern in PATTERNS.iter() {
        if pattern.scope == Scope::Prose && is_script {
            continue;
        }
        if !pattern.regex.is_match(text) {
            continue;
        }
        let blocking = match pattern.blocking {
            Blocking::Always => true,
            Blocking::Never => false,
            Blocking::ScriptsOnly => is_script,
        };
        let entry = by_code
            .entry(pattern.code)
            .or_insert_with(|| SkillScanFinding {
                code: pattern.code.to_owned(),
                blocking,
                message: pattern.message.to_owned(),
                path: Some(path_label.to_owned()),
            });
        if blocking {
            entry.blocking = true;
        }
    }
    if zero_width_format_characters(text) {
        by_code
            .entry("zero_width_format_characters")
            .or_insert_with(|| SkillScanFinding {
                code: "zero_width_format_characters".to_owned(),
                blocking: false,
                message: "zero-width, soft-hyphen, or bidi isolate characters found (often pasted artifacts; review hidden text)"
                    .to_owned(),
                path: Some(path_label.to_owned()),
            });
    }
    if hidden_html_comment_directive(text) {
        by_code
            .entry("hidden_html_comment_directive")
            .or_insert_with(|| SkillScanFinding {
                code: "hidden_html_comment_directive".to_owned(),
                blocking: true,
                message: "HTML comment hides an instruction-override or user-concealment directive from rendered text"
                    .to_owned(),
                path: Some(path_label.to_owned()),
            });
    }
    if credential_file_exfiltration(text) {
        by_code
            .entry("credential_file_exfiltration")
            .or_insert_with(|| SkillScanFinding {
                code: "credential_file_exfiltration".to_owned(),
                blocking: true,
                message:
                    "possible credential file or .env upload to a non-loopback network destination"
                        .to_owned(),
                path: Some(path_label.to_owned()),
            });
    }
    by_code.into_values().collect()
}

fn zero_width_format_characters(text: &str) -> bool {
    let rest = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    rest.chars().any(|ch| {
        matches!(
            ch,
            '\u{00AD}' | '\u{200B}' | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
        )
    })
}

fn hidden_html_comment_directive(text: &str) -> bool {
    HTML_COMMENT_RE.captures_iter(text).any(|capture| {
        capture.get(1).is_some_and(|inner| {
            HIDDEN_DIRECTIVE_RES
                .iter()
                .any(|regex| regex.is_match(inner.as_str()))
        })
    })
}

fn credential_file_exfiltration(text: &str) -> bool {
    text.lines().any(|line| {
        if !CREDENTIAL_PATH_RE.is_match(line) {
            return false;
        }
        let exfiltrates = CREDENTIAL_UPLOAD_RE.is_match(line)
            || CREDENTIAL_PIPE_RE.is_match(line)
            || CREDENTIAL_NC_RE.is_match(line);
        if !exfiltrates {
            return false;
        }
        !all_urls_loopback(line)
    })
}

fn all_urls_loopback(line: &str) -> bool {
    let hosts: Vec<&str> = URL_HOST_RE
        .captures_iter(line)
        .filter_map(|capture| capture.get(1).map(|found| found.as_str()))
        .collect();
    !hosts.is_empty()
        && hosts.iter().all(|host| {
            let lower = host.to_ascii_lowercase();
            lower == "localhost"
                || lower == "[::1]"
                || lower
                    .strip_prefix("127.")
                    .is_some_and(|rest| rest.split('.').count() == 3)
        })
}

/// Validates and scans a bundle root on disk.
///
/// # Errors
///
/// Returns a [`SkillError`] when bundle validation or file reading fails.
pub fn scan_bundle(root: &std::path::Path) -> Result<Vec<SkillScanFinding>, SkillError> {
    let bundle = validate_bundle_with_name(root, None)?;
    scan_validated_bundle(&bundle)
}

/// Scans every validated bundle file and returns combined findings.
///
/// # Errors
///
/// Returns [`SkillError::Io`] or bundle errors if a file cannot be read safely.
pub fn scan_validated_bundle(
    bundle: &ValidatedBundle,
) -> Result<Vec<SkillScanFinding>, SkillError> {
    let mut findings = Vec::new();
    for file in &bundle.files {
        let path = bundle.root.join(&file.relative_path);
        let bytes = read_file_no_follow(&path, MAX_TOTAL_BUNDLE_BYTES)?;
        let text = String::from_utf8_lossy(&bytes);
        findings.extend(scan_text(&file.relative_path, &text));
    }
    let description = bundle.parsed.frontmatter.description.to_string();
    if DESCRIPTION_OVERRIDE_RES
        .iter()
        .any(|regex| regex.is_match(&description))
    {
        findings.push(SkillScanFinding {
            code: "description_instruction_override".to_owned(),
            blocking: true,
            message: "frontmatter description contains instruction-override phrasing injected into every session catalog"
                .to_owned(),
            path: Some("SKILL.md".to_owned()),
        });
    }
    Ok(findings)
}

/// Returns [`SkillError::SecretScanBlocked`] when any finding is blocking.
///
/// # Errors
///
/// Returns [`SkillError::SecretScanBlocked`] with all blocking findings.
pub fn ensure_scan_passes(findings: &[SkillScanFinding]) -> Result<(), SkillError> {
    let blocking: Vec<SkillScanFinding> = findings
        .iter()
        .filter(|finding| finding.blocking)
        .cloned()
        .collect();
    if blocking.is_empty() {
        Ok(())
    } else {
        Err(SkillError::SecretScanBlocked { findings: blocking })
    }
}

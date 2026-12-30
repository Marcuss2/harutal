//! Pure byte-level parsers for NUL/RS-delimited porcelain, diff, log, and show output.

use std::collections::BTreeMap;

use harutal_core::error::ToolError;
use harutal_core::ids::MillisTimestamp;
use harutal_core::subagent::GitCommitOid;
use harutal_core::tools::{
    GitDiffFile, GitLogCommit, GitLogOutput, GitStatusEntry, GitStatusOutput,
};

use crate::redactor::SecretRedactor;

/// Parsed commit metadata fields shared by `git.show`.
#[derive(Debug)]
pub(super) struct CommitMeta {
    pub oid: GitCommitOid,
    pub short_oid: String,
    pub author: String,
    pub timestamp: MillisTimestamp,
    pub subject: String,
    pub body: String,
}

struct Bucket<T> {
    items: Vec<T>,
    limit: usize,
    overflowed: bool,
}

impl<T> Bucket<T> {
    fn new(limit: usize) -> Self {
        Self {
            items: Vec::new(),
            limit,
            overflowed: false,
        }
    }

    fn push(&mut self, item: T) {
        if self.items.len() < self.limit {
            self.items.push(item);
        } else {
            self.overflowed = true;
        }
    }
}

fn io_parse_error(redactor: &SecretRedactor, message: &str) -> ToolError {
    ToolError::Io {
        message: redactor.redact(message),
    }
}

fn parse_oid(raw: &[u8], redactor: &SecretRedactor) -> Result<GitCommitOid, ToolError> {
    let hex = std::str::from_utf8(raw).map_err(|error| {
        io_parse_error(
            redactor,
            &format!("git commit OID was not valid UTF-8: {error}"),
        )
    })?;
    GitCommitOid::from_hex(hex).map_err(|error| {
        io_parse_error(
            redactor,
            &format!("invalid git commit OID in git output: {error}"),
        )
    })
}

fn parse_timestamp(raw: &[u8], redactor: &SecretRedactor) -> Result<MillisTimestamp, ToolError> {
    let text = std::str::from_utf8(raw).map_err(|error| {
        io_parse_error(
            redactor,
            &format!("git author timestamp was not valid UTF-8: {error}"),
        )
    })?;
    text.parse::<jiff::Timestamp>()
        .map(MillisTimestamp::new)
        .map_err(|error| {
            io_parse_error(
                redactor,
                &format!("invalid git author timestamp in git output: {error}"),
            )
        })
}

fn parse_count(raw: &[u8]) -> u64 {
    if raw == b"-" {
        0
    } else {
        std::str::from_utf8(raw)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .unwrap_or(0)
    }
}

fn push_xy(
    xy: &[u8],
    path: &[u8],
    staged: &mut Bucket<GitStatusEntry>,
    unstaged: &mut Bucket<GitStatusEntry>,
    redactor: &SecretRedactor,
) {
    if let (Some(&x), Some(&y)) = (xy.first(), xy.get(1)) {
        if x != b'.' {
            staged.push(GitStatusEntry {
                path: redactor.redact(&String::from_utf8_lossy(path)),
                status: char::from(x).to_string(),
            });
        }
        if y != b'.' {
            unstaged.push(GitStatusEntry {
                path: redactor.redact(&String::from_utf8_lossy(path)),
                status: char::from(y).to_string(),
            });
        }
    }
}

fn parse_branch_ab(raw: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(raw).ok()?;
    let after_plus = text.strip_prefix('+')?;
    let (ahead, behind_part) = after_plus.split_once(' ')?;
    let behind = behind_part.strip_prefix('-')?;
    Some((ahead.parse().ok()?, behind.parse().ok()?))
}

struct StatusAcc {
    branch: Option<String>,
    head_oid: Option<GitCommitOid>,
    detached: bool,
    ahead: Option<u64>,
    behind: Option<u64>,
    staged: Bucket<GitStatusEntry>,
    unstaged: Bucket<GitStatusEntry>,
    untracked: Bucket<String>,
}

impl StatusAcc {
    fn new(limit: usize) -> Self {
        Self {
            branch: None,
            head_oid: None,
            detached: false,
            ahead: None,
            behind: None,
            staged: Bucket::new(limit),
            unstaged: Bucket::new(limit),
            untracked: Bucket::new(limit),
        }
    }

    fn finish(self) -> GitStatusOutput {
        GitStatusOutput {
            branch: self.branch,
            head_oid: self.head_oid,
            detached: self.detached,
            ahead: self.ahead,
            behind: self.behind,
            staged: self.staged.items,
            unstaged: self.unstaged.items,
            untracked: self.untracked.items,
            truncated: self.staged.overflowed
                || self.unstaged.overflowed
                || self.untracked.overflowed,
        }
    }
}

fn parse_status_record(
    token: &[u8],
    acc: &mut StatusAcc,
    redactor: &SecretRedactor,
) -> Result<usize, ToolError> {
    if token.starts_with(b"#") {
        if let Some(rest) = token.strip_prefix(b"# branch.oid ") {
            if rest != b"(initial)" {
                acc.head_oid = Some(parse_oid(rest, redactor)?);
            }
        } else if let Some(rest) = token.strip_prefix(b"# branch.head ") {
            if rest == b"(detached)" {
                acc.detached = true;
                acc.branch = None;
            } else {
                acc.detached = false;
                acc.branch = Some(redactor.redact(&String::from_utf8_lossy(rest)));
            }
        } else if let Some(rest) = token.strip_prefix(b"# branch.ab ")
            && let Some((a, b)) = parse_branch_ab(rest)
        {
            acc.ahead = Some(a);
            acc.behind = Some(b);
        }
        return Ok(1);
    }

    Ok(match token {
        [b'1', b' ', ..] => {
            let fields: Vec<&[u8]> = token.splitn(9, |byte| *byte == b' ').collect();
            if let (Some(xy), Some(path)) = (fields.get(1), fields.get(8)) {
                push_xy(xy, path, &mut acc.staged, &mut acc.unstaged, redactor);
            }
            1
        }
        [b'2', b' ', ..] => {
            let fields: Vec<&[u8]> = token.splitn(10, |byte| *byte == b' ').collect();
            if let (Some(xy), Some(path)) = (fields.get(1), fields.get(9)) {
                push_xy(xy, path, &mut acc.staged, &mut acc.unstaged, redactor);
            }
            // Also consume `<origPath>` NUL token following a `2` record.
            2
        }
        [b'u', b' ', ..] => {
            let fields: Vec<&[u8]> = token.splitn(11, |byte| *byte == b' ').collect();
            if let Some(path) = fields.get(10) {
                acc.staged.push(GitStatusEntry {
                    path: redactor.redact(&String::from_utf8_lossy(path)),
                    status: "U".to_owned(),
                });
                acc.unstaged.push(GitStatusEntry {
                    path: redactor.redact(&String::from_utf8_lossy(path)),
                    status: "U".to_owned(),
                });
            }
            1
        }
        [b'?', b' ', rest @ ..] => {
            acc.untracked
                .push(redactor.redact(&String::from_utf8_lossy(rest)));
            1
        }
        _ => 1,
    })
}

/// Parses `git status --porcelain=v2 --branch -z` bytes into bounded buckets.
///
/// # Errors
///
/// Returns [`ToolError::Io`] if `# branch.oid` contains a malformed commit OID.
pub(super) fn parse_status(
    bytes: &[u8],
    limit: usize,
    redactor: &SecretRedactor,
) -> Result<GitStatusOutput, ToolError> {
    let tokens: Vec<&[u8]> = bytes.split(|byte| *byte == b'\0').collect();
    let mut acc = StatusAcc::new(limit);
    let mut i = 0;
    while i < tokens.len() {
        i += parse_status_record(tokens[i], &mut acc, redactor)?;
    }
    Ok(acc.finish())
}

fn parse_name_status_z(bytes: &[u8]) -> Vec<(String, String)> {
    let tokens: Vec<&[u8]> = bytes
        .split(|byte| *byte == b'\0')
        .filter(|token| !token.is_empty())
        .collect();
    let mut entries = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let status = tokens[i];
        let code = status.first().copied().unwrap_or(b'?');
        let rename_or_copy = matches!(status.first().copied(), Some(b'R' | b'C'));
        let path_index = if rename_or_copy { i + 2 } else { i + 1 };
        if let Some(path) = tokens.get(path_index).filter(|path| !path.is_empty()) {
            entries.push((
                String::from_utf8_lossy(path).into_owned(),
                char::from(code).to_string(),
            ));
            i += if rename_or_copy { 3 } else { 2 };
        } else {
            break;
        }
    }
    entries
}

fn parse_numstat_z(bytes: &[u8]) -> BTreeMap<String, (u64, u64)> {
    let tokens: Vec<&[u8]> = bytes.split(|byte| *byte == b'\0').collect();
    let mut stats = BTreeMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if token.is_empty() {
            i += 1;
        } else {
            let mut cols = token.splitn(3, |byte| *byte == b'\t');
            let add = parse_count(cols.next().unwrap_or_default());
            let del = parse_count(cols.next().unwrap_or_default());
            let path = cols.next().unwrap_or_default();
            if path.is_empty() {
                // Rename numstat `-z`: `<ins>\t<del>\t\0<orig>\0<new>\0`.
                if let Some(new_path) = tokens.get(i + 2).filter(|p| !p.is_empty()) {
                    stats.insert(String::from_utf8_lossy(new_path).into_owned(), (add, del));
                    i += 3;
                } else {
                    break;
                }
            } else {
                stats.insert(String::from_utf8_lossy(path).into_owned(), (add, del));
                i += 1;
            }
        }
    }
    stats
}

/// Combines `--name-status -z` and `--numstat -z` into ordered `GitDiffFile` entries.
pub(super) fn combine_diff_files(
    name_status: &[u8],
    numstat: &[u8],
    redactor: &SecretRedactor,
) -> Vec<GitDiffFile> {
    let mut stats = parse_numstat_z(numstat);
    parse_name_status_z(name_status)
        .into_iter()
        .map(|(path, status)| {
            let (insertions, deletions) = stats.remove(&path).unwrap_or((0, 0));
            GitDiffFile {
                path: redactor.redact(&path),
                status,
                insertions,
                deletions,
            }
        })
        .collect()
}

/// Parses `git log` output formatted as `%x1e%H%x00%h%x00%an <%ae>%x00%aI%x00%s%x00`.
///
/// # Errors
///
/// Returns [`ToolError::Io`] on malformed commit OID or author timestamp fields.
pub(super) fn parse_log(
    bytes: &[u8],
    limit: u64,
    stat: bool,
    redactor: &SecretRedactor,
) -> Result<GitLogOutput, ToolError> {
    let mut commits = Vec::new();
    for segment in bytes
        .split(|byte| *byte == 0x1e)
        .filter(|segment| !segment.is_empty())
    {
        let fields: Vec<&[u8]> = segment.splitn(6, |byte| *byte == b'\0').collect();
        if fields.len() < 5 {
            return Err(io_parse_error(
                redactor,
                "malformed git log record: expected NUL-separated header fields",
            ));
        }
        let oid = parse_oid(fields[0], redactor)?;
        let short_oid = redactor.redact(&String::from_utf8_lossy(fields[1]));
        let author = redactor.redact(&String::from_utf8_lossy(fields[2]));
        let timestamp = parse_timestamp(fields[3], redactor)?;
        let subject = redactor.redact(&String::from_utf8_lossy(fields[4]));
        let (files_changed, insertions, deletions) = if stat {
            let mut files_changed = 0_u64;
            let mut insertions = 0_u64;
            let mut deletions = 0_u64;
            if let Some(tail) = fields.get(5) {
                for line in tail
                    .split(|byte| *byte == b'\n')
                    .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
                    .filter(|line| !line.is_empty())
                {
                    let mut cols = line.splitn(3, |byte| *byte == b'\t');
                    if let (Some(add), Some(del), Some(_path)) =
                        (cols.next(), cols.next(), cols.next())
                    {
                        files_changed = files_changed.saturating_add(1);
                        insertions = insertions.saturating_add(parse_count(add));
                        deletions = deletions.saturating_add(parse_count(del));
                    }
                }
            }
            (Some(files_changed), Some(insertions), Some(deletions))
        } else {
            (None, None, None)
        };
        commits.push(GitLogCommit {
            oid,
            short_oid,
            author,
            timestamp,
            subject,
            files_changed,
            insertions,
            deletions,
        });
    }

    let total_count = u64::try_from(commits.len()).unwrap_or(u64::MAX);
    let truncated = total_count > limit;
    let keep = usize::try_from(limit).unwrap_or(usize::MAX);
    commits.truncate(keep);
    Ok(GitLogOutput { commits, truncated })
}

/// Parses `git show` metadata from `%H%x00%h%x00%an <%ae>%x00%aI%x00%s%x00%b%x00`.
///
/// # Errors
///
/// Returns [`ToolError::Io`] on missing fields, malformed commit OID, or malformed timestamp.
pub(super) fn parse_commit_meta(
    bytes: &[u8],
    redactor: &SecretRedactor,
) -> Result<CommitMeta, ToolError> {
    let fields: Vec<&[u8]> = bytes.splitn(7, |byte| *byte == b'\0').collect();
    if fields.len() < 6 {
        return Err(io_parse_error(
            redactor,
            "malformed git show metadata: expected 6 NUL-separated fields",
        ));
    }
    let oid = parse_oid(fields[0], redactor)?;
    let short_oid = redactor.redact(&String::from_utf8_lossy(fields[1]));
    let author = redactor.redact(&String::from_utf8_lossy(fields[2]));
    let timestamp = parse_timestamp(fields[3], redactor)?;
    let subject = redactor.redact(&String::from_utf8_lossy(fields[4]));
    let body = redactor.redact(&String::from_utf8_lossy(fields[5]));
    Ok(CommitMeta {
        oid,
        short_oid,
        author,
        timestamp,
        subject,
        body,
    })
}

/// Converts raw patch bytes into lossy UTF-8 whose byte length is at most `max_bytes`.
///
/// Returns `(text, truncated)` where `truncated` is `true` if either input bytes past `max_bytes`
/// were dropped or lossy replacement expansion forced truncation to stay within `max_bytes`.
/// If `bytes.len() > max_bytes` and byte `max_bytes` falls inside a valid multi-byte UTF-8
/// sequence, that split trailing sequence is trimmed before decoding so no spurious `U+FFFD` is
/// emitted. Runs in O(n) time even on dense invalid-UTF-8 content.
pub(super) fn bounded_lossy_patch(bytes: &[u8], max_bytes: usize) -> (String, bool) {
    if bytes.is_empty() || max_bytes == 0 {
        return (String::new(), !bytes.is_empty());
    }
    let mut cut = bytes.len().min(max_bytes);
    if bytes.len() > max_bytes && (bytes[max_bytes] & 0xC0) == 0x80 {
        let mut lead = max_bytes;
        let floor = max_bytes.saturating_sub(3);
        while lead > floor && (bytes[lead] & 0xC0) == 0x80 {
            lead -= 1;
        }
        let width = utf8_char_width(bytes[lead]);
        if width > 1 && lead + width > max_bytes {
            let end = (lead + width).min(bytes.len());
            if std::str::from_utf8(&bytes[lead..end]).is_ok() {
                cut = lead;
            }
        }
    }
    let mut truncated = cut < bytes.len();
    let mut text = String::from_utf8_lossy(&bytes[..cut]).into_owned();
    if text.len() > max_bytes {
        let end = text.floor_char_boundary(max_bytes);
        text.truncate(end);
        truncated = true;
    }
    (text, truncated)
}

fn utf8_char_width(lead: u8) -> usize {
    match lead {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// Truncates a UTF-8 string to at most `max_bytes` on a character boundary.
pub(super) fn bounded_str(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    text[..text.floor_char_boundary(max_bytes)].to_owned()
}

/// Bounds and redacts git diagnostic bytes for error messages.
pub(super) fn bounded_redacted_bytes(bytes: &[u8], redactor: &SecretRedactor) -> String {
    let lossy = String::from_utf8_lossy(&bytes[..bytes.len().min(16 * 1024)]);
    let text = bounded_str(&lossy, 8 * 1024);
    bounded_str(&redactor.redact(&text), 16 * 1024)
}

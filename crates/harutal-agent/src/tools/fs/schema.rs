//! Generated tool descriptors and parameter schemas for the `fs.*` tools.

use super::*;

pub(super) fn param(name: &str, ty: ValueType, required: bool, description: &str) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

pub(super) fn field(name: &str, ty: ValueType, required: bool, description: &str) -> FieldSpec {
    FieldSpec {
        name: name.to_owned(),
        ty,
        required,
        description: description.to_owned(),
    }
}

pub(super) fn object(name: &str, fields: Vec<FieldSpec>) -> ValueType {
    ValueType::Object {
        name: name.to_owned(),
        fields,
    }
}

pub(super) fn list(inner: ValueType) -> ValueType {
    ValueType::List(Box::new(inner))
}

pub(super) fn literal(values: &[&str]) -> ValueType {
    ValueType::Literal(values.iter().map(|value| (*value).to_owned()).collect())
}

pub(super) const fn read_only_annotations() -> ToolAnnotations {
    ToolAnnotations {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    }
}

pub(super) const fn write_annotations() -> ToolAnnotations {
    ToolAnnotations {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    }
}

pub(super) fn descriptor(
    name: &str,
    description: &str,
    params: Vec<ParamSpec>,
    returns: ValueType,
    annotations: ToolAnnotations,
) -> ToolDescriptor {
    ToolDescriptor {
        name: tool_name(name),
        display_name: name.to_owned(),
        description: description.to_owned(),
        params,
        returns,
        annotations,
        version: "1".to_owned(),
    }
}

pub(super) fn build_descriptors() -> Vec<ToolDescriptor> {
    vec![
        descriptor(
            "fs.read",
            "Read a UTF-8 file (1-based offset; limit<=2000 or inclusive end_line; force=True bypasses live-output dedup).",
            vec![
                param(
                    "path",
                    ValueType::Str,
                    true,
                    "Workspace-relative or absolute path to read.",
                ),
                param(
                    "offset",
                    ValueType::Int,
                    false,
                    "Optional 1-based starting line.",
                ),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Optional maximum number of lines (default 2000). Mutually exclusive with `end_line`.",
                ),
                param(
                    "end_line",
                    ValueType::Int,
                    false,
                    "Optional 1-based inclusive ending line. Mutually exclusive with `limit`.",
                ),
                param(
                    "force",
                    ValueType::Bool,
                    false,
                    "Bypass live-context deduplication and print unchanged content verbatim.",
                ),
            ],
            object(
                "FsReadResult",
                vec![
                    field(
                        "content",
                        ValueType::Str,
                        true,
                        "Raw clean UTF-8 text without injected line prefixes.",
                    ),
                    field(
                        "start_line",
                        ValueType::Int,
                        true,
                        "1-based line number of the first returned line.",
                    ),
                    field(
                        "end_line",
                        ValueType::Int,
                        true,
                        "1-based line number of the last returned line.",
                    ),
                    field(
                        "total_lines",
                        ValueType::Int,
                        true,
                        "Total line count of the file.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether the read was truncated by the 1 MiB cap.",
                    ),
                    field(
                        "sha256",
                        ValueType::Str,
                        true,
                        "SHA-256 digest of the full file.",
                    ),
                ],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.list",
            "List directory entries sorted by name.",
            vec![param(
                "path",
                ValueType::Str,
                false,
                "Optional directory path (default `.`).",
            )],
            object(
                "FsListResult",
                vec![field(
                    "entries",
                    list(object(
                        "FsListEntry",
                        vec![
                            field(
                                "name",
                                ValueType::Str,
                                true,
                                "Entry name relative to the listed directory.",
                            ),
                            field(
                                "kind",
                                literal(&["file", "dir", "symlink"]),
                                true,
                                "Entry kind.",
                            ),
                            field(
                                "size",
                                ValueType::Int,
                                false,
                                "File size in bytes, when available.",
                            ),
                        ],
                    )),
                    true,
                    "Entries sorted by name.",
                )],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.glob",
            "Find workspace files by glob pattern.",
            vec![
                param("pattern", ValueType::Str, true, "Glob pattern to match."),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional base directory path.",
                ),
                param(
                    "include_ignored",
                    ValueType::Bool,
                    false,
                    "Whether to include `.gitignore`d paths (still pruning `.git/`).",
                ),
            ],
            object(
                "FsGlobResult",
                vec![
                    field(
                        "paths",
                        list(ValueType::Str),
                        true,
                        "Workspace-relative paths in deterministic order.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether the path cap truncated the result.",
                    ),
                ],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.grep",
            "Rust regex search (path or 1-64 paths; before/after_context 0..=100; default limit 200).",
            vec![
                param(
                    "pattern",
                    ValueType::Str,
                    true,
                    "Rust regular expression to search for.",
                ),
                param(
                    "path",
                    ValueType::Str,
                    false,
                    "Optional file or directory path. Mutually exclusive with `paths`.",
                ),
                param(
                    "paths",
                    list(ValueType::Str),
                    false,
                    "Optional list of 1-64 workspace-confined files/directories. Mutually exclusive with `path`.",
                ),
                param("glob", ValueType::Str, false, "Optional glob filter."),
                param(
                    "limit",
                    ValueType::Int,
                    false,
                    "Optional match cap (default 200).",
                ),
                param(
                    "include_ignored",
                    ValueType::Bool,
                    false,
                    "Whether to include `.gitignore`d paths (still pruning `.git/`).",
                ),
                param(
                    "before_context",
                    ValueType::Int,
                    false,
                    "Number of preceding context lines to attach to each match (0..=100, default 0).",
                ),
                param(
                    "after_context",
                    ValueType::Int,
                    false,
                    "Number of following context lines to attach to each match (0..=100, default 0).",
                ),
            ],
            object(
                "FsGrepResult",
                vec![
                    field(
                        "matches",
                        list(object(
                            "FsGrepMatch",
                            vec![
                                field(
                                    "path",
                                    ValueType::Str,
                                    true,
                                    "Workspace-relative file path.",
                                ),
                                field("line", ValueType::Int, true, "1-based line number."),
                                field("text", ValueType::Str, true, "Matching line text."),
                                field(
                                    "before",
                                    list(ValueType::Str),
                                    false,
                                    "Up to before_context preceding lines, present when before_context > 0.",
                                ),
                                field(
                                    "after",
                                    list(ValueType::Str),
                                    false,
                                    "Up to after_context following lines, present when after_context > 0.",
                                ),
                            ],
                        )),
                        true,
                        "Matches in deterministic order.",
                    ),
                    field(
                        "truncated",
                        ValueType::Bool,
                        true,
                        "Whether the match cap truncated the result.",
                    ),
                ],
            ),
            read_only_annotations(),
        ),
        descriptor(
            "fs.write",
            "Write a UTF-8 file atomically.",
            vec![
                param(
                    "path",
                    ValueType::Str,
                    true,
                    "Workspace-relative or absolute path to write.",
                ),
                param("content", ValueType::Str, true, "Full file content."),
                param(
                    "expected_sha256",
                    ValueType::Str,
                    false,
                    "Optional optimistic-lock digest of the expected current file.",
                ),
            ],
            object(
                "FsWriteResult",
                vec![
                    field("bytes", ValueType::Int, true, "Number of bytes written."),
                    field("lines", ValueType::Int, true, "Number of lines written."),
                    field(
                        "created",
                        ValueType::Bool,
                        true,
                        "Whether the file was newly created.",
                    ),
                    field(
                        "diff",
                        ValueType::Str,
                        false,
                        "Optional unified diff against the previous content.",
                    ),
                    field(
                        "sha256",
                        ValueType::Str,
                        true,
                        "SHA-256 digest of the written content.",
                    ),
                ],
            ),
            write_annotations(),
        ),
        descriptor(
            "fs.edit",
            "Edit UTF-8 file atomically (single old_string/new_string or edits batch; optional expected_sha256).",
            vec![
                param(
                    "path",
                    ValueType::Str,
                    true,
                    "Workspace-relative or absolute path to edit.",
                ),
                param(
                    "old_string",
                    ValueType::Str,
                    false,
                    "Single-edit exact text to replace.",
                ),
                param(
                    "new_string",
                    ValueType::Str,
                    false,
                    "Single-edit replacement text.",
                ),
                param(
                    "replace_all",
                    ValueType::Bool,
                    false,
                    "Whether the single edit replaces every occurrence.",
                ),
                param(
                    "edits",
                    list(object(
                        "FsEditHunk",
                        vec![
                            field("old_string", ValueType::Str, true, "Exact text to replace."),
                            field("new_string", ValueType::Str, true, "Replacement text."),
                            field(
                                "replace_all",
                                ValueType::Bool,
                                false,
                                "Whether to replace every occurrence of `old_string`.",
                            ),
                        ],
                    )),
                    false,
                    "Optional atomic multi-hunk edit batch.",
                ),
                param(
                    "expected_sha256",
                    ValueType::Str,
                    false,
                    "Optional optimistic-lock digest of the expected current file.",
                ),
            ],
            object(
                "FsEditResult",
                vec![
                    field(
                        "replacements",
                        ValueType::Int,
                        true,
                        "Number of replacements applied.",
                    ),
                    field(
                        "diff",
                        ValueType::Str,
                        true,
                        "Unified diff of the applied edits.",
                    ),
                    field(
                        "first_changed_line",
                        ValueType::Int,
                        false,
                        "1-based line number of the first changed line.",
                    ),
                    field(
                        "sha256",
                        ValueType::Str,
                        true,
                        "SHA-256 digest of the edited content.",
                    ),
                ],
            ),
            write_annotations(),
        ),
    ]
}

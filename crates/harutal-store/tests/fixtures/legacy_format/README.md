# Legacy event fixture

`events.jsonl` is a small session log written by an older Harutal version.

**Keep at least one event in this file from the previous event-schema version.**
Do not regenerate it from the current Rust types: its purpose is to catch
backward-incompatible event changes, such as a newly required field that makes
existing session logs fail to open.

When the event schema changes, add a small event written by the version that is
becoming the previous version (and keep the older events) rather than replacing
this file. The current fixture includes a pre-paging `context.stats` result whose
`RangeStats` object has no `blocks_total`, `blocks_offset`, or `truncated` field,
and whose block rows predate `turn_id`/`measured_tokens`.

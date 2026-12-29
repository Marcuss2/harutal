# 17 · Implement durable session working state without conflating it with history

**P1 · Accepted design, not an existing data-loss bug.** Variables survive repeated programs in a live worker, not every reset or restart. The implementation target is [ADR 0042](../docs/adr/0042-session-memory-dict.md), not the older database or cross-session memory proposals.

## Evidence and boundaries

The [worker test](../crates/harutal-runtime/src/worker/tests.rs#L253-L291) shows state surviving in one process. The [worker input builder](../crates/harutal-runtime/src/worker.rs#L1188-L1197) supplies tools at this revision. The [memory design](../docs/design/memory.md) distinguishes the intended log-backed JSON dictionary from broader memory work. Recheck current status before starting: other sessions may have landed part of the design.

## Ordered work and acceptance

1. Map the ADR’s typed events, net changes, limits, key stamps, redaction and snapshot ordering to one authoritative reducer. Demonstrate deterministic replay, including old logs, interrupted writes, restarted sessions and a sealed-segment checkpoint. Pin the event contract before dividing implementation work.
2. Exercise worker injection and resynchronization across successful calls, aliasing, rebinding, invalid values and resets. Test failure, timeout and Stop with pending writes. A successful host file edit is not rolled back by discarding dictionary changes.
3. Verify the [commit ordering](../docs/adr/0042-session-memory-dict.md#L46-L51), especially a rejected memory update alongside valid deferred compaction. Check that the next program observes the authoritative state, not the rejected mutation. Include independent sessions using identical keys.
4. Check schema-backed settings and provenance, value-free manifests, bounded reset notices, reminders and redaction in every projection. Run the same case through the real worker and fake provider. No cross-session retrieval, new database or automatic value injection into the prompt.

Report mechanical guarantees separately from behavioral gains; [18](18-memory-efficacy.md) measures the latter.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). This is a cross-crate feature. Use one integration owner for event types, reducer, worker boundaries and shared fixtures. Only split work after that contract lands. Serialize shared edits with 07/13/16/21/22.

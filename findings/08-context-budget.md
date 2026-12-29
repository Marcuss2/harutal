# 08 · Catch unusable input budgets before a model request

**P1 · Reproducible calculation, conditional on missing metadata.** A model can advertise a valid context size while its effective input allowance is too small to hold the harness prompt.

## Evidence

[Capability resolution](../crates/harutal-config/src/schema/mod.rs#L1182-L1206) combines user overrides, discovery and fallback fields independently. The [fallback](../crates/harutal-core/src/llm.rs#L343-L361) uses a 128,000-token output maximum; the [requested reserve](../crates/harutal-config/src/schema/mod.rs#L296-L298) defaults to the same value. With a 2,048-token margin, the [budget](../crates/harutal-core/src/compaction.rs#L609-L680) is max(0, window − effective output − margin).

| Window | Effective output | Available input |
|---:|---:|---:|
| 1,000,000 | 128,000 | 869,952 |
| 131,072 | 128,000 | 1,024 |
| 32,768 | 128,000 | 0 |
| 131,072 | 8,192 | 120,832 |

The [tier caps](../crates/harutal-core/src/compaction.rs#L455-L477) can collapse all four thresholds. Existing warnings are relevant; first establish when users see them. This is not a blanket claim that small models fail.

## Work and acceptance

1. Reproduce the table with resolved configuration, including an unknown output maximum, lower discovered maximum and explicit user override. Compare the GUI, request builder and context statistics after switching models.
2. Propose a setup preview showing the provenance of each limit, remaining input and collapsed tiers. Provide a clear recovery path for zero input before network work. Changing automatic clamping or blocking requests requires a decision; preserve deliberate settings.
3. Test missing usage, equality at the margin, real overflow responses from a fake provider and correction of the setting without restart. No invented provider token counts, repeated compaction or retry loop. Treat 8,192 as an example, not a universal fix.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own budget fixtures and capability presentation. Coordinate settings with 02/03/09 and compaction policy with 14.

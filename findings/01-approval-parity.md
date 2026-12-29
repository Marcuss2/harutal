# 01 · Show the complete request before Mission Control approves it

**P0 · Confirmed UI inconsistency.** A user should be able to make the same informed decision from a session tile as from the main approval card.

## Evidence

[Mission Control](../crates/harutal-app/src/mission.rs#L252-L315) serializes the call for a preview, passes a budget of 90 to the text sanitizer and truncates the label to the tile. “Allow once” dispatches a decision via the [render loop](../crates/harutal-app/src/app/render.rs#L387-L398). The [full card](../crates/harutal-app/src/approval_card.rs#L253-L268) explains the shell boundary. The [tools specification](../docs/design/tools.md#L170) requires full arguments with resolved secrets redacted; the [GUI specification](../docs/design/gui.md#L41) also wants inline decisions. Reconcile both requirements, rather than widening the preview by an arbitrary amount.

## Work and acceptance

1. Render two pending sessions with distinct benign multiline commands and working directories. At wide and portrait widths, establish which fields a user can actually read before agreeing.
2. Reuse the host-provided approval details. A compact tile may offer immediate denial or open a full review; allowing must expose the complete redacted command, resolved directory, reason and authority warning. Keep the decision bound to the displayed session and approval ID, not whichever request happens to be next.
3. Test that changing the active session, cancelling the request or replacing it while the details are open never approves a different call. Verify one decision per click, keyboard navigation, scrollable long text, no secret in rendered output, and no new session-wide grant. Inspect visual snapshots and the running app.

**Parallel Harutal sessions:** [coordinate first](README.md#parallel-harutal-sessions). Own the tile, approval card and matching GUI tests. Serialize edits to app dispatch and the GUI spec with 04–06 and 16. Do not implement shell confinement here; see 19.

# ADR-0018: V1 image input for UI screenshots

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** Harutal maintainers
- **Amends:** the v1 scope in [ADR 0017](0017-v1-bootstrap-scope.md); clarifies image input in [ADR 0004](0004-openai-wire-protocol.md) and [ADR 0015](0015-audio-video-support.md) for v1
- **Amended by:** [ADR 0019](0019-own-openai-wire-crate.md) — the wire layer is Harutal's own API-only crate; [ADR 0027](0027-compaction-stateful-shell-credentials-corrections.md) — `drop_images_before` accepts removed block ids and `"active"`; [ADR 0028](0028-compaction-spans-summary-recompaction-and-recovery.md) — user messages folded into compacted spans lose their images with the message; complete-compaction image pruning is subsumed by message shadowing
- **Research:** [media-support.md](../research/media-support.md)

## Context

ADR 0017 scoped v1 as text-only to keep the first coding loop small. Harutal will be used to build its own native GUI; while developing that UI, the model needs to see screenshots and other images. Text alone cannot provide that feedback.

Both supported OpenAI-compatible protocols carry user images: Chat Completions uses `image_url` content parts and Responses uses `input_image` parts. Harutal's own wire crate `harutal-llm` (ADR 0019) serializes each user image with typed base64 data to both shapes. User image attachments are therefore a narrow extension of the existing user-message path, not a general media pipeline.

## Decision

- **Scope: user-attached static image input only.** V1 accepts PNG, JPEG, and WebP images attached by the user to user messages. Image output/generation, assistant images, tool-produced images, an image-reading tool, automatic screenshot capture, image editing, OCR pipelines, documents, audio, and video are not in v1.
- **Composer and timeline.** The composer accepts images through a file picker, drag-and-drop, and clipboard paste. Selected images are previewed with name, size, and dimensions before send, can be removed individually, and an image-only message is allowed. The timeline renders user images with a bounded preview and no external fetch. Images are sent only to the configured provider when the user sends the message; the GUI states that images leave the device.
- **Capability.** Add `image_input: bool` to the v1 model capability record with field-level provenance (`default` / `discovered` / `user`). The conservative fallback for unknown/manual models is `false`; discovery may prefill `true` when the endpoint explicitly reports image input; the user can toggle it either way. Sending a message with images while `image_input` is false fails before the request with a typed `CAPABILITY_UNSUPPORTED` error and never silently strips images. Existing images remain in history; switching to a model without image input fails the same way until the capability is enabled or the images are compacted away.
- **Wire format.** For each projected `user/message`, Chat Completions sends text plus `{"type":"image_url","image_url":{"url":"data:<mime>;base64,<data>"}}` parts; Responses sends `input_text` plus `{"type":"input_image","image_url":"data:<mime>;base64,<data>"}` parts. Images are sent inline as base64 data URLs with `detail: auto` (or omitted), from local blobs. No remote image URLs, provider file uploads/file IDs, Files API calls, or hosted image tools are used. Images are content parts of user messages only; assistant and tool outputs cannot carry images in v1.
- **Storage and content block.** Add a canonical `image` content block (`ImageRef`): `{ sha256, media_type, bytes, width, height, name? }` (no filesystem path and no inline base64 in the event). Image bytes live in immutable content-addressed blobs resolved by `BlobStore` via `SessionDir::blob_path(digest)` at `$XDG_DATA_HOME/harutal/sessions/<session-id>/blobs/<sha256>`. The host streams the selected file, validates type and dimensions, computes SHA-256, and atomically writes (temp + fsync + rename) the blob before appending `user/message`. Duplicate images in a session reuse the blob. Filenames are display-only untrusted strings. Missing or corrupt blobs produce a visible placeholder and a typed error; they are never silently dropped. There is no blob GC in v1 beyond the session directory being self-contained.
- **Post-v1 image zoom/crop & blob retention (recorded, not in v1).** `BlobStore` is also the owning layer for two planned post-v1 capabilities: (1) a host image-inspection/crop tool allowing models to zoom into sub-regions of attached images to read dense text or UI details (scoped to currently projected, un-dropped images by default), and (2) configurable blob retention/GC — defaulting to **always keep** blobs on disk (preserving lossless GUI scrollback) while warning the user when stored image blobs grow too large, with an opt-in setting to delete/GC dropped blobs.
- **Formats and limits.** Accepted formats are PNG, JPEG, and WebP, identified by magic bytes and matched against dimensions, not by filename extension. SVG, GIF, and all other formats are rejected; image files are untrusted input and are never executed. Defaults, all GUI-editable under `[limits]`: `max_image_bytes = 10485760`, `max_images_per_message = 8`, and `max_message_image_bytes = 20971520`. The host also rejects images above 40,000,000 pixels or with malformed headers. Images are not resized or recompressed in v1; the original bytes are sent. Validation failures are typed and shown inline without appending a user message.
- **Image accounting.** There is no approximate `image_token_estimate`; actual image token cost is reflected directly in provider-reported `usage.input_tokens`. `context.stats` reports exact projected image count and bytes in its aggregate, and reminder summaries include the count.
- **Compaction.** Because user images live outside assistant step blocks, `context.compact` gains a top-level `drop_images_before: "block N" | "active"` action: `"block N"` replaces every image block in user messages strictly before block `block N`'s first sequence with a recoverable text placeholder naming the attachment (any completed block id remains valid even if its content was later shadowed/removed); `"active"` resolves to the active user message's seq and drops images in older user messages, covering cancelled turns with images and no later completed block. The protected current user message is never shadowed or image-dropped; when idle during manual Full compaction, the most recent user message is the protected current prompt. At least one of `ranges` or `drop_images_before` must be present; combining them in one call is atomic. A range's `remove_block` or complete compaction shadows non-active user messages inside its span as whole messages, so their images leave projection with the message and no separate image-prune event is needed for them (ADR 0028); explicit `drop_images_before` still replaces image blocks in retained user messages. The summarizer receives text placeholders for images in its input, never image bytes. Dropped/shadowed images are not sent in later requests, but originals and blobs remain in the log.
- **Security and privacy.** Images are untrusted local files. Header validation and preview decoding are bounded, never follow remote URLs, never parse or execute active content, and run in the host (with bounded decode work) rather than in Monty. The secret redaction pass does not inspect pixels; the composer warns users to avoid including secrets in screenshots. Raw base64 and image bytes are never written to session events or logs; events reference blobs only.
- **Errors and Stop.** Stop aborts in-flight requests, image decode/preview work, and sends immediately. Typed errors cover `IMAGE_UNSUPPORTED_FORMAT`, `IMAGE_TOO_LARGE`, `IMAGE_TOO_MANY`, `IMAGE_MESSAGE_TOO_LARGE`, `IMAGE_INVALID`, `IMAGE_MISSING`, and `CAPABILITY_UNSUPPORTED`; rejected inputs never become user messages. Retry rules are unchanged.

## Consequences

- Harutal v1 can accept screenshots and inspect them with vision-capable models while developing its own GUI. The model cannot capture a screenshot by itself; a user attaches captures manually, which is acceptable for the single-user desktop workflow.
- Session history, token budgeting, and stateless full-history requests now include image bytes by reference; exact image token usage comes from provider-reported `usage.input_tokens` without synthetic token guesses.
- Images leave the device when sent to a hosted provider; this is an explicit user action and is disclosed in the GUI. Local blobs are unencrypted files under the XDG Data root.
- No new model-visible tool is introduced; `run_code` remains the only function tool, and code mode is unchanged.

## Alternatives considered

| Alternative | Why not chosen for v1 |
|---|---|
| Keep v1 text-only | Blocks visual feedback while developing the native GUI; the user requires seeing the UI. |
| Add an autonomous screenshot or image-read tool to v1 | Adds a second image path while user attachments are enough for UI review; can be considered later as an explicit tool/feature. |
| Store base64 in `events.jsonl` | Bloats append-only logs, duplicates bytes in every replay, and makes redaction/streaming harder. |
| Remote image URLs or provider Files API | Adds network/SSRF/file lifecycle dependencies and provider-specific behavior; inline data URLs work across both protocols and our own wire crate. |
| Support every image format (SVG, GIF, etc.) | SVG is active-content risk and GIF/animation adds decoder/complexity for little UI value; PNG/JPEG/WebP cover screenshots. |
| Auto-resize/recompress images | Changes bytes silently and needs more image-pipeline work; v1 preserves originals and tracks exact image counts/bytes plus provider-reported usage. |
| Image output/generation or tool-result images | Separate workflow and provider/tool surface; deferred with audio/video and hosted tools. |

## References

- [ADR 0017](0017-v1-bootstrap-scope.md) — v1 scope
- [ADR 0015](0015-audio-video-support.md) — audio/video; image input in v1
- [ADR 0004](0004-openai-wire-protocol.md) — OpenAI multimodal protocol layer
- [media-support.md](../research/media-support.md) — media cost/work research
- [design/sessions.md](../design/sessions.md), [design/llm.md](../design/llm.md), [design/gui.md](../design/gui.md), [design/agent-runtime.md](../design/agent-runtime.md), [design/skills-and-config.md](../design/skills-and-config.md), [design/security.md](../design/security.md)

# ADR-0015: Audio and video support

- **Status:** Accepted

> **Post-v1 (ADR 0017, amended by ADR 0018):** audio and video are not implemented in v1. User-attached image input is in v1 per [ADR 0018](0018-v1-image-input.md); audio/video remain post-v1.
- **Date:** 2026-12-22
- **Deciders:** Harutal maintainers
- **Supersedes:** none; amends the multimodal portion of [ADR 0004](0004-openai-wire-protocol.md)
- **Research:** [media-support.md](../research/media-support.md)

## Context

ADR 0004 opened the audio and video capability fields but left harness scope pending. The research found that Chat Completions and Responses expose narrow media surfaces: Chat supports audio input (`input_audio` base64 WAV/MP3) and spoken audio output (`modalities` + `audio`, streamed as `delta.audio`); Responses supports audio input only (inline data URL or file_id) on limited models; neither has a plain video content part, and Responses video is only a hosted `video_read` tool. Gateways/local servers have wider native-video support. The portable video path that stays inside Harutal's Chat/Responses-only and `run_code`-only invariants is sampling video frames to ordinary images.

On 2026-12-22 the user decided that Harutal will support audio and video (open question #36), superseding the recommendation to defer them. The research note's costed slices are the implementation basis.

## Decision

- **Audio and video are in scope.** Harutal implements the media capabilities below, staged in this order: (1) native audio input, (2) microphone recording, (3) model audio output playback, (4) video frame input. Each capability is gated by both a model capability flag and a Harutal harness-support/limit setting. Image input is part of v1 under [ADR 0018](0018-v1-image-input.md); audio/video model capability fields stay conservative default-off until the user enables them or accepts discovered metadata with provenance.
- **Audio input.** Attach WAV/MP3 clips; validate and normalize to mono PCM16 WAV (default cap 5 minutes / 25 MiB) and send inline via Chat `input_audio` base64. Responses audio input (`input_audio` data URL or file id) is gated per model and wired once the `harutal-llm` adapter supports it (including whatever beyond pinned `rig-core` is required); unsupported protocol/capability returns a typed error, never a silent format change. No remote audio URL fetching by the provider.
- **Microphone capture.** User-initiated host capture with level meter, explicit local-retention notice, OS permissions, bounded duration, and graceful no-device errors. Stop cancels capture immediately and writes only a cancelled state. Recorded audio enters the same validation/attachment path as an uploaded clip.
- **Audio output.** Chat Completions only: request `modalities: ["text", "audio"]` with `audio` settings where the model declares support; decode raw SSE `delta.audio` bytes (not dropped by the canonical stream), append a canonical audio event/block and blob, keep the audio transcript as text, and stream PCM16/WAV audio to a playback engine. Playback supports pause/stop/seek and releases devices on Stop or session close. No OpenAI `/v1/audio/speech` or Realtime dependency.
- **Video input via frame sampling.** Attach MP4/MOV/WebM; use an optional system `ffmpeg`/`ffprobe` (configured path; discovered on PATH; disabled with a clear reason when absent—do not bundle or link FFmpeg by default). Probe and sample up to 12 evenly spaced frames, downscale the long edge to at most 1024 px, encode JPEG, send as ordinary image parts with timestamps and a text note, and store the original video blob plus derived frame blobs. Frame input requires image input capability. No audio-track extraction in this slice. Limit duration, resolution, frame count, and total pixels; kill the child process tree on Stop; parse codec/container input as untrusted.
- **Not in scope without a further ADR.** `/v1/audio/transcriptions`, `/v1/audio/speech`, `/v1/realtime`, and other endpoint categories; provider-hosted `video_read` or any second model-visible tool; provider-native video content parts in v1 (possible later per gateway/provider capability); video generation APIs; and in-app video playback (post-v1 GUI player; the original video is still retained as a blob).
- **Canonical blocks and log.** `ContentBlock::Audio` and `ContentBlock::Video` get concrete fields: attachment id/blob hash, MIME/format, duration, channels, sample rate for audio; source, duration/dimensions, and derived frame references for video. Base64 media is elided from raw provider capture into blobs. Session schema bumps use the existing versioned format rules. Compaction/pruning can drop audio/video blocks or video frame images with placeholders naming the attachment; the per-block compaction flags are extended to media (`drop_audio`, `drop_video`, plus `drop_images` for frames) with atomic validation and shadowed events.
- **Capability and settings.** Extend the model record with audio input (protocol, transport, formats, limits, roles), audio output (protocol, voices, formats, sample-rate notes), and video input (`frames`, native flag off v1; limits). Harness settings under `[media]` include enable flags, audio byte/duration caps, sample limits, frame cap and pixel cap, and the optional FFmpeg path; every field is schema-defined and GUI-editable. GUI attachment pickers show disabled reasons when the model lacks the capability or the harness feature is off; Settings gains a Media section plus the existing model capability editor.
- **Security and Stop.** Media decoding runs in bounded workers; raw capture redacts inline media to blob references; no secrets/redaction promise is made for binary media bytes beyond access controls and explicit upload warnings; display/retention tells the user when media leaves the device. Stop cancels recording, upload, decoding, FFmpeg, streaming, and playback immediately; cancelled media is logged as interrupted, never complete. Dependencies (Symphonia, hound, rubato, cpal/rodio, image, optional system FFmpeg) require license review before adoption.
- **Tests.** Generated/resized image fixtures; WAV/MP3 and corrupted-container fixtures; truncation/over-limit/empty errors; Chat raw SSE audio output; transcript preservation; capability gating for both model and harness flags; FFmpeg cancel/limits; playback no-device path; Stop during each stage; raw capture elision and blob de-duplication; session format converter fixtures; UI attachment/preview state mapping.

## Consequences

- Harutal can accept voice notes and spoken model replies, and can reason over video via frame timelines without breaking code-mode-only or Chat/Responses-only rules.
- Binary media adds storage, token-cost, dependency, and privacy weight; limits and default-off model capability flags make uploads opt-in per model.
- Linux builds of capture/playback need ALSA development headers unless the audio backend is feature-gated; headless/CI builds must compile and run with audio absent.
- Video frame sampling depends on a separately installed FFmpeg for many formats; the GUI must surface that clearly. No codec binaries are shipped by Harutal.
- Protocol gaps remain: Responses audio input only when wired, no Responses audio output, no OpenAI video content part; capability errors must be explicit.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Keep audio/video out of v1 | Superseded by the user's decision to support them. |
| Add `/v1/audio/transcriptions` / `/v1/audio/speech` first | Outside the Chat/Responses invariant; OpenAI speech models deprecate in early 2027; needs a separate ADR exception. |
| Use OpenAI `video_read` | Hosted or second model-visible tool; bypasses `run_code`-only and hosted-tools-disabled rules. |
| Bundle FFmpeg by default | GPL/LGPL and codec-patent exposure, binary size, and platform packaging work; optional system FFmpeg is enough for the first slice. |
| Native provider video parts in v1 | Provider-specific, low portability, and deals with remote URL fetch/egress; frames-to-images works across Chat/Responses. |
| Video generation / in-app cinematic playback | Not available in Chat/Responses for generation; playback is a large post-v1 player project. |

## References

- [media-support.md](../research/media-support.md) — accessed 2026-12-22
- [ADR 0004](0004-openai-wire-protocol.md), [design/llm.md](../design/llm.md), [design/gui.md](../design/gui.md), [design/sessions.md](../design/sessions.md)
- [OpenAI audio in Chat Completions](https://developers.openai.com/api/docs/guides/audio-chat-completions) — accessed 2026-12-22
- [OpenAI audio understanding (Responses)](https://developers.openai.com/api/docs/guides/audio-understanding) — accessed 2026-12-22
- [OpenAI video understanding](https://developers.openai.com/api/docs/guides/tools-video-understanding) — accessed 2026-12-22

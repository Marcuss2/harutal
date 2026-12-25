//! End-to-end M1 proof covering configuration, instructions, durable events, blobs, recovery, and replay.

use std::{fs, time::Duration};

use harutal_config::{AgentsMdLoader, ConfigStore, ConfigV1, XdgRoots};
use harutal_core::{
    content::{AssistantPart, OriginIdentity, UserContentPart},
    events::{EventEnvelope, SessionEvent, SessionHeader, ToolCallPayload},
    ids::{
        ApiProtocol, BaseUrl, CallId, ModelId, ProviderId, Seq, SessionId, Sha256Digest, StepId,
        TurnId,
    },
    llm::{FinishReason, HistoryItem},
    tools::RunCodeArgs,
};
use harutal_store::{
    BlobStore, JsonlLog, ProjectionEngine, SessionDir, SessionLock, recover_writer,
};
use jiff::Timestamp;

fn fixed_id<T: std::str::FromStr>(last: char) -> T
where
    T::Err: std::fmt::Debug,
{
    match format!("018c0000-0000-7000-8000-00000000000{last}").parse() {
        Ok(id) => id,
        Err(error) => panic!("invalid test UUID: {error:?}"),
    }
}

fn one_pixel_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&1_u32.to_be_bytes());
    bytes.extend_from_slice(&1_u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IDAT-PAYLOAD");
    bytes
}

#[test]
fn config_instructions_blob_recovery_and_projection_replay_deterministically() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let workspace = temp.path().join("workspace");
    fs::create_dir_all(home.join(".config/harutal")).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        home.join(".config/harutal/AGENTS.md"),
        "global instruction\n",
    )
    .unwrap();
    fs::write(workspace.join("AGENTS.md"), "project instruction\n").unwrap();
    fs::write(workspace.join("AGENTS.local.md"), "local instruction\n").unwrap();

    let roots = XdgRoots::for_home(&home).unwrap();
    let config_store = ConfigStore::from_roots(&roots);
    let config = ConfigV1::default();
    config_store.save(&config).unwrap();
    assert_eq!(config_store.load().unwrap().config(), &config);

    let instructions = AgentsMdLoader::from_xdg(&roots, &workspace, &workspace).load();
    assert!(instructions.warnings().is_empty());
    assert!(instructions.text().contains("global instruction"));
    assert!(instructions.text().contains("project instruction"));
    assert!(instructions.text().contains("local instruction"));

    let session_id: SessionId = fixed_id('1');
    let turn_id: TurnId = fixed_id('2');
    let step_id: StepId = fixed_id('3');
    let dir = SessionDir::for_session(&roots.sessions_dir(), &session_id);
    dir.ensure_layout().unwrap();
    let log = JsonlLog::for_session(&dir);
    let ts: Timestamp = "2026-01-02T03:04:05.006Z".parse().unwrap();
    log.create(&SessionHeader::new(
        session_id,
        ts,
        workspace.clone(),
        "0.0.0",
    ))
    .unwrap();

    let _writer_lock = SessionLock::acquire_writer(&dir).unwrap();
    assert!(SessionLock::try_acquire_writer(&dir).unwrap().is_none());

    let png = one_pixel_png();
    let blob_store = BlobStore::new(dir.clone());
    let stored = blob_store.put_atomic(&png).unwrap();
    assert_eq!(blob_store.read_blob(&stored.digest).unwrap(), png);

    let mut events = vec![instructions.to_snapshot_event()];
    events.push(SessionEvent::TurnStart { turn_id });
    events.push(SessionEvent::UserMessage {
        turn_id,
        content: vec![UserContentPart::Image(
            stored.image_ref(Some("one.png".to_owned())),
        )],
    });
    events.push(SessionEvent::AssistantMessage {
        turn_id,
        step_id,
        content: vec![AssistantPart::Text {
            text: "running".to_owned(),
        }],
        provider_items: Vec::new(),
        finish_reason: Some(FinishReason::ToolCalls),
    });
    events.push(SessionEvent::ToolCall {
        call_id: CallId::try_new("call-1").unwrap(),
        turn_id,
        step_id,
        payload: ToolCallPayload::RunCode(RunCodeArgs {
            code: "print('still running')".to_owned(),
            timeout: Some(Duration::from_millis(1_000)),
        }),
    });
    events.push(SessionEvent::ProgramStart {
        call_id: CallId::try_new("call-1").unwrap(),
        code: "print('still running')".to_owned(),
        timeout: Duration::from_millis(1_000),
    });
    let envelopes = events
        .into_iter()
        .enumerate()
        .map(|(index, event)| EventEnvelope::new(Seq(index as u64), ts, event))
        .collect::<Vec<_>>();
    log.append_batch(&envelopes[0..3]).unwrap();
    log.append_batch(&envelopes[3..5]).unwrap();
    log.append_batch(&envelopes[5..]).unwrap();

    let before_recovery = fs::read(log.path()).unwrap();
    let source = fs::read_to_string(log.path()).unwrap();
    assert!(!source.contains("base64"));
    assert!(!source.contains("iVBOR"));

    let recovered = recover_writer(&log, ts).unwrap();
    assert!(!recovered.plan.is_empty());
    let after_recovery = fs::read(log.path()).unwrap();
    assert!(after_recovery.starts_with(&before_recovery));
    let after_second_recovery = recover_writer(&log, ts).unwrap();
    assert!(after_second_recovery.plan.is_empty());
    assert_eq!(fs::read(log.path()).unwrap(), after_recovery);

    let origin = OriginIdentity {
        provider: ProviderId::try_new("deepseek").unwrap(),
        base_url: BaseUrl::parse("https://api.deepseek.com/v1/").unwrap(),
        model: ModelId::try_new("deepseek-chat").unwrap(),
        api: ApiProtocol::Responses,
        prompt_sha256: Sha256Digest::from_bytes(b"system"),
        sdk_sha256: Sha256Digest::from_bytes(b"sdk"),
    };
    let prefix = log.read_valid_prefix().unwrap();
    let first = ProjectionEngine::derive_model_history(&prefix.events, &origin, None);
    let second = ProjectionEngine::derive_model_history(&prefix.events, &origin, None);
    assert_eq!(first, second);
    assert_eq!(prefix.events.len(), 11);
    assert!(prefix.events.iter().any(|envelope| matches!(
        &envelope.event,
        SessionEvent::Diagnostic(harutal_core::error::SessionDiagnostic::Warning(
            harutal_core::error::DiagnosticWarning::CrashRecoveredBlock { block_id }
        )) if block_id.0 == 0
    )));
    assert_eq!(first.open_turn, None);
    assert_eq!(first.images.count, 1);
    assert_eq!(first.images.bytes, png.len() as u64);
    assert!(first.items.iter().any(|item| matches!(item, HistoryItem::ProjectInstructions { text } if text.contains("local instruction"))));
    assert!(first.items.iter().any(|item| matches!(item, HistoryItem::ToolResult { content, .. } if content.contains("INTERRUPTED"))));
    assert!(first.items.iter().any(|item| matches!(
        item,
        HistoryItem::ToolResult { suffix_notices, .. }
            if suffix_notices.iter().any(|notice| notice.contains("app_restart"))
    )));
    assert!(
        !ProjectionEngine::derive_ui_state(&prefix.events)
            .timeline
            .is_empty()
    );
}

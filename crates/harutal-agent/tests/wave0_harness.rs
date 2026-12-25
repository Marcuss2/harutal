//! Wave 0 smoke test for the shared behavioral harness.

#[expect(
    dead_code,
    reason = "Wave 0 smoke covers infrastructure; later behavioral suites use the full harness API"
)]
mod common;

use std::io;
use std::time::Duration;

use common::{CrashWindow, HarnessOptions};
use harutal_agent::tools::pipeline::EventSink as _;
use harutal_core::events::{SessionEvent, SessionHeader, TurnEndReason};
use harutal_core::ids::TurnId;
use harutal_store::jsonl::JsonlLog;
use jiff::Timestamp;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_writes_gap_free_events_and_holds_crash_window() -> common::HarnessResult<()> {
    let environment = common::HarnessEnvironment::new(HarnessOptions::default()).await?;
    let log = JsonlLog::for_session(&environment.session_dir);
    log.create(&SessionHeader::new(
        environment.session_id,
        Timestamp::now(),
        environment.workspace.clone(),
        "0.0.0",
    ))?;
    let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0));
    environment
        .sink
        .append_batch(&[SessionEvent::TurnStart { turn_id }])?;

    let barrier = environment.sink.barrier();
    barrier.arm(CrashWindow::BeforeTurnEnd);
    let sink = std::sync::Arc::clone(&environment.sink);
    let append = std::thread::spawn(move || {
        sink.append_batch(&[SessionEvent::TurnEnd {
            turn_id,
            reason: TurnEndReason::Complete,
        }])
    });
    let wait = tokio::task::spawn_blocking({
        let barrier = std::sync::Arc::clone(&barrier);
        move || barrier.wait_armed()
    });
    tokio::time::timeout(Duration::from_secs(5), wait).await??;
    assert_eq!(log.read_valid_prefix()?.events.len(), 1);
    barrier.release();
    let seqs = append.join().map_err(|error| {
        io::Error::other(format!("crash-barrier append thread panicked: {error:?}"))
    })??;
    assert_eq!(seqs.len(), 1);
    let events = log.read_valid_prefix()?.events;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].seq.0, 0);
    assert_eq!(events[1].seq.0, 1);
    assert!(matches!(
        events[1].event,
        SessionEvent::TurnEnd {
            reason: TurnEndReason::Complete,
            ..
        }
    ));
    environment.runtime.close().await;
    Ok(())
}

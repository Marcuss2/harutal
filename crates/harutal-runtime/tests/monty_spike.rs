//! Executable Wave 0 spikes for persistent Monty workers and Linux process groups.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use monty_pool::{Checkout, Pool, PoolConfig, ReplConfig, ResumeValue, TurnEvent, on_print_sync};
use monty_types::MontyObject;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;

#[expect(
    clippy::unwrap_used,
    reason = "Wave 0 test driver requires the scripted Monty call sequence"
)]
async fn finish_gather(session: &mut Checkout, mut event: TurnEvent) -> MontyObject {
    let mut no_print = on_print_sync(|_, _| {});
    let mut arguments = BTreeMap::new();
    loop {
        event = match event {
            TurnEvent::FunctionCall { call_id, args, .. } => {
                let argument = i64::try_from(args.arg(0).unwrap()).unwrap();
                arguments.insert(call_id, argument);
                session
                    .resume(ResumeValue::Future, &mut no_print)
                    .await
                    .unwrap()
            }
            TurnEvent::ResolveFutures {
                pending_call_ids, ..
            } => {
                let results = pending_call_ids
                    .into_iter()
                    .map(|id| {
                        let value = arguments.get(&id).copied().unwrap() * 10;
                        (id, ResumeValue::Return(MontyObject::int(value)))
                    })
                    .collect();
                session
                    .resume_futures(results, &mut no_print)
                    .await
                    .unwrap()
            }
            TurnEvent::Complete(value) => return value,
            other => panic!("unexpected Monty event: {other:?}"),
        };
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_worker_preserves_state_and_drives_async_calls_in_order() {
    let mut config = PoolConfig::subprocess(env!("CARGO_BIN_EXE_harutal-monty-worker"));
    config.min_processes = 1;
    config.max_processes = 1;
    config.request_timeout = Some(Duration::from_secs(20));
    let pool = Pool::new(config).await.unwrap();
    let mut session = pool.checkout(&ReplConfig::default()).await.unwrap();
    if let Some(pid) = session.pid() {
        let environment = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
        assert!(!String::from_utf8_lossy(&environment).contains("HARUTAL_TEST_SECRET"));
    }
    let mut no_print = on_print_sync(|_, _| {});

    let result = session
        .feed("x = 41", vec![], vec![], false, &mut no_print)
        .await
        .unwrap();
    let TurnEvent::Complete(value) = result else {
        panic!("persistent assignment did not complete")
    };
    assert_eq!(value, MontyObject::none());
    let result = session
        .feed("x + 1", vec![], vec![], false, &mut no_print)
        .await
        .unwrap();
    let TurnEvent::Complete(value) = result else {
        panic!("persistent expression did not complete")
    };
    assert_eq!(value, MontyObject::int(42));

    let inputs = vec![("demo".to_owned(), MontyObject::async_function("demo", None))];
    let result = session
        .feed("await demo(x=1)", inputs, vec![], false, &mut no_print)
        .await
        .unwrap();
    let TurnEvent::FunctionCall { call_id, args, .. } = result else {
        panic!("await did not suspend for the host")
    };
    assert_eq!(i64::try_from(args.kwarg("x").unwrap()).unwrap(), 1);
    let result = session
        .resume_futures(
            vec![(call_id, ResumeValue::Return(MontyObject::int(2)))],
            &mut no_print,
        )
        .await
        .unwrap();
    let TurnEvent::Complete(value) = result else {
        panic!("direct async result did not complete")
    };
    assert_eq!(value, MontyObject::int(2));

    let inputs = vec![("f".to_owned(), MontyObject::async_function("f", None))];
    let code = "import asyncio\nawait asyncio.gather(*[f(i) for i in range(3)])";
    let event = session
        .feed(code, inputs, vec![], false, &mut no_print)
        .await
        .unwrap();
    let result = finish_gather(&mut session, event).await;
    assert_eq!(
        result,
        MontyObject::list([
            MontyObject::int(0),
            MontyObject::int(10),
            MontyObject::int(20)
        ])
    );
    session.finish().await.unwrap();
    pool.close().await;
}

struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            assert_eq!(
                killpg(pid, Signal::SIGKILL),
                Ok(()),
                "test process-group cleanup must succeed"
            );
        }
    }
}

#[tokio::test]
async fn process_group_stop_kills_grandchildren_without_orphans() {
    let mut child = Command::new("/bin/bash")
        .args(["--noprofile", "--norc", "-c", "sleep 60 & echo $!; wait"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let group = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
    let mut guard = ProcessGroup(Some(group));
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let grandchild = Pid::from_raw(line.parse::<i32>().unwrap());

    killpg(group, Signal::SIGTERM).unwrap();
    if tokio::time::timeout(Duration::from_millis(250), child.wait())
        .await
        .is_err()
    {
        killpg(group, Signal::SIGKILL).unwrap();
        child.wait().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(kill(grandchild, None), Err(nix::errno::Errno::ESRCH));
    guard.disarm();
}

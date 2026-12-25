//! Empty-environment Monty protocol worker owned by Harutal.
//!
//! `monty-pool` launches this executable with the single `subprocess` argument.

use std::{
    env,
    io::{self, Write as _},
    panic,
    process::ExitCode,
    thread,
};

use monty_proto::{
    FrameError, FrameReader, pb,
    worker::{
        EventSink, HandleOutcome, SessionBudget, Worker, fatal_error_event, protocol_violation,
    },
    write_frame,
};
use monty_types::memory_limit_with_headroom;

const EX_PROTOCOL: u8 = 76;
const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

#[global_allocator]
static ALLOCATOR: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

fn diagnostic(arguments: std::fmt::Arguments<'_>) {
    drop(writeln!(io::stderr().lock(), "{arguments}"));
}

fn apply_budget(budget: SessionBudget) {
    let limit = memory_limit_with_headroom(budget.max_memory, budget.type_check);
    #[expect(
        clippy::expect_used,
        reason = "this binary installs LimitedAllocator as its global allocator"
    )]
    monty_alloc::set_hard_limit(limit)
        .expect("Harutal Monty worker must use its limited allocator");
}

struct StdoutSink;

impl EventSink for StdoutSink {
    fn send(&mut self, event: &pb::WorkerEvent) -> Result<(), FrameError> {
        write_frame(&mut io::stdout().lock(), event)
    }

    fn session_opened(&mut self, budget: SessionBudget) {
        apply_budget(budget);
    }
}

fn fatal(worker: &Worker, sink: &mut impl EventSink, message: &str) {
    diagnostic(format_args!("Monty worker fatal error: {message}"));
    drop(sink.send(&worker.fatal_event(message)));
}

fn install_panic_hook() {
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        drop(write_frame(
            &mut io::stdout().lock(),
            &fatal_error_event(&format!("worker panicked: {info}")),
        ));
        default_hook(info);
    }));
}

fn warm_up(worker: &mut Worker, failed: &mut bool) {
    if let Err(error) = worker.warm_up()
        && !*failed
    {
        *failed = true;
        diagnostic(format_args!(
            "warning: Monty type-checker warm-up failed: {error}"
        ));
    }
}

fn serve() -> ExitCode {
    install_panic_hook();
    let mut reader = FrameReader::new(io::stdin().lock());
    let mut worker = Worker::default();
    let mut sink = StdoutSink;
    apply_budget(worker.session_budget());
    let mut warm_up_failed = false;
    warm_up(&mut worker, &mut warm_up_failed);

    loop {
        match reader.read::<pb::ClientRequest>() {
            Ok(Some(request)) => {
                let outcome = worker.handle(request, &mut sink);
                apply_budget(worker.session_budget());
                match outcome {
                    Ok(HandleOutcome::Continue) => warm_up(&mut worker, &mut warm_up_failed),
                    Ok(HandleOutcome::Shutdown) => return ExitCode::SUCCESS,
                    Ok(HandleOutcome::Fatal) => return ExitCode::from(4),
                    Err(FrameError::FrameTooLarge { len, max }) => {
                        fatal(
                            &worker,
                            &mut sink,
                            &format!(
                                "response frame of {len} bytes exceeds maximum of {max} bytes"
                            ),
                        );
                        return ExitCode::from(EX_PROTOCOL);
                    }
                    Err(_) => return ExitCode::from(3),
                }
            }
            Ok(None) => return ExitCode::SUCCESS,
            Err(FrameError::Decode(error)) => {
                if sink
                    .send(&protocol_violation(&format!("malformed request: {error}")))
                    .is_err()
                {
                    return ExitCode::from(3);
                }
            }
            Err(error) => {
                fatal(
                    &worker,
                    &mut sink,
                    &format!("malformed request frame: {error}"),
                );
                return ExitCode::from(EX_PROTOCOL);
            }
        }
    }
}

fn main() -> ExitCode {
    if env::args_os().len() != 2
        || env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("subprocess"))
    {
        diagnostic(format_args!("usage: harutal-monty-worker subprocess"));
        return ExitCode::FAILURE;
    }
    let Ok(thread) = thread::Builder::new()
        .name("harutal-monty-worker".to_owned())
        .stack_size(WORKER_STACK_SIZE)
        .spawn(serve)
    else {
        diagnostic(format_args!("failed to spawn the Monty worker thread"));
        return ExitCode::FAILURE;
    };
    thread.join().unwrap_or_else(|_| ExitCode::from(101))
}

//! Binary entrypoint for `harutal-cli`.

use std::io::{self, Write as _};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let args = match harutal_cli::parse_args(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            let _ignored = writeln!(stderr, "error: {error}\n\n{}", harutal_cli::HELP_TEXT);
            return ExitCode::from(2);
        }
    };
    if args.help {
        let _ignored = write!(stdout, "{}", harutal_cli::HELP_TEXT);
        return ExitCode::SUCCESS;
    }
    if args.version {
        let _ignored = writeln!(stdout, "harutal-cli {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.list_models || args.export.is_some() {
        return harutal_cli::run_cli(&args, String::new(), &mut stdout, &mut stderr).await;
    }
    let mut stdin = io::stdin().lock();
    let prompt = match harutal_cli::resolve_prompt(&args, &mut stdin) {
        Ok(text) if !text.trim().is_empty() => text,
        Ok(_) => {
            let _ignored = writeln!(stderr, "error: prompt must not be empty");
            return ExitCode::from(2);
        }
        Err(error) => {
            let _ignored = writeln!(stderr, "error: failed to read prompt: {error}");
            return ExitCode::FAILURE;
        }
    };
    drop(stdin);
    harutal_cli::run_cli(&args, prompt, &mut stdout, &mut stderr).await
}

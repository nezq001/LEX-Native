#![windows_subsystem = "windows"]
#![forbid(unsafe_code)]

use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    if std::env::args_os().skip(1).eq(["--shutdown"]) {
        return if lex_app::desktop::request_shutdown().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    match lex_app::desktop::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            lex_app::desktop::show_error(&error.to_string());
            ExitCode::FAILURE
        }
    }
}

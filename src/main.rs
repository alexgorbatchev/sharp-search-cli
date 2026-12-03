use std::io::{self, Write};
use std::process::ExitCode;

use cli_command_kit::Mode;

#[tokio::main]
async fn main() -> ExitCode {
    let mode = Mode::from_env();
    let mut stdout = io::stdout();
    match sharp_search_cli::cli::run(std::env::args_os(), mode, &mut stdout).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "{}", err.format_for_mode(mode));
            ExitCode::FAILURE
        }
    }
}

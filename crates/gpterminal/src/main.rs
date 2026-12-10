use std::process::ExitCode;

fn main() -> ExitCode {
    gpterminal::app::run(std::env::args_os().collect())
}

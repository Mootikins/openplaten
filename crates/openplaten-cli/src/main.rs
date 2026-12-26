//! `platen-cli` — Headless CLI for `OpenPlaten` Hub (`platen-hub`).

fn main() -> std::process::ExitCode {
    openplaten_cli::run_from_args(std::env::args_os())
}

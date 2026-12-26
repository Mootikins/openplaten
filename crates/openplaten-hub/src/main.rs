//! Standalone `platen-hub` entrypoint (zero-GUI daemon for headless Linux servers and CLI use).

fn main() -> Result<(), Box<dyn std::error::Error>> {
    openplaten_hub::runner::run_cli().map_err(Into::into)
}

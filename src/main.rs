use anyhow::{Result, bail};
use std::process::ExitCode;

fn main() -> Result<ExitCode> {
    match std::env::args().nth(1).as_deref() {
        Some("exec-tool") => {
            soryu::tools::worker()?;
            Ok(ExitCode::SUCCESS)
        }
        Some("harbor") => tokio::runtime::Runtime::new()?.block_on(soryu::harbor::run()),
        _ => bail!("expected exec-tool or harbor"),
    }
}

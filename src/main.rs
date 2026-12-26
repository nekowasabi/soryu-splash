use std::{env, process::ExitCode};

fn start() -> anyhow::Result<u8> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("soryu {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        Some("--help" | "-h") => {
            println!("{}", soryu::cli::HELP);
            return Ok(0);
        }
        Some("exec-tool") => {
            soryu::tools::worker()?;
            return Ok(0);
        }
        Some("harbor") => return tokio::runtime::Runtime::new()?.block_on(soryu::harbor::run()),
        _ => {}
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(soryu::cli::run(args))
}
fn main() -> ExitCode {
    match start() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("soryu: {error:#}");
            ExitCode::FAILURE
        }
    }
}

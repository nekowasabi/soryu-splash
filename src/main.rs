use anyhow::{Result, bail};
fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("exec-tool") {
        return soryu::tools::worker();
    }
    bail!("expected exec-tool")
}

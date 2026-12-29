use std::io::Write as _;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_soryu");

#[test]
fn worker_reports_path_and_cause_for_a_missing_read() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let missing = tmp.path().join("missing.txt");
    let request = serde_json::json!({
        "name": "read",
        "arguments": { "path": missing.display().to_string() }
    })
    .to_string();
    let mut child = Command::new(BIN)
        .arg("exec-tool")
        .env("SORYU_BOXED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(request.as_bytes())?;
    drop(child.stdin.take());
    let output = child.wait_with_output()?;
    let parsed: soryu::tools::ToolOutput = serde_json::from_slice(&output.stdout)?;
    assert_eq!(parsed.code, 1);
    assert!(
        parsed.stderr.contains(&missing.display().to_string()),
        "{}",
        parsed.stderr
    );
    assert!(parsed.stderr.contains("No such file"), "{}", parsed.stderr);
    Ok(())
}

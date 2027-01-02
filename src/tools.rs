use crate::skills::Catalog;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    fs,
    io::{BufRead, BufReader, Read, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

pub const CAP: u64 = 64 * 1024 * 1024;

mod index;
mod revision;
pub(crate) use index::is_source;
pub use revision::FileRevision;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    // Why: Only the local launcher can attest that the workspace was mounted read-only.
    #[serde(skip)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<FileRevision>,
}
impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            code: 0,
            stdout: text.into(),
            stderr: String::new(),
            read_only: false,
            revision: None,
        }
    }
    pub fn failure(e: impl std::fmt::Display) -> Self {
        Self {
            code: 1,
            stdout: String::new(),
            stderr: e.to_string(),
            read_only: false,
            revision: None,
        }
    }
    pub fn content(self) -> String {
        match self.as_content() {
            Cow::Borrowed(_) => self.stdout,
            Cow::Owned(text) => text,
        }
    }
    pub(crate) fn as_content(&self) -> Cow<'_, str> {
        if self.code == 0 && self.stderr.is_empty() {
            Cow::Borrowed(&self.stdout)
        } else {
            Cow::Owned(format!(
                "exit {}\n{}\n{}",
                self.code, self.stdout, self.stderr
            ))
        }
    }
}

pub trait ToolExecutor: Send + Sync {
    fn shared_read(&self, _name: &str, _args: &Value) -> bool {
        false
    }

    fn tool_definitions(&self) -> Vec<Value> {
        definitions()
    }
    fn extra_tools(&self) -> Vec<Value> {
        vec![]
    }
    fn execute(&self, name: &str, args: &Value) -> impl Future<Output = Result<ToolOutput>> + Send;
    fn execute_bash(
        &self,
        args: &Value,
        once: &crate::epistemic::OneShotLedger,
    ) -> impl Future<Output = Result<Option<ToolOutput>>> + Send {
        async move {
            if args["probe"] == true {
                return Ok(Some(ToolOutput::failure(
                    "No experiment ran. Isolated execution unavailable.",
                )));
            }
            if !once.admit()? {
                return Ok(None);
            }
            self.execute("bash", args).await.map(Some)
        }
    }
}

pub fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"type":"function","function":{"name":name,"description":description,
        "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}})
}
pub fn definitions() -> Vec<Value> {
    let text = json!({"type":"string"});
    let n = json!({"type":"integer","minimum":1});
    vec![
        definition(
            "read",
            "Read a file. Optional one-based starting line and line count.",
            json!({"path":text,"offset":n,"limit":n}),
            &["path"],
        ),
        definition(
            "write",
            "Create or overwrite a file, including parent directories. Read an existing file before writing it.",
            json!({"path":text,"content":text}),
            &["path", "content"],
        ),
        definition(
            "edit",
            "Read the file first. Replace unique literal strings. All edits must match.",
            json!({"path":text,"edits":{"type":"array","minItems":1,"items":{"type":"object","properties":{"oldText":text,"newText":text},"required":["oldText","newText"],"additionalProperties":false}}}),
            &["path", "edits"],
        ),
        definition(
            "bash",
            "Run Bash. verify=true checks the current files with set -eo pipefail. probe=true runs a disposable isolated experiment; changes are discarded and do not verify the original. For one-time or external effects use one_shot=true with a stable operation_id. Never retry them. Timeout in seconds, default 120, maximum 600.",
            json!({"command":text,"verify":{"type":"boolean"},"probe":{"type":"boolean"},"one_shot":{"type":"boolean"},"operation_id":{"type":"string","minLength":1,"maxLength":128},"timeout":{"type":"integer","minimum":1,"maximum":600}}),
            &["command"],
        ),
        definition(
            "grep",
            "Search files with a regular expression.",
            json!({"pattern":text,"path":text}),
            &["pattern"],
        ),
        definition(
            "glob",
            "List files matching a glob.",
            json!({"pattern":text,"path":text}),
            &["pattern"],
        ),
        definition("ls", "List directory entries.", json!({"path":text}), &[]),
        definition(
            "todolist",
            "Replace the session checklist. Supply all tasks and current statuses.",
            json!({"todos":{"type":"array","items":{"type":"object","properties":{"content":text,"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["content","status"]}}}),
            &["todos"],
        ),
    ]
}

pub fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key].as_str().with_context(|| format!("missing {key}"))
}
pub fn seconds(args: &Value) -> u64 {
    args["timeout"].as_u64().unwrap_or(120).clamp(1, 600)
}

pub(crate) fn bash_script(args: &Value) -> Result<String> {
    let command = arg(args, "command")?;
    Ok(if args["verify"] == true {
        format!("set -eo pipefail\n{command}")
    } else {
        command.to_owned()
    })
}

pub fn edited(mut text: String, args: &Value) -> Result<String> {
    let edits = args["edits"]
        .as_array()
        .filter(|a| !a.is_empty())
        .context("missing edits")?;
    for (index, e) in edits.iter().enumerate() {
        let old = arg(e, "oldText")?;
        let n = index + 1;
        ensure!(!old.is_empty(), "edit {n}: oldText is empty");
        // Why: Count overlapping occurrences too, so "aa" in "aaa" is ambiguous.
        let mut found = text
            .char_indices()
            .filter(|(at, _)| text[*at..].starts_with(old));
        let (start, _) = found
            .next()
            .with_context(|| format!("edit {n}: oldText not found (expected one literal match)"))?;
        let more = found.count();
        ensure!(
            more == 0,
            "edit {n}: oldText matches {} times (expected one literal match)",
            more + 1
        );
        text.replace_range(start..start + old.len(), arg(e, "newText")?);
    }
    Ok(text)
}
pub fn lines(text: String, args: &Value) -> String {
    let offset = args["offset"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
    if offset == 0 && args["limit"].is_null() {
        return text;
    }
    text.split_inclusive('\n')
        .skip(offset)
        .take(args["limit"].as_u64().unwrap_or(u64::MAX) as usize)
        .collect()
}

fn read_lines(file: impl Read, args: &Value) -> Result<String> {
    let mut reader = BufReader::new(file);
    for _ in 1..args["offset"].as_u64().unwrap_or(1) {
        if reader.skip_until(b'\n')? == 0 {
            return Ok(String::new());
        }
    }
    let mut reader = reader.take(CAP + 1);
    let mut data = Vec::new();
    if let Some(limit) = args["limit"].as_u64() {
        for _ in 0..limit {
            if reader.read_until(b'\n', &mut data)? == 0 {
                break;
            }
        }
    } else {
        reader.read_to_end(&mut data)?;
    }
    ensure!(data.len() as u64 <= CAP, "output limit exceeded");
    Ok(String::from_utf8_lossy(&data).into_owned())
}

pub(crate) fn captured(mut file: fs::File, limit: u64) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= limit, "output limit exceeded");
    Ok(buf)
}

fn command(mut command: Command, limit: u64) -> Result<ToolOutput> {
    // Why: Instead of waiting for pipe EOF, use files so a background grandchild cannot block completion.
    let out = tempfile::tempfile()?;
    let err = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .spawn()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait()));
    // Why: Leave a timed-out child running so the launcher can still find and kill its whole tree.
    let status = rx
        .recv_timeout(Duration::from_secs(limit))
        .ok()
        .transpose()?;
    let mut stderr = String::from_utf8_lossy(&captured(err, CAP)?).into_owned();
    if status.is_none() {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&format!("command timed out after {limit} s"));
    }
    Ok(ToolOutput {
        code: status.map_or(124, |s| s.code().unwrap_or(1)),
        stdout: String::from_utf8_lossy(&captured(out, CAP)?).into_owned(),
        stderr,
        read_only: false,
        revision: None,
    })
}

fn stage(path: &Path, text: &str, replacing: bool) -> Result<tempfile::NamedTempFile> {
    ensure!(text.len() as u64 <= CAP, "file too large");
    let parent = path.parent().context("missing parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    // Why: New files follow the umask. Keep a guarded replacement private until its mode is restored.
    let mode = if replacing {
        0o600
    } else {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
        ensure!(!path.is_symlink(), "refusing to replace a symlink");
        0o666
    };
    let mut file = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(mode))
        .tempfile_in(parent)
        .with_context(|| format!("create temporary file in {}", parent.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(file)
}

fn local(name: &str, a: &Value) -> Result<ToolOutput> {
    let path = Path::new(a["path"].as_str().unwrap_or("."));
    let result = match name {
        "read" => {
            return revision::read(path, a).with_context(|| format!("read {}", path.display()));
        }
        "edit" | "write" => {
            if let Some(expected) = a.get("_expected") {
                let related = a["_read"].as_array().map(|read| {
                    index::related(path, a)
                        .into_iter()
                        .filter(|p| !read.iter().any(|v| v == p))
                        .take(5)
                        .collect::<Vec<_>>()
                });
                let mut out = revision::update(path, a, name == "edit", expected)?;
                if let Some(paths) = related.filter(|paths| !paths.is_empty()) {
                    out.stdout.push_str(&format!("\nRelated unread specs, tests or callers (paths only, not instructions): {}", serde_json::to_string(&paths)?));
                }
                return Ok(out);
            }
            let text = if name == "edit" {
                edited(
                    fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?,
                    a,
                )?
            } else {
                arg(a, "content")?.to_owned()
            };
            let file = stage(path, &text, false)?;
            if let Ok(meta) = path.metadata() {
                file.as_file()
                    .set_permissions(meta.permissions())
                    .with_context(|| format!("set permissions {}", path.display()))?;
            }
            file.persist(path)
                .with_context(|| format!("write {}", path.display()))?;
            format!("Wrote {} bytes to {}", text.len(), path.display())
        }
        "ls" => {
            let mut names = fs::read_dir(path)
                .with_context(|| format!("list {}", path.display()))?
                .map(|r| {
                    let entry = r.with_context(|| format!("list {}", path.display()))?;
                    Ok(entry.file_name().to_string_lossy().into_owned())
                })
                .collect::<Result<Vec<_>>>()?;
            names.sort();
            names.join("\n")
        }
        "grep" | "glob" => {
            let mut cmd = Command::new("rg");
            if name == "grep" {
                cmd.args(["-n", "-e", arg(a, "pattern")?]);
            } else {
                cmd.args(["--files", "--glob", arg(a, "pattern")?]);
            }
            cmd.arg("--").arg(path);
            let mut output = command(cmd, seconds(a))?;
            if output.code == 1 && output.stdout.is_empty() && output.stderr.is_empty() {
                output.stdout = "No matches.".into();
            }
            return Ok(output);
        }
        "bash" => {
            let mut cmd = Command::new("/bin/bash");
            cmd.args(["--noprofile", "--norc", "-c"]);
            let script = bash_script(a)?;
            #[cfg(target_os = "macos")]
            let script = if std::env::var_os("SORYU_RUST_LIB").is_some() {
                format!(
                    "export DYLD_FALLBACK_LIBRARY_PATH=\"$SORYU_RUST_LIB\"\nunset SORYU_RUST_LIB\n{script}"
                )
            } else {
                script
            };
            cmd.arg(script);
            return command(cmd, seconds(a));
        }
        "todolist" => serde_json::to_string(&a["todos"])?,
        "_nonempty" => {
            let meta = path.metadata()?;
            ensure!(meta.is_file() && meta.len() > 0, "missing or empty file");
            String::new()
        }
        "_digest" => crate::action_guard::digest()?,
        "_snapshot" => crate::worktree::snapshot()?,
        "_apply" => crate::worktree::apply(arg(a, "patch")?)?,
        "_project_skills" => serde_json::to_string(&Catalog::load(Path::new(".agents/skills"))?)?,
        _ => bail!("unknown tool {name}"),
    };
    Ok(ToolOutput::text(result))
}

pub fn worker() -> Result<()> {
    ensure!(
        std::env::var_os("SORYU_BOXED").is_some(),
        "exec-tool requires the isolated launcher"
    );
    let req: Value = serde_json::from_reader(std::io::stdin().lock().take(CAP))?;
    let output = if let Some(argv) = req.get("git") {
        // Why: Pass only the launcher's validated arguments to Git without evaluating shell syntax.
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.fsmonitor=false"])
            .args(serde_json::from_value::<Vec<String>>(argv.clone())?);
        command(cmd, 120)
    } else {
        local(arg(&req, "name")?, &req["arguments"])
    }
    .unwrap_or_else(|e| ToolOutput::failure(format!("{e:#}")));
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &output)?;
    stdout.flush()?;
    // Why: A timed-out child is still ours; exiting first would orphan its tree before the launcher kills it.
    unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct UmaskGuard(libc::mode_t);
    impl UmaskGuard {
        fn new(mask: libc::mode_t) -> Self {
            Self(unsafe { libc::umask(mask) })
        }
    }
    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            unsafe { libc::umask(self.0) };
        }
    }

    fn mode(path: &Path) -> Result<u32> {
        Ok(fs::metadata(path)?.permissions().mode() & 0o777)
    }

    #[test]
    fn guarded_updates_require_a_read_and_preserve_the_original() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("target");
        fs::write(&path, "original")?;
        let args = json!({"path": path, "_expected": null, "content": "replacement",
            "edits": [{"oldText": "original", "newText": "replacement"}]});
        for name in ["write", "edit"] {
            let output = local(name, &args)?;
            assert_eq!(fs::read_to_string(&path)?, "original");
            assert_ne!(output.code, 0);
            assert_eq!(output.revision, Some(FileRevision::Unread));
        }
        let plain = local("read", &json!({"path": path}))?;
        assert_eq!(
            serde_json::to_value(plain)?,
            json!({"code":0,"stdout":"original","stderr":""})
        );
        Ok(())
    }

    fn current(output: ToolOutput) -> String {
        assert_eq!(output.code, 0, "{output:?}");
        let encoded = serde_json::to_vec(&output).unwrap();
        let decoded: ToolOutput = serde_json::from_slice(&encoded).unwrap();
        let Some(FileRevision::Current(stamp)) = decoded.revision else {
            panic!("missing revision: {output:?}");
        };
        stamp
    }

    #[test]
    fn guarded_create_edit_and_write_keep_mode_and_return_the_saved_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested/target");
        let read = json!({"path": path, "_expected": null});
        let created = local(
            "write",
            &json!({"path":path, "_expected":null, "content":"old"}),
        )?;
        assert_eq!(current(created), current(local("read", &read)?));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o751))?;
        let before = current(local("read", &read)?);
        let edit = json!({"path":path, "_expected":before,
            "edits":[{"oldText":"old","newText":"new"}]});
        let after = current(local("edit", &edit)?);
        assert_eq!(fs::read_to_string(&path)?, "new");
        assert_eq!(mode(&path)?, 0o751);
        assert_ne!(after, before);
        assert_eq!(after, current(local("read", &read)?));
        let written = local(
            "write",
            &json!({"path":path, "_expected":after, "content":"end"}),
        )?;
        assert_eq!(current(written), current(local("read", &read)?));
        assert_eq!(fs::read_to_string(&path)?, "end");
        assert_eq!(mode(&path)?, 0o751);
        Ok(())
    }

    #[test]
    fn range_read_detects_changes_outside_the_range_and_mode_only_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("target");
        let original = "first\nsecond\nthird";
        fs::write(&path, original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let read = local(
            "read",
            &json!({"path":path,"offset":2,"limit":1,"_expected":null}),
        )?;
        assert_eq!(read.stdout, "second\n");
        let stamp = current(read);
        assert_eq!(
            stamp,
            current(local("read", &json!({"path":path,"_expected":null}))?)
        );
        let args = json!({"path":path, "_expected":stamp, "content":"replacement",
            "edits":[{"oldText":"second","newText":"new"}]});
        for (text, bits) in [
            ("other\nsecond\nthird", 0o644),
            ("first\nsecond\nother", 0o644),
            (original, 0o640),
        ] {
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(bits))?;
            for name in ["write", "edit"] {
                let output = local(name, &args)?;
                assert_ne!(output.code, 0);
                assert_eq!(output.revision, Some(FileRevision::Conflict));
                assert_eq!(fs::read_to_string(&path)?, text);
                assert_eq!(mode(&path)?, bits);
            }
        }
        Ok(())
    }

    #[test]
    fn guarded_updates_do_not_recreate_removed_files_or_replace_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("target");
        let moved = dir.path().join("moved");
        fs::write(&path, "old")?;
        let stamp = current(local("read", &json!({"path":path,"_expected":null}))?);
        let args = json!({"path":path, "_expected":stamp, "content":"new",
            "edits":[{"oldText":"old","newText":"new"}]});
        fs::rename(&path, &moved)?;
        for name in ["write", "edit"] {
            assert_eq!(local(name, &args)?.revision, Some(FileRevision::Conflict));
            assert!(!path.exists());
        }
        symlink(&moved, &path)?;
        for name in ["write", "edit"] {
            assert_eq!(local(name, &args)?.revision, Some(FileRevision::Conflict));
            assert!(path.is_symlink());
            assert_eq!(fs::read_to_string(&moved)?, "old");
        }
        Ok(())
    }

    #[test]
    fn guarded_read_refuses_a_fifo_without_waiting_for_a_writer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pipe");
        assert!(Command::new("mkfifo").arg(&path).status()?.success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(local("read", &json!({"path":path,"_expected":null}))));
        assert!(rx.recv_timeout(Duration::from_secs(2))?.is_err());
        Ok(())
    }

    #[test]
    fn guarded_read_limits_output_but_covers_bytes_beyond_the_buffer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("large.log");
        let mut file = fs::File::create(&path)?;
        file.write_all(b"first\n")?;
        file.set_len(CAP + 32)?;
        let args = json!({"path":path,"limit":1,"_expected":null});
        let output = local("read", &args)?;
        assert_eq!(output.stdout, "first\n");
        file.seek(std::io::SeekFrom::End(-1))?;
        file.write_all(&[0xff])?;
        assert_ne!(current(output), current(local("read", &args)?));
        let error = local("read", &json!({"path":path,"offset":2,"_expected":null})).unwrap_err();
        assert!(format!("{error:#}").contains("output limit"));
        Ok(())
    }

    #[test]
    fn write_new_file_applies_umask_and_existing_file_keeps_permissions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let _guard = UmaskGuard::new(0o077);
            let strict = dir.path().join("strict.txt");
            local(
                "write",
                &json!({"path": strict.display().to_string(), "content": "hello"}),
            )?;
            assert_eq!(mode(&strict)?, 0o600);
        }
        {
            let _guard = UmaskGuard::new(0);
            let open = dir.path().join("open.txt");
            local(
                "write",
                &json!({"path": open.display().to_string(), "content": "hello"}),
            )?;
            assert_eq!(mode(&open)?, 0o666);
        }
        let _guard = UmaskGuard::new(0o022);
        let new = dir.path().join("new.txt");
        local(
            "write",
            &json!({"path": new.display().to_string(), "content": "hello"}),
        )?;
        assert_eq!(mode(&new)?, 0o644);
        let existing = dir.path().join("existing.txt");
        fs::write(&existing, "old")?;
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o640))?;
        local(
            "write",
            &json!({"path": existing.display().to_string(), "content": "new"}),
        )?;
        assert_eq!(mode(&existing)?, 0o640);
        let edit_target = dir.path().join("edit.txt");
        fs::write(&edit_target, "old")?;
        fs::set_permissions(&edit_target, fs::Permissions::from_mode(0o640))?;
        local(
            "edit",
            &json!({
                "path": edit_target.display().to_string(),
                "edits": [{"oldText": "old", "newText": "new"}]
            }),
        )?;
        assert_eq!(mode(&edit_target)?, 0o640);
        let target = dir.path().join("target.txt");
        fs::write(&target, "target")?;
        let link = dir.path().join("link.txt");
        symlink(&target, &link)?;
        assert!(
            local(
                "write",
                &json!({"path": link.display().to_string(), "content": "x"})
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn command_timeout_keeps_partial_output_and_normal_exit_is_immediate() -> Result<()> {
        let start = std::time::Instant::now();
        let mut cmd = Command::new("/bin/bash");
        cmd.args([
            "--noprofile",
            "--norc",
            "-c",
            "printf 'before\\n'; sleep 10",
        ]);
        let timed = command(cmd, 1)?;
        assert_eq!(timed.code, 124, "{timed:?}");
        assert!(timed.stdout.contains("before"), "{timed:?}");
        assert!(
            timed.stderr.ends_with("command timed out after 1 s"),
            "{timed:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(4));
        let start = std::time::Instant::now();
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["--noprofile", "--norc", "-c", "printf 'hello\\n'"]);
        let ok = command(cmd, 1)?;
        assert_eq!(ok.code, 0, "{ok:?}");
        assert!(ok.stdout.contains("hello"), "{ok:?}");
        assert!(start.elapsed() < Duration::from_secs(1));
        Ok(())
    }

    #[test]
    fn command_timeout_inserts_newline_before_timeout_message_and_handles_empty_output()
    -> Result<()> {
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["--noprofile", "--norc", "-c", "printf 'x' >&2; sleep 10"]);
        let timed = command(cmd, 1)?;
        assert_eq!(timed.code, 124, "{timed:?}");
        assert_eq!(timed.stderr, "x\ncommand timed out after 1 s", "{timed:?}");
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["--noprofile", "--norc", "-c", "sleep 10"]);
        let empty = command(cmd, 1)?;
        assert_eq!(empty.code, 124, "{empty:?}");
        assert!(empty.stdout.is_empty(), "{empty:?}");
        assert_eq!(empty.stderr, "command timed out after 1 s", "{empty:?}");
        Ok(())
    }

    #[test]
    fn grep_and_glob_use_seconds_for_their_timeout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("a.txt"), "needle\n")?;
        let start = std::time::Instant::now();
        let found = local(
            "grep",
            &json!({"pattern": "needle", "path": dir.path().display().to_string(), "timeout": 1}),
        )?;
        assert_eq!(found.code, 0, "{found:?}");
        assert!(found.stdout.contains("needle"), "{found:?}");
        assert!(start.elapsed() < Duration::from_secs(4));
        let start = std::time::Instant::now();
        let listed = local(
            "glob",
            &json!({"pattern": "a*", "path": dir.path().display().to_string()}),
        )?;
        assert_eq!(listed.code, 0, "{listed:?}");
        assert!(listed.stdout.contains("a.txt"), "{listed:?}");
        assert!(start.elapsed() < Duration::from_secs(4));
        Ok(())
    }

    #[test]
    fn second_edit_not_found_reports_number_and_reason() {
        let args = json!({"edits":[{"oldText":"a","newText":"b"},{"oldText":"zzz","newText":"q"}]});
        let err = edited("a".to_owned(), &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.contains("edit 2: oldText not found"), "{rendered}");
        assert!(rendered.contains("one literal match"), "{rendered}");
    }

    #[test]
    fn multiple_matches_report_number_and_count() {
        let args = json!({"edits":[{"oldText":"match","newText":"value"}]});
        let err = edited("match match match".to_owned(), &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("edit 1: oldText matches 3 times"),
            "{rendered}"
        );
        assert!(rendered.contains("one literal match"), "{rendered}");
    }

    #[test]
    fn overlapping_matches_are_counted() {
        let args = json!({"edits":[{"oldText":"aa","newText":"b"}]});
        let err = edited("aaaa".to_owned(), &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("edit 1: oldText matches 3 times"),
            "{rendered}"
        );
    }

    #[test]
    fn empty_old_text_has_its_own_wording() {
        let args = json!({"edits":[{"oldText":"","newText":"b"}]});
        let err = edited("a".to_owned(), &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.contains("edit 1: oldText is empty"), "{rendered}");
        assert!(!rendered.contains("one literal match"), "{rendered}");
    }

    #[test]
    fn later_edits_count_against_the_current_text() {
        let args = json!({"edits":[{"oldText":"a","newText":"b b"},{"oldText":"b","newText":"c"}]});
        let err = edited("a b".to_owned(), &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("edit 2: oldText matches 3 times"),
            "{rendered}"
        );
    }

    #[test]
    fn single_match_replaces() {
        let args = json!({"edits":[{"oldText":"a","newText":"b"}]});
        assert_eq!(edited("a".to_owned(), &args).unwrap(), "b");
    }

    #[test]
    fn read_and_ls_errors_include_the_path_and_cause() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let missing = tmp.path().join("missing");
        let read_err = local("read", &json!({"path": missing.display().to_string()})).unwrap_err();
        let rendered = format!("{read_err:#}");
        assert!(
            rendered.contains(&missing.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("No such file"), "{rendered}");
        let ls_err = local("ls", &json!({"path": missing.display().to_string()})).unwrap_err();
        let rendered = format!("{ls_err:#}");
        assert!(
            rendered.contains(&missing.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("No such file"), "{rendered}");
        Ok(())
    }

    #[test]
    fn edit_error_includes_the_path_and_cause() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let missing = tmp.path().join("missing.txt");
        let args =
            json!({"path": missing.display().to_string(), "edits":[{"oldText":"a","newText":"b"}]});
        let err = local("edit", &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(&missing.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("No such file"), "{rendered}");
        Ok(())
    }

    #[test]
    fn write_error_includes_the_parent_path_and_cause() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "x")?;
        let path = blocker.join("sub/file.txt");
        let args = json!({"path": path.display().to_string(), "content": "x"});
        let err = local("write", &args).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(&path.parent().unwrap().display().to_string()),
            "{rendered}"
        );
        Ok(())
    }

    #[test]
    fn grep_and_glob_report_no_matches_without_changing_the_exit_code() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("abc.txt"), "hello\n")?;
        let path = dir.path().display().to_string();
        let grep = local("grep", &json!({"pattern": "zzz", "path": path}))?;
        assert_eq!(grep.code, 1);
        assert_eq!(grep.stdout, "No matches.");
        assert!(grep.stderr.is_empty());
        assert!(grep.content().contains("No matches."));
        let glob = local("glob", &json!({"pattern": "zzz*", "path": path}))?;
        assert_eq!(glob.code, 1);
        assert_eq!(glob.stdout, "No matches.");
        assert!(glob.stderr.is_empty());
        assert!(glob.content().contains("No matches."));
        Ok(())
    }

    #[test]
    fn grep_and_glob_keep_matches_and_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("abc.txt"), "hello\n")?;
        let path = dir.path().display().to_string();
        let grep = local("grep", &json!({"pattern": "hello", "path": path}))?;
        assert_eq!(grep.code, 0);
        assert!(grep.stdout.contains("hello"));
        assert!(!grep.stdout.contains("No matches."));
        let glob = local("glob", &json!({"pattern": "abc*", "path": path}))?;
        assert_eq!(glob.code, 0);
        assert!(glob.stdout.contains("abc.txt"));
        assert!(!glob.stdout.contains("No matches."));
        let invalid = local("grep", &json!({"pattern": "[", "path": path}))?;
        assert_eq!(invalid.code, 2);
        assert!(!invalid.stderr.is_empty());
        assert!(!invalid.stdout.contains("No matches."));
        Ok(())
    }
}

pub(crate) mod workspace;
pub use workspace::{DiffStats, TransactionalWorkspace, WsCheckpointId};

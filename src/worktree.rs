use crate::{
    sandbox::{LocalSandboxExecutor, allowed, queue},
    skills::Catalog,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Seek, Write},
    path::PathBuf,
    process::Command,
};

fn checked(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "git: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

pub(crate) fn snapshot() -> Result<String> {
    // Why: Instead of copying only modified paths, stage the working tree into disposable Git storage to capture additions and deletions too.
    let tmp = tempfile::tempdir()?;
    let objects = tmp.path().join("objects");
    fs::create_dir(&objects)?;
    let original = checked(Command::new("git").args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects",
    ]))?;
    let git = |args: &[&str]| {
        checked(
            Command::new("git")
                .env("GIT_INDEX_FILE", tmp.path().join("index"))
                .env("GIT_OBJECT_DIRECTORY", &objects)
                .env(
                    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                    std::str::from_utf8(&original)?.trim(),
                )
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args),
        )
    };
    git(&["read-tree", "HEAD"])?;
    git(&[
        "add",
        "-A",
        "--",
        ".",
        ":(exclude).worktree",
        ":(exclude).audit",
    ])?;
    let patch = git(&[
        "diff",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--binary",
        "HEAD",
    ])?;
    Ok(STANDARD.encode(patch))
}

pub(crate) fn apply(encoded: &str) -> Result<String> {
    let mut patch = tempfile::tempfile()?;
    patch.write_all(&STANDARD.decode(encoded)?)?;
    patch.rewind()?;
    checked(
        Command::new("git")
            .args(["apply", "--whitespace=nowarn", "-"])
            .stdin(patch),
    )?;
    Ok(String::new())
}

impl LocalSandboxExecutor {
    pub async fn changes(&self) -> Result<String> {
        let _guard = self.gate.lock().await;
        let result = self.run("_snapshot", &Value::Null).await?;
        ensure!(result.code == 0, "{}", result.stderr);
        Ok(result.stdout)
    }
    pub async fn fork_worktree(
        &self,
        branch: &str,
        patch: Option<&str>,
        global: &Catalog,
    ) -> Result<Self> {
        ensure!(
            branch.starts_with("soryu-")
                && branch
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "invalid child branch"
        );
        ensure!(self.work().join(".git").exists(), "worktree root required");
        let _guard = self.gate.lock().await;
        let mut git = tokio::process::Command::new("git");
        git.current_dir(self.work())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ]);
        let common = self.frozen.last().context("missing git metadata")?.clone();
        let parent = allowed(common.parent().context("invalid repo")?)?;
        ensure!(common == parent.join(".git"), "invalid git metadata");
        let shared = queue(&common);
        let _common = shared.lock().await;
        let base = self.work().join(".worktree");
        let dest = base.join(branch);
        ensure!(
            !base.is_symlink() && !dest.try_exists()?,
            "unsafe or existing worktree"
        );
        let out = git
            .args([
                "wt",
                "--nocd",
                "--hook=:",
                "--copyuntracked=false",
                "--copyignored=false",
                "--copymodified=false",
                "--nocopy=*",
                "--basedir",
            ])
            .arg(&base)
            .args([branch, "HEAD"])
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            out.status.success(),
            "git wt: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let actual = String::from_utf8(out.stdout)?;
        let path =
            PathBuf::from(actual.lines().last().context("missing git wt path")?).canonicalize()?;
        ensure!(path == dest, "unexpected git wt location");
        let child = Self::new(&path, &self.exe, global, false)?;
        if let Some(patch) = patch {
            if !patch.is_empty() {
                let applied = child.run("_apply", &json!({"patch":patch})).await?;
                ensure!(applied.code == 0, "{}", applied.stderr);
            }
            ensure!(
                child.changes().await? == patch,
                "worktree copy mismatch before child execution"
            );
        }
        Ok(child)
    }
}

use anyhow::Result;
use serde_json::json;
use soryu::{
    sandbox::LocalSandboxExecutor,
    skills::Catalog,
    tools::{ToolExecutor, TransactionalWorkspace},
};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

fn local(root: &Path) -> Result<LocalSandboxExecutor> {
    LocalSandboxExecutor::new(
        root,
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )
}

#[tokio::test]
async fn checkpoint_keeps_runnable_products_and_user_data_inside_a_cargo_target() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for path in [
        ".git",
        ".audit",
        ".worktree",
        ".wt",
        "target/debug/deps",
        "target/debug/incremental",
    ] {
        fs::create_dir_all(root.join(path))?;
    }
    fs::write(
        root.join("target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
    )?;
    fs::write(root.join(".wt/notes"), "mine")?;
    fs::write(root.join("target/debug/incremental/.notes"), "keep")?;
    let dependency = "target/debug/deps/input";
    fs::write(root.join(dependency), "saved")?;
    let product = root.join("target/debug/tool");
    fs::write(&product, "#!/bin/sh\ncat target/debug/deps/input\n")?;
    fs::set_permissions(&product, fs::Permissions::from_mode(0o755))?;
    symlink("target/debug/tool", root.join("run"))?;
    symlink("absent", root.join("target/dangling"))?;

    let ws = local(root)?;
    let id = ws.checkpoint().await?;
    fs::write(root.join(dependency), "concurrent edit")?;
    let branch = ws.spawn_isolated(&id).await?;
    let work = branch.work();
    for path in [".git", ".audit", ".worktree"] {
        assert!(!work.join(path).try_exists()?);
    }
    assert_eq!(fs::read(work.join(".wt/notes"))?, b"mine");
    assert_eq!(
        fs::read(work.join("target/debug/incremental/.notes"))?,
        b"keep"
    );
    assert_eq!(
        fs::read_link(work.join("run"))?,
        Path::new("target/debug/tool")
    );
    assert_eq!(
        fs::read_link(work.join("target/dangling"))?,
        Path::new("absent")
    );
    let out = branch.execute("bash", &json!({"command":"./run"})).await?;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout, "saved");
    fs::write(work.join(dependency), "branch")?;
    assert_eq!(fs::read(root.join(dependency))?, b"concurrent edit");
    assert_eq!(
        fs::read(ws.spawn_isolated(&id).await?.work().join(dependency))?,
        b"saved"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_top_level_fifo_does_not_leave_a_partial_checkpoint() -> Result<()> {
    use std::{os::unix::fs::FileTypeExt, process::Command};

    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("data"), "intact")?;
    assert!(
        Command::new("mkfifo")
            .arg(dir.path().join("pipe"))
            .status()?
            .success()
    );
    let ws = local(dir.path())?;
    let branch = ws.spawn_isolated(&ws.checkpoint().await?).await?;
    assert!(branch.work().join("pipe").metadata()?.file_type().is_fifo());
    assert_eq!(fs::read(branch.work().join("data"))?, b"intact");
    Ok(())
}

use anyhow::Result;
use serde_json::json;
use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog, tools::ToolExecutor};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn executor(path: &Path, read_only: bool) -> Result<LocalSandboxExecutor> {
    LocalSandboxExecutor::new(
        path,
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        read_only,
    )
}

#[tokio::test]
async fn cargo_runs_tests_in_the_box() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = 'probe'\nversion = '0.1.0'\nedition = '2024'\n",
    )?;
    fs::create_dir(dir.path().join("src"))?;
    fs::write(
        dir.path().join("src/lib.rs"),
        r#"#[test] fn boxed() {
    assert!(std::env::var_os("SORYU_BOXED").is_some());
    let home = std::env::home_dir().unwrap();
    let tmp = std::env::temp_dir();
    assert_eq!(tmp.parent(), Some(home.as_path()));
    assert!(tmp.is_dir() && !tmp.is_symlink());
    assert!(!tmp.metadata().unwrap().permissions().readonly());
}"#,
    )?;
    let ex = executor(dir.path(), false)?;
    let out = ex
        .execute("bash", &json!({"command":"cargo test --offline"}))
        .await?;
    assert_eq!(out.code, 0, "{out:?}");
    assert!(out.stdout.contains("1 passed"), "{out:?}");
    #[cfg(target_os = "macos")]
    {
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n")?;
        let release = ex
            .execute(
                "bash",
                &json!({"command":"cargo build --release --offline"}),
            )
            .await?;
        assert_eq!(release.code, 0, "{release:?}");
        assert!(
            !release.stderr.contains("stripping debug info"),
            "{release:?}"
        );
        assert!(!release.stderr.contains("rust-objcopy"), "{release:?}");
    }
    Ok(())
}

#[tokio::test]
async fn verification_reports_the_failing_step_without_changing_ordinary_shells() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ex = executor(dir.path(), false)?;
    for command in ["false | tail -n 1", "false; printf done"] {
        for (verify, expected) in [(false, 0), (true, 1)] {
            let out = ex
                .execute("bash", &json!({"command":command,"verify":verify}))
                .await?;
            assert_eq!(out.code, expected, "{command} verify={verify}: {out:?}");
        }
    }
    let ok = ex
        .execute(
            "bash",
            &json!({"command":"printf '一行目\\n' | grep 一行目", "verify":true}),
        )
        .await?;
    assert_eq!(ok.code, 0, "{ok:?}");
    Ok(())
}

#[tokio::test]
async fn read_limit_applies_to_selected_lines_of_a_large_file() -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir()?;
    let mut file = fs::File::create(dir.path().join("large.log"))?;
    file.write_all("先頭\r\n二行目\n".as_bytes())?;
    file.seek(SeekFrom::Start(soryu::tools::CAP + 32))?;
    file.write_all(b"\nlast")?;
    let ex = executor(dir.path(), true)?;
    for (offset, limit, expected) in [(1, 2, "先頭\r\n二行目\n"), (4, 1, "last"), (5, 1, "")] {
        let result = ex
            .execute(
                "read",
                &json!({"path":"large.log","offset":offset,"limit":limit}),
            )
            .await?;
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert_eq!(result.stdout, expected);
    }
    let too_large = ex
        .execute("read", &json!({"path":"large.log","offset":3,"limit":1}))
        .await?;
    assert_ne!(too_large.code, 0);
    assert!(too_large.stderr.contains("limit"));
    Ok(())
}

#[tokio::test]
async fn real_box_confines_tools_and_freezes_git() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("repo");
    fs::create_dir_all(work.join(".git/hooks"))?;
    let secret = tmp.path().join("hub-key");
    fs::write(&secret, "do not leak")?;
    symlink(&secret, work.join("leak"))?;
    symlink(std::env::home_dir().unwrap().join(".ssh"), work.join("ssh"))?;
    let ex = executor(&work, false)?;
    let out = ex
        .execute("write", &json!({"path":"d/abc","content":"first\n"}))
        .await?;
    assert_eq!(out.code, 0, "{out:?}");
    let out = ex
        .execute(
            "edit",
            &json!({"path":"d/abc","edits":[{"oldText":"first","newText":"second"}]}),
        )
        .await?;
    assert_eq!(out.code, 0, "{out:?}");
    for (name, args) in [
        ("read", json!({"path":"d/abc"})),
        ("bash", json!({"command":"cat d/abc"})),
        ("grep", json!({"pattern":"second"})),
    ] {
        let r = ex.execute(name, &args).await?;
        assert!(r.stdout.contains("second"), "{r:?}");
    }
    for (name, args) in [
        ("read", json!({"path":"leak"})),
        ("read", json!({"path":secret})),
        (
            "write",
            json!({"path":".git/hooks/post-commit","content":"bad"}),
        ),
        ("bash", json!({"command":"echo bad > .git/config"})),
        ("bash", json!({"command":"cat leak"})),
        ("ls", json!({"path":"ssh"})),
    ] {
        let r = ex.execute(name, &args).await?;
        assert_ne!(r.code, 0, "{r:?}");
        assert!(!r.stdout.contains("do not leak"));
    }
    for (name, args, expected) in [
        ("ls", json!({"path":"d"}), "abc"),
        ("glob", json!({"pattern":"a*"}), "abc"),
        (
            "todolist",
            json!({"todos":[{"content":"verify","status":"pending"}]}),
            "verify",
        ),
    ] {
        let result = ex.execute(name, &args).await?;
        assert!(
            result.code == 0 && result.stdout.contains(expected),
            "{result:?}"
        );
    }
    let failed = ex
        .execute(
            "edit",
            &json!({"path":"d/abc","edits":[
        {"oldText":"second","newText":"third"},{"oldText":"missing","newText":"bad"}]}),
        )
        .await?;
    assert_ne!(failed.code, 0);
    assert_eq!(fs::read_to_string(work.join("d/abc"))?, "second\n");
    let ro = executor(&work, true)?;
    assert_ne!(
        ro.execute("bash", &json!({"command":"echo test > denied"}))
            .await?
            .code,
        0
    );
    assert!(!work.join("denied").exists());
    assert!(!work.join(".git/hooks/post-commit").exists());
    Ok(())
}

#[tokio::test]
async fn edit_rejects_overlapping_utf8_occurrences_and_accepts_unique_replacement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("file.txt"), "日本日本日\n")?;
    let ex = executor(dir.path(), false)?;
    let ambiguous = ex
        .execute(
            "edit",
            &json!({"path":"file.txt","edits":[{"oldText":"日本日","newText":"置換"}]}),
        )
        .await?;
    assert_ne!(ambiguous.code, 0, "{ambiguous:?}");
    assert_eq!(
        fs::read_to_string(dir.path().join("file.txt"))?,
        "日本日本日\n"
    );
    let unique = ex
        .execute(
            "edit",
            &json!({"path":"file.txt","edits":[{"oldText":"日本日本日","newText":"置換済み"}]}),
        )
        .await?;
    assert_eq!(unique.code, 0, "{unique:?}");
    assert_eq!(
        fs::read_to_string(dir.path().join("file.txt"))?,
        "置換済み\n"
    );
    Ok(())
}

#[tokio::test]
async fn timeout_with_grandchild_and_held_output() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let ex = executor(tmp.path(), false)?;
    let start = Instant::now();
    let r=ex.execute("bash",&json!({"command":"python3 -c 'import os,time; os.setsid(); print(os.getpid(),file=open(\"grandchild\",\"w\")); time.sleep(30)' & wait","timeout":1})).await?;
    assert_eq!(r.code, 124, "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(4));
    let pid = fs::read_to_string(tmp.path().join("grandchild"))?;
    #[cfg(target_os = "macos")]
    {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(unsafe { libc::kill(pid.trim().parse()?, 0) }, -1);
    }
    assert!(!pid.is_empty());
    let r = ex
        .execute(
            "bash",
            &json!({"command":"sleep 15 & echo done","timeout":2}),
        )
        .await?;
    assert_eq!(r.stdout.trim(), "done");
    Ok(())
}

#[tokio::test]
async fn timeout_preserves_partial_output() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let ex = executor(tmp.path(), false)?;
    let start = Instant::now();
    let r = ex
        .execute(
            "bash",
            &json!({"command": "printf 'before\\n'; sleep 10", "timeout": 1}),
        )
        .await?;
    assert_eq!(r.code, 124, "{r:?}");
    assert!(r.stdout.contains("before"), "{r:?}");
    assert!(r.stderr.ends_with("command timed out after 1 s"), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(4));
    Ok(())
}

#[tokio::test]
async fn realpath_queue_serializes_mutations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let work = dir.path().join("repo");
    fs::create_dir(&work)?;
    symlink(&work, dir.path().join("link"))?;
    let a = executor(&work, false)?;
    let b = executor(&dir.path().join("link"), false)?;
    let req = json!({"command":"mkdir lock || exit 6; sleep 0.2; rmdir lock"});
    let (r, s) = tokio::join!(a.execute("bash", &req), b.execute("bash", &req));
    assert_eq!((r?.code, s?.code), (0, 0));
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn dirty_linked_checkout_includes_deletions_and_prevents_git_writes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let git = |args: &[&str]| -> Result<()> {
        assert!(
            std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()?
                .success()
        );
        Ok(())
    };
    git(&["init", "-q"])?;
    fs::write(root.join("tracked"), "v1")?;
    fs::write(root.join("gone"), "original")?;
    git(&["add", "tracked", "gone"])?;
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "fixture",
    ])?;
    fs::write(root.join("added"), "staged")?;
    git(&["add", "added"])?;
    fs::rename(root.join("gone"), root.join("moved"))?;
    fs::write(root.join("tracked"), "v2")?;
    let local = executor(&root, false)?;
    let patch = local.changes().await?;
    let fork = local
        .fork_worktree("soryu-copy", Some(&patch), &Catalog::default())
        .await?;
    for (name, value) in [
        ("tracked", "v2"),
        ("added", "staged"),
        ("moved", "original"),
    ] {
        assert_eq!(fs::read_to_string(fork.work().join(name))?, value);
    }
    assert!(!fork.work().join("gone").exists());
    let target = fs::read_to_string(fork.work().join(".git"))?;
    let gitdir = Path::new(target.trim().strip_prefix("gitdir: ").unwrap());
    for path in [
        fork.work().join(".git"),
        gitdir.join("config"),
        root.join(".git/hooks/post-commit"),
    ] {
        let out = fork
            .execute("write", &json!({"path":path,"content":"must fail"}))
            .await?;
        assert_ne!(out.code, 0);
    }
    assert_eq!(fs::read_to_string(root.join("tracked"))?, "v2");
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn git_in_subdirectory_finds_repo_but_not_sibling_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let git = |args: &[&str]| -> Result<()> {
        assert!(
            std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()?
                .success()
        );
        Ok(())
    };
    git(&["init", "-q"])?;
    fs::write(root.join("tracked"), "v1")?;
    git(&["add", "tracked"])?;
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "fixture",
    ])?;
    fs::write(root.join("sibling-secret"), "sibling-secret")?;
    let sub = root.join("sub");
    fs::create_dir(&sub)?;
    fs::write(sub.join("untracked"), "staged")?;
    let ex = executor(&sub, true)?;
    let status = ex
        .execute("bash", &json!({"command": "git status --short"}))
        .await?;
    assert_eq!(status.code, 0, "{status:?}");
    assert!(status.stdout.contains("?? ./"), "{status:?}");
    let log = ex
        .execute("bash", &json!({"command": "git log --oneline -1"}))
        .await?;
    assert_eq!(log.code, 0, "{log:?}");
    assert!(log.stdout.contains("fixture"), "{log:?}");
    let leaked = ex
        .execute("bash", &json!({"command": "cat ../sibling-secret"}))
        .await?;
    assert_ne!(leaked.code, 0, "{leaked:?}");
    assert!(!leaked.stdout.contains("sibling-secret"), "{leaked:?}");

    // A linked worktree outside the repository must not expose its own ancestors.
    let outside = tempfile::tempdir()?;
    let outside = outside.path().canonicalize()?;
    let linked = outside.join("linked");
    git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str().unwrap(),
    ])?;
    let ex = executor(&linked, true)?;
    let listed = ex
        .execute("bash", &json!({"command": "git log --oneline -1 && ls .."}))
        .await?;
    assert!(listed.stdout.contains("fixture"), "{listed:?}");
    assert_ne!(listed.code, 0, "{listed:?}");
    Ok(())
}

#[tokio::test]
async fn shared_cargo_home_across_sessions() -> Result<()> {
    let host_cargo = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::home_dir().unwrap().join(".cargo"));
    if !host_cargo.join("registry").is_dir() {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let a = executor(dir.path(), false)?;
    let b = executor(dir.path(), false)?;
    let script = r#"
        cache="${CARGO_HOME:-$HOME/.cargo}"
        test -d "$cache/registry" &&
        test "$(ls -A "$cache")" = registry &&
        test ! -w "$cache" &&
        printf '%s\n%s\n' "$HOME" "$cache"
    "#;
    let req = json!({"command": script});
    let (ra, rb) = tokio::join!(a.execute("bash", &req), b.execute("bash", &req));
    let a_out = ra?;
    let b_out = rb?;
    assert_eq!(a_out.code, 0, "{a_out:?}");
    assert_eq!(b_out.code, 0, "{b_out:?}");
    let a_lines: Vec<_> = a_out.stdout.lines().collect();
    let b_lines: Vec<_> = b_out.stdout.lines().collect();
    assert_eq!(a_lines.len(), 2, "{a_out:?}");
    assert_eq!(b_lines.len(), 2, "{b_out:?}");
    assert_ne!(a_lines[0], b_lines[0]);
    assert_eq!(a_lines[1], b_lines[1]);
    assert!(Path::new(&a_lines[1]).is_absolute());
    Ok(())
}

#[tokio::test]
async fn child_can_be_killed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ex = executor(dir.path(), false)?;
    let start = Instant::now();
    let out = ex
        .execute(
            "bash",
            &json!({"command": "sleep 5 & pid=$!; kill $pid; wait $pid; echo killed", "timeout": 5}),
        )
        .await?;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout.trim(), "killed");
    assert!(start.elapsed() < Duration::from_secs(4));
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn dev_stderr_is_writable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ex = executor(dir.path(), false)?;
    let out = ex
        .execute("bash", &json!({"command": "echo hi | tee /dev/stderr"}))
        .await?;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout.trim(), "hi");
    assert_eq!(out.stderr.trim(), "hi");
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn dev_stdout_and_fd_are_writable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ex = executor(dir.path(), false)?;
    for command in ["echo hi > /dev/stdout", "echo hi > /dev/fd/1"] {
        let out = ex.execute("bash", &json!({"command": command})).await?;
        assert_eq!(out.code, 0, "{command}: {out:?}");
        assert_eq!(out.stdout.trim(), "hi");
        assert!(out.stderr.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn killing_parent_is_tool_failure_not_error() -> Result<()> {
    for read_only in [false, true] {
        let dir = tempfile::tempdir()?;
        let ex = executor(dir.path(), read_only)?;
        let out = ex
            .execute(
                "bash",
                &json!({"command": "kill -9 $PPID; echo unreachable"}),
            )
            .await?;
        assert_eq!(out.code, 137, "{out:?}");
        assert!(out.stdout.is_empty());
        assert_eq!(
            out.stderr,
            "the command terminated its own execution environment before producing output"
        );
        assert_eq!(out.read_only, read_only);
    }
    Ok(())
}

#[tokio::test]
async fn killing_process_group_is_tool_failure_not_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ex = executor(dir.path(), false)?;
    let out = ex
        .execute("bash", &json!({"command": "kill 0; echo unreachable"}))
        .await?;
    assert_eq!(out.code, 143, "{out:?}");
    assert!(out.stdout.is_empty());
    assert_eq!(
        out.stderr,
        "the command terminated its own execution environment before producing output"
    );
    assert!(!out.read_only);
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn outside_process_cannot_be_killed() -> Result<()> {
    let mut host = std::process::Command::new("sleep").arg("30").spawn()?;
    let pid = host.id() as i32;
    let dir = tempfile::tempdir()?;
    let ex = executor(dir.path(), false)?;
    let out = ex
        .execute("bash", &json!({"command": format!("kill -9 {pid}")}))
        .await?;
    assert_ne!(out.code, 0, "{out:?}");
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    let _ = host.kill();
    Ok(())
}

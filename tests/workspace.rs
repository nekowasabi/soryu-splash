use anyhow::{Result, ensure};
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use soryu::{
    harbor_bridge::HarborBridgeExecutor,
    sandbox::LocalSandboxExecutor,
    skills::Catalog,
    tools::{ToolExecutor, TransactionalWorkspace, WsCheckpointId},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

async fn run(ws: &impl ToolExecutor, cmd: &str) -> Result<String> {
    let out = ws.execute("bash", &json!({"command":cmd})).await?;
    ensure!(out.code == 0, "{out:?}");
    Ok(out.stdout)
}

async fn digest(ws: &impl ToolExecutor) -> Result<String> {
    let out = ws.execute("_digest", &Value::Null).await?;
    ensure!(out.code == 0, "{out:?}");
    Ok(out.stdout)
}

async fn exercise<W: TransactionalWorkspace<Isolated = W>>(ws: W, root: &Path) -> Result<()> {
    fs::write(root.join("edit"), "original")?;
    fs::write(root.join("delete"), "delete")?;
    fs::create_dir(root.join(".audit"))?;
    fs::write(root.join("mode"), "unchanged")?;
    fs::set_permissions(root.join("mode"), fs::Permissions::from_mode(0o644))?;
    fs::create_dir(root.join("public"))?;
    fs::write(root.join("public/input one's.txt"), "start")?;
    fs::write(root.join("public/other.txt"), "private")?;
    std::os::unix::fs::symlink("public", root.join("alias"))?;
    let before = ws.checkpoint().await?;
    fs::write(root.join("public/input one's.txt"), "candidate")?;
    let public = ws
        .public_checkpoint(
            &before,
            &[
                "public/input one's.txt".into(),
                "alias/other.txt".into(),
                "../private.txt".into(),
                ".audit/notes".into(),
            ],
        )
        .await?;
    let blind = ws.spawn_isolated(&public).await?;
    assert_eq!(run(&blind, "test ! -e edit && test ! -e alias && test ! -e public/other.txt && cat \"public/input one's.txt\"").await?, "start");
    for _ in 0..2 {
        let probe = ws
            .execute(
                "bash",
                &json!({
                    "command":"test ! -e .audit && cat edit && printf trial > edit && cat edit",
                    "probe":true,
                    "verify":true
                }),
            )
            .await?;
        assert_eq!(probe.code, 0, "{probe:?}");
        assert_eq!(probe.stdout, "originaltrial");
        assert_eq!(fs::read_to_string(root.join("edit"))?, "original");
        assert!(probe.read_only);
    }
    for args in [
        json!({"command":"printf trial > edit","probe":true,"one_shot":true}),
        json!({"command":"printf trial > edit","probe":true,"operation_id":"external"}),
        json!({"command":"git commit -m check","probe":true}),
    ] {
        let denied = ws.execute("bash", &args).await?;
        assert_ne!(denied.code, 0);
        assert_eq!(fs::read_to_string(root.join("edit"))?, "original");
    }
    let isolated = ws.spawn_isolated(&ws.checkpoint().await?).await?;
    for (script, code) in [
        (
            "print('log'); compare('file', 'content', 'original', open('edit').read())",
            0,
        ),
        (
            "compare('file','size',9,len(open('edit').read()),unit='bytes')",
            42,
        ),
        ("compare('file','unmeasured',1,None,unit='1')", 2),
        (
            "compare('boundary','error',1e-7,3.77e-16,unit='1',relation='le')",
            0,
        ),
        (
            "compare('boundary','error',1e-7,1.01e-7,unit='1',relation='le')",
            42,
        ),
        (
            "compare('boundary','rate',100,101,unit='Hz',relation='ge')",
            0,
        ),
        (
            "compare('boundary','rate',100,99,unit='Hz',relation='ge')",
            42,
        ),
        ("compare('boundary','text','a','b',relation='le')", 2),
        (
            "compare('boundary','error',1e-7,1.01e-7,unit='1',relation='le',tolerance=1e-7)",
            2,
        ),
    ] {
        let program = format!("{}\n{script}", include_str!("../src/solver/compare.py"));
        let command = shlex::try_join(["python3", "-I", "-B", "-c", &program])?;
        let output = isolated
            .execute("bash", &json!({"command":command,"verify":true}))
            .await?;
        assert_eq!(output.code, code, "{output:?}");
        if code == 2 {
            assert!(output.stdout.is_empty());
        } else {
            let record: Value = serde_json::from_str(&output.stdout)?;
            let passed = match record["relation"].as_str().unwrap() {
                "eq" => record["expected"] == record["actual"],
                "le" => record["actual"].as_f64().unwrap() <= record["expected"].as_f64().unwrap(),
                "ge" => record["actual"].as_f64().unwrap() >= record["expected"].as_f64().unwrap(),
                op => panic!("unexpected relation {op}"),
            };
            assert_eq!(passed, code == 0);
        }
    }
    let before = digest(&ws).await?;
    let base = ws.checkpoint().await?;
    run(
        &ws,
        "echo after > edit; echo added > add; echo keep > .audit/a",
    )
    .await?;
    fs::remove_file(root.join("delete"))?;
    fs::write(root.join("empty"), "")?;
    fs::write(root.join("binary"), b"\0data")?;
    fs::set_permissions(root.join("mode"), fs::Permissions::from_mode(0o755))?;
    let after = ws.checkpoint().await?;
    let stats = ws.diff_stats(&base, &after).await?;
    assert_eq!(stats.files_changed, 6);
    assert!(stats.changed_bytes > 0 && stats.zstd_diff_bytes > 0);
    assert!(
        ws.commit_cas(&after, &WsCheckpointId("../".into()))
            .await
            .is_err()
    );
    assert_ne!(digest(&ws).await?, before);
    ws.commit_cas(&after, &base).await?;
    assert_eq!(digest(&ws).await?, before);
    assert_eq!(
        ws.diff_stats(&base, &ws.checkpoint().await?)
            .await?
            .files_changed,
        0
    );
    assert!(root.join(".audit/a").exists());
    for (path, previous) in [
        ("add", None),
        ("edit", Some("original")),
        ("delete", Some("delete")),
    ] {
        let file = root.join(path);
        fs::write(&file, "concurrent")?;
        assert!(ws.commit_cas(&base, &after).await.is_err(), "{path}");
        assert_eq!(fs::read_to_string(&file)?, "concurrent");
        assert!(!root.join("binary").exists());
        assert!(!root.join("empty").exists());
        assert_eq!(
            root.join("mode").metadata()?.permissions().mode() & 0o777,
            0o644
        );
        if let Some(original) = previous {
            fs::write(file, original)?;
        } else {
            fs::remove_file(file)?;
        }
        assert_eq!(digest(&ws).await?, before);
    }
    fs::remove_file(root.join("edit"))?;
    assert!(ws.commit_cas(&base, &after).await.is_err());
    assert!(!root.join("edit").exists() && !root.join("add").exists());
    fs::write(root.join("edit"), "original")?;
    fs::set_permissions(root.join("mode"), fs::Permissions::from_mode(0o600))?;
    assert!(ws.commit_cas(&base, &after).await.is_err());
    assert_eq!(
        root.join("mode").metadata()?.permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(root.join("mode"), fs::Permissions::from_mode(0o644))?;
    let branch = ws.spawn_isolated(&base).await?;
    let nested = branch
        .execute(
            "bash",
            &json!({
                "command":"printf nested > edit && cat edit","probe":true
            }),
        )
        .await?;
    assert_eq!(nested.stdout, "nested");
    assert_eq!(run(&branch, "cat edit").await?, "original");
    let isolated = run(&branch, "echo cloned > edit; sleep 1; cat edit");
    let main = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        run(&ws, "echo main > edit; cat edit").await
    };
    tokio::pin!(isolated);
    tokio::select! {
        out=main=>assert_eq!(out?,"main\n"),
        out=&mut isolated=>panic!("clone serialized before main: {out:?}"),
    }
    assert_eq!(isolated.await?, "cloned\n");
    assert_eq!(fs::read_to_string(root.join("edit"))?, "main\n");
    let winner = branch.checkpoint().await?;
    assert!(ws.commit_cas(&base, &winner).await.is_err());
    assert_eq!(fs::read_to_string(root.join("edit"))?, "main\n");
    fs::write(root.join("edit"), "original")?;
    fs::write(root.join("concurrent"), "keep")?;
    ws.commit_cas(&base, &winner).await?;
    assert_eq!(fs::read_to_string(root.join("edit"))?, "cloned\n");
    assert_eq!(fs::read_to_string(root.join("concurrent"))?, "keep");
    ws.commit_cas(&base, &winner).await?;
    fs::write(root.join("edit"), "newer")?;
    assert!(ws.commit_cas(&base, &winner).await.is_err());
    assert_eq!(fs::read_to_string(root.join("edit"))?, "newer");
    let original = ws.checkpoint().await?;
    let large = root.join("large");
    let binary = root.join("tail");
    let text = vec![b'x'; 4 * 1024 * 1024 + 128];
    fs::write(&large, &text)?;
    fs::write(&binary, vec![0; 16384])?;
    let simple = ws.checkpoint().await?;
    let stats = ws.diff_stats(&original, &simple).await?;
    assert_eq!(stats.files_changed, 2);
    assert_eq!(stats.changed_bytes, text.len() as u64 + 16384);
    fs::File::open(&large)?.set_modified(std::time::UNIX_EPOCH)?;
    let identical = ws.checkpoint().await?;
    assert_eq!(
        stats.zstd_diff_bytes,
        ws.diff_stats(&original, &identical).await?.zstd_diff_bytes
    );
    let mut bytes = vec![0; 16384];
    for (i, chunk) in bytes.chunks_mut(32).enumerate() {
        chunk.copy_from_slice(blake3::hash(&i.to_le_bytes()).as_bytes());
    }
    bytes[0] = 0;
    fs::write(&binary, bytes)?;
    let complex = ws.checkpoint().await?;
    let other = ws.diff_stats(&original, &complex).await?;
    assert_eq!(other.files_changed, 2);
    assert_eq!(other.changed_bytes, stats.changed_bytes);
    assert!(other.zstd_diff_bytes > stats.zstd_diff_bytes);
    assert!(ws.diff_text(&original, &complex).await?.len() <= 4 * 1024 * 1024);

    let proposal = ws.spawn_isolated(&complex).await?;
    run(&proposal, "printf result > new-file").await?;
    let saved = proposal.checkpoint().await?;
    fs::rename(root, root.with_file_name("renamed"))?;
    if ws.recovery_store().is_some() {
        let kept = ws.preserve(&complex, &saved).await?;
        let kept = Path::new(&kept);
        assert_eq!(fs::read(kept.join("winner/work/new-file"))?, b"result");
        assert!(!kept.join("base/work/new-file").exists());
        fs::remove_dir_all(kept)?;
    }
    fs::create_dir(root)?;
    assert!(ws.commit_cas(&complex, &saved).await.is_err());
    assert!(!root.join("new-file").exists());

    Ok(())
}

#[test]
fn interrupted_publications_recover_without_replaying_user_edits() -> Result<()> {
    let status = std::process::Command::new("python3")
        .args(["-I", "-B", "tests/workspace/test_commit.py"])
        .status()?;
    ensure!(status.success(), "commit interruption tests failed");
    Ok(())
}

#[tokio::test]
async fn local_workspace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let work = dir.path().join("work");
    fs::create_dir(&work)?;
    let ws = LocalSandboxExecutor::new(
        &work,
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    exercise(ws, &work).await
}

#[tokio::test]
async fn probe_cannot_modify_the_original_by_path_or_symlink() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ws = LocalSandboxExecutor::new(
        dir.path(),
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    let target = ws.work().join("file");
    fs::write(&target, "unchanged")?;
    std::os::unix::fs::symlink(&target, dir.path().join("link"))?;
    for path in [&target, Path::new("link")] {
        let command = format!(
            "printf attempted > {}",
            shlex::try_quote(path.to_str().unwrap())?
        );
        let output = ws
            .execute("bash", &json!({"command":command,"probe":true}))
            .await?;
        assert_ne!(output.code, 0);
        assert_eq!(fs::read_to_string(&target)?, "unchanged");
    }
    let output = ws
        .execute(
            "bash",
            &json!({"command":"pwd; printf x > copy; exit 3","probe":true}),
        )
        .await?;
    assert_eq!(output.code, 3);
    assert!(output.read_only);
    assert!(!output.stdout.trim().is_empty());
    assert!(!Path::new(output.stdout.trim()).exists());
    assert!(!dir.path().join("copy").exists());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let command = format!(
        "python3 -IB -c 'import socket; print(1); socket.create_connection((\"127.0.0.1\",{port}), 1)'"
    );
    let output = ws
        .execute("bash", &json!({"command":command,"probe":true}))
        .await?;
    assert_eq!(output.stdout.trim(), "1", "{output:?}");
    assert_ne!(output.code, 0);
    assert!(output.read_only);
    Ok(())
}

#[tokio::test]
async fn unavailable_harbor_copy_stops_before_sending_the_probe() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let ws = HarborBridgeExecutor::new(listener.local_addr()?.port(), "test".repeat(10))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handler = move |Json(body): Json<Value>| {
        let _ = tx.send(body);
        async { axum::http::StatusCode::SERVICE_UNAVAILABLE }
    };
    let app = Router::new().route("/tool", post(handler));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let denied = ws
        .execute(
            "bash",
            &json!({"command":"printf marker > edit","probe":true}),
        )
        .await;
    assert!(denied.is_err());
    let requests = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|body| body["transaction"] == true && !body.to_string().contains("printf marker"))
    );
    Ok(())
}

#[tokio::test]
async fn harbor_workspace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let ws = HarborBridgeExecutor::new(listener.local_addr()?.port(), "test".repeat(10))?;
    let work = dir.path().join("work");
    fs::create_dir(&work)?;
    let root = work.clone();
    let snapshots = store.path().canonicalize()?;
    let handler = move |Json(body): Json<Value>| {
        let command = if let Some(probe) = body.get("probe_command") {
            assert!(body["isolated"].is_string() && body["transaction"] == false);
            assert!(body.get("command").is_none());
            probe
        } else {
            &body["command"]
        }
        .as_str()
        .unwrap()
        .to_owned();
        let work = match body["isolated"].as_str() {
            Some(id) => snapshots.join(format!("iso-{id}/work")),
            None => root.clone(),
        };
        let store = snapshots.clone();
        async move {
            let out = tokio::process::Command::new("/bin/bash")
                .current_dir(work)
                .env("store", store)
                .env("results", "")
                .args(["-c", &command])
                .output()
                .await
                .unwrap();
            Json(json!({
                "code":out.status.code(),
                "stdout":String::from_utf8_lossy(&out.stdout),
                "stderr":String::from_utf8_lossy(&out.stderr)
            }))
        }
    };
    let app = Router::new().route("/tool", post(handler));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    exercise(ws, &work).await
}

#[tokio::test]
async fn a_queued_checkpoint_does_not_block_another_sessions_catalog() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = || {
        LocalSandboxExecutor::new(
            dir.path(),
            Path::new(env!("CARGO_BIN_EXE_soryu")),
            &Catalog::default(),
            false,
        )
    };
    let writer = open()?;
    let reader = open()?;
    let bash = run(
        &writer,
        "touch busy; while [ ! -f release ]; do sleep 0.05; done",
    );
    let observe = async {
        while !dir.path().join("busy").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let queued = reader.checkpoint();
        tokio::pin!(queued);
        tokio::select! {
            biased;
            result = &mut queued => panic!("checkpoint overtook bash: {result:?}"),
            result = reader.catalog() => { result?; }
        }
        fs::write(dir.path().join("release"), "")?;
        let saved = reader.spawn_isolated(&queued.await?).await?;
        assert!(saved.work().join("release").exists());
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::try_join!(bash, observe)
    })
    .await??;
    Ok(())
}

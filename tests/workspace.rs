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
    assert!(ws.restore(&WsCheckpointId("../".into())).await.is_err());
    assert_ne!(digest(&ws).await?, before);
    ws.restore(&base).await?;
    assert_eq!(digest(&ws).await?, before);
    assert_eq!(
        ws.diff_stats(&base, &ws.checkpoint().await?)
            .await?
            .files_changed,
        0
    );
    assert!(root.join(".audit/a").exists());
    let branch = ws.spawn_isolated(&base).await?;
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
    ws.restore(&branch.checkpoint().await?).await?;
    assert_eq!(fs::read_to_string(root.join("edit"))?, "cloned\n");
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

    Ok(())
}

#[tokio::test]
async fn local_workspace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ws = LocalSandboxExecutor::new(
        dir.path(),
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    exercise(ws, dir.path()).await
}

#[tokio::test]
async fn harbor_workspace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let ws = HarborBridgeExecutor::new(listener.local_addr()?.port(), "test".repeat(10))?;
    let root = dir.path().to_owned();
    let snapshots = store.path().to_owned();
    let handler = move |Json(body): Json<Value>| {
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
                .args(["-c", body["command"].as_str().unwrap()])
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
    exercise(ws, dir.path()).await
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

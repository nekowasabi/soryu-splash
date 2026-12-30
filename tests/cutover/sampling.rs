use super::projects::api;
use super::*;

#[tokio::test]
async fn cli_session_persists_sampling_and_forwards_it_upstream() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let out = f
        .client(&[
            "--session-id",
            &id,
            "--temperature",
            "1.0",
            "--top-p",
            "0.95",
            "--top-k",
            "64",
            "-p",
            "show sampling",
        ])
        .await?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let want = json!({"temperature":1.0,"top_p":0.95,"top_k":64});
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, want);
    f.stop();
    f.start().await?;
    let resumed = f.client(&["--resume", &id, "-p", "show sampling"]).await?;
    assert!(resumed.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&resumed.stdout)?, want);
    Ok(())
}

#[tokio::test]
async fn print_forwards_sampling_to_upstream() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let input = f._tmp.path().join("print-input.txt");
    fs::write(&input, "show sampling\n")?;
    let mut cmd = tokio::process::Command::from(f.command());
    let out = timeout(
        Duration::from_secs(20),
        cmd.args([
            "--print",
            "--temperature",
            "1.0",
            "--top-p",
            "0.95",
            "--top-k",
            "64",
        ])
        .stdin(fs::File::open(&input)?)
        .kill_on_drop(true)
        .output(),
    )
    .await??;
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?,
        json!({"temperature":1.0,"top_p":0.95,"top_k":64})
    );
    Ok(())
}

#[tokio::test]
async fn api_create_and_fork_reject_invalid_and_keep_parent() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let (status, created) = api(
        &f,
        None,
        "",
        Some(json!({"workdir":f.work,"temperature":1.0,"top_p":0.95,"top_k":64})),
    )
    .await?;
    assert_eq!(status, 201);
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let (_, info) = api(&f, None, &format!("/{id}"), None).await?;
    let version = info["history_version"]
        .as_u64()
        .context("missing history_version")?;
    let (status, forked) = api(
        &f,
        None,
        &format!("/{id}/fork"),
        Some(json!({"history_version":version,"temperature":2.0})),
    )
    .await?;
    assert_eq!(status, 201);
    let child_id = forked["id"]
        .as_str()
        .context("missing child id")?
        .to_owned();
    assert_ne!(child_id, id);
    let child_out = f
        .client(&["--resume", &child_id, "-p", "show sampling"])
        .await?;
    assert!(child_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&child_out.stdout)?,
        json!({"temperature":2.0,"top_p":0.95,"top_k":64})
    );
    let (_, parent_info) = api(&f, None, &format!("/{id}"), None).await?;
    assert_eq!(parent_info["history_version"], json!(version));
    let parent_out = f.client(&["--resume", &id, "-p", "show sampling"]).await?;
    assert!(parent_out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&parent_out.stdout)?,
        json!({"temperature":1.0,"top_p":0.95,"top_k":64})
    );
    let (status, _) = api(
        &f,
        None,
        &format!("/{id}/fork"),
        Some(json!({"history_version":99,"top_p":1.5})),
    )
    .await?;
    assert_eq!(status, 400);
    let (status, _) = api(
        &f,
        None,
        "",
        Some(json!({"workdir":f.work,"temperature":-1.0})),
    )
    .await?;
    assert_eq!(status, 400);
    Ok(())
}

#[tokio::test]
async fn invalid_arena_option_leaves_history_unchanged() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let dir = f.work.join(".agents/skills/arena");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: arena\ndescription: test\n---\n",
    )?;
    let (status, created) = api(
        &f,
        None,
        "",
        Some(json!({"workdir":f.work,"temperature":0.5,"top_p":0.9,"top_k":32})),
    )
    .await?;
    assert_eq!(status, 201);
    let id = created["id"].as_str().context("missing id")?.to_owned();
    let (_, before) = api(&f, None, &format!("/{id}"), None).await?;
    let version = before["history_version"]
        .as_u64()
        .context("missing history_version")?;
    let out = f
        .client(&["--resume", &id, "-p", "/arena temperature=-1 -- one"])
        .await?;
    assert!(!out.status.success());
    let (_, after) = api(&f, None, &format!("/{id}"), None).await?;
    assert_eq!(after["history_version"], json!(version));
    Ok(())
}

#[tokio::test]
async fn arena_keeps_approval_handoff_with_the_isolated_candidate() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new()?;
    let dir = f.work.join(".agents/skills/arena");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: arena\ndescription: test\n---\n",
    )?;
    let hook = f._tmp.path().join("hook.sh");
    fs::write(&hook, "#!/bin/sh\ncat >/dev/null\nexit 2\n")?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    f.upstream()?;
    f.start().await?;
    let out = f.client(&["-p", "/arena require approval"]).await?;
    let reply = String::from_utf8(out.stdout)?;
    assert_eq!(out.status.code(), Some(2), "{reply}");
    let path = reply
        .lines()
        .find_map(|line| line.strip_prefix("作業ディレクトリ "))
        .context("missing candidate path")?;
    let candidate = Path::new(path);
    assert_ne!(candidate, f.work);
    assert!(candidate.join(".audit/handoff.json").is_file());
    assert!(!candidate.join("unexpected").exists());
    assert!(!f.work.join(".audit/handoff.json").exists());
    Ok(())
}

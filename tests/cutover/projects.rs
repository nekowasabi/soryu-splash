use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{collections::BTreeSet, os::unix::fs::PermissionsExt, path::Path};

fn register(f: &Fixture, roots: &[&Path]) -> Result<()> {
    fs::create_dir_all(&f.state)?;
    fs::set_permissions(&f.state, fs::Permissions::from_mode(0o700))?;
    fs::write(f.state.join("projects.json"), serde_json::to_vec(roots)?)?;
    Ok(())
}

struct AutoStop<'a>(&'a Fixture);

impl Drop for AutoStop<'_> {
    fn drop(&mut self) {
        if self.0.socket.exists() {
            let _ = self.0.command().arg("stop").output();
        }
    }
}

async fn api(
    f: &Fixture,
    project: Option<&Path>,
    path: &str,
    body: Option<Value>,
) -> Result<(u16, Value)> {
    let mut cmd = tokio::process::Command::new("curl");
    cmd.args([
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--unix-socket",
    ])
    .arg(&f.socket)
    .args(["-H", &format!("Authorization: Bearer {}", "s".repeat(40))]);
    if let Some(work) = project {
        let header = URL_SAFE_NO_PAD.encode(work.as_os_str().as_encoded_bytes());
        cmd.args(["-H", &format!("x-soryu-workdir: {header}")]);
    }
    if let Some(body) = body {
        cmd.args([
            "-H",
            "Content-Type: application/json",
            "-d",
            &body.to_string(),
        ]);
    }
    let response = cmd
        .args([
            "-w",
            "\n%{http_code}",
            &format!("http://localhost/v1/sessions{path}"),
        ])
        .output()
        .await?;
    anyhow::ensure!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let raw = String::from_utf8(response.stdout)?;
    let (json, status) = raw.rsplit_once('\n').context("no HTTP status")?;
    Ok((status.parse()?, serde_json::from_str(json)?))
}

async fn wait_file(path: &Path) -> Result<()> {
    timeout(Duration::from_secs(15), async {
        while !path.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("waiting for {}", path.display()))
}

fn spawn(f: &Fixture, work: &Path, args: &[&str]) -> Result<tokio::process::Child> {
    Ok(tokio::process::Command::from(f.command())
        .current_dir(work)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?)
}

async fn finish(child: tokio::process::Child) -> Result<Output> {
    Ok(timeout(Duration::from_secs(20), child.wait_with_output()).await??)
}

fn success(output: Output) -> Result<()> {
    anyhow::ensure!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(())
}

#[tokio::test]
async fn seven_clients_share_the_daemon_and_only_their_project_sessions() -> Result<()> {
    let f = Fixture::new()?;
    let a = &f.work;
    let b = a.with_file_name("second");
    fs::create_dir(&b)?;
    register(&f, &[a, &b])?;
    f.upstream()?;
    let _cleanup = AutoStop(&f);
    let mut clients = vec![];
    for n in 0..7 {
        let work = if n < 3 { a } else { &b };
        let id = Uuid::new_v4().to_string();
        let prompt = format!(
            "run bash: touch entered; while [ ! -f release ]; do sleep 0.05; done; echo {n} > result-{n}; test -s result-{n}"
        );
        let child = spawn(&f, work, &["--session-id", &id, "-p", &prompt])?;
        clients.push((id, child));
    }

    // Both worktrees reach their tool even though neither has been released.
    wait_file(&a.join("entered")).await?;
    wait_file(&b.join("entered")).await?;
    for (work, range) in [(a, 0..3), (&b, 3..7)] {
        let expected: BTreeSet<_> = clients[range].iter().map(|(id, _)| id.clone()).collect();
        timeout(Duration::from_secs(10), async {
            loop {
                let (code, reply) = api(&f, Some(work), "", None).await?;
                assert_eq!(code, 200, "{reply}");
                let ids: BTreeSet<String> = serde_json::from_value(reply["sessions"].clone())?;
                if ids == expected {
                    return Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
    }

    let foreign = format!("/{}", clients[3].0);
    for (path, body) in [
        (foreign.clone(), None),
        (
            format!("{foreign}/messages"),
            Some(json!({"content":"wrong project"})),
        ),
        (
            format!("{foreign}/fork"),
            Some(json!({"history_version":0})),
        ),
        (format!("{foreign}/cancel"), Some(json!({}))),
    ] {
        let (code, reply) = api(&f, Some(a), &path, body).await?;
        assert_eq!(code, 404, "{reply}");
    }
    let (code, _) = api(&f, None, "", None).await?;
    assert!((400..500).contains(&code));
    let outside = a.with_file_name("unregistered");
    fs::create_dir(&outside)?;
    let link = a.join("outside-link");
    std::os::unix::fs::symlink(&outside, &link)?;
    for work in [&outside, &link] {
        let (code, _) = api(&f, None, "", Some(json!({"workdir":work}))).await?;
        assert!((400..500).contains(&code));
    }

    let b_id = clients[3].0.clone();
    let (id, cancelled) = clients.remove(0);
    assert_eq!(
        api(&f, Some(a), &format!("/{id}/cancel"), Some(json!({})))
            .await?
            .1["cancelled"],
        true
    );
    assert!(!finish(cancelled).await?.status.success());
    fs::write(b.join("release"), "")?;
    for (_, child) in clients.drain(2..) {
        success(finish(child).await?)?;
    }
    for n in 3..7 {
        assert_eq!(
            fs::read_to_string(b.join(format!("result-{n}")))?,
            format!("{n}\n")
        );
    }
    fs::write(a.join("release"), "")?;
    for (i, (_, child)) in clients.into_iter().enumerate() {
        success(finish(child).await?)?;
        let n = i + 1;
        assert_eq!(
            fs::read_to_string(a.join(format!("result-{n}")))?,
            format!("{n}\n")
        );
    }
    assert!(!a.join("result-0").exists());
    let cross = format!("run bash: echo wrong > {}/alien", b.display());
    let out = finish(spawn(&f, a, &["--mode", "json", "-p", &cross])?).await?;
    let events = String::from_utf8(out.stdout)?;
    let failed_tool = events
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|event| {
            event["type"] == "tool_end"
                && event["data"]["name"] == "bash"
                && event["data"]["code"].as_i64().is_some_and(|code| code != 0)
        });
    assert!(failed_tool, "{events}");
    assert!(!b.join("alien").exists());
    success(f.client(&["stop"]).await?)?;
    success(finish(spawn(&f, &b, &["--resume", &b_id, "-p", "resume"])?).await?)?;
    assert!(
        !finish(spawn(&f, a, &["--resume", &b_id, "-p", "resume"])?)
            .await?
            .status
            .success()
    );
    success(f.client(&["stop"]).await?)?;
    Ok(())
}

#[tokio::test]
async fn one_projects_paused_contract_does_not_hold_another_projects_contract() -> Result<()> {
    let f = Fixture::new()?;
    let b = f.work.with_file_name("second");
    fs::create_dir(&b)?;
    register(&f, &[&f.work, &b])?;
    f.upstream()?;
    let _cleanup = AutoStop(&f);
    fs::write(f._tmp.path().join("hold-count"), "")?;
    let a = spawn(&f, &f.work, &["code-1"])?;
    wait_file(&f._tmp.path().join("count-started")).await?;
    success(finish(spawn(&f, &b, &["code-1"])?).await?)?;
    assert!(b.join(".audit/code-1/state.json").is_file());
    fs::write(f._tmp.path().join("release-count"), "")?;
    success(finish(a).await?)?;
    assert!(f.work.join(".audit/code-1/state.json").is_file());
    success(f.client(&["stop"]).await?)?;
    Ok(())
}

#[tokio::test]
async fn cancelling_a_count_wait_releases_the_next_task_in_the_same_project() -> Result<()> {
    for (first_extra, second_args) in [
        (&["-p", "hello"][..], &["-p", "hello"][..]),
        (&["code-1"][..], &["code-1"][..]),
        (&["-p", "/arena compare"][..], &["-p", "hello"][..]),
    ] {
        let mut f = Fixture::new()?;
        f.upstream()?;
        f.start().await?;
        if *first_extra == ["-p", "/arena compare"][..] {
            let dir = f.work.join(".agents/skills/arena");
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("SKILL.md"),
                "---\nname: arena\ndescription: test\n---\n",
            )?;
        }
        fs::write(f._tmp.path().join("hold-count"), "")?;
        let id = Uuid::new_v4().to_string();
        let mut first_args: Vec<&str> = vec!["--session-id", id.as_str()];
        first_args.extend(first_extra);
        let first = spawn(&f, &f.work, &first_args)?;
        wait_file(&f._tmp.path().join("count-started")).await?;
        let (code, reply) =
            api(&f, Some(&f.work), &format!("/{id}/cancel"), Some(json!({}))).await?;
        assert_eq!(code, 200, "{reply}");
        assert_eq!(reply["cancelled"], true);
        let result = timeout(Duration::from_secs(5), async {
            let first_out = finish(first).await?;
            anyhow::ensure!(
                !first_out.status.success(),
                "cancelled first request should end non-successfully"
            );
            success(finish(spawn(&f, &f.work, second_args)?).await?)?;
            Ok::<(), anyhow::Error>(())
        })
        .await;
        fs::write(f._tmp.path().join("release-count"), "")?;
        result.with_context(|| {
            format!("timed out or failed for {first_extra:?} then {second_args:?}")
        })??;
        if *second_args == ["code-1"][..] {
            anyhow::ensure!(
                f.work.join(".audit/code-1/state.json").is_file(),
                "missing code-1 state"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn stop_reports_waiting_for_in_flight_request_once_and_then_succeeds() -> Result<()> {
    let f = Fixture::new()?;
    f.upstream()?;
    let _cleanup = AutoStop(&f);
    fs::write(f._tmp.path().join("hold-count"), "")?;
    let client = spawn(&f, &f.work, &["-p", "hello"])?;
    wait_file(&f._tmp.path().join("count-started")).await?;
    let stop = spawn(&f, &f.work, &["stop"])?;
    sleep(Duration::from_secs(3)).await;
    fs::write(f._tmp.path().join("release-count"), "")?;
    let stopped = finish(stop).await?;
    let stderr = String::from_utf8_lossy(&stopped.stderr).into_owned();
    assert_eq!(
        stderr
            .matches("処理中の依頼が終わるのを待っています")
            .count(),
        1,
        "{stderr}"
    );
    success(stopped)?;
    assert!(!f.socket.exists());
    success(finish(client).await?)?;
    Ok(())
}

#[tokio::test]
async fn stop_timeout_explains_in_flight_request_without_deadline_error() -> Result<()> {
    let f = Fixture::new()?;
    f.upstream()?;
    let _cleanup = AutoStop(&f);
    fs::write(f._tmp.path().join("hold-count"), "")?;
    let client = spawn(&f, &f.work, &["-p", "hello"])?;
    wait_file(&f._tmp.path().join("count-started")).await?;
    let stop = spawn(&f, &f.work, &["stop"])?;
    let stopped = stop.wait_with_output().await?;
    let stderr = String::from_utf8_lossy(&stopped.stderr).into_owned();
    assert_eq!(stopped.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("処理中の依頼が終わりしだい停止します"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Ctrl+C で中断すれば早く止まります"),
        "{stderr}"
    );
    assert!(!stderr.contains("deadline has elapsed"), "{stderr}");
    fs::write(f._tmp.path().join("release-count"), "")?;
    success(finish(client).await?)?;
    Ok(())
}

#[tokio::test]
async fn stop_without_in_flight_request_succeeds_without_waiting_message() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let _cleanup = AutoStop(&f);
    let stopped = finish(spawn(&f, &f.work, &["stop"])?).await?;
    let stderr = String::from_utf8_lossy(&stopped.stderr).into_owned();
    assert!(
        !stderr.contains("処理中の依頼が終わるのを待っています"),
        "{stderr}"
    );
    success(stopped)?;
    assert!(!f.socket.exists());
    Ok(())
}

#[tokio::test]
async fn overlapping_project_registration_fails_before_serving() -> Result<()> {
    let f = Fixture::new()?;
    let subdir = f.work.join("nested");
    fs::create_dir(&subdir)?;
    let _cleanup = AutoStop(&f);
    for roots in [[&f.work, &f.work], [&f.work, &subdir], [&subdir, &f.work]] {
        register(&f, &[roots[0], roots[1]])?;
        assert!(
            !finish(spawn(&f, &f.work, &["serve"])?)
                .await?
                .status
                .success()
        );
        assert!(!f.socket.exists());
    }
    Ok(())
}

#[tokio::test]
async fn single_root_history_survives_registration_and_both_start_orders() -> Result<()> {
    let f = Fixture::new()?;
    let b = f.work.with_file_name("second");
    fs::create_dir(&b)?;
    f.upstream()?;
    let _cleanup = AutoStop(&f);
    let id = Uuid::new_v4().to_string();
    success(
        f.client(&["--session-id", &id, "-p", "original message"])
            .await?,
    )?;
    assert_eq!(api(&f, None, "", None).await?.1["sessions"], json!([id]));
    success(f.client(&["stop"]).await?)?;
    register(&f, &[&b, &f.work])?;
    for first in [&b, &f.work] {
        success(finish(spawn(&f, first, &["-p", "hello"])?).await?)?;
        let (status, _) = api(&f, Some(&f.work), &format!("/{id}"), None).await?;
        assert_eq!(status, 200);
        let (status, _) = api(&f, Some(&b), &format!("/{id}"), None).await?;
        assert_eq!(status, 404);
        success(f.client(&["--resume", &id, "-p", "more"]).await?)?;
        success(f.client(&["stop"]).await?)?;
    }
    Ok(())
}

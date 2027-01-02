use super::*;

#[tokio::test]
async fn a_new_request_can_finish_while_an_isolated_proposal_is_waiting() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start_with_search(true).await?;
    let id = Uuid::new_v4().to_string();
    fs::write(f._tmp.path().join("hold-count"), "")?;
    let first = tokio::process::Command::from(f.command())
        .args([
            "--mode",
            "json",
            "--session-id",
            &id,
            "-p",
            "run bash: printf primary > answer",
        ])
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()?;
    timeout(Duration::from_secs(5), async {
        while !f._tmp.path().join("count-started").is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let correction = timeout(
        Duration::from_secs(5),
        f.client(&[
            "--resume",
            &id,
            "--mode",
            "json",
            "-p",
            "run bash: test 2 -eq 2",
        ]),
    )
    .await??;
    assert!(correction.status.success(), "{correction:?}");
    let prior = fs::read(saved_session(&f, &id)?)?;
    fs::write(f._tmp.path().join("release-count"), "")?;
    let first = timeout(Duration::from_secs(10), first.wait_with_output()).await??;
    let events = String::from_utf8(first.stdout)?;
    let result: Value = serde_json::from_str(events.lines().last().context("missing outcome")?)?;
    assert_eq!(result["data"]["status"], "blocked", "{events}");
    assert!(!f.work.join("answer").exists());
    assert_eq!(fs::read(saved_session(&f, &id)?)?, prior);
    let conflict = events
        .lines()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|e| e["data"]["phase"] == "commit_blocked")
        .context("missing conflict")?;
    let preserved = Path::new(
        conflict["data"]["saved"]
            .as_str()
            .context("missing preserved files")?,
    );
    assert!(
        preserved
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b"soryu-blocked-")
    );
    assert_eq!(
        fs::read_to_string(preserved.join("winner/work/answer"))?,
        "primary"
    );
    assert!(!preserved.join("base/work/answer").exists());
    fs::remove_dir_all(preserved)?;
    Ok(())
}

#[tokio::test]
async fn the_default_does_not_start_search_and_the_trial_does_not_replan_a_verified_answer()
-> Result<()> {
    for search in [false, true] {
        let mut f = Fixture::new()?;
        f.upstream()?;
        f.start_with_search(search).await?;
        let id = Uuid::new_v4().to_string();
        let out = f
            .client(&[
                "--mode",
                "json",
                "--session-id",
                &id,
                "-p",
                "run bash: test 1 -eq 1",
            ])
            .await?;
        let events = String::from_utf8(out.stdout)?;
        assert!(out.status.success(), "{events}");
        assert_eq!(events.matches("\"type\":\"usage\"").count(), 2);
        assert_eq!(events.contains("\"phase\":\"search_end\""), search);
        assert!(!events.contains("\"phase\":\"plan\""));
        let saved: Value = serde_json::from_slice(&fs::read(saved_session(&f, &id)?)?)?;
        assert_eq!(saved["history"]["id"], id);
        assert!(saved["pending"].is_null());
        assert_eq!(saved["refs"].as_array().unwrap().len(), 1);
        f.stop();
        f.start().await?;
        let resumed = f.client(&["--resume", &id, "-p", "show sampling"]).await?;
        assert!(resumed.status.success(), "{resumed:?}");
    }
    Ok(())
}

async fn trace(f: &Fixture, args: &[&str]) -> Result<Vec<Value>> {
    let out = f.client(args).await?;
    assert!(out.status.success(), "{out:?}");
    let lines = String::from_utf8(out.stdout)?;
    assert!(!lines.contains("PRIVATE") && !lines.contains("history "));
    let rows: Vec<Value> = lines
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?;
    assert!(!rows.is_empty());
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["type"], "ooda");
        assert_eq!(row["seq"], i + 1);
        assert_eq!(row.as_object().unwrap().len(), 20);
        assert!(!row["context"].is_null());
        assert!(row["shared_segments"].as_u64() <= row["segments"].as_u64());
        assert!(row["shared_messages"].as_u64() <= row["messages"].as_u64());
        assert_ne!(row["context"], "mismatch", "{row}");
    }
    assert_eq!(rows.last().unwrap()["status"], "complete");
    Ok(rows)
}

#[tokio::test]
async fn live_trace_follows_real_turns_redacts_contents_and_checks_resume() -> Result<()> {
    for automatic in [false, true] {
        let mut f = Fixture::new()?;
        f.upstream()?;
        f.start_with_search(automatic).await?;
        let id = Uuid::new_v4().to_string();
        let rows = trace(
            &f,
            &[
                "--mode",
                "ooda",
                "--session-id",
                &id,
                "-p",
                "PRIVATE request. run bash: test PRIVATE = PRIVATE",
            ],
        )
        .await?;
        for phase in ["observe", "orient", "decide", "act"] {
            assert!(rows.iter().any(|r| r["phase"] == phase), "{phase}");
        }
        assert!(!rows.iter().any(|r| r["action"] == "isolate"));
        let inferred = rows
            .iter()
            .filter(|r| r["action"] == "infer")
            .collect::<Vec<_>>();
        assert_eq!(inferred.len(), 2);
        assert_eq!(inferred[1]["shared_messages"], inferred[0]["messages"]);
        assert_eq!(inferred[1]["segments"], 1);
        assert_eq!(
            rows.iter()
                .any(|r| r["action"] == "publish" && r["shared_segments"] == 1),
            automatic
        );
        assert!(!format!("{rows:?}").contains(&id));
        f.stop();
        f.start_with_search(automatic).await?;
        let later = trace(
            &f,
            &["--mode", "ooda", "--resume", &id, "-p", "PRIVATE follow up"],
        )
        .await?;
        assert!(
            later
                .iter()
                .any(|r| r["action"] == "resume" && r["segments"] == 1)
        );
        assert!(later.iter().any(|r| r["action"] == "infer"
            && r["context"] == "resumed"
            && r["shared_segments"] == 1
            && r["shared_messages"] == rows.last().unwrap()["messages"]));
    }
    Ok(())
}

#[test]
fn demo_shows_the_public_review_separately_from_the_resumed_session() -> Result<()> {
    let out = Command::new("python3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-B",
            "-c",
            r#"
from bench.ooda_demo import demonstration
from bench.ooda_watch import parse_event
import sys
with demonstration(sys.argv[1], delay=0) as lines:
    for line in lines:
        assert parse_event(line) is not None
        sys.stdout.buffer.write(line)
"#,
            BIN,
        ])
        .output()?;
    assert!(out.status.success(), "{:?}", out.stderr);
    let text = String::from_utf8(out.stdout)?;
    assert!(!text.contains("api.py") && !text.contains("brief.md") && !text.contains("score"));
    let rows = text
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    let split = rows
        .iter()
        .position(|r| r["action"] == "resume")
        .context("session did not resume")?;
    assert_eq!(rows[split - 1]["status"], "complete");
    let search = &rows[split..];
    assert!(search.iter().any(|r| r["action"] == "yield"));
    for role in ["review", "plan"] {
        assert!(search.iter().any(|r| r["role"] == role
            && r["action"] == "infer"
            && r["context"] == "isolated"
            && r["segments"] == 0));
    }
    let child = search
        .iter()
        .find(|r| r["role"] == "branch")
        .context("no branch")?;
    assert!(search.iter().any(|r| r["action"] == "publish"
        && r["parent"] == child["session"]
        && r["verified"] == true
        && r["shared_segments"] == r["segments"]));
    assert_eq!(search.last().unwrap()["status"], "complete");
    assert!(!rows.iter().any(|r| r["context"] == "mismatch"));
    Ok(())
}

#[test]
fn final_verification_labels_do_not_look_like_lost_context() -> Result<()> {
    let out = Command::new("python3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-B",
            "-c",
            r#"
from bench import ooda_demo
import subprocess,sys
from pathlib import Path
exe=Path(sys.argv[1])
with ooda_demo.fixture(exe, {}) as (work,env):
    prompt='Implement api.py. Both test_a.py and test_b.py must pass.'
    run=subprocess.run([exe,'--mode','ooda','-p',prompt],env=env,cwd=work,timeout=30)
    assert run.returncode == 2
def no_local_test(_):
    yield [('write',dict(path='api.py',content='def score(): return 7\n'))]
    yield from ['done']*3
ooda_demo.replies=no_local_test
test='import unittest\nfrom api import score\nclass T(unittest.TestCase):\n def test_value(self): self.assertEqual(score(),7)\n'
for files,req,rc in [({},'Implement api.py.',2),({'test_api.py':test},'Implement api.py. The existing test_api.py must pass.',0)]:
    with ooda_demo.fixture(exe,files) as (work,env):
        run=subprocess.run([exe,'--mode','ooda','-p',req],env=env,cwd=work,timeout=30)
        assert run.returncode==rc
"#,
            BIN,
        ])
        .output()?;
    assert!(out.status.success(), "{:?}", out.stderr);
    let rows = String::from_utf8(out.stdout)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert!(rows.iter().any(|r| r["status"] == "partial"));
    assert_eq!(rows.last().unwrap()["status"], "complete");
    assert!(rows.iter().all(|r| r["context"] != "mismatch"));
    for transfer in rows.iter().filter(|r| r["action"] == "publish") {
        assert_eq!(transfer["context"], "shared");
        assert_eq!(transfer["shared_messages"], transfer["messages"]);
    }
    Ok(())
}

#[test]
fn automatic_search_cannot_substitute_a_local_check_for_an_unavailable_original() -> Result<()> {
    let out = Command::new("python3")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-B",
            "-c",
            r#"
from bench import ooda_demo
from pathlib import Path
import json,subprocess,sys
exe=Path(sys.argv[1])
def replies(_):
    yield [('write',dict(path='api.py',content='def score(): return 7\n')),
           ('bash',dict(command="python3 -B -c 'from api import score; assert score() == 7'",verify=True))]
    yield 'done'
ooda_demo.replies=replies
many=' '.join(f'file-{i}.md' for i in range(257))
test='import unittest\nfrom api import score\nclass T(unittest.TestCase):\n def test_value(self): self.assertEqual(score(),7)\n'
four={f'test_{name}.py':test for name in 'abcd'}
for prompt,files,missing,reason in [
    ('api.py を作成。test_a.pyを実行してください。',{},'test_a.py','unreadable'),
    ('Implement api.py. Run test_a.py. '+many,{},'test_a.py','public_input_limit'),
    ('Implement api.py. Run '+' '.join(four),four,'test_d.py','limit'),
]:
    with ooda_demo.fixture(exe,files) as (work,env):
        run=subprocess.run([exe,'--mode','json','-p',prompt],env=env,cwd=work,timeout=30,stdout=subprocess.PIPE)
        assert run.returncode==2,run.returncode
        events=[e['data'] for e in map(json.loads,run.stdout.splitlines()) if e['type']=='solver']
        assert [(e['id'],e['reason']) for e in events if e['phase']=='test_unavailable']==[(missing,reason)]
        gate=next(e for e in events if e['phase']=='gate')
        assert gate['verified'] and missing in gate['verdict']['skipped']
"#,
            BIN,
        ])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn closing_the_monitor_does_not_cancel_the_requested_work() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start_with_search(true).await?;
    let id = Uuid::new_v4().to_string();
    let mut client = tokio::process::Command::from(f.command())
        .args([
            "--mode",
            "ooda",
            "--session-id",
            &id,
            "-p",
            "run bash: test 1 -eq 1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    drop(client.stdout.take());
    let output = timeout(Duration::from_secs(10), client.wait_with_output()).await??;
    assert!(output.status.success(), "{output:?}");
    let saved: Value = serde_json::from_slice(&fs::read(saved_session(&f, &id)?)?)?;
    assert_eq!(
        saved["history"]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["role"],
        "assistant"
    );
    Ok(())
}

#[tokio::test]
async fn a_superseded_trace_cannot_report_the_new_request_as_its_own() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start_with_search(true).await?;
    let id = Uuid::new_v4().to_string();
    fs::write(f._tmp.path().join("hold-count"), "")?;
    let first = tokio::process::Command::from(f.command())
        .args(["--mode", "ooda", "--session-id", &id, "-p", "first request"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    timeout(Duration::from_secs(5), async {
        while !f._tmp.path().join("count-started").exists() {
            sleep(Duration::from_millis(10)).await
        }
    })
    .await?;
    let next = f
        .client(&[
            "--resume",
            &id,
            "--mode",
            "json",
            "-p",
            "run bash: test 1 -eq 1",
        ])
        .await?;
    assert!(next.status.success());
    fs::write(f._tmp.path().join("release-count"), "")?;
    let old = timeout(Duration::from_secs(10), first.wait_with_output()).await??;
    let lines = String::from_utf8(old.stdout)?;
    let last: Value = serde_json::from_str(lines.lines().last().context("no summary")?)?;
    assert_eq!(last["status"], "blocked");
    assert_eq!(last["verified"], false);
    assert_eq!(last["context"], "unknown");
    assert_eq!(last["segments"], 0);
    Ok(())
}

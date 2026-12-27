use anyhow::{Result, ensure};
use serde_json::{Value, json};
use soryu::{
    agent::{Agent, History, Session, Status},
    scheduler::TurnScheduler,
    splash::{InferenceBackend, Observer},
    stream_guard::{Reply, ToolCall},
    tools::{ToolExecutor, ToolOutput},
    types::{Priority, SessionId, TurnEnvelope},
    vcm::{OUTPUT, WINDOW},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Probe {
    sent: Mutex<Vec<Value>>,
    counts: Mutex<Vec<u32>>,
    script: Mutex<Vec<&'static str>>,
}
impl InferenceBackend for Probe {
    async fn count(&self, _: &Value) -> Result<u32> {
        Ok(self.counts.lock().unwrap().pop().unwrap_or(1000))
    }
    async fn infer(
        &self,
        body: Value,
        _: &mut TurnEnvelope,
        _: &CancellationToken,
        _: &mut Observer<'_>,
    ) -> Result<Reply> {
        self.sent.lock().unwrap().push(body);
        let action = self.script.lock().unwrap().pop().unwrap_or("done");
        let mut calls = vec![];
        let mut message =
            json!({"role":"assistant","content":"answer","reasoning_content":"reason"});
        if action == "invalid" {
            return Ok(Reply {
                message: json!({"content":"invalid arguments for edit"}),
                calls: vec![],
                finish_reason: "invalid_tool".into(),
                usage: Value::Null,
                timings: Value::Null,
                metrics: Value::Null,
            });
        }
        let mut wire = Vec::new();
        for (i, action) in action.split_whitespace().enumerate() {
            let (name, args) = match action {
                "done" => break,
                "verify" => ("bash", json!({"command":"cargo test","verify":true})),
                "checkfile" => ("bash", json!({"command":"test -s file","verify":true})),
                "logcheck" => (
                    "bash",
                    json!({"command":"test -s file && echo checked >> check.log","verify":true}),
                ),
                "diff" => (
                    "bash",
                    json!({"command":"git status --short && git diff --stat"}),
                ),
                "gitclaim" => (
                    "bash",
                    json!({"command":"git status --short; git diff --stat", "verify":true}),
                ),
                "labeldiff" => (
                    "bash",
                    json!({"command":"git status --short; echo ---; git diff", "verify":true}),
                ),
                "change" => (
                    "bash",
                    json!({"command":"git status --short; printf changed > file"}),
                ),
                "failed" => ("bash", json!({"command":"false | tail -n 1","verify":true})),
                "masked" => (
                    "bash",
                    json!({"command":"echo checking; test -s missing || echo FAILED","verify":true}),
                ),
                "labelled" => (
                    "bash",
                    json!({"command":"printf 'checking'; cargo test","verify":true}),
                ),
                "printed" => (
                    "bash",
                    json!({"command":"echo 'cargo test; passed'","verify":true}),
                ),
                "inspect" => ("bash", json!({"command":"printf 'cargo test'"})),
                "child" => ("task", json!({"prompt":"work"})),
                "emptywait" => ("task", json!({"wait":true})),
                "memory" => ("mem_read", json!({"id":1})),
                "write" => ("write", json!({"path":"file","content":"edited"})),
                "ls" => ("ls", json!({})),
                "other" => ("read", json!({"path":"other"})),
                _ => ("read", json!({"path":"file"})),
            };
            let id = format!("x{i}");
            wire.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}));
            calls.push(ToolCall {
                id,
                name: name.into(),
                arguments: args,
            });
        }
        if !calls.is_empty() {
            message["tool_calls"] = wire.into();
        }
        Ok(Reply {
            message,
            finish_reason: if calls.is_empty() {
                "stop"
            } else {
                "tool_calls"
            }
            .into(),
            calls,
            usage: Value::Null,
            timings: Value::Null,
            metrics: Value::Null,
        })
    }
}
struct Tools {
    lane: Arc<TurnScheduler>,
    calls: Mutex<Vec<String>>,
    digests: Mutex<usize>,
}
impl ToolExecutor for Tools {
    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        if name == "_digest" {
            *self.digests.lock().unwrap() += 1;
            let writes = self
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|s| *s == "write")
                .count();
            return Ok(ToolOutput::text(format!("tree-{writes}")));
        }
        let _slot = timeout(
            Duration::from_millis(100),
            self.lane.acquire(Priority::Background),
        )
        .await?;
        self.calls.lock().unwrap().push(name.to_owned());
        if name == "task" && args["wait"] == true {
            return Ok(ToolOutput::failure("No tasks were pending"));
        }
        Ok(ToolOutput::text("ok"))
    }
}
fn setup(script: &[&'static str]) -> (Agent<Probe>, Tools, History) {
    let a = Agent::new(Probe::default());
    *a.backend.script.lock().unwrap() = script.iter().copied().rev().collect();
    let t = Tools {
        lane: a.scheduler.clone(),
        calls: Mutex::new(vec![]),
        digests: Mutex::default(),
    };
    let h = History::new(
        SessionId("test".into()),
        "scope".into(),
        vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":"goal"}),
        ],
    );
    (a, t, h)
}

#[tokio::test]
async fn invalid_batch_is_not_run_and_the_model_gets_feedback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["invalid", "verify", "done"]);
    let session = Session::new(history, dir.path())?;
    let out = agent
        .run(
            &session,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(*tools.calls.lock().unwrap(), ["bash"]);
    let sent = agent.backend.sent.lock().unwrap();
    assert_eq!(sent[1]["repetition_penalty"], 1.08);
    assert!(
        sent[1]["messages"]
            .to_string()
            .contains("invalid arguments for edit")
    );
    Ok(())
}

#[tokio::test]
async fn command_text_alone_is_not_verification() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, t, h) = setup(&["inspect", "done", "verify", "done"]);
    let out = a
        .run(
            &Session::new(h, tmp.path())?,
            &t,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.version.0, 4);
    assert_eq!(out.status, Status::Complete);
    Ok(())
}
#[tokio::test]
async fn a_label_before_a_real_check_does_not_discard_the_verification() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, t, h) = setup(&["printed", "done", "labelled", "done"]);
    let session = Session::new(h, dir.path())?;
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(*t.calls.lock().unwrap(), ["bash", "bash"]);
    Ok(())
}

#[tokio::test]
async fn a_successful_check_resets_the_retry_budget_for_later_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, t, h) = setup(&["done", "done", "verify", "write", "done", "verify", "done"]);
    let session = Session::new(h, dir.path())?;
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(*t.calls.lock().unwrap(), ["bash", "write", "bash"]);
    Ok(())
}

#[tokio::test]
async fn a_final_git_inspection_preserves_but_cannot_create_a_verification() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    let dir = tempfile::tempdir()?;
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()?
            .success()
    );
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    std::fs::write(dir.path().join("other"), "other")?;
    for (script, edit_after, want) in [
        ("checkfile diff", None, Status::Complete),
        ("checkfile gitclaim", None, Status::Complete),
        ("checkfile labeldiff", None, Status::Complete),
        ("labeldiff", None, Status::Partial),
        ("checkfile labeldiff", Some(1), Status::Partial),
        ("checkfile diff", Some(1), Status::Partial),
        ("checkfile gitclaim", Some(1), Status::Partial),
        ("checkfile read", Some(1), Status::Partial),
        ("checkfile other read", Some(2), Status::Partial),
        ("logcheck diff", None, Status::Complete),
        ("diff", None, Status::Partial),
        ("checkfile change", None, Status::Partial),
        ("checkfile failed", None, Status::Partial),
        ("masked", None, Status::Partial),
        ("failed gitclaim", None, Status::Partial),
        ("gitclaim", None, Status::Partial),
    ] {
        let state = tempfile::tempdir()?;
        std::fs::write(dir.path().join("file"), "initial")?;
        let (agent, _, history) = setup(&[script]);
        let out = agent
            .run(
                &Session::new(history, state.path())?,
                &worker,
                None,
                &CancellationToken::new(),
                &mut |event| {
                    if event.kind == "tool_end" && event.data["segment"].as_u64() == edit_after {
                        std::fs::write(dir.path().join("file"), "").unwrap();
                    }
                },
            )
            .await?;
        assert_eq!(out.status, want, "{script}, edit_after={edit_after:?}");
        if script == "checkfile change" {
            assert_eq!(std::fs::read_to_string(dir.path().join("file"))?, "changed");
        }
    }
    Ok(())
}

#[tokio::test]
async fn child_wait_releases_slot_and_unverified_completion_is_deferred() -> Result<()> {
    let d = tempfile::tempdir()?;
    let (a, t, h) = setup(&["child", "done", "verify", "done"]);
    let session = Session::new(h, d.path())?;
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(out.version.0, 4);
    assert_eq!(*t.calls.lock().unwrap(), ["task", "bash"]);
    Ok(())
}
#[tokio::test]
async fn isolated_workers_do_not_replace_or_invalidate_parent_checks() -> Result<()> {
    for (script, want) in [
        ("child", Status::Complete),
        ("emptywait", Status::Partial),
        ("emptywait child", Status::Complete),
        ("write child", Status::Partial),
        ("verify child", Status::Complete),
        ("verify emptywait", Status::Partial),
    ] {
        let dir = tempfile::tempdir()?;
        let (agent, tools, mut history) = setup(&[script, "done"]);
        history.require_verification = false;
        let session = Session::new(history, dir.path())?;
        let out = agent
            .run(
                &session,
                &tools,
                None,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        assert_eq!(out.status, want, "{script}");
    }
    Ok(())
}

#[tokio::test]
async fn one_workspace_scan_per_read_batch_with_fresh_checks_after_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, t, h) = setup(&["read other write read ls", "ls ls verify other", "done"]);
    let session = Session::new(h, dir.path())?;
    let mut trees = Vec::new();
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |e| {
            if e.kind == "tool_start" && e.data["tree_digest"].is_string() {
                trees.push(e.data["tree_digest"].as_str().unwrap().to_owned());
            }
        })
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(
        trees,
        [
            "tree-0", "tree-0", "tree-1", "tree-1", "tree-1", "tree-1", "tree-1"
        ]
    );
    assert_eq!(*t.digests.lock().unwrap(), 7);
    assert_eq!(
        *t.calls.lock().unwrap(),
        ["read", "read", "write", "read", "ls", "ls", "bash", "read"]
    );
    Ok(())
}

#[tokio::test]
async fn repeated_file_question_requests_fresh_evidence_only_after_read_only_tools() -> Result<()> {
    for (action, question, refresh) in [
        ("read", "read file", true),
        ("read", "summarize earlier answer", false),
        ("verify", "read file", false),
    ] {
        let dir = tempfile::tempdir()?;
        let (agent, tools, mut history) = setup(&[action, "done", "done"]);
        history.require_verification = false;
        history.messages[1]["content"] =
            json!("Working directory: /repo\nProject skills:\n\nread file\n");
        let session = Session::new(history, dir.path())?;
        for text in [None, Some(question.to_owned())] {
            agent
                .run(
                    &session,
                    &tools,
                    text,
                    &CancellationToken::new(),
                    &mut |_| {},
                )
                .await?;
        }
        let sent = agent.backend.sent.lock().unwrap();
        let messages = sent[2]["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"], question);
        assert_eq!(messages[messages.len() - 2]["role"] == "user", refresh);
    }
    Ok(())
}

#[tokio::test]
async fn repeated_read_in_one_reply_observes_an_external_edit() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog, types::SegmentId};
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("file");
    std::fs::write(&file, "first")?;
    std::fs::write(dir.path().join("other"), "unrelated")?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        true,
    )?;
    let (agent, _, mut history) = setup(&["other read read read", "done"]);
    history.require_verification = false;
    let state = tempfile::tempdir()?;
    let session = Session::new(history, state.path())?;
    agent
        .run(
            &session,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "tool_end" {
                    match event.data["segment"].as_u64() {
                        Some(1) => std::fs::write(&file, "temporary").unwrap(),
                        Some(2) => std::fs::write(&file, "first").unwrap(),
                        Some(3) => std::fs::write(&file, "later").unwrap(),
                        _ => {}
                    }
                }
            },
        )
        .await?;
    let memory = session.snapshot().memory;
    assert_eq!(memory.read(SegmentId(1), 0)?, "unrelated");
    assert_eq!(memory.read(SegmentId(2), 0)?, "temporary");
    assert_eq!(memory.read(SegmentId(3), 0)?, "first");
    assert_eq!(memory.read(SegmentId(4), 0)?, "later");
    Ok(())
}

#[tokio::test]
async fn no_recursive_memory_or_repeated_side_effects() -> Result<()> {
    let d = tempfile::tempdir()?;
    let (a, t, h) = setup(&["read", "read", "read", "memory", "verify", "done"]);
    let session = Session::new(h, d.path())?;
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(*t.calls.lock().unwrap(), ["read", "bash"]);
    assert_eq!(session.snapshot().memory.refs().len(), 2);
    let sent = a.backend.sent.lock().unwrap();
    assert_eq!(sent[3]["repetition_penalty"], 1.08);
    assert_eq!(sent[3]["reasoning_effort"], "xhigh");
    Ok(())
}
#[tokio::test]
async fn rebuild_and_recount_before_inference() -> Result<()> {
    for overflow in [true, false] {
        let d = tempfile::tempdir()?;
        let (a, t, mut h) = setup(&[]);
        h.require_verification = false;
        h.messages
            .push(json!({"role":"tool","name":"read","content":"s".repeat(500_000)}));
        *a.backend.counts.lock().unwrap() = vec![if overflow { 245761 } else { 245760 }, WINDOW];
        let r = a
            .run(
                &Session::new(h, d.path())?,
                &t,
                None,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await;
        let sent = a.backend.sent.lock().unwrap();
        if overflow {
            ensure!(r.is_err() && sent.is_empty());
        } else {
            assert_eq!(r?.status, Status::Complete);
            assert!(sent[0].to_string().len() < 10000);
        }
    }
    Ok(())
}
#[tokio::test]
async fn oversized_rebuilt_history_preserves_the_initial_and_current_requests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    let cap = WINDOW - OUTPUT;
    *agent.backend.counts.lock().unwrap() = vec![cap, cap + 1, WINDOW];
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            Some("current request".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let sent = agent.backend.sent.lock().unwrap();
    let messages = sent[0]["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"], "goal");
    assert_eq!(messages[2]["content"], "current request");
    assert_eq!(messages.len(), 4);
    Ok(())
}
#[tokio::test]
async fn same_session_serialized_and_fork_version_checked() -> Result<()> {
    let d = tempfile::tempdir()?;
    let (a, t, mut h) = setup(&[]);
    h.require_verification = false;
    let session = Session::new(h, d.path())?;
    let token = CancellationToken::new();
    let mut one = |_| {};
    let mut two = |_| {};
    let (r, s) = tokio::join!(
        a.run(&session, &t, Some("a".into()), &token, &mut one),
        a.run(&session, &t, Some("b".into()), &token, &mut two)
    );
    assert_ne!(r?.version, s?.version);
    let snapshot = session.snapshot();
    assert_eq!(snapshot.history.version.0, 2);
    assert!(
        snapshot
            .fork(SessionId("stale".into()), soryu::types::HistoryVersion(1))
            .is_err()
    );
    assert_eq!(
        snapshot
            .fork(SessionId("child".into()), snapshot.history.version)?
            .history
            .salt,
        "scope"
    );
    Ok(())
}

#[tokio::test]
async fn deadline_is_visible_before_verification_and_blocks_late_calls() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (mut a, t, h) = setup(&["verify", "done"]);
    a.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(100));
    let s = Session::new(h, tmp.path())?;
    let out = a
        .run(&s, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Complete);
    let body = a.backend.sent.lock().unwrap()[0].to_string();
    assert!(body.contains("seconds remain"));
    a.deadline = Some(tokio::time::Instant::now());
    let out = a
        .run(
            &s,
            &t,
            Some("late".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.status, Status::Partial);
    assert_eq!(a.backend.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn real_edit_changes_the_workspace_digest() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    let dir = tempfile::tempdir()?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    let mut previous = String::new();
    for text in ["abc", "xyz"] {
        let output = worker
            .execute("write", &json!({"path":"data","content":text}))
            .await?;
        assert_eq!(output.code, 0);
        let digest = worker.execute("_digest", &Value::Null).await?;
        assert_eq!(digest.code, 0);
        assert_ne!(previous, digest.stdout);
        previous = digest.stdout;
    }
    Ok(())
}

#[tokio::test]
async fn a_timed_trial_can_use_its_remaining_time_after_the_interactive_limit() -> Result<()> {
    for timed in [false, true] {
        let trial = tempfile::tempdir()?;
        let (mut a, t, h) = setup(&["verify", "done"]);
        a.max_turns = 1;
        a.deadline = timed.then(|| tokio::time::Instant::now() + Duration::from_secs(1000));
        let r = a
            .run(
                &Session::new(h, trial.path())?,
                &t,
                None,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        assert_eq!(
            r.status,
            if timed {
                Status::Complete
            } else {
                Status::Partial
            }
        );
    }
    Ok(())
}

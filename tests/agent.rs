use anyhow::{Result, ensure};
use serde_json::{Value, json};
use soryu::{
    agent::{Agent, Episode, History, Session, Status},
    scheduler::TurnScheduler,
    splash::{Event, InferenceBackend, Observer, RepeatedGeneration},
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

#[path = "agent/ooda.rs"]
mod ooda;

#[derive(Default)]
struct Probe {
    sent: Mutex<Vec<Value>>,
    counted: Mutex<Vec<Value>>,
    counts: Mutex<Vec<u32>>,
    script: Mutex<Vec<&'static str>>,
    timings_queue: Mutex<Vec<Value>>,
}
impl InferenceBackend for Probe {
    async fn count(&self, body: &Value) -> Result<u32> {
        self.counted.lock().unwrap().push(body.clone());
        Ok(self.counts.lock().unwrap().pop().unwrap_or(1000))
    }
    async fn infer(
        &self,
        body: Value,
        turn: &mut TurnEnvelope,
        cancel: &CancellationToken,
        observer: &mut Observer<'_>,
    ) -> Result<Reply> {
        self.sent.lock().unwrap().push(body);
        let action = self.script.lock().unwrap().pop().unwrap_or("done");
        // Why: The default queue is empty, so existing probes keep returning Null timings.
        let timings = if action == "handoff" {
            Value::Null
        } else {
            self.timings_queue
                .lock()
                .unwrap()
                .pop()
                .unwrap_or(Value::Null)
        };
        let mut calls = vec![];
        let mut message =
            json!({"role":"assistant","content":"answer","reasoning_content":"reason"});
        if action == "handoff" {
            observer(Event {
                turn: turn.clone(),
                kind: "text",
                data: json!({"content": "結論: 原因特定の結論。棄却した仮説: 棄却した仮説。#1 を参照。"}),
            });
            return Ok(Reply {
                message: json!({"role":"assistant","content":"結論: 原因特定の結論。棄却した仮説: 棄却した仮説。#1 を参照。","reasoning_content":"reason"}),
                calls: vec![],
                finish_reason: "stop".into(),
                usage: json!({"summary": true}),
                timings: json!({"summary": true}),
                metrics: Value::Null,
                continuation: None,
            });
        }
        if action == "empty" {
            return Ok(Reply {
                message: json!({"role":"assistant","content":"  ","reasoning_content":"reason"}),
                calls: vec![],
                finish_reason: "empty".into(),
                usage: Value::Null,
                timings,
                metrics: Value::Null,
                continuation: None,
            });
        }
        if action == "length" {
            return Ok(Reply {
                message: json!({"role":"assistant","content":"truncated","reasoning_content":"reason"}),
                calls: vec![],
                finish_reason: "length".into(),
                usage: Value::Null,
                timings,
                metrics: Value::Null,
                continuation: None,
            });
        }
        if action == "error" {
            return Err(anyhow::anyhow!("probe error"));
        }
        if action == "repeated" {
            return Err(RepeatedGeneration.into());
        }
        if action == "cancel" {
            cancel.cancel();
            return Err(anyhow::anyhow!("cancelled"));
        }
        if action == "invalid" {
            return Ok(Reply {
                message: json!({"content":"invalid arguments for edit"}),
                calls: vec![],
                finish_reason: "invalid_tool".into(),
                usage: Value::Null,
                timings,
                metrics: Value::Null,
                continuation: None,
            });
        }
        if action == "length" {
            return Ok(Reply {
                message: json!({"role":"assistant","content":"truncated"}),
                calls: vec![],
                finish_reason: "length".into(),
                usage: Value::Null,
                timings: Value::Null,
                metrics: Value::Null,
                continuation: None,
            });
        }
        let mut wire = Vec::new();
        for (i, action) in action.split_whitespace().enumerate() {
            let (name, args) = match action {
                name if name.starts_with("case:") => ooda::call(&name[5..]),
                "done" => break,
                "verify" => ("bash", json!({"command":"cargo test","verify":true})),
                "checkfile" => ("bash", json!({"command":"test -s file","verify":true})),
                "grep" => ("bash", json!({"command":"grep -n initial file"})),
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
                "pagediff" => (
                    "bash",
                    json!({"command":"git --no-pager status --short; echo ---; git -C . diff --stat", "verify":true}),
                ),
                "pagecheck" => (
                    "bash",
                    json!({"command":"git -C . --no-pager diff --check", "verify":true}),
                ),
                "labeldiff" => (
                    "bash",
                    json!({"command":"git status --short; echo ---; git diff", "verify":true}),
                ),
                "diffhead" => (
                    "bash",
                    json!({"command":"git diff --stat; git diff -- file | head -n 120", "verify":true}),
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
                "shortcircuit" => (
                    "bash",
                    json!({"command":"cd . && test -s missing && if test -s file; then echo ok; else echo failed; fi && echo done || true","verify":true}),
                ),
                "cdguard" => (
                    "bash",
                    json!({"command":"cd . || exit 1\ntest -s file","verify":true}),
                ),
                "iffalse" => (
                    "bash",
                    json!({"command":"if false; then\n  test -s surely_missing\nfi","verify":true}),
                ),
                "whilefalse" => (
                    "bash",
                    json!({"command":"while false; do\n  test -s surely_missing\ndone","verify":true}),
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
                "editA" => (
                    "edit",
                    json!({"path":"file","edits":[{"oldText":"A","newText":"B"}]}),
                ),
                "editB" => (
                    "edit",
                    json!({"path":"file","edits":[{"oldText":"B","newText":"A"}]}),
                ),
                "editMissing" => (
                    "edit",
                    json!({"path":"file","edits":[{"oldText":"missing","newText":"replacement"}]}),
                ),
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
            timings,
            metrics: Value::Null,
            continuation: None,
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
        if name == "edit"
            && args["edits"]
                .as_array()
                .is_some_and(|edits| edits.iter().any(|e| e["oldText"] == "missing"))
        {
            return Ok(ToolOutput::failure("expected one literal match"));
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

fn set_counts(agent: &Agent<Probe>, desired: Vec<u32>) {
    *agent.backend.counts.lock().unwrap() = desired.into_iter().rev().collect();
}
fn set_timings(agent: &Agent<Probe>, desired: Vec<Value>) {
    *agent.backend.timings_queue.lock().unwrap() = desired.into_iter().rev().collect();
}
fn high_timings(count: usize) -> Vec<Value> {
    vec![json!({"prompt_ms": 30, "predicted_ms": 10}); count]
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
        ("checkfile", None, Status::Complete),
        ("checkfile", Some(1), Status::Partial),
        ("diffhead", None, Status::Partial),
        ("checkfile diffhead", None, Status::Complete),
        ("checkfile diffhead", Some(1), Status::Partial),
        ("checkfile grep", None, Status::Complete),
        ("grep", None, Status::Partial),
        ("checkfile grep", Some(1), Status::Partial),
        ("checkfile diff", None, Status::Complete),
        ("checkfile gitclaim", None, Status::Complete),
        ("failed pagediff", None, Status::Partial),
        ("pagediff", None, Status::Partial),
        ("checkfile pagediff", None, Status::Complete),
        ("checkfile pagediff", Some(1), Status::Partial),
        ("pagecheck", None, Status::Complete),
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
        ("shortcircuit", None, Status::Partial),
        ("cdguard", None, Status::Complete),
        ("iffalse", None, Status::Partial),
        ("whilefalse", None, Status::Partial),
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
    // Recovery: an external change after the first check must hold the first
    // final answer, and a second check of the changed file must complete.
    std::fs::write(dir.path().join("file"), "initial")?;
    let state = tempfile::tempdir()?;
    let (agent, _, history) = setup(&["checkfile", "done", "checkfile", "done"]);
    let out = agent
        .run(
            &Session::new(history, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "tool_end" && event.data["segment"].as_u64() == Some(1) {
                    std::fs::write(dir.path().join("file"), "changed").unwrap();
                }
            },
        )
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 4);
    assert_eq!(std::fs::read_to_string(dir.path().join("file"))?, "changed");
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
async fn third_unverified_answer_is_returned_with_prefix_and_kept_in_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, t, h) = setup(&["done", "done", "done"]);
    let session = Session::new(h, dir.path())?;
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Partial);
    assert_eq!(out.text, "【未検証】answer");
    let sent = a.backend.sent.lock().unwrap();
    for index in [1, 2] {
        let text = sent[index]["messages"].to_string();
        assert!(text.contains("The previous answer was not delivered to the user."));
        assert!(text.contains("Never repeat a one-shot command."));
        assert!(text.contains("If the user forbids additional tools, commands, or verification"));
        assert!(text.contains("call no additional tools"));
        assert!(text.contains("return the final answer immediately"));
        assert!(text.contains("even if unverified"));
        assert!(text.contains("preserving the specified format"));
        assert!(text.contains("Otherwise, use bash with verify=true"));
        assert!(text.contains("Unrelated search is not verification."));
    }
    let history = session.snapshot().history;
    let last = history.messages.last().expect("missing final history");
    assert_eq!(last["role"], "assistant");
    assert_eq!(last["content"], "【未検証】answer");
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
async fn normal_mode_rechecks_the_verified_version_before_answering() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, t, mut h) = setup(&["verify", "done"]);
    h.require_verification = false;
    let session = Session::new(h, dir.path())?;
    let out = a
        .run(&session, &t, None, &CancellationToken::new(), &mut |_| {})
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(*t.digests.lock().unwrap(), 3);
    assert_eq!(*t.calls.lock().unwrap(), ["bash"]);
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
            "tree-0", "tree-0", "tree-0", "tree-1", "tree-1", "tree-1", "tree-1", "tree-1"
        ]
    );
    assert_eq!(*t.digests.lock().unwrap(), 9);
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
async fn alternating_edits_block_before_execution_and_escalate() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("file");
    std::fs::write(&file, "A")?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    let (agent, _, mut history) = setup(&[
        "read", "editA", "editB", "editA", "editB", "editA", "editB", "editA", "done",
    ]);
    history.require_verification = false;
    let state = tempfile::tempdir()?;
    let session = Session::new(history, state.path())?;
    let mut blocked = Vec::new();
    let mut successful_edits = 0;
    agent
        .run(
            &session,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "blocked_repeat" {
                    blocked.push((
                        event.data["name"].as_str().unwrap_or_default().to_owned(),
                        event.data["escalate"].as_bool().unwrap_or(false),
                    ));
                }
                if event.kind == "tool_end"
                    && event.data["name"] == "edit"
                    && event.data["code"] == 0
                {
                    successful_edits += 1;
                }
            },
        )
        .await?;
    assert_eq!(blocked.len(), 2);
    assert_eq!(blocked[0].0, "edit");
    assert!(!blocked[0].1);
    assert_eq!(blocked[1].0, "edit");
    assert!(blocked[1].1);
    assert_eq!(successful_edits, 4);
    assert_eq!(std::fs::read_to_string(&file)?, "A");
    let messages = session.snapshot().history.messages;
    assert!(messages.iter().any(|m| {
        m["content"]
            .as_str()
            .unwrap_or_default()
            .contains("Switch strategy.")
    }));
    Ok(())
}

#[tokio::test]
async fn failed_edit_is_refused_before_second_execution() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("file");
    std::fs::write(&file, "A")?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    let (agent, _, mut history) = setup(&["read", "editMissing", "editMissing", "done"]);
    history.require_verification = false;
    let state = tempfile::tempdir()?;
    let session = Session::new(history, state.path())?;
    let mut blocked = 0;
    let mut edit_ends = 0;
    agent
        .run(
            &session,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "blocked_repeat" {
                    blocked += 1;
                }
                if event.kind == "tool_end" && event.data["name"] == "edit" {
                    edit_ends += 1;
                }
            },
        )
        .await?;
    assert_eq!(blocked, 1);
    assert_eq!(edit_ends, 1);
    assert_eq!(std::fs::read_to_string(&file)?, "A");
    Ok(())
}

#[tokio::test]
async fn failed_edit_preserves_verification_and_completes_without_recheck() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["checkfile", "editMissing", "done"]);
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
    assert_eq!(*tools.calls.lock().unwrap(), ["bash", "edit"]);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn successful_edit_requires_reverification() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["verify", "editA", "done", "verify", "done"]);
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
    assert_eq!(*tools.calls.lock().unwrap(), ["bash", "edit", "bash"]);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 5);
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
async fn expanded_output_reserves_the_full_window_before_inference() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&[]);
    let episode = Episode {
        max_tokens: 28672,
        thinking_token_budget: 24576,
        ..Episode::default()
    };
    let count = WINDOW - episode.max_tokens + 1;
    set_counts(&agent, vec![count, count, count]);
    let error = agent
        .run_episode(
            &Session::new(history, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
            Some((episode, |_| async { Ok(()) })),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("reserved output"));
    assert!(agent.backend.sent.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn oversized_rebuilt_history_preserves_the_initial_and_current_requests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    h.messages
        .push(json!({"role":"tool","name":"read","content":"preserved result"}));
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
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[3]["content"], "current request");
    assert!(
        messages[2]["content"]
            .as_str()
            .unwrap()
            .contains("Recent tool results")
    );
    assert!(!sent[0].to_string().contains("\"internal\""));
    assert!(!sent[0].to_string().contains("\"tool_notes\""));
    assert!(
        messages[2]["content"]
            .as_str()
            .unwrap()
            .contains("read: preserved result")
    );
    Ok(())
}
#[tokio::test]
async fn handoff_summary_prefix_matches_the_counted_body_after_a_normal_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["read", "handoff", "done"]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    *agent.backend.counts.lock().unwrap() = vec![1000, 190000, 1000];
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let sent = agent.backend.sent.lock().unwrap();
    let counted = agent.backend.counted.lock().unwrap();
    assert_eq!(sent.len(), 3);
    let summary = &sent[1];
    let counted_body = &counted[1];
    let summary_messages = summary["messages"].as_array().unwrap();
    let counted_messages = counted_body["messages"].as_array().unwrap();
    assert_eq!(
        serde_json::to_string(&summary_messages[..counted_messages.len()]).unwrap(),
        serde_json::to_string(&counted_messages).unwrap()
    );
    assert_eq!(summary["tools"], counted_body["tools"]);
    assert_eq!(summary["cache_salt"], counted_body["cache_salt"]);
    assert_eq!(
        summary["reasoning_effort"],
        counted_body["reasoning_effort"]
    );
    let first = &sent[0];
    let first_messages = first["messages"].as_array().unwrap();
    assert_eq!(
        serde_json::to_string(&summary_messages[..first_messages.len()]).unwrap(),
        serde_json::to_string(&first_messages).unwrap()
    );
    assert_eq!(summary["tools"], first["tools"]);
    assert_eq!(summary["cache_salt"], first["cache_salt"]);
    assert_eq!(summary["reasoning_effort"], first["reasoning_effort"]);
    assert_eq!(summary_messages.len(), counted_messages.len() + 1);
    assert!(
        summary_messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Summarize the current work")
    );
    assert_eq!(summary["max_tokens"], json!(2048));
    assert_eq!(summary["thinking_token_budget"], json!(1024));
    Ok(())
}
#[tokio::test]
async fn handoff_summary_reaches_the_main_request_without_its_instruction_or_key() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["handoff", "done"]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    *agent.backend.counts.lock().unwrap() = vec![1000, 190000];
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let sent = agent.backend.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let main = sent[1].to_string();
    assert!(main.contains("原因特定の結論"));
    assert!(main.contains("棄却した仮説"));
    assert!(main.contains("#1"));
    assert!(!main.contains("Summarize the current work"));
    assert!(!main.contains("\"handoff_note\""));
    Ok(())
}
#[tokio::test]
async fn handoff_window_boundary_is_exact() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["handoff", "done"]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    *agent.backend.counts.lock().unwrap() = vec![1000, WINDOW - 4096];
    let out = agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 2);
    let dir2 = tempfile::tempdir()?;
    let (agent2, tools2, mut h2) = setup(&["done"]);
    h2.require_verification = false;
    h2.messages
        .push(json!({"role":"user","content":"earlier request"}));
    *agent2.backend.counts.lock().unwrap() = vec![1000, WINDOW - 4096 + 1];
    let out2 = agent2
        .run(
            &Session::new(h2, dir2.path())?,
            &tools2,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out2.status, Status::Complete);
    assert_eq!(agent2.backend.sent.lock().unwrap().len(), 1);
    Ok(())
}
#[tokio::test]
async fn handoff_failure_falls_back_and_keeps_the_previous_note() -> Result<()> {
    for action in ["error", "empty", "length", "grep", "invalid"] {
        let dir = tempfile::tempdir()?;
        let (agent, tools, mut h) = setup(&[action, "done"]);
        h.require_verification = false;
        h.messages.push(json!({"role":"user","content":"previous: 原因特定の結論。棄却した仮説。#2", "internal": true, "handoff_note": "previous: 原因特定の結論。棄却した仮説。#2"}));
        *agent.backend.counts.lock().unwrap() = vec![1000, 190000];
        let out = agent
            .run(
                &Session::new(h, dir.path())?,
                &tools,
                None,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        assert_eq!(out.status, Status::Complete);
        assert_eq!(agent.backend.sent.lock().unwrap().len(), 2);
        assert!(tools.calls.lock().unwrap().is_empty());
        let main = agent.backend.sent.lock().unwrap()[1].to_string();
        assert!(
            main.contains("previous: 原因特定の結論"),
            "{action}: {main}"
        );
        assert!(main.contains("#2"));
        assert!(!main.contains("\"handoff_note\""));
    }
    Ok(())
}
#[tokio::test]
async fn repeated_generation_recovery_skips_summary_and_keeps_the_previous_note() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["repeated", "done"]);
    h.require_verification = false;
    h.messages.push(json!({"role":"user","content":"previous: 原因特定の結論。棄却した仮説。#3", "internal": true, "handoff_note": "previous: 原因特定の結論。棄却した仮説。#3"}));
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let sent = agent.backend.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["max_tokens"], json!(OUTPUT));
    let main = sent[1].to_string();
    assert!(main.contains("previous: 原因特定の結論"));
    assert!(main.contains("#3"));
    Ok(())
}
#[tokio::test]
async fn cancelling_during_summary_stops_before_the_main_inference() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["cancel", "done"]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    *agent.backend.counts.lock().unwrap() = vec![1000, 190000];
    let token = CancellationToken::new();
    let r = agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &token,
            &mut |_| {},
        )
        .await;
    assert!(r.is_err());
    assert!(r.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 1);
    Ok(())
}
#[tokio::test]
async fn summary_text_does_not_leak_to_the_observer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["handoff", "done"]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    *agent.backend.counts.lock().unwrap() = vec![1000, 190000];
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    assert!(
        !events
            .iter()
            .any(|e| e.data.to_string().contains("原因特定の結論"))
    );
    assert!(!events.iter().any(|e| e.kind == "text"));
    let rebuilds: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "memory_rebuild")
        .collect();
    assert_eq!(rebuilds.len(), 1);
    assert_eq!(rebuilds[0].data["handoff"], json!("ok"));
    assert_eq!(rebuilds[0].data["usage"], json!({"summary": true}));
    assert_eq!(rebuilds[0].data["timings"], json!({"summary": true}));
    Ok(())
}

#[tokio::test]
async fn prompt_ratio_fires_after_eight_high_ratio_turns() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[
        "read", "read", "read", "read", "read", "read", "read", "read", "handoff", "done",
    ]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    let mut counts = vec![64_000; 9];
    counts.push(1000);
    set_counts(&agent, counts);
    set_timings(&agent, high_timings(9));
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    let sent = agent.backend.sent.lock().unwrap();
    assert_eq!(sent.len(), 10);
    let rebuilds: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "memory_rebuild")
        .collect();
    assert_eq!(rebuilds.len(), 1);
    assert_eq!(rebuilds[0].data["reason"], json!("prompt_ratio"));
    assert_eq!(rebuilds[0].data["handoff"], json!("ok"));
    let main = sent[9].to_string();
    assert!(main.contains("原因特定の結論"));
    assert!(main.contains("棄却した仮説"));
    assert!(main.contains("#1"));
    Ok(())
}
#[tokio::test]
async fn prompt_ratio_does_not_fire_below_64000_tokens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[
        "read", "read", "read", "read", "read", "read", "read", "read", "done",
    ]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    set_counts(&agent, vec![63_999; 9]);
    set_timings(&agent, high_timings(9));
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 9);
    assert!(!events.iter().any(|e| e.kind == "memory_rebuild"));
    Ok(())
}
#[tokio::test]
async fn prompt_ratio_does_not_fire_at_exactly_25_percent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[
        "read", "read", "read", "read", "read", "read", "read", "read", "done",
    ]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    set_counts(&agent, vec![64_000; 9]);
    set_timings(
        &agent,
        vec![json!({"prompt_ms": 25, "predicted_ms": 75}); 9],
    );
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 9);
    assert!(!events.iter().any(|e| e.kind == "memory_rebuild"));
    Ok(())
}
#[tokio::test]
async fn prompt_ratio_does_not_fire_with_seven_samples() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[
        "read", "read", "read", "read", "read", "read", "read", "done",
    ]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    set_counts(&agent, vec![64_000; 8]);
    set_timings(&agent, high_timings(8));
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 8);
    assert!(!events.iter().any(|e| e.kind == "memory_rebuild"));
    Ok(())
}
#[tokio::test]
async fn prompt_ratio_does_not_refire_on_the_next_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[
        "read", "read", "read", "read", "read", "read", "read", "read", "handoff", "read", "read",
        "done",
    ]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    set_counts(&agent, vec![64_000; 12]);
    set_timings(&agent, high_timings(11));
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 12);
    let rebuilds: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "memory_rebuild")
        .collect();
    assert_eq!(rebuilds.len(), 1);
    assert_eq!(rebuilds[0].data["reason"], json!("prompt_ratio"));
    Ok(())
}
#[tokio::test]
async fn null_timings_do_not_count_toward_prompt_ratio() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&[
        "read", "read", "read", "read", "read", "read", "read", "read", "done",
    ]);
    h.require_verification = false;
    h.messages
        .push(json!({"role":"user","content":"earlier request"}));
    set_counts(&agent, vec![64_000; 9]);
    let mut timings = high_timings(7);
    timings.push(Value::Null);
    timings.push(Value::Null);
    set_timings(&agent, timings);
    let mut events: Vec<Event> = Vec::new();
    let mut observer = |e: Event| events.push(e);
    agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut observer,
        )
        .await?;
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 9);
    assert!(!events.iter().any(|e| e.kind == "memory_rebuild"));
    Ok(())
}
#[tokio::test]
async fn history_restores_without_recent_timings_field() -> Result<()> {
    let h = History::new(
        SessionId("test".into()),
        "scope".into(),
        vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":"goal"}),
        ],
    );
    let mut value = serde_json::to_value(&h)?;
    value.as_object_mut().unwrap().remove("recent_timings");
    let restored: History = serde_json::from_value(value)?;
    assert_eq!(restored.id, h.id);
    assert_eq!(restored.salt, h.salt);
    assert_eq!(restored.messages, h.messages);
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

async fn workspace_digest(worker: &soryu::sandbox::LocalSandboxExecutor) -> Result<String> {
    let digest = worker.execute("_digest", &Value::Null).await?;
    assert_eq!(digest.code, 0);
    Ok(digest.stdout)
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
        let current = workspace_digest(&worker).await?;
        assert_ne!(previous, current);
        previous = current;
    }
    std::fs::write(dir.path().join("target"), "first")?;
    assert_ne!(previous, workspace_digest(&worker).await?);
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(dir.path().join("data"))?.permissions();
    let before = workspace_digest(&worker).await?;
    permissions.set_mode(permissions.mode() ^ 0o100);
    std::fs::set_permissions(dir.path().join("data"), permissions)?;
    assert_ne!(before, workspace_digest(&worker).await?);
    std::fs::create_dir_all(dir.path().join("nested"))?;
    let before = workspace_digest(&worker).await?;
    std::fs::create_dir_all(dir.path().join("nested/target"))?;
    std::fs::write(dir.path().join("nested/target/inner"), "first")?;
    assert_eq!(before, workspace_digest(&worker).await?);
    Ok(())
}

#[tokio::test]
async fn digest_ignores_target_and_symlink_target_at_1024_entries() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    let dir = tempfile::tempdir()?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    for i in (1..=1022).rev() {
        std::fs::write(
            dir.path().join(format!("file-{i:04}")),
            format!("content-{i}"),
        )?;
    }
    std::os::unix::fs::symlink("target/inner", dir.path().join("link"))?;
    let first = workspace_digest(&worker).await?;
    std::fs::create_dir_all(dir.path().join("target"))?;
    std::fs::write(dir.path().join("target/inner"), "first")?;
    assert_eq!(first, workspace_digest(&worker).await?);
    std::fs::write(dir.path().join("target/inner"), "second")?;
    assert_eq!(first, workspace_digest(&worker).await?);
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(dir.path().join("target/inner"))?.permissions();
    permissions.set_mode(permissions.mode() ^ 0o100);
    std::fs::set_permissions(dir.path().join("target/inner"), permissions)?;
    assert_eq!(first, workspace_digest(&worker).await?);
    std::fs::write(dir.path().join("file-0001"), "changed")?;
    assert_ne!(first, workspace_digest(&worker).await?);
    Ok(())
}

#[tokio::test]
async fn digest_tolerates_an_unreadable_file_in_the_serial_path() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    std::fs::write(dir.path().join("secret"), "secret-content")?;
    std::fs::write(dir.path().join("other"), "other-content")?;
    let readable = workspace_digest(&worker).await?;
    let mut permissions = std::fs::metadata(dir.path().join("secret"))?.permissions();
    permissions.set_mode(0o000);
    std::fs::set_permissions(dir.path().join("secret"), permissions.clone())?;
    let unreadable = workspace_digest(&worker).await?;
    assert_ne!(readable, unreadable);
    assert_eq!(unreadable, workspace_digest(&worker).await?);
    permissions.set_mode(0o644);
    std::fs::set_permissions(dir.path().join("secret"), permissions)?;
    assert_eq!(readable, workspace_digest(&worker).await?);
    Ok(())
}

#[tokio::test]
async fn digest_tolerates_an_unreadable_directory() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    std::fs::create_dir_all(dir.path().join("locked"))?;
    std::fs::write(dir.path().join("locked/inner"), "inner-content")?;
    let readable = workspace_digest(&worker).await?;
    let mut permissions = std::fs::metadata(dir.path().join("locked"))?.permissions();
    permissions.set_mode(0o000);
    std::fs::set_permissions(dir.path().join("locked"), permissions.clone())?;
    let unreadable = workspace_digest(&worker).await?;
    assert_ne!(readable, unreadable);
    assert_eq!(unreadable, workspace_digest(&worker).await?);
    permissions.set_mode(0o755);
    std::fs::set_permissions(dir.path().join("locked"), permissions)?;
    assert_eq!(readable, workspace_digest(&worker).await?);
    Ok(())
}

#[tokio::test]
async fn digest_tolerates_a_read_only_directory() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    std::fs::create_dir_all(dir.path().join("locked"))?;
    std::fs::write(dir.path().join("locked/inner"), "inner-content")?;
    let readable = workspace_digest(&worker).await?;
    let mut permissions = std::fs::metadata(dir.path().join("locked"))?.permissions();
    permissions.set_mode(0o400);
    std::fs::set_permissions(dir.path().join("locked"), permissions.clone())?;
    let read_only = workspace_digest(&worker).await?;
    assert_ne!(readable, read_only);
    assert_eq!(read_only, workspace_digest(&worker).await?);
    permissions.set_mode(0o755);
    std::fs::set_permissions(dir.path().join("locked"), permissions)?;
    assert_eq!(readable, workspace_digest(&worker).await?);
    Ok(())
}

#[tokio::test]
async fn digest_tolerates_an_unreadable_file_in_the_parallel_path() -> Result<()> {
    use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let worker = LocalSandboxExecutor::new(
        dir.path(),
        std::path::Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    for i in 1..=1025 {
        std::fs::write(
            dir.path().join(format!("file-{i:04}")),
            format!("content-{i}"),
        )?;
    }
    let readable = workspace_digest(&worker).await?;
    let mut permissions = std::fs::metadata(dir.path().join("file-0500"))?.permissions();
    permissions.set_mode(0o000);
    std::fs::set_permissions(dir.path().join("file-0500"), permissions.clone())?;
    let unreadable = workspace_digest(&worker).await?;
    assert_ne!(readable, unreadable);
    assert_eq!(unreadable, workspace_digest(&worker).await?);
    permissions.set_mode(0o644);
    std::fs::set_permissions(dir.path().join("file-0500"), permissions)?;
    assert_eq!(readable, workspace_digest(&worker).await?);
    Ok(())
}

#[tokio::test]
async fn turn_limit_applies_with_and_without_deadline() -> Result<()> {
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
        assert_eq!(r.status, Status::Partial);
        assert_eq!(r.text, "turn limit reached");
        assert_eq!(r.stop_reason, "turn_limit");
        assert_eq!(a.backend.sent.lock().unwrap().len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn episode_forks_the_complete_read_prefix_before_a_mixed_batch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (agent, tools, mut history) = setup(&["read grep", "ls write", "verify", "done"]);
    history.effort = soryu::types::Effort::Low;
    let session = Session::new(history, root.path())?;
    let mut anchor = None;
    let slot = &mut anchor;
    let calls = &tools.calls;
    let cancel = CancellationToken::new();
    let result = agent
        .run_episode(
            &session,
            &tools,
            Some("fix it".into()),
            &cancel,
            &mut |_| {},
            Some((Episode::default(), move |snapshot| async move {
                assert_eq!(*calls.lock().unwrap(), ["read", "bash"]);
                *slot = Some(snapshot);
                Ok(())
            })),
        )
        .await?;
    assert_eq!(result.status, Status::Complete);
    let base = anchor.unwrap();
    assert_eq!(base.memory.refs().len(), 2);
    assert_eq!(base.history.messages[2]["content"], "fix it");
    let mut branch = base.fork(SessionId("branch".into()), base.history.version)?;
    branch.history.require_verification = false;
    let fork = Session::restore(branch);
    let short = Episode {
        max_tokens: 1024,
        thinking_token_budget: 512,
        ..Episode::default()
    };
    agent
        .run_episode(
            &fork,
            &tools,
            Some("plan".into()),
            &cancel,
            &mut |_| {},
            Some((short, |_| async { anyhow::bail!("unexpected mutation") })),
        )
        .await?;
    session.adopt(fork.snapshot()).await?;
    let winner = session.snapshot();
    assert_eq!(winner.history.id, SessionId("test".into()));
    assert_eq!(winner.memory.refs().len(), 2);
    assert!(winner.history.version > result.version);
    let sent = agent.backend.sent.lock().unwrap();
    assert_eq!(sent.len(), 5);
    let plan = &sent[4];
    assert_eq!(plan["max_tokens"], 1024);
    assert_eq!(plan["thinking_token_budget"], 512);
    assert_eq!(plan["reasoning_effort"], "low");
    for key in ["cache_salt", "reasoning_effort", "tools"] {
        assert_eq!(plan[key], sent[1][key]);
    }
    let messages = plan["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "plan");
    assert_eq!(
        &messages[..messages.len() - 1],
        sent[1]["messages"].as_array().unwrap()
    );
    Ok(())
}

#[tokio::test]
async fn failed_anchor_prevents_first_mutation() -> Result<()> {
    for first in ["write", "editA", "change"] {
        let root = tempfile::tempdir()?;
        let (agent, tools, history) = setup(&[first]);
        let session = Session::new(history, root.path())?;
        let result = agent
            .run_episode(
                &session,
                &tools,
                Some("fix it".into()),
                &CancellationToken::new(),
                &mut |_| {},
                Some((
                    Episode::default(),
                    |snapshot: soryu::agent::Snapshot| async move {
                        assert_eq!(
                            snapshot.history.messages.last().unwrap()["content"],
                            "fix it"
                        );
                        anyhow::bail!("checkpoint failed")
                    },
                )),
            )
            .await;
        assert!(result.is_err());
        assert!(tools.calls.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn length_tool_length_then_done_completes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["length", "verify", "length", "done"]);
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
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 4);
    Ok(())
}

#[tokio::test]
async fn length_blocked_length_returns_partial() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["grep", "length", "grep", "length"]);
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
    assert_eq!(out.status, Status::Partial);
    assert_eq!(*tools.calls.lock().unwrap(), ["bash"]);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 4);
    Ok(())
}

#[tokio::test]
async fn length_blocked_and_executed_length_then_done_completes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["length", "grep", "grep verify", "length", "done"]);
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
    assert_eq!(*tools.calls.lock().unwrap(), ["bash", "bash"]);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 5);
    Ok(())
}

#[tokio::test]
async fn length_memory_length_returns_partial() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["length", "memory", "length"]);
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
    assert_eq!(out.status, Status::Partial);
    assert_eq!(*tools.calls.lock().unwrap(), Vec::<String>::new());
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn length_twice_returns_partial_with_split_instruction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["length", "length"]);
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
    assert_eq!(out.status, Status::Partial);
    let sent = agent.backend.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["repetition_penalty"], 1.08);
    assert!(
        sent[1]["messages"]
            .to_string()
            .contains("Output was truncated. Break the next action into smaller steps.")
    );
    Ok(())
}

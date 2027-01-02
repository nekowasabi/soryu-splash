use super::*;
use crate::agent::Status;
use tokio::time::Instant;

fn session(root: &std::path::Path) -> Result<Session> {
    Session::new(
        History::new(SessionId("parent".into()), "salt".into(), vec![]),
        root,
    )
}

fn agent(steps: VecDeque<String>) -> Agent<Script> {
    let mut agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    agent.deadline = Some(Instant::now() + Duration::from_secs(1780));
    agent
}

#[tokio::test(start_paused = true)]
async fn improving_work_crosses_the_midpoint_but_preserves_the_last_review() -> Result<()> {
    for single in [false, true] {
        let root = tempfile::tempdir()?;
        let session = session(root.path())?;
        let before = Instant::now();
        let steps = VecDeque::from([
            "measure 1".into(),
            "measure 2".into(),
            "measure 3".into(),
            "stall".into(),
            suite("distinguish"),
        ]);
        let agent = agent(steps);
        let workspace = Workspace::default();
        let mut solver = SearchOrchestrator::new(&agent);
        if single {
            solver.config.max_branches = 1;
        }
        let mut events = vec![];
        let result = solver
            .solve(
                &session,
                &workspace,
                Some("produce answer".into()),
                &CancellationToken::new(),
                &mut |event| events.push(event.data),
            )
            .await?;
        assert_eq!(before.elapsed().as_secs(), 1280);
        assert_eq!(result.stop_reason, "deadline");
        assert_eq!(result.status, Status::Partial);
        assert_eq!(*workspace.answer.lock().unwrap(), "3");
        assert_eq!(events.iter().filter(|e| e["phase"] == "gate").count(), 1);
        assert!(events.iter().all(|e| e["phase"] != "rewind"));
        assert!(agent.backend.0.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn automatic_handoff_yields_once_and_does_not_reenter_from_a_branch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = session(root.path())?;
    let mut steps: VecDeque<_> = (0..8).map(|i| format!("inspect {i}")).collect();
    steps.extend([
        suite("repair"),
        json!([{"family_id":"other","directive":"try another method"}]).to_string(),
    ]);
    steps.extend((0..9).map(|i| format!("inspect child-{i}")));
    steps.extend(["submit branch".into(), "branch".into()]);
    let agent = agent(steps);
    let workspace = Workspace::default();
    let mut solver = SearchOrchestrator::new(&agent);
    solver.on_stall = session.search_base();
    let mut events = vec![];
    let pending = session.submit("later", "later".into(), solver.on_stall);
    let outcome = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |event| {
                if matches!(
                    event.data["phase"].as_str(),
                    Some("yield_search" | "rewind" | "gate")
                ) {
                    assert!(workspace.answer.lock().unwrap().is_empty());
                    assert!(session.snapshot().history.messages.is_empty());
                }
                events.push(event.data);
            },
        )
        .await?;
    let yields: Vec<_> = events
        .iter()
        .filter(|e| e["phase"] == "yield_search")
        .collect();
    assert_eq!(yields.len(), 1);
    assert_eq!(yields[0]["stop_reason"], "no_improvement");
    assert_eq!(yields[0]["remaining_turns"], 152);
    assert_eq!(yields[0]["base"], 8);
    assert_eq!(outcome.status, Status::Complete, "{events:?}");
    assert_eq!(outcome.session_id.0, "parent");
    assert!(
        pending
            .await
            .unwrap_err()
            .to_string()
            .contains("stale history")
    );
    assert_eq!(session.snapshot().history.version, outcome.version);
    assert_eq!(*workspace.answer.lock().unwrap(), "branch");
    assert!(session.snapshot().evidence.verified());
    assert!(agent.backend.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_edit_to_the_parent_or_target_blocks_only_publication() -> Result<()> {
    use std::task::{Context, Waker};
    for history in [true, false] {
        let root = tempfile::tempdir()?;
        let session = session(root.path())?;
        let agent = agent(VecDeque::from([
            "submit primary".into(),
            "primary".into(),
            suite("distinguish"),
        ]));
        let workspace = Workspace::default();
        let outcome = SearchOrchestrator::new(&agent)
            .solve(
                &session,
                &workspace,
                Some("produce answer".into()),
                &CancellationToken::new(),
                &mut |event| {
                    if event.data["phase"] == "search_end" {
                        assert!(workspace.answer.lock().unwrap().is_empty());
                        if history {
                            let mut edit = std::pin::pin!(session.submit(
                                "correction",
                                "correction".into(),
                                None
                            ));
                            assert!(matches!(
                                edit.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                                std::task::Poll::Ready(Ok(()))
                            ));
                        } else {
                            *workspace.answer.lock().unwrap() = "user".into();
                        }
                    }
                },
            )
            .await?;
        assert_eq!(outcome.status, Status::Blocked);
        assert!(outcome.text.contains("+primary"));
        assert_eq!(
            *workspace.answer.lock().unwrap(),
            if history { "" } else { "user" }
        );
        assert!(workspace.restores.lock().unwrap().is_empty());
        let parent = session.snapshot();
        assert!(!parent.evidence.verified());
        assert_eq!(parent.history.messages.len(), usize::from(history));
        if history {
            assert_eq!(parent.history.messages[0]["content"], "correction");
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn three_failed_repairs_yield_only_with_time_for_a_real_alternative() -> Result<()> {
    for seconds in [245, 1780] {
        let root = tempfile::tempdir()?;
        let session = session(root.path())?;
        let mut steps = VecDeque::from(["fail A".into(), "fail B".into(), "fail C".into()]);
        if seconds == 1780 {
            steps.extend([suite("distinguish"), "[]".into()]);
        } else {
            steps.push_back(suite("distinguish"));
        }
        let mut agent = agent(steps);
        agent.deadline = Some(Instant::now() + Duration::from_secs(seconds));
        let workspace = Workspace::default();
        let mut solver = SearchOrchestrator::new(&agent);
        solver.on_stall = session.search_base();
        let mut events = vec![];
        let out = solver
            .solve(
                &session,
                &workspace,
                Some("produce answer".into()),
                &CancellationToken::new(),
                &mut |event| events.push(event.data),
            )
            .await?;
        let yields = events
            .iter()
            .filter(|e| e["phase"] == "yield_search")
            .collect::<Vec<_>>();
        if seconds == 1780 {
            assert_eq!(yields.len(), 1, "{events:?}");
            assert_eq!(yields[0]["stop_reason"], "repeated_failure");
            assert_eq!(yields[0]["remaining_turns"], 157);
        } else {
            assert!(yields.is_empty());
            assert!(
                !events
                    .iter()
                    .any(|e| e["phase"] == "plan" || e["phase"] == "rewind")
            );
        }
        assert_eq!(out.status, Status::Partial);
        assert_eq!(events.iter().filter(|e| e["phase"] == "gate").count(), 1);
        assert!(agent.backend.0.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_draft_gets_its_missing_check_before_another_solution() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = session(root.path())?;
    let mut steps: VecDeque<_> = (0..7).map(|i| format!("inspect {i}")).collect();
    steps.extend([
        "draft 4".into(),
        "verify draft".into(),
        "four tests passed".into(),
    ]);
    let agent = agent(steps);
    let mut solver = SearchOrchestrator::new(&agent);
    solver.on_stall = session.search_base();
    let workspace = Workspace::default();
    let mut events = vec![];
    let result = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    assert_eq!(result.status, Status::Complete);
    assert_eq!(result.text, "four tests passed");
    assert_eq!(*workspace.answer.lock().unwrap(), "4");
    assert!(session.snapshot().evidence.verified());
    assert!(!events.iter().any(|e| matches!(
        e["phase"].as_str(),
        Some("plan" | "rewind" | "yield_search")
    )));
    assert!(agent.backend.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn automatic_reads_commit_history_without_copying_the_workspace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut history = History::new(SessionId("read".into()), "scope".into(), vec![]);
    history.require_verification = false;
    let session = Session::new(history, root.path())?;
    let agent = agent(VecDeque::from(["inspect public".into(), "answer".into()]));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.on_stall = session.search_base();
    let records = std::sync::Arc::new(Mutex::new(vec![]));
    let output = records.clone();
    solver.attempts = Some(std::sync::Arc::new(move |e| output.lock().unwrap().push(e)));
    let workspace = Workspace::default();
    let outcome = solver
        .solve(
            &session,
            &workspace,
            Some("inspect input".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(outcome.status, Status::Complete);
    assert_eq!(outcome.session_id.0, "read");
    let saved = session.snapshot();
    assert_eq!(saved.history.version, outcome.version);
    assert_eq!(saved.history.messages.last().unwrap()["content"], "answer");
    assert_eq!(saved.memory.refs().len(), 1);
    assert_eq!(*workspace.activity.lock().unwrap(), ["shared read"]);
    assert_eq!(agent.backend.1.lock().unwrap().len(), 2);
    assert!(
        records
            .lock()
            .unwrap()
            .iter()
            .any(|row| row["phase"] == "candidate_end"
                && row["disposition"] == "selected"
                && row["checkpoint"].is_null())
    );
    Ok(())
}

#[tokio::test]
async fn automatic_switches_before_a_whole_mixed_batch_and_never_replays() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = session(root.path())?;
    let agent = agent(VecDeque::from([
        "inspect public".into(),
        "mixed write".into(),
        "verify draft".into(),
        "done".into(),
    ]));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.on_stall = session.search_base();
    let workspace = Workspace::default();
    let outcome = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(outcome.status, Status::Complete);
    assert_eq!(*workspace.answer.lock().unwrap(), "4");
    let activity = workspace.activity.lock().unwrap();
    assert_eq!(activity.first(), Some(&"shared read"));
    assert_eq!(activity.iter().filter(|e| **e == "isolate").count(), 1);
    assert_eq!(activity.iter().filter(|e| **e == "write").count(), 1);
    assert!(
        activity
            .windows(2)
            .any(|pair| pair == ["isolated read", "write"])
    );
    assert_eq!(agent.backend.1.lock().unwrap().len(), 4);
    Ok(())
}

#[tokio::test]
async fn an_edit_between_read_and_isolation_prevents_the_first_write() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = session(root.path())?;
    let agent = agent(VecDeque::from([
        "inspect public".into(),
        "mixed write".into(),
        "verify draft".into(),
        "done".into(),
    ]));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.on_stall = session.search_base();
    let workspace = Workspace::default();
    let outcome = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| {
                if e.kind == "tool_end" && e.data["name"] == "ls" {
                    *workspace.answer.lock().unwrap() = "user".into();
                }
            },
        )
        .await?;
    assert_eq!(outcome.status, Status::Blocked);
    assert_eq!(*workspace.answer.lock().unwrap(), "user");
    assert!(!workspace.activity.lock().unwrap().contains(&"write"));
    Ok(())
}

#[tokio::test]
async fn a_read_only_answer_cannot_overwrite_a_concurrent_correction() -> Result<()> {
    use std::task::{Context, Poll, Waker};
    let root = tempfile::tempdir()?;
    let mut history = History::new(SessionId("read".into()), "scope".into(), vec![]);
    history.require_verification = false;
    let session = Session::new(history, root.path())?;
    let agent = agent(VecDeque::from([
        "inspect public".into(),
        "old answer".into(),
    ]));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.on_stall = session.search_base();
    let workspace = Workspace::default();
    let out = solver
        .solve(
            &session,
            &workspace,
            Some("read request".into()),
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "tool_end" {
                    let mut change =
                        std::pin::pin!(session.submit("correction", "correction".into(), None));
                    assert!(matches!(
                        change
                            .as_mut()
                            .poll(&mut Context::from_waker(Waker::noop())),
                        Poll::Ready(Ok(()))
                    ));
                }
            },
        )
        .await?;
    assert_eq!(out.status, Status::Blocked);
    assert_eq!(
        session.snapshot().history.messages.last().unwrap()["content"],
        "correction"
    );
    assert_eq!(*workspace.activity.lock().unwrap(), ["shared read"]);
    Ok(())
}

#[tokio::test]
async fn a_direct_answer_cannot_claim_unexecuted_required_tests() -> Result<()> {
    for (text, want) in [
        ("Both test_a.py and test_b.py must pass.", Status::Partial),
        (
            "既存の「test_a.py」を必ず実行してください。",
            Status::Partial,
        ),
        ("test_a.pyを実行してください。", Status::Partial),
        (
            "api.py を作成し、test_a.pyを実行してください。",
            Status::Partial,
        ),
        ("Create api.py and run test_a.py.", Status::Partial),
        ("Run test_example.py.", Status::Partial),
        ("Run test_optional.py.", Status::Partial),
        ("Create and run test_new.py.", Status::Partial),
        ("test_new.pyを作成して実行してください。", Status::Partial),
        ("Describe test_required.py.", Status::Complete),
        (
            "既存テスト「test_a.py」の内容を説明して。",
            Status::Complete,
        ),
        ("Describe the existing test in test_a.py.", Status::Complete),
        ("「test_a.py」を実行する方法を教えて。", Status::Complete),
        (
            "Explain how to run test_a.py without executing it.",
            Status::Complete,
        ),
        (
            "Describe the output format. Example: run test_demo.py.",
            Status::Complete,
        ),
        ("Create a new test plan for test_demo.py.", Status::Complete),
    ] {
        let root = tempfile::tempdir()?;
        let mut history = History::new(SessionId("direct".into()), "scope".into(), vec![]);
        history.require_verification = false;
        let session = Session::new(history, root.path())?;
        let agent = agent(VecDeque::from(vec!["done".to_owned(); 3]));
        let mut solver = SearchOrchestrator::new(&agent);
        solver.on_stall = session.search_base();
        let workspace = Workspace::default();
        let out = solver
            .solve(
                &session,
                &workspace,
                Some(text.into()),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        assert_eq!(out.status, want, "{text}");
        assert!(workspace.activity.lock().unwrap().is_empty());
        assert!(!session.snapshot().history.require_verification);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_timeout_waiting_for_the_lane_is_not_reported_as_inference() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = session(root.path())?;
    let mut agent = agent(VecDeque::new());
    agent.deadline = Some(Instant::now() + Duration::from_secs(2));
    let _occupied = agent
        .scheduler
        .acquire(crate::types::Priority::Foreground)
        .await;
    let (send, mut rows) = tokio::sync::mpsc::unbounded_channel();
    let outcome = crate::ooda::scope(
        send,
        agent.run(
            &session,
            &Workspace::default(),
            Some("question".into()),
            &CancellationToken::new(),
            &mut |_| {},
        ),
    )
    .await?;
    assert_eq!(outcome.stop_reason, "deadline");
    let mut observed = false;
    while let Some(row) = rows.recv().await {
        observed |= row["phase"] == "observe";
        assert_ne!(row["phase"], "orient");
    }
    assert!(observed);
    Ok(())
}

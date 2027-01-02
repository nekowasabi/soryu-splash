use super::super::{
    Candidate, CheckTier, FalsifierSuite, Mode, Outcome, PlanSpec, Status, deterministic, policy,
    verify,
};
use super::*;
use tokio::time::Instant;

#[tokio::test]
async fn partial_matches_guide_repair_until_the_best_score_stalls() -> Result<()> {
    let root = tempfile::tempdir()?;
    let snapshot = Session::new(
        History::new(
            SessionId("progress".into()),
            "salt".into(),
            vec![json!({"role":"user","content":"produce answer for 780 examples"})],
        ),
        root.path(),
    )?
    .snapshot();
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let mut suite = FalsifierSuite {
        checks: vec![deterministic::check(
            "matches",
            CheckTier::HardInvariant,
            "produce answer for 780 examples",
            "answer",
            "expected = 780",
            "compare('data','count',expected,int(open('answer').read()),unit='matches')",
        )],
        ..Default::default()
    };
    suite.validate(&snapshot.history)?;
    suite.controls(&workspace, &base).await?;
    let mut candidates = vec![];
    let freeze = Some(Instant::now() + Duration::from_secs(120));
    let config = super::super::SolverConfig {
        extend_on_improvement: true,
        ..Default::default()
    };
    for (count, expected, extend) in [
        (250, Mode::Deeper, false),
        (635, Mode::Deeper, true),
        (635, Mode::Wider, false),
        (400, Mode::Wider, false),
        (500, Mode::Wider, false),
        (700, Mode::Deeper, true),
        (780, Mode::Deeper, false),
    ] {
        let family = count.to_string();
        *workspace.answer.lock().unwrap() = family.clone();
        let outcome = Outcome {
            stop_reason: "fixture",
            session_id: snapshot.history.id.clone(),
            version: snapshot.history.version,
            status: Status::Partial,
            text: String::new(),
        };
        let mut candidate =
            Candidate::new(&workspace, &base, snapshot.clone(), outcome, family).await?;
        candidate.gate = verify(&workspace, &mut candidate, &suite, 1).await?;
        assert_eq!(
            candidate.gate.successes().count(),
            usize::from(count == 780)
        );
        assert_eq!(
            candidate.gate.measured_score(),
            Some(f64::from(count) / 780.)
        );
        candidates.push(candidate);
        let plan = PlanSpec {
            family_id: "next".into(),
            directive: "other".into(),
            warm: expected == Mode::Wider,
        };
        assert_eq!(policy::mode(&candidates, &plan), expected);
        assert!(policy::extension(&Default::default(), &candidates, freeze).is_err());
        assert!(policy::extension(&config, &candidates, None).is_err());
        assert!(policy::extension(&config, &candidates, Some(Instant::now())).is_err());
        let next = policy::extension(&config, &candidates, freeze);
        assert_eq!(
            next.ok().map(|p| policy::mode(&candidates, &p)),
            extend.then_some(Mode::Deeper)
        );
    }
    assert!(!policy::stalled(&candidates, freeze));
    candidates.truncate(4);
    assert!(policy::stalled(&candidates, freeze));
    assert!(!policy::stalled(&candidates, None));
    let summary = candidates[3].public_summary();
    assert!(summary.contains("400"));
    assert!(!summary.contains("produce answer"));
    let winner = candidates.iter().max_by(|a, b| a.compare(b)).unwrap();
    assert_eq!(winner.id.0, "635");

    // Why: Public sound pairs are a probe. A complete answer can pass format with only one match.
    suite.checks[0].tier = CheckTier::GeneralizationProbe;
    let mut format: FalsifierSuite = serde_json::from_str(&super::suite("distinguish"))?;
    format.checks[0].quoted = Some("produce answer".into());
    format.checks[0].deterministic = true;
    suite.checks.extend(format.checks);
    suite.controls(&workspace, &base).await?;
    candidates.truncate(3);
    candidates[0].id.0 = "1".into();
    let snapshot = &mut candidates[0].snapshot;
    let (receipt, _) = snapshot.memory.save(snapshot.history.version, b"ok")?;
    snapshot.evidence.observe_check(
        "cargo test",
        &ToolOutput::text("ok"),
        "tree-1",
        Some("tree-1".into()),
        receipt,
    );
    candidates[0].outcome.status = Status::Complete;
    candidates[2].id.0 = "780".into();
    for candidate in &mut candidates {
        candidate.gate = verify(&workspace, candidate, &suite, 1).await?;
    }
    assert!(candidates[0].passed());
    assert!(!candidates[1].passed());
    assert_eq!(candidates[0].gate.probe_score(), 1. / 780.);
    assert_eq!(candidates[1].gate.probe_score(), 635. / 780.);
    let format = candidates[2]
        .gate
        .checks
        .iter_mut()
        .find(|e| e.tier == CheckTier::HardInvariant)
        .unwrap();
    format.code = 42;
    format.score = 0.;
    assert!(candidates[1].compare(&candidates[0]).is_gt());
    assert!(candidates[0].compare(&candidates[2]).is_gt());
    assert!(candidates[1].compare(&candidates[2]).is_gt());
    candidates[1].outcome.status = Status::Blocked;
    assert!(candidates[0].compare(&candidates[1]).is_gt());
    candidates[0].outcome.status = Status::Partial;
    candidates[0].gate.checks[0].inconclusive = true;
    assert!(candidates[0].compare(&candidates[1]).is_gt());
    Ok(())
}

#[test]
fn progress_receives_more_time_and_turns_within_the_freeze() {
    let now = Instant::now();
    let freeze = Some(now + Duration::from_secs(120));
    let wider = policy::budget(Mode::Wider, 24, 3, now, freeze);
    for mode in [Mode::Deeper, Mode::Continue] {
        let deeper = policy::budget(mode, 24, 3, now, freeze);
        assert!(wider.max_turns < deeper.max_turns && deeper.max_turns <= 24);
        assert!(wider.deadline < deeper.deadline && deeper.deadline < freeze);
        let later = policy::budget(mode, 24, 1, now + Duration::from_secs(90), freeze);
        assert!(later.deadline > deeper.deadline && later.deadline < freeze);
    }
    assert_eq!(policy::budget(Mode::Wider, 1, 2, now, None).max_turns, 1);
    assert_eq!(
        policy::budget(Mode::Wider, 48, 2, now, freeze).max_turns,
        24
    );
    assert_eq!(
        policy::budget(Mode::Wider, 48, 1, now, freeze).max_turns,
        48
    );
}

#[tokio::test]
async fn missing_output_continues_once_when_the_planner_returns_invalid_json() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut history = History::new(SessionId("progress".into()), "salt".into(), vec![]);
    history.effort = crate::types::Effort::XHigh;
    history.sampling = crate::types::Sampling {
        temperature: Some(1.),
        top_p: Some(0.95),
        top_k: Some(64),
    };
    let session = Session::new(history, root.path())?;
    let mut checks: Value = serde_json::from_str(&suite("distinguish"))?;
    checks["outputs"] = json!(["answer", "receipt.csv"]);
    let script = VecDeque::from([
        "submit primary".into(),
        checks.to_string(),
        "invalid plan".into(),
        "inspect 1".into(),
    ]);
    let mut agent = Agent::new(Script(Mutex::new(script), Mutex::default()));
    agent.deadline = Some(Instant::now() + Duration::from_secs(900));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.thinking_token_budget = 24576;
    solver.config.primary_max_turns = 1;
    solver.config.branch_max_turns = 1;
    let workspace = Workspace::default();
    let mut events = vec![];
    let outcome = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer and receipt.csv".into()),
            &CancellationToken::new(),
            &mut |event| events.push(event.data),
        )
        .await?;
    assert_eq!(outcome.status, Status::Partial);
    assert!(events.iter().any(|e| e["phase"] == "plan_error"));
    assert!(
        events
            .iter()
            .any(|e| e["mode"] == "Continue" && e["warm"] == true)
    );
    let gates: Vec<_> = events.iter().filter(|e| e["phase"] == "gate").collect();
    assert_eq!(gates.len(), 2);
    assert!(
        events
            .iter()
            .any(|e| e["phase"] == "search_end" && e["stop_reason"] == "plans_exhausted")
    );
    for event in gates {
        assert_eq!(event["stop_reason"], "turn_limit");
        assert!(event["remaining_ms"].as_u64().unwrap() > 0);
    }
    let requests = agent.backend.1.lock().unwrap();
    let settings: Vec<_> = requests
        .iter()
        .map(|r| {
            json!([
                r["reasoning_effort"],
                r["temperature"],
                r["top_p"],
                r["top_k"],
                r["thinking_token_budget"],
                r["max_tokens"]
            ])
        })
        .collect();
    assert_eq!(
        settings,
        [
            json!(["xhigh", 1., 0.95, 64, 24576, 28672]),
            json!(["xhigh", 0., 1., 0, 1536, 4096]),
            json!(["xhigh", 1., 0.95, 64, 1536, 4096]),
            json!(["xhigh", 1., 0.95, 64, 24576, 28672]),
        ]
    );
    assert_eq!(workspace.answer.into_inner().unwrap(), "primary");
    assert!(agent.backend.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn smaller_measured_error_wins_even_before_it_reaches_the_limit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(
            SessionId("numeric".into()),
            "salt".into(),
            vec![json!({"role":"user","content":"produce answer with error below 1e-7"})],
        ),
        root.path(),
    )?;
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let mut suite = FalsifierSuite {
        checks: vec![
            deterministic::check(
                "format",
                CheckTier::HardInvariant,
                "produce answer",
                "answer",
                "expected = bool(1)",
                "compare('answer','format',expected,bool(open('answer').read()))",
            ),
            deterministic::check(
                "error",
                CheckTier::GeneralizationProbe,
                "error below 1e-7",
                "answer",
                "expected = 10 ** -7",
                "compare('sample','relative error',expected,float(open('answer').read()),unit='1',relation='le')",
            ),
        ],
        ..Default::default()
    };
    suite.validate(&session.snapshot().history)?;
    suite.controls(&workspace, &base).await?;
    let mut candidates = vec![];
    for (error, status) in [
        ("3.81659705688e-05", Status::Partial),
        ("0.148934831022", Status::Complete),
    ] {
        *workspace.answer.lock().unwrap() = error.into();
        let outcome = Outcome {
            stop_reason: "fixture",
            session_id: SessionId("numeric".into()),
            version: Default::default(),
            status,
            text: String::new(),
        };
        let mut candidate =
            Candidate::new(&workspace, &base, session.snapshot(), outcome, error.into()).await?;
        candidate.gate = verify(&workspace, &mut candidate, &suite, 1).await?;
        assert!(!candidate.gate.perfect());
        assert_eq!(candidate.gate.hard_failures().count(), 0);
        candidates.push(candidate);
    }
    assert!(candidates[0].compare(&candidates[1]).is_gt());
    for (candidate, errors) in candidates.iter_mut().zip([5, 6]) {
        let probe = candidate
            .gate
            .checks
            .iter_mut()
            .find(|check| check.tier == CheckTier::GeneralizationProbe)
            .unwrap();
        probe.measurement =
            Some(json!({"unit":"violations","actual":errors,"expected":0,"relation":"eq"}));
    }
    assert!(candidates[0].compare(&candidates[1]).is_gt());
    Ok(())
}

#[tokio::test]
async fn primary_error_keeps_the_last_submission_before_any_gate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("failure".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let agent = Agent::new(Script(
        Mutex::new(VecDeque::from([
            "submit primary".into(),
            "generation failure".into(),
        ])),
        Mutex::default(),
    ));
    let mut solver = SearchOrchestrator::new(&agent);
    let log = std::sync::Arc::new(Mutex::new(Vec::new()));
    let events = log.clone();
    solver.attempts = Some(std::sync::Arc::new(move |data| {
        events.lock().unwrap().push(data)
    }));
    let result = solver
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| assert_ne!(e.data["phase"], "gate"),
        )
        .await;
    assert_eq!(
        result.err().unwrap().to_string(),
        "private backend diagnostic"
    );
    let events = log.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["mode"], "Primary");
    assert_eq!(events[1]["candidate_id"], events[0]["candidate_id"]);
    assert_eq!(events[1]["checkpoint"], "primary");
    assert_eq!(events[1]["disposition"], "unverified");
    assert_eq!(events[1]["stop_reason"], "generation_error");
    assert!(events[1]["elapsed_ms"].is_u64());
    assert!(!json!(*events).to_string().contains("private backend"));
    Ok(())
}

#[tokio::test]
async fn single_track_deadline_still_checks_the_primary_once() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("budget".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let mut agent = Agent::new(Script(
        Mutex::new(VecDeque::from([suite("distinguish")])),
        Mutex::default(),
    ));
    agent.deadline = Some(Instant::now() + Duration::from_secs(600));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.max_branches = 1;
    solver.config.primary_max_turns = 256;
    let attempts = std::sync::Arc::new(Mutex::new(Vec::new()));
    let log = attempts.clone();
    solver.attempts = Some(std::sync::Arc::new(move |data| {
        log.lock().unwrap().push(data)
    }));
    let mut events = vec![];
    let result = solver
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    assert_eq!(result.status, Status::Partial);
    let log = attempts.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0]["phase"], "candidate_start");
    assert_eq!(log[0]["max_turns"], 160);
    assert_eq!(log[1]["phase"], "candidate_end");
    assert_eq!(log[1]["stop_reason"], "deadline");
    assert_eq!(log[1]["candidate_id"], log[0]["candidate_id"]);
    for (phase, count) in [("gate", 1), ("search_end", 1), ("rewind", 0)] {
        assert_eq!(
            events.iter().filter(|e| e["phase"] == phase).count(),
            count,
            "{events:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn missing_checks_uses_one_correction_and_keeps_the_first_diagnostic() -> Result<()> {
    let (_, events) = solve(
        1200,
        vec![r#"{"outputs":["answer"]}"#.into(), suite("distinguish")],
        "primary",
    )
    .await?;
    let forms: Vec<_> = events
        .iter()
        .filter(|e| e["phase"] == "falsifier_form")
        .collect();
    assert_eq!(forms.len(), 2);
    assert_eq!(forms[0]["diagnostic"], "Missing required checks array.");
    assert_eq!(forms[1]["valid"], true);
    assert_eq!(events.last().unwrap()["phase"], "restore");
    Ok(())
}

#[tokio::test]
async fn incomplete_coverage_attempts_one_alternative_and_preserves_better_primary() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("coverage".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let steps = VecDeque::from([
        "submit primary".into(),
        "primary".into(),
        suite("distinguish"),
        "submit branch".into(),
        "branch".into(),
        suite("distinguish"),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.retry_unverified = true;
    let mut events = vec![];
    let result = solver
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    assert_eq!(result.text, "primary");
    assert!(
        events
            .iter()
            .any(|e| e["phase"] == "rank" && e["comparable"] == true)
    );
    assert_eq!(events.iter().filter(|e| e["phase"] == "rewind").count(), 1);
    assert!(
        events
            .iter()
            .any(|e| e["phase"] == "search_end" && e["stop_reason"] == "coverage_retry")
    );
    assert!(
        events
            .iter()
            .any(|e| e["phase"] == "gate" && e["verdict"]["unverified"][0].is_string())
    );
    Ok(())
}

#[tokio::test]
async fn completed_verification_cancels_speculation_and_restores_repair() -> Result<()> {
    let plans = json!([{"family_id":"repair","directive":"repair"},{"family_id":"alternate","directive":"try again"}]);
    let run = solve(
        1200,
        vec![
            suite("repair").replace("produce answer", "produce → answer"),
            plans.to_string(),
            "submit branch".into(),
            "branch".into(),
            "stall".into(),
        ],
        "branch",
    );
    let (restores, events) = tokio::time::timeout(Duration::from_secs(2), run).await??;
    let discarded = events
        .iter()
        .find(|e| e["phase"] == "rewind" && e["family"] == "alternate")
        .unwrap();
    assert!(events.iter().any(|e| e["phase"] == "candidate_end"
        && e["candidate_id"] == discarded["candidate_id"]
        && e["disposition"] == "interrupted"));
    assert_eq!(restores, ["branch"]);
    assert!(
        events
            .iter()
            .any(|e| e["phase"] == "rewind" && e["family"] == "alternate")
    );
    Ok(())
}

#[tokio::test]
async fn stalled_final_inference_cannot_take_single_track_validation_time() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("deadline".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let steps = VecDeque::from([
        "submit primary".into(),
        "stall".into(),
        suite("distinguish"),
    ]);
    let mut agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    agent.deadline = Some(Instant::now() + Duration::from_millis(601500));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.max_branches = 1;
    solver.config.primary_max_turns = 256;
    let mut events = vec![];
    let workspace = Workspace::default();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        solver.solve(
            &session,
            &workspace,
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        ),
    )
    .await??;
    assert_eq!(result.stop_reason, "deadline");
    assert_eq!(workspace.answer.into_inner().unwrap(), "primary");
    assert_eq!(events.iter().filter(|e| e["phase"] == "gate").count(), 1);
    assert_eq!(
        events.iter().filter(|e| e["phase"] == "search_end").count(),
        1
    );
    assert!(!events.iter().any(|e| e["phase"] == "rewind"));
    Ok(())
}

#[tokio::test]
async fn coverage_retry_uses_a_shared_public_boundary_in_both_orders() -> Result<()> {
    for (first, second) in [("primary", "branch"), ("branch", "primary")] {
        let root = tempfile::tempdir()?;
        let session = Session::new(
            History::new(SessionId("compare".into()), "salt".into(), vec![]),
            root.path(),
        )?;
        let steps = VecDeque::from([
            format!("submit {first}"),
            first.into(),
            suite("given").replace("produce answer", "produce → answer"),
            format!("submit {second}"),
            second.into(),
            suite("repair"),
        ]);
        let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
        let mut solver = SearchOrchestrator::new(&agent);
        solver.config.retry_unverified = true;
        let workspace = Workspace::default();
        let mut events = vec![];
        let result = solver
            .solve(
                &session,
                &workspace,
                Some("produce answer\nproduce → answer".into()),
                &CancellationToken::new(),
                &mut |e| events.push(e.data),
            )
            .await?;
        assert_eq!(result.status, Status::Complete);
        assert_eq!(result.text, "branch");
        assert_eq!(*workspace.answer.lock().unwrap(), "branch");
        assert!(
            events
                .iter()
                .any(|e| e["phase"] == "rank" && e["comparable"] == true)
        );
        let requests = agent.backend.1.lock().unwrap();
        let contrast = requests.last().unwrap()["messages"].to_string();
        assert!(contrast.contains("produce → answer"));
        assert!(!contrast.contains("submit primary") && !contrast.contains("submit branch"));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_saved_winner_needs_a_verified_answer_and_cannot_be_edited_during_confirmation()
-> Result<()> {
    for (last, expected) in [
        ("final response", Status::Complete),
        ("mixed write", Status::Partial),
        ("generation failure", Status::Partial),
        ("stall", Status::Partial),
    ] {
        let root = tempfile::tempdir()?;
        let session = Session::new(
            History::new(SessionId("saved".into()), "salt".into(), vec![]),
            root.path(),
        )?;
        let steps = VecDeque::from([
            "submit primary".into(),
            "primary".into(),
            suite("given").replace("produce answer", "produce → answer"),
            "submit branch".into(),
            suite("repair"),
            last.into(),
        ]);
        let mut agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
        agent.deadline = Some(Instant::now() + Duration::from_secs(1200));
        let mut solver = SearchOrchestrator::new(&agent);
        solver.config.retry_unverified = true;
        solver.config.branch_max_turns = 1;
        let workspace = Workspace::default();
        let result = solver
            .solve(
                &session,
                &workspace,
                Some("produce answer\nproduce → answer".into()),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        assert_eq!(*workspace.answer.lock().unwrap(), "branch");
        assert_eq!(result.status, expected);
        if expected == Status::Complete {
            assert_eq!(result.text, last);
        } else {
            assert_eq!(result.stop_reason, "turn_limit");
        }
        assert!(agent.backend.0.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn description_length_only_breaks_ties_between_passed_solutions() -> Result<()> {
    use super::super::gate;
    let root = tempfile::tempdir()?;
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let mut checks: gate::FalsifierSuite = serde_json::from_str(&suite("distinguish"))?;
    checks.checks[0].quoted = Some("produce answer".into());
    checks.controls(&workspace, &base).await?;
    let mut candidates = vec![];
    for name in ["first", "second"] {
        let session_id = SessionId(name.into());
        let history = History::new(session_id.clone(), "salt".into(), vec![]);
        let result = Outcome {
            stop_reason: "fixture",
            session_id,
            status: Status::Partial,
            version: history.version,
            text: "unfinished".into(),
        };
        *workspace.answer.lock().unwrap() = name.into();
        let mut c = Candidate::new(
            &workspace,
            &base,
            Session::new(history, root.path())?.snapshot(),
            result,
            name.into(),
        )
        .await?;
        c.gate = gate::verify(&workspace, &mut c, &checks, 1).await?;
        candidates.push(c);
    }
    let [a, b] = candidates.as_mut_slice() else {
        unreachable!()
    };
    a.gate.complexity = 100;
    b.gate.complexity = 1;
    assert!(a.compare(b).is_eq());
    let (segment, _) = a.snapshot.memory.save(a.snapshot.history.version, b"ok")?;
    a.snapshot.evidence.observe_check(
        "cargo test",
        &ToolOutput::text("ok"),
        "tree",
        Some("tree".into()),
        segment,
    );
    assert!(a.compare(b).is_gt());
    a.outcome.status = Status::Complete;
    b.outcome.status = Status::Complete;
    assert!(a.compare(b).is_gt());
    let (segment, _) = b.snapshot.memory.save(b.snapshot.history.version, b"ok")?;
    b.snapshot.evidence.observe_check(
        "cargo test",
        &ToolOutput::text("ok"),
        "tree",
        Some("tree".into()),
        segment,
    );
    assert!(b.compare(a).is_gt());
    assert!(b.rank_against(a, false).is_eq());
    b.gate.checks[0].comparison_id = Some("different-input".into());
    assert!(b.compare(a).is_eq());
    Ok(())
}

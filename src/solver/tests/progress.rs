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
    suite.validate(&snapshot)?;
    suite.controls(&workspace, &base).await?;
    let mut candidates = vec![];
    for (count, expected) in [
        (250, Mode::Deeper),
        (635, Mode::Deeper),
        (635, Mode::Wider),
        (400, Mode::Wider),
    ] {
        let family = count.to_string();
        *workspace.answer.lock().unwrap() = family.clone();
        let outcome = Outcome {
            session_id: snapshot.history.id.clone(),
            version: snapshot.history.version,
            status: Status::Partial,
            text: String::new(),
        };
        let mut candidate =
            Candidate::new(&workspace, &base, snapshot.clone(), outcome, family).await?;
        candidate.gate = verify(&workspace, &mut candidate, &suite, 1).await?;
        assert_eq!(candidate.gate.successes().count(), 0);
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
    }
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
    Ok(())
}

#[test]
fn progress_receives_more_time_and_turns_within_the_freeze() {
    let now = Instant::now();
    let freeze = Some(now + Duration::from_secs(120));
    let primary = policy::primary_deadline(now, None, freeze);
    assert_eq!(primary, Some(now + Duration::from_secs(60)));
    let wider = policy::budget(Mode::Wider, 24, 3, now, freeze);
    for mode in [Mode::Deeper, Mode::Continue] {
        let deeper = policy::budget(mode, 24, 3, now, freeze);
        assert!(wider.max_turns < deeper.max_turns && deeper.max_turns <= 24);
        assert!(wider.deadline < deeper.deadline && deeper.deadline < freeze);
        let later = policy::budget(mode, 24, 1, now + Duration::from_secs(90), freeze);
        assert!(later.deadline > deeper.deadline && later.deadline < freeze);
    }
    assert_eq!(policy::budget(Mode::Wider, 1, 2, now, None).max_turns, 1);
}

#[tokio::test]
async fn missing_output_continues_once_when_the_planner_returns_invalid_json() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("progress".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let mut checks: Value = serde_json::from_str(&suite("distinguish"))?;
    checks["outputs"] = json!(["answer", "receipt.csv"]);
    let script = VecDeque::from([
        "submit primary".into(),
        checks.to_string(),
        "invalid plan".into(),
        "inspect 1".into(),
    ]);
    let agent = Agent::new(Script(Mutex::new(script), Mutex::default()));
    let mut solver = SearchOrchestrator::new(&agent);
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
    suite.validate(&session.snapshot())?;
    suite.controls(&workspace, &base).await?;
    let mut candidates = vec![];
    for (error, status) in [
        ("3.81659705688e-05", Status::Partial),
        ("0.148934831022", Status::Complete),
    ] {
        *workspace.answer.lock().unwrap() = error.into();
        let outcome = Outcome {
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

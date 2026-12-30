use super::*;

fn check(reference: &str, python: &str) -> Value {
    json!({"id":"length","tier":"HardInvariant","basis":"produce answer",
        "artifact":"answer","reference":reference,"python":python})
}

const OBSERVE: &str =
    "actual=len(open('answer').read())\ncompare('x','length',expected,actual,unit='1')";

async fn partial(checks: Value, patch: Value) -> Result<Vec<Value>> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let steps = VecDeque::from([
        "submit primary".into(),
        json!({"outputs":["answer","receipt.csv"],"checks":checks}).to_string(),
        patch.to_string(),
        json!([{"family_id":"another","directive":"restart"}]).to_string(),
        "inspect 1".into(),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.attempts = Some(std::sync::Arc::new(|_| {}));
    solver.config.primary_max_turns = 1;
    solver.config.branch_max_turns = 1;
    let mut events = vec![];
    solver
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer and receipt.csv".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    assert_eq!(
        events
            .iter()
            .filter(|e| e["phase"] == "repair_checks")
            .count(),
        1,
        "{events:?}"
    );
    assert!(agent.backend.0.lock().unwrap().is_empty());
    Ok(events
        .into_iter()
        .filter(|e| e["phase"] == "gate")
        .collect())
}

#[tokio::test]
async fn partial_and_missing_output_still_repair_public_errors() -> Result<()> {
    for broken in [
        check("expected = the length of a public word", OBSERVE),
        check("expected=sum([3,4])", "actual = a missing calculation"),
        check("expected = [{(3,4):'n3'}]", OBSERVE),
        check(
            "import absent_runtime_for_check\nexpected = sum([3,4])",
            OBSERVE,
        ),
    ] {
        let patch = json!({"checks":[check("expected=sum([3,4])", OBSERVE)]});
        let gates = partial(json!([broken]), patch).await?;
        assert!(gates[0]["candidate_id"].is_string());
        assert_eq!(gates[0]["candidate_id"], gates[1]["candidate_id"]);
        assert_ne!(gates[0]["candidate_id"], gates[2]["candidate_id"]);
        assert_eq!(gates[0]["verdict"]["checks"][0]["inconclusive"], true);
        assert_eq!(gates[1]["verdict"]["checks"][0]["code"], 0);
        assert_eq!(gates[1]["verdict"]["checks"][0]["inconclusive"], false);
        assert_eq!(gates[2]["verdict"]["checks"][0]["inconclusive"], false);
    }
    Ok(())
}

#[tokio::test]
async fn broken_repair_never_repeats_or_replaces_valid_evidence() -> Result<()> {
    let good = serde_json::from_str::<Value>(&suite("distinguish"))?["checks"][0].clone();
    let checks = json!([check("expected = prose here", OBSERVE), good]);
    for patch in [
        json!({"checks":[{"id":"length","reference":"expected = still broken"}]}),
        json!({"checks":[{"id":"distinguish","command":"shared"}]}),
        json!({}),
    ] {
        let gates = partial(checks.clone(), patch).await?;
        let branch = gates.last().unwrap();
        assert_eq!(branch["family"], "another");
        assert_eq!(branch["verdict"]["skipped"], json!(["length"]));
        assert_eq!(branch["verdict"]["checks"].as_array().unwrap().len(), 1);
        assert_eq!(branch["verdict"]["checks"][0]["id"], "distinguish");
        assert_eq!(gates[0]["verdict"]["checks"][0]["code"], 0);
    }
    Ok(())
}

#[tokio::test]
async fn malformed_patch_does_not_discard_a_sibling_repair() -> Result<()> {
    let mut other = check("expected = other prose", OBSERVE);
    other["id"] = json!("other");
    let checks = json!([check("expected = prose here", OBSERVE), other]);
    let patch = json!({"checks":[
        {"id":"length","reference":"expected=sum([3,4])"},
        {"id":"other","timeout_secs":0}
    ]});
    let gates = partial(checks, patch).await?;
    assert_eq!(gates[1]["verdict"]["checks"][0]["inconclusive"], false);
    assert_eq!(gates[2]["verdict"]["skipped"], json!(["other"]));
    assert_eq!(gates[2]["verdict"]["checks"][0]["id"], "length");
    Ok(())
}

#[tokio::test]
async fn missing_submission_import_does_not_disable_later_candidates() -> Result<()> {
    use super::super::{Candidate, FalsifierSuite, Outcome, Search, Status, verify};
    let root = tempfile::tempdir()?;
    let id = SessionId("imports".into());
    let snapshot = Session::new(
        History::new(
            id.clone(),
            "salt".into(),
            vec![json!({"role":"user","content":"produce answer"})],
        ),
        root.path(),
    )?
    .snapshot();
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let agent = Agent::new(Script(Mutex::default(), Mutex::default()));
    let solver = SearchOrchestrator::new(&agent);
    let mut turn = TurnEnvelope::new(
        id.clone(),
        snapshot.history.version,
        1,
        snapshot.history.salt.clone(),
    );
    let cancel = CancellationToken::new();
    let mut search = Search {
        solver: &solver,
        workspace: &workspace,
        v0: &snapshot,
        base: &base,
        cancel: &cancel,
        turn: &mut turn,
    };
    let observation = "from pathlib import Path\nif not Path('answer').exists() or Path('answer').read_text() != 'branch':\n    import candidate_module_missing\ncompare('x','length',expected,len(open('answer').read()),unit='1')";
    for (deterministic, status) in [
        (true, Status::Partial),
        (false, Status::Partial),
        (false, Status::Complete),
    ] {
        let mut suite: FalsifierSuite =
            serde_json::from_value(json!({"checks":[check("expected=sum([3,3])",observation)]}))?;
        suite.checks[0].deterministic = deterministic;
        suite.validate(&snapshot)?;
        suite.controls(&workspace, &base).await?;
        let outcome = Outcome {
            stop_reason: "fixture",
            session_id: id.clone(),
            version: snapshot.history.version,
            status,
            text: String::new(),
        };
        *workspace.answer.lock().unwrap() = "primary".into();
        let mut candidate = Candidate::new(
            &workspace,
            &base,
            snapshot.clone(),
            outcome,
            "primary".into(),
        )
        .await?;
        search
            .verify_primary(&mut candidate, &mut suite, &mut |_| {})
            .await?;
        assert!(candidate.gate.checks[0].inconclusive);
        assert!(suite.skipped.is_empty());
        candidate.id = WsCheckpointId("branch".into());
        let gate = verify(&workspace, &mut candidate, &suite, 1).await?;
        assert!(gate.perfect());
    }
    Ok(())
}

#[tokio::test]
async fn promote_only_a_valid_replacement_for_a_probe() -> Result<()> {
    let mut initial: Value = serde_json::from_str(&suite("distinguish"))?;
    initial["checks"][0]["tier"] = json!("GeneralizationProbe");
    for (command, success) in [("distinguish", true), ("timeout", false)] {
        let patch =
            json!({"checks":[{"id":"distinguish","tier":"HardInvariant","command":command}]});
        let root = tempfile::tempdir()?;
        let session = Session::new(
            History::new(SessionId("probe".into()), "salt".into(), vec![]),
            root.path(),
        )?;
        let steps = VecDeque::from([
            "submit primary".into(),
            "primary".into(),
            initial.to_string(),
            patch.to_string(),
        ]);
        let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
        let mut events = vec![];
        let outcome = SearchOrchestrator::new(&agent)
            .solve(
                &session,
                &Workspace::default(),
                Some("produce answer".into()),
                &CancellationToken::new(),
                &mut |event| events.push(event.data),
            )
            .await?;
        assert!(agent.backend.0.lock().unwrap().is_empty());
        assert_eq!(outcome.status == crate::agent::Status::Complete, success);
        let gates: Vec<_> = events
            .iter()
            .filter(|event| event["phase"] == "gate")
            .collect();
        let last = &gates.last().unwrap()["verdict"]["checks"][0];
        assert_eq!(last["inconclusive"], false);
        assert_eq!(last["tier"] == "HardInvariant", success);
        if !success {
            assert_eq!(last, &gates[0]["verdict"]["checks"][0]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn invalid_suite_shape_gets_one_blind_retry() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let snapshot = Session::new(
        History::new(
            SessionId("shape".into()),
            "salt".into(),
            vec![json!({"role":"user","content":"produce answer"})],
        ),
        root.path(),
    )?
    .snapshot();
    for second in [suite("distinguish"), "{}".into()] {
        let agent = Agent::new(Script(
            Mutex::new(VecDeque::from([
                "{\"outputs\":[\"answer\"]}".into(),
                second.clone(),
            ])),
            Mutex::default(),
        ));
        let result = SearchOrchestrator::new(&agent)
            .falsify(
                &snapshot,
                &workspace,
                &base,
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await;
        assert_eq!(result.is_ok(), second != "{}");
        assert!(agent.backend.0.lock().unwrap().is_empty());
    }
    Ok(())
}

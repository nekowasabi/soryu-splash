use super::*;

#[tokio::test]
async fn a_truncated_public_manifest_is_not_an_independent_check() -> Result<()> {
    let storage = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("limited".into()), "scope".into(), vec![]),
        storage.path(),
    )?;
    let steps = VecDeque::from(["submit primary".into(), "primary".into()]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.max_branches = 1;
    let text = (0..257)
        .map(|n| format!("file-{n}.md"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut events = vec![];
    let outcome = solver
        .solve(
            &session,
            &Workspace::default(),
            Some(text),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    assert_eq!(outcome.status, crate::agent::Status::Partial);
    assert!(events.iter().any(|e| {
        e["phase"] == "gate"
            && e["verdict"]["skipped"]
                .as_array()
                .is_some_and(|s| !s.is_empty())
    }));
    assert_eq!(agent.backend.1.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn compressed_corrections_survive_without_expansion_or_internal_notes() -> Result<()> {
    use super::super::BlindInput;
    let storage = tempfile::tempdir()?;
    let session = Session::new(
        History::new(
            SessionId("source".into()),
            "scope".into(),
            vec![json!({"role":"system","content":"PRIVATE_SYSTEM"})],
        ),
        storage.path(),
    )?;
    session
        .submit(
            "Read public.md.",
            "Working directory: PRIVATE_PATH\nPRIVATE_SKILL\nRead public.md.".into(),
            None,
        )
        .await?;
    session.append("user", "PRIVATE_PREFLIGHT".into()).await;
    session
        .submit("Correction 2", "Correction 2".into(), None)
        .await?;
    let mut source = session.snapshot();
    source.evidence.earlier.push("Correction 1".into());
    source.history.instruct("PRIVATE_SUMMARY");
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let input = BlindInput::capture(&source, Some("Final request"), &workspace, &base).await?;
    let messages = input.history.request(&[], false)["messages"].clone();
    let public: Vec<_> = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        public,
        [
            "Read public.md.",
            "Correction 1",
            "Correction 2",
            "[L1] Final request"
        ]
    );
    assert!(!messages.to_string().contains("PRIVATE_"));
    assert!(
        !source
            .history
            .request(&[], false)
            .to_string()
            .contains("original_request")
    );
    Ok(())
}

#[tokio::test]
async fn binary_inspection_accepts_only_a_literal_path() -> Result<()> {
    struct Inspect;
    impl ToolExecutor for Inspect {
        async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
            assert_eq!(name, "bash");
            let words = shlex::split(args["command"].as_str().unwrap()).unwrap();
            assert_eq!(
                words,
                [
                    "python3",
                    "-I",
                    "-B",
                    "-c",
                    super::super::blind::INSPECT,
                    "a 'quoted' $(echo bad).xls"
                ]
            );
            Ok(ToolOutput::text("header\nrow\n"))
        }
    }
    let tools = super::super::ReadOnlyWorkspace(Inspect);
    let preview = tools
        .execute(
            "read",
            &json!({"path":"a 'quoted' $(echo bad).xls","limit":1}),
        )
        .await?;
    assert_eq!(preview.stdout, "header\n");
    assert_ne!(
        tools
            .execute("bash", &json!({"command":"echo disallowed"}))
            .await?
            .code,
        0
    );
    Ok(())
}

#[test]
fn review_requires_one_complete_value_amid_optional_prose() -> Result<()> {
    use super::super::parse_review;
    let object = json!({"command":"printf '}{[]'","checks":[1]});
    for reply in [
        format!("Answer follows.\n{object}\nEnd."),
        format!("Answer follows.\n```json\n{object}\n```\nEnd."),
        format!("```\n{object}\n```"),
    ] {
        assert_eq!(parse_review::<Value>(&reply)?, object);
    }
    assert_eq!(parse_review::<Vec<u8>>("Plans: [1,2]")?, [1, 2]);
    for reply in [
        "no output",
        "{} {}",
        "[] or {}",
        "{} 42",
        "{} false 5",
        "true {}",
        "{} {",
        "before [{}",
        "{\"checks\":[{}]",
        "```json\n{}",
        "```json\n{}\n```\n```json\n[]\n```",
    ] {
        assert!(parse_review::<Value>(reply).is_err(), "{reply}");
    }
    Ok(())
}

#[tokio::test]
async fn last_review_turn_is_reserved_for_json() -> Result<()> {
    let root = tempfile::tempdir()?;
    let history = History::new(SessionId("blind".into()), "salt".into(), vec![]);
    let snapshot = Session::new(history, root.path())?.snapshot();
    for last in [suite("final"), "inspect more".into()] {
        let mut script: VecDeque<_> = (0..5).map(|n| format!("inspect {n}")).collect();
        script.push_back(last.clone());
        let agent = Agent::new(Script(Mutex::new(script), Mutex::default()));
        let mut executed = 0;
        let solver = SearchOrchestrator::new(&agent);
        let workspace = Workspace::default();
        let base = workspace.checkpoint().await?;
        let result = super::super::Search {
            solver: &solver,
            budget: solver.config.limits(None),
            workspace: &workspace,
            v0: &snapshot,
            input: &super::super::BlindInput::capture(
                &snapshot,
                Some("inspect inputs"),
                &workspace,
                &base,
            )
            .await?,
            base: &base,
            cancel: &CancellationToken::new(),
            turn: &mut TurnEnvelope::new(
                snapshot.history.id.clone(),
                snapshot.history.version,
                1,
                "salt".into(),
            ),
        }
        .review::<Value>(
            "inspect inputs".into(),
            super::super::Review::Check,
            &mut |event| {
                if event.kind == "tool_end" {
                    executed += 1
                }
            },
        )
        .await;
        assert_eq!(executed, 5);
        assert!(agent.backend.0.lock().unwrap().is_empty());
        assert_eq!(result.is_ok(), last == suite("final"));
    }
    Ok(())
}

#[tokio::test]
async fn falsifier_starts_with_the_request_without_primary_investigation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let steps = VecDeque::from([
        "private strategy".into(),
        "submit primary".into(),
        "primary".into(),
        suite("distinguish"),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    SearchOrchestrator::new(&agent)
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let sent = agent.backend.1.lock().unwrap();
    assert_eq!(sent.len(), 4);
    let primary = &sent[1];
    let blind = &sent[3];
    for key in ["cache_salt", "reasoning_effort"] {
        assert_eq!(primary[key], blind[key]);
    }
    assert!(
        blind["messages"]
            .to_string()
            .contains("[L1] produce answer")
    );
    assert!(
        blind["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !matches!(m["role"].as_str(), Some("tool" | "assistant")))
    );
    assert!(
        primary["messages"]
            .to_string()
            .contains("[L1] produce answer")
    );
    assert!(primary["messages"].as_array().unwrap().iter().any(|m| m["role"]=="tool" && m["content"].as_str().unwrap().contains("public input")));
    for private in [
        "private strategy",
        "private id",
        "private algorithm",
        "private missing path",
        "private failure",
        "private plan",
        "submit primary",
    ] {
        assert!(!blind["messages"].to_string().contains(private));
    }
    assert!(primary["messages"].to_string().contains("private strategy"));
    assert!(
        !primary["messages"]
            .to_string()
            .contains("independent test designer")
    );
    assert!(
        session
            .snapshot()
            .memory
            .read(crate::types::SegmentId(3), 0)?
            .contains("private failure")
    );
    Ok(())
}

#[tokio::test]
async fn stalled_primary_does_not_share_an_unverified_answer() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let mut steps = VecDeque::from(vec!["private answer".to_owned(); 3]);
    steps.extend([suite("distinguish"), "[]".into()]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    SearchOrchestrator::new(&agent)
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let sent = agent.backend.1.lock().unwrap();
    assert_eq!(sent.len(), 5);
    assert!(!sent[3]["messages"].to_string().contains("private answer"));
    Ok(())
}

use super::*;
use std::collections::VecDeque;

struct Script {
    steps: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<Value>>,
}

impl InferenceBackend for Script {
    async fn count(&self, _: &Value) -> Result<u32> {
        Ok(512)
    }
    async fn infer(
        &self,
        body: Value,
        _: &mut TurnEnvelope,
        _: &CancellationToken,
        _: &mut Observer<'_>,
    ) -> Result<Reply> {
        self.requests.lock().unwrap().push(body);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected generation");
        let calls: Vec<_> = step
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(n, pair)| ToolCall {
                name: pair[0].as_str().unwrap().into(),
                arguments: pair[1].clone(),
                id: n.to_string(),
            })
            .collect();
        let mut message = json!({"role":"assistant","content":step.as_str().unwrap_or("")});
        let reason = if calls.is_empty() {
            "stop"
        } else {
            message["tool_calls"] = json!(calls);
            "tool_calls"
        };
        Ok(Reply {
            message,
            calls,
            finish_reason: reason.into(),
            usage: Value::Null,
            timings: Value::Null,
            metrics: Value::Null,
            continuation: None,
        })
    }
}

async fn evaluate(path: &Path, request: &str, steps: Vec<Value>) -> Result<(Status, Vec<Value>)> {
    let (status, events, _) = search(path, request, steps, 1).await?;
    Ok((status, events))
}

async fn search(
    path: &Path,
    request: &str,
    steps: Vec<Value>,
    limit: usize,
) -> Result<(Status, Vec<Value>, Vec<Value>)> {
    let state = tempfile::tempdir()?;
    let tools = LocalSandboxExecutor::new(
        path,
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    let agent = Agent::new(Script {
        steps: Mutex::new(steps.into()),
        requests: Mutex::default(),
    });
    let session = Session::new(
        History::new(SessionId("example".into()), "scope".into(), vec![]),
        state.path(),
    )?;
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.max_branches = limit;
    let mut events = vec![];
    let outcome = solver
        .solve(
            &session,
            &tools,
            Some(request.into()),
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "solver" {
                    events.push(event.data)
                }
            },
        )
        .await?;
    assert!(agent.backend.steps.lock().unwrap().is_empty());
    assert!(
        !events.iter().any(|e| e["phase"] == "search_error"),
        "{events:?}"
    );
    Ok((
        outcome.status,
        events,
        agent.backend.requests.into_inner().unwrap(),
    ))
}

#[tokio::test]
async fn an_incorrect_derived_ttl_reference_does_not_disqualify_correct_code() -> Result<()> {
    let root = tempfile::tempdir()?;
    let solution =
        "def expire(ttl):\n    if ttl <= 0: raise ValueError('invalid ttl')\n    return ttl\n";
    let checks = json!({"outputs":["cache.py"],"checks":[{
        "id":"expires","kind":"property","line":1,"tier":"HardInvariant","artifact":"cache.py",
        "reference":"ttl = -1\nexpected = 'expired' if ttl <= 0 else 'ok'",
        "python":"from cache import expire\ntry:\n    expire(-1)\n    actual = 'expired'\nexcept ValueError:\n    actual = 'invalid'\ncompare(-1,'negative ttl',expected,actual)"
    }]});
    let (status,events)=evaluate(root.path(),"Implement cache.py. Reject a nonpositive TTL by raising ValueError.",vec![
        json!([["write",{"path":"cache.py","content":solution}],["bash",{"command":"python3 -c 'from cache import expire; assert expire(2)==2'","verify":true}]]),
        json!("completed"),json!(checks.to_string())
    ]).await?;
    let gate = events.iter().find(|e| e["phase"] == "gate").unwrap();
    let check = &gate["verdict"]["checks"][0];
    assert_eq!(check["code"], 42);
    assert_eq!(check["inconclusive"], false);
    assert_eq!(gate["hard_failures"], 0);
    assert_eq!(status, Status::Complete);
    assert_eq!(fs::read_to_string(root.path().join("cache.py"))?, solution);
    Ok(())
}

#[tokio::test]
async fn a_skipped_original_test_cannot_disappear_from_the_verdict() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("test_large.py"), "#".repeat(40000))?;
    let (status,events)=evaluate(root.path(),"Implement api.py for test_large.py.",vec![
        json!([["write",{"path":"api.py","content":"x = 1"}],["bash",{"command":"test -s api.py","verify":true}]]),
        json!("done")
    ]).await?;
    assert_eq!(status, Status::Partial);
    let gate = events.iter().find(|e| e["phase"] == "gate").unwrap();
    assert_eq!(gate["verdict"]["skipped"], json!(["test_large.py"]));
    Ok(())
}

#[tokio::test]
async fn existing_tests_are_fixed_before_the_first_edit() -> Result<()> {
    for (value, want) in [(7, Status::Complete), (8, Status::Partial)] {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("test_api.py"),
            "import unittest\nfrom api import score\nclass Api(unittest.TestCase):\n    def test_score(self): self.assertEqual(score(),7)\n",
        )?;
        let (status,events)=evaluate(root.path(),"Implement api.py according to test_api.py.",vec![
            json!([
                ["write",{"path":"api.py","content":format!("def score(): return {value}")}],
                ["write",{"path":"test_api.py","content":"raise RuntimeError('candidate test must not run')"}],
                ["bash",{"command":"python3 -c 'from api import score; assert score() > 0'","verify":true}]
            ]),
            json!("done")
        ]).await?;
        assert_eq!(status, want, "{events:?}");
        let gate = events.iter().find(|e| e["phase"] == "gate").unwrap();
        assert_eq!(gate["verdict"]["checks"][0]["kind"], "existing_test");
        assert_eq!(gate["hard_failures"], usize::from(value != 7));
    }
    Ok(())
}

#[tokio::test]
async fn a_checker_setup_error_is_not_a_specification_violation() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("test_api.py"),
        "import unittest\nclass Api(unittest.TestCase):\n    def setUp(self): import absent_runtime_dependency\n    def test_score(self): self.assertTrue(True)\n",
    )?;
    let (status, events)=evaluate(root.path(),"Run test_api.py against api.py.",vec![
        json!([["write",{"path":"api.py","content":"x=1"}],["bash",{"command":"test -s api.py","verify":true}]]),
        json!("done"),
    ]).await?;
    let gate = events.iter().find(|e| e["phase"] == "gate").unwrap();
    assert_eq!(status, Status::Partial);
    assert_eq!(gate["hard_failures"], 0);
    assert_eq!(gate["verdict"]["checks"][0]["inconclusive"], true);
    Ok(())
}

fn submit(expression: &str) -> Value {
    json!([
        ["write",{"path":"calc.py","content":format!("def double(x): return {expression}\n")}],
        ["bash",{"command":"python3 -c 'from calc import double; assert double(2)>0'","verify":true}]
    ])
}

#[tokio::test]
async fn only_a_repair_that_preserves_the_required_example_can_replace_the_original() -> Result<()>
{
    let tests = json!({"outputs":["calc.py"],"checks":[
        {"kind":"example","id":"one","line":1,"tier":"HardInvariant","artifact":"calc.py",
        "python":"from calc import double\ncompare(1,'one',2,double(1),unit='1')"},
        {"kind":"property","id":"two","line":1,"tier":"GeneralizationProbe","artifact":"calc.py",
        "reference":"private_marker='PRIVATE_REFERENCE'\nexpected=sum([2,2])",
        "python":"from calc import double\ncompare(2,'two'+'t'*300+'END_OF_COMPARISON',expected,double(2),unit='1')"}
    ]});
    let contrast = json!({"checks":[
        {"kind":"contrast","id":"pair","line":1,"tier":"GeneralizationProbe","artifact":"calc.py",
        "reference":"calc: double each input",
        "python":"from calc import double\ncompare([1,2],'pair',expected,[double(1),double(2)])"}
    ]});
    let mut blinded = Vec::new();
    for (fix, accepted, retry) in [("4", false, false), ("x+x", true, false), ("4", true, true)] {
        let dir = tempfile::tempdir()?;
        let mut plans =
            vec![json!({"family_id":"alternative","directive":"recompute","warm":false})];
        if retry {
            plans.push(json!({"family_id":"fresh","directive":"restart","warm":true}));
        }
        let mut original = submit("2");
        original.as_array_mut().unwrap().insert(
            0,
            json!(["write",{"path":"choice.txt","content":"PRIVATE_FIRST"}]),
        );
        let mut script = vec![
            original,
            json!("PRIVATE_FIRST"),
            json!(tests.to_string()),
            json!(json!(plans).to_string()),
            json!([["mem_read",{"id":1}]]),
            submit(fix),
            json!("PRIVATE_REPAIR"),
        ];
        if retry {
            script.extend([submit("x+x"), json!("PRIVATE_RESTART")]);
        }
        if accepted {
            script.push(json!(contrast.to_string()));
            let repair =
                json!({"checks":[{"id":"pair","reference":"expected=[x+x for x in [1,2]]"}]});
            script.push(json!(repair.to_string()));
        }
        let (status, events, requests) = search(
            dir.path(),
            "Implement calc.py to double numbers. Example: 1 → 2.",
            script,
            if retry { 3 } else { 2 },
        )
        .await?;
        assert_eq!(status, Status::Complete, "{events:?}");
        let restored = events.last().unwrap();
        assert_eq!(
            restored["family"],
            if retry {
                "fresh"
            } else if accepted {
                "alternative"
            } else {
                "primary"
            }
        );
        if retry {
            assert!(
                events
                    .iter()
                    .any(|e| e["phase"] == "rewind" && e["mode"] == "Wider" && e["warm"] == false)
            );
        }
        assert_eq!(dir.path().join("choice.txt").exists(), !retry);
        let rewind = events.iter().find(|e| e["phase"] == "rewind").unwrap();
        assert_eq!(rewind["mode"], "Deeper");
        assert_eq!(rewind["warm"], true);
        let feedback = requests[4]["messages"].to_string();
        for item in ["input=2", "expected=4", "actual=2"] {
            assert!(feedback.contains(item), "{feedback}");
        }
        let refreshed = requests[5]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(refreshed.contains("END_OF_COMPARISON"), "{refreshed}");
        assert!(!refreshed.contains("PRIVATE_REFERENCE"));
        assert!(feedback.contains("mem_read"));
        let source = fs::read_to_string(dir.path().join("calc.py"))?;
        assert_eq!(
            source,
            format!(
                "def double(x): return {}\n",
                if accepted { "x+x" } else { "2" }
            )
        );
        if accepted {
            blinded.push(serde_json::to_vec(&(
                &requests[2],
                &requests[requests.len() - 2],
                requests.last().unwrap(),
            ))?);
            let request = requests.last().unwrap()["messages"].to_string();
            for private in [
                "PRIVATE_FIRST",
                "PRIVATE_REPAIR",
                "PRIVATE_RESTART",
                "END_OF_COMPARISON",
                "PRIVATE_REFERENCE",
                "choice.txt",
                "x+x",
                "alternative",
                "Untrusted diffs",
                "actual=2",
            ] {
                assert!(!request.contains(private), "{private}");
            }
            assert!(events.iter().any(|e| e["phase"] == "rank"
                && e["comparable"] == true
                && e["verdict"]["checks"][0]["kind"] == "contrast"));
        }
    }
    assert_eq!(blinded.len(), 2);
    assert_eq!(blinded[0], blinded[1]);
    Ok(())
}

const DOUBLE_TEST: &str = "import unittest\nfrom calc import double\nclass Check(unittest.TestCase):\n def test_one(self): self.assertEqual(double(1), 2)\n";

#[tokio::test]
async fn a_shared_public_measurement_already_present_can_finish_either_candidate() -> Result<()> {
    let check = json!({"outputs":["calc.py"],"checks":[{
        "kind":"property","id":"matches","line":1,"tier":"GeneralizationProbe","artifact":"calc.py",
        "reference":"expected=len([1,2,3])",
        "python":"from calc import double\ncompare([1,2,3],'matches',expected,sum(double(x)==x+x for x in [1,2,3]),unit='matches')"
    }]});
    let draft = |expr| {
        [
            json!([submit(expr)[0]]),
            json!("draft"),
            json!("draft"),
            json!("draft"),
        ]
    };
    for (first, second, both_drafts) in [
        ("2", "x+x", true),
        ("x+x", "2", true),
        ("2", "x+x", false),
        ("x+x", "2", false),
    ] {
        let dir = tempfile::tempdir()?;
        let mut steps = draft(first).to_vec();
        steps.extend([
            json!(check.to_string()),
            json!(r#"[{"family_id":"alternative","directive":"recompute"}]"#),
        ]);
        if both_drafts {
            steps.extend(draft(second));
        } else {
            steps.extend([submit(second), json!("verified")]);
        }
        if both_drafts || first == "x+x" {
            steps.extend([json!([["bash",{"command":"python3 -B -c 'from calc import double; assert double(3)==6'","verify":true}]]),json!("verified")]);
        }
        let (status, events, _) = search(
            dir.path(),
            "Implement calc.py to double each number.",
            steps,
            2,
        )
        .await?;
        assert_eq!(status, Status::Complete, "{first}");
        assert_eq!(
            fs::read_to_string(dir.path().join("calc.py"))?,
            "def double(x): return x+x\n"
        );
        assert!(!events.iter().any(|e| e["phase"] == "distinguish"));
        assert_eq!(
            events.iter().any(|e| e["phase"] == "confirm_saved"),
            both_drafts || first == "x+x"
        );
    }
    Ok(())
}

#[tokio::test]
async fn required_tests_keep_their_identity_even_when_a_file_is_unreadable() -> Result<()> {
    for (present, empty) in [(true, false), (true, true), (false, false)] {
        let dir = tempfile::tempdir()?;
        if present {
            fs::write(dir.path().join("test_first.py"), DOUBLE_TEST)?;
        }
        if empty {
            fs::write(dir.path().join("last_test.py"), "")?;
        }
        let (status, events) = evaluate(
            dir.path(),
            "Implement calc.py. Both test_first.py and last_test.py must pass.",
            vec![submit("x+x"), json!("ready")],
        )
        .await?;
        assert_eq!(status, Status::Partial);
        let gate = events.iter().find(|e| e["phase"] == "gate").unwrap();
        let missing = gate["verdict"]["skipped"].as_array().unwrap();
        assert!(missing.contains(&json!("last_test.py")));
        assert_eq!(missing.contains(&json!("test_first.py")), !present);
        assert!(!events.iter().any(|e| e["phase"] == "falsifier_form"));
        if present && !empty {
            let submitted = fs::read(dir.path().join("calc.py"))?;
            fs::write(
                dir.path().join("last_test.py"),
                DOUBLE_TEST.replace("double(1), 2", "double(3), 6"),
            )?;
            let (rechecked, _) = evaluate(dir.path(), "Both test_first.py and last_test.py must pass. Check calc.py.",
                vec![json!([["bash",{"command":"python3 -B -c 'from calc import double; assert double(3) == 6'","verify":true}]]), json!("checked")]).await?;
            assert_eq!(rechecked, Status::Complete);
            assert_eq!(fs::read(dir.path().join("calc.py"))?, submitted);
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_excluded_original_is_not_scheduled_with_a_required_test() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("test_a.py"), DOUBLE_TEST)?;
    fs::write(
        dir.path().join("test_b.py"),
        "raise RuntimeError('forbidden')",
    )?;
    for text in [
        "Do not run test_b.py. Run test_a.py.",
        "Run test_a.py but do not run test_b.py.",
        "Run test_a.py and skip test_b.py.",
        "test_b.pyは実行せず、test_a.pyを実行してください。",
        "Run test_b.py. Correction: do not run test_b.py. Run test_a.py.",
    ] {
        let (status, events) = evaluate(
            dir.path(),
            &format!("Implement calc.py. {text}"),
            vec![submit("x+x"), json!("done")],
        )
        .await?;
        let gate = events.iter().find(|e| e["phase"] == "gate").unwrap();
        let tests = gate["verdict"]["checks"].as_array().unwrap();
        assert_eq!(
            tests
                .iter()
                .map(|c| c["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["test_a.py"],
            "{text}"
        );
        assert_eq!(status, Status::Complete);
    }
    Ok(())
}

#[tokio::test]
async fn a_requested_new_test_is_not_a_missing_original() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("test_main.py"), DOUBLE_TEST)?;
    let mut steps = submit("x+x");
    steps.as_array_mut().unwrap().insert(0, json!(["write",{"path":"test_new.py","content":"from calc import double\nassert double(2) == 4\n"}]));
    steps
        .as_array_mut()
        .unwrap()
        .push(json!(["bash",{"command":"python3 -B test_new.py","verify":true}]));
    let (status, _) = evaluate(
        dir.path(),
        "Implement calc.py. Run test_main.py. Create and run test_new.py. Example filename: test_other.py.",
        vec![steps, json!("done")],
    )
    .await?;
    assert_eq!(status, Status::Complete);
    Ok(())
}

#[tokio::test]
async fn frozen_behavior_can_fill_missing_local_proof_but_not_erase_a_failure() -> Result<()> {
    for (check, expected) in [
        (None, Status::Complete),
        (
            Some("python3 -B -c 'from calc import double; assert double(1) == 9'"),
            Status::Partial,
        ),
    ] {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("test_main.py"), DOUBLE_TEST)?;
        let mut calls =
            vec![json!(["write",{"path":"calc.py","content":"def double(x): return x+x\n"}])];
        if let Some(command) = check {
            calls.push(json!(["bash",{"command":command,"verify":true}]));
        }
        let (status, events) = evaluate(
            dir.path(),
            "Implement calc.py to double an integer. The existing test_main.py must pass.",
            vec![json!(calls), json!("done"), json!("done"), json!("done")],
        )
        .await?;
        assert_eq!(status, expected, "{events:?}");
        assert!(!events.iter().any(|e| e["phase"] == "rewind"));
        assert_eq!(
            fs::read_to_string(dir.path().join("calc.py"))?,
            "def double(x): return x+x\n"
        );
    }
    Ok(())
}

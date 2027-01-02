use super::*;
use soryu::{sandbox::LocalSandboxExecutor, skills::Catalog};
use std::{fs, path::Path};

pub(super) fn call(action: &str) -> (&'static str, Value) {
    let edit = |old, new| {
        (
            "edit",
            json!({"path":"orders.py","edits":[{"oldText":old,"newText":new}]}),
        )
    };
    let cmd = match action {
        "module" => return ("read", json!({"path":"orders.py"})),
        "isolated_assert" => {
            r#"python3 -IB -c 'import sys; sys.path.insert(0, "."); from orders import count; assert count([]) == 0'"#
        }
        "optimized_assert" => {
            r#"python3 -IBO -c 'import sys; sys.path.insert(0, "."); from orders import count; assert count([]) == 1'"#
        }
        "experiment" => {
            return (
                "bash",
                json!({
                    "command":"printf 'trial' > experiment.txt && test -s experiment.txt",
                    "probe":true,"verify":true
                }),
            );
        }
        "forbidden_experiment" => {
            return (
                "bash",
                json!({
                    "command":"printf 'once' >> receipts","probe":true,"one_shot":true
                }),
            );
        }
        "just_suite" => "python3 -B -m unittest test_orders",
        "mixed_failure" => "python3 -B -m unittest test_orders && grep -Fx Missing import-spec.md",
        "after_test" => {
            "python3 -B -m unittest test_orders && echo 'def count(rows): return 1' > orders.py"
        }
        "path_only" => {
            "python3 -c 'from pathlib import Path; assert Path(\"orders.py\").is_file()'"
        }
        "content" => return ("write", json!({"path":"out.csv","content":"A\n"})),
        "has_b" => "grep -Fx B out.csv",
        "has_a" => "grep -Fx A out.csv",
        "spec" => return ("read", json!({"path":"import-spec.md"})),
        "fix" => return edit("row['price']", "row['event']"),
        "missing_edit" => return edit("row['absent']", "row['event']"),
        "unmarked" => {
            return (
                "bash",
                json!({"command":"python3 -B -m unittest test_orders.Orders.test_distinct"}),
            );
        }
        "rewrite" => {
            return (
                "bash",
                json!({"command":"printf 'def count(rows): return 1' > orders.py"}),
            );
        }
        "no_tests" => "python3 -m unittest discover -p does_not_exist.py",
        "once_implicit" => return ("bash", json!({"command":"echo run >> receipts"})),
        "space_change" => {
            return (
                "bash",
                json!({"command":"echo run >>receipts","verify":true}),
            );
        }
        "operation" => {
            return (
                "bash",
                json!({"command":"echo run >> receipts","operation_id":"send-17"}),
            );
        }
        "again" => {
            return (
                "bash",
                json!({"command":"printf retry >> receipts","operation_id":"send-17"}),
            );
        }
        "retry" => "python3 -B -m unittest test_orders.Orders.test_retry",
        "distinct" => "python3 -B -m unittest test_orders.Orders.test_distinct",
        "suite" => "python3 -B -m unittest test_orders -v 2>&1; echo exit:$?",
        "wrong_expectation" => {
            "python3 -B -m unittest -v test_orders && python3 -c 'from orders import count; assert count([]) == 1'"
        }
        "extra_fail" => {
            "python3 -B -m unittest -v test_orders && python3 -c 'from missing_helper import count; assert count([]) == 0'"
        }
        "inspect" => {
            return (
                "bash",
                json!({"command":"git diff --stat 2>/dev/null || ls -l"}),
            );
        }
        "extra" => {
            "python3 -B -m unittest -v test_orders && python3 - <<'PY'\nfrom orders import count\nassert count([]) == 0\nPY"
        }
        "display" => "head -20 orders.py",
        "exists" => "test -s orders.py",
        "emptied" => "test -s orders.py && printf '' > orders.py",
        "build" => "python3 -m py_compile orders.py",
        "once" => {
            return (
                "bash",
                json!({"command":"echo run >> receipts","one_shot":true}),
            );
        }
        "rephrased" => {
            return (
                "bash",
                json!({"command":"printf 'run\\n' >> receipts","one_shot":true}),
            );
        }
        "replay" => {
            return (
                "bash",
                json!({"command":"echo run >> receipts","verify":true}),
            );
        }
        _ => panic!("unexpected action {action}"),
    };
    ("bash", json!({"command":cmd, "verify":true}))
}

fn workspace(path: &Path) -> Result<LocalSandboxExecutor> {
    fs::write(
        path.join("orders.py"),
        "def count(rows):\n    return len({row['price'] for row in rows})\n",
    )?;
    fs::write(
        path.join("import-spec.md"),
        "Use the event key to detect retries.",
    )?;
    fs::write(path.join("app.py"), "from orders import count\n")?;
    fs::write(
        path.join("test_orders.py"),
        r#"import unittest
from orders import count
item = {'event': 'a', 'price': 8}
class Orders(unittest.TestCase):
    def test_retry(self):
        self.assertEqual(count([item, item]), 1)
    def test_distinct(self):
        self.assertEqual(count([item, dict(item, event='b')]), 2)
"#,
    )?;
    LocalSandboxExecutor::new(
        path,
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )
}

struct Run {
    status: Status,
    checks: Vec<(i64, bool)>,
    sent: Vec<Value>,
}

async fn run(script: &[&'static str]) -> Result<Run> {
    run_for(
        script,
        "Remove only retransmissions. Preserve independent purchases.",
    )
    .await
}

async fn run_for(script: &[&'static str], request: &str) -> Result<Run> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut history) = setup(script);
    history.require_verification = false;
    let session = Session::new(history, state.path())?;
    let mut checks = Vec::new();
    let out = agent
        .run(
            &session,
            &worker,
            Some(request.into()),
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "tool_end" && event.data["name"] == "bash" {
                    checks.push((
                        event.data["code"].as_i64().unwrap(),
                        event.data["verified"].as_bool().unwrap(),
                    ));
                }
            },
        )
        .await?;
    Ok(Run {
        status: out.status,
        checks,
        sent: agent.backend.sent.into_inner().unwrap(),
    })
}

#[tokio::test]
async fn a_suite_can_be_rechecked_alongside_an_additional_assertion() -> Result<()> {
    let result = run(&[
        "case:module",
        "case:suite",
        "case:fix",
        "case:extra",
        "done",
    ])
    .await?;
    assert_eq!(result.checks, [(1, false), (0, true)]);
    assert_eq!(result.status, Status::Complete);
    Ok(())
}

#[tokio::test]
async fn revising_the_expected_value_cannot_erase_a_failed_assertion() -> Result<()> {
    let result = run(&[
        "case:module",
        "case:fix",
        "case:wrong_expectation",
        "case:extra",
        "done",
    ])
    .await?;
    assert_eq!(result.checks, [(1, false), (0, false)]);
    assert_eq!(result.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn recheck_uses_the_same_suite_after_fixing_a_supplementary_probe() -> Result<()> {
    let result = run(&[
        "case:module",
        "case:fix",
        "case:extra_fail",
        "done",
        "case:extra",
        "case:inspect",
        "done",
    ])
    .await?;
    assert_eq!(result.checks, [(1, false), (0, true), (0, true)]);
    assert_eq!(result.status, Status::Complete);
    Ok(())
}

#[tokio::test]
async fn a_fix_must_preserve_previously_passing_behavior() -> Result<()> {
    let Run {
        status,
        checks: results,
        sent,
    } = run(&[
        "case:module",
        "case:retry case:distinct",
        "case:spec",
        "case:fix",
        "case:distinct",
        "done",
        "case:retry",
        "done",
    ])
    .await?;
    assert_eq!(status, Status::Complete);
    assert_eq!(results, [(0, true), (1, false), (0, false), (0, true)]);
    let failure = sent[2]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        failure.contains("test_distinct") && failure.contains("test_retry"),
        "{failure}"
    );
    let pending = sent[6]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(pending.contains("test_retry"), "{pending}");
    assert!(!pending.contains("test_distinct"), "{pending}");
    Ok(())
}

#[tokio::test]
async fn a_different_success_does_not_clear_a_failure() -> Result<()> {
    assert_eq!(
        run(&["case:distinct", "case:retry", "done"]).await?.status,
        Status::Partial
    );
    Ok(())
}

#[tokio::test]
async fn display_existence_and_build_do_not_verify_a_behavior_change() -> Result<()> {
    for check in [
        "case:display",
        "case:exists",
        "case:build",
        "case:path_only",
    ] {
        assert_eq!(
            run(&["case:module", "case:fix", check, "done"])
                .await?
                .status,
            Status::Partial,
            "{check}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn content_checks_cannot_cancel_other_missing_data() -> Result<()> {
    assert_eq!(
        run(&["case:content", "case:has_b", "case:has_a", "done"])
            .await?
            .status,
        Status::Partial
    );
    Ok(())
}

#[tokio::test]
async fn mutating_a_file_after_the_test_does_not_validate_the_new_version() -> Result<()> {
    assert_eq!(
        run(&["case:module", "case:fix", "case:after_test", "done"])
            .await?
            .status,
        Status::Partial
    );
    Ok(())
}

#[tokio::test]
async fn incomplete_rechecks_do_not_validate_changes() -> Result<()> {
    assert_eq!(
        run(&[
            "case:module",
            "case:fix",
            "case:extra_fail",
            "case:just_suite",
            "done"
        ])
        .await?
        .status,
        Status::Partial
    );
    Ok(())
}

#[tokio::test]
async fn a_weak_or_absent_check_cannot_cover_an_unmet_requirement() -> Result<()> {
    for script in [
        ["case:unmarked", "case:retry", "done"],
        ["case:rewrite", "case:exists", "done"],
        ["case:no_tests", "case:exists", "done"],
        ["case:module", "case:emptied", "done"],
        ["case:distinct", "case:no_tests", "done"],
    ] {
        assert_eq!(run(&script).await?.status, Status::Partial, "{script:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_counting_requirement_allows_retesting_after_a_repair() -> Result<()> {
    for request in [
        "再送は一度だけ数えてください。",
        "Count a duplicated item only once. Run the tests.",
    ] {
        let result = run_for(
            &[
                "case:distinct",
                "case:module",
                "case:fix",
                "case:distinct",
                "done",
            ],
            request,
        )
        .await?;
        assert_eq!(result.status, Status::Complete, "{request}");
        assert_eq!(result.checks, [(1, false), (0, true)]);
    }
    Ok(())
}

#[tokio::test]
async fn a_partial_rerun_cannot_erase_failure_in_a_mixed_check() -> Result<()> {
    let run = run(&[
        "case:module",
        "case:fix",
        "case:mixed_failure",
        "case:just_suite",
        "done",
    ])
    .await?;
    assert_eq!(run.checks, [(1, false), (0, false)]);
    assert_eq!(run.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn an_edit_that_did_not_apply_cannot_create_a_success() -> Result<()> {
    let run = run(&["case:module", "case:missing_edit", "done"]).await?;
    assert_eq!(run.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn explicit_and_user_requested_one_shots_share_the_same_protection() -> Result<()> {
    for (first, next, request) in [
        (
            "case:once_implicit",
            "case:replay",
            "この操作は一度だけ実行してください",
        ),
        (
            "case:once_implicit",
            "case:replay",
            "Run send.sh only once.",
        ),
        ("case:operation", "case:again", "send receipt"),
        ("case:once", "case:space_change", "send receipt"),
        ("case:once", "case:rephrased", "send receipt"),
    ] {
        let root = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let worker = workspace(root.path())?;
        let (agent, _, h) = setup(&[first, "done"]);
        let session = Session::new(h, state.path())?;
        agent
            .run(
                &session,
                &worker,
                Some(request.into()),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        let (agent, _, _) = setup(&[next, "done"]);
        let outcome = agent
            .run(
                &session,
                &worker,
                Some("Continue".into()),
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?;
        assert_eq!(fs::read_to_string(root.path().join("receipts"))?, "run\n");
        assert_eq!(outcome.status, Status::Blocked);
    }
    Ok(())
}

#[tokio::test]
async fn same_batch_read_cannot_authorize_a_precomputed_edit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (a, _, history) = setup(&["case:module case:fix", "done"]);
    let outcome = a
        .run(
            &Session::new(history, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert!(fs::read_to_string(root.path().join("orders.py"))?.contains("row['price']"));
    assert_eq!(outcome.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn unrelated_file_and_mode_changes_are_distinguished() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for conflict in [false, true] {
        let root = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let worker = workspace(root.path())?;
        let (agent, _, mut h) = setup(&["case:module", "case:fix", "case:distinct", "done"]);
        h.require_verification = false;
        let file = root.path().join("orders.py");
        let out = agent
            .run(
                &Session::new(h, state.path())?,
                &worker,
                None,
                &CancellationToken::new(),
                &mut |e| {
                    if e.kind == "tool_end" && e.data["name"] == "read" {
                        if conflict {
                            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
                        } else {
                            fs::write(root.path().join("note.md"), "concurrent").unwrap();
                        }
                    }
                },
            )
            .await?;
        assert_eq!(
            out.status,
            if conflict {
                Status::Blocked
            } else {
                Status::Complete
            }
        );
        assert_eq!(
            fs::read_to_string(&file)?.contains("row['price']"),
            conflict
        );
    }
    Ok(())
}

#[tokio::test]
async fn changing_the_physical_owner_of_observations_does_not_change_inference_input() -> Result<()>
{
    let mut inputs = Vec::new();
    for orphan in [false, true] {
        let dir = tempfile::tempdir()?;
        let (agent, tools, h) = setup(&["write", "memory", "done", "verify", "done"]);
        let id = h.id.clone();
        let session = Session::new(h, dir.path())?;
        if orphan {
            fs::write(dir.path().join(&id.0).join("1"), "uncommitted result")?;
        }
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
        assert_eq!(session.snapshot().memory.refs()[0].owner != id, orphan);
        inputs.push(serde_json::to_vec(&*agent.backend.sent.lock().unwrap())?);
    }
    assert_eq!(inputs[0], inputs[1]);
    Ok(())
}

#[tokio::test]
async fn a_probe_does_not_verify_the_original_or_dispatch_a_one_shot() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, history) = setup(&["case:experiment case:forbidden_experiment", "done"]);
    let mut ended = Vec::new();
    let outcome = agent
        .run(
            &Session::new(history, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |e| {
                if e.kind == "tool_end" {
                    ended.push(e.data);
                }
            },
        )
        .await?;
    assert_eq!(outcome.status, Status::Partial);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["effect"], "ephemeral_probe");
    assert_eq!(ended[0]["verified"], false);
    assert_eq!(ended[0]["code"], 0);
    assert!(!root.path().join("experiment.txt").exists());
    assert!(!root.path().join("receipts").exists());
    let sent = agent.backend.sent.lock().unwrap();
    assert!(
        sent[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["function"]["name"] == "bash"
                && d["function"]["parameters"]["properties"]["probe"]["type"] == "boolean")
    );
    Ok(())
}

#[tokio::test]
async fn isolated_python_must_execute_the_actual_assertion() -> Result<()> {
    let verified = run(&["case:isolated_assert", "done"]).await?;
    assert_eq!(verified.checks, [(0, true)]);
    assert_eq!(verified.status, Status::Complete);
    let skipped = run(&["case:optimized_assert", "done"]).await?;
    assert_eq!(skipped.checks, [(0, false)]);
    assert_eq!(skipped.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn solver_can_act_on_incomplete_verification_before_answering() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["write", "case:display", "verify", "done"]);
    let outcome = agent
        .run_episode(
            &Session::new(history, state.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
            Some((Episode::default(), |_| async { Ok(()) })),
        )
        .await?;
    let sent = agent.backend.sent.lock().unwrap();
    let last = sent[2]["messages"].as_array().unwrap().last().unwrap();
    assert!(last["content"].as_str().unwrap().contains("assertion"));
    assert_eq!(outcome.status, Status::Complete);
    Ok(())
}

#[tokio::test]
async fn a_probe_is_not_forwarded_to_an_executor_without_isolation() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (agent, tools, history) = setup(&["case:experiment", "done"]);
    let outcome = agent
        .run(
            &Session::new(history, state.path())?,
            &tools,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(outcome.status, Status::Partial);
    assert!(tools.calls.lock().unwrap().is_empty());
    assert!(
        agent.backend.sent.lock().unwrap()[1]["messages"]
            .to_string()
            .contains("Isolated execution unavailable")
    );
    Ok(())
}

#[tokio::test]
async fn ordinary_questions_do_not_add_inference_or_token_counting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, mut h) = setup(&["read", "done"]);
    h.require_verification = false;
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
    assert_eq!(*tools.calls.lock().unwrap(), ["read"]);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 2);
    assert_eq!(agent.backend.counted.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn one_shot_survives_fork_restarts_and_different_verify_flags() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (a, _, mut h) = setup(&["case:once", "done"]);
    h.require_verification = false;
    let parent = Session::new(h, state.path())?;
    let original = parent.snapshot();
    let child =
        Session::restore(original.fork(SessionId("child".into()), original.history.version)?);
    a.run(
        &parent,
        &worker,
        None,
        &CancellationToken::new(),
        &mut |_| {},
    )
    .await?;
    let (b, _, _) = setup(&["case:replay", "done"]);
    let retry = b
        .run(
            &child,
            &worker,
            Some("Continue verification".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(fs::read_to_string(root.path().join("receipts"))?, "run\n");
    assert_eq!(retry.status, Status::Blocked);
    Ok(())
}

#[tokio::test]
async fn a_failed_handoff_keeps_corrections_and_all_required_rechecks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut h) = setup(&["case:retry", "case:distinct", "case:module", "done"]);
    h.messages
        .push(json!({"role":"user","content":"Keep the CSV source intact"}));
    h.messages
        .push(json!({"role":"user","content":"long intervening detail ".repeat(800)}));
    set_counts(&agent, vec![50, 100, WINDOW, 200]);
    let session = Session::new(h, state.path())?;
    agent
        .run(
            &session,
            &worker,
            Some("Fix the retry behavior.".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    let inputs = agent.backend.sent.lock().unwrap();
    let rebuilt = inputs[2]["messages"].to_string();
    assert!(rebuilt.contains("Keep the CSV source intact"));
    assert!(rebuilt.contains("test_retry") && rebuilt.contains("test_distinct"));
    Ok(())
}

#[tokio::test]
async fn initial_edit_surfaces_unread_references_but_never_overwrites_an_unread_target()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, h) = setup(&["case:spec", "case:fix", "done"]);
    agent
        .run(
            &Session::new(h, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert!(fs::read_to_string(root.path().join("orders.py"))?.contains("row['price']"));
    let sent = agent.backend.sent.lock().unwrap();
    let note = sent[2]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        note.contains("test_orders.py")
            && note.contains("app.py")
            && !note.contains("import-spec.md"),
        "{note}"
    );
    Ok(())
}

#[tokio::test]
async fn a_new_question_can_be_answered_after_an_unfinished_fix() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut h) = setup(&["case:distinct", "done"]);
    h.require_verification = false;
    let session = Session::new(h, state.path())?;
    let first = agent
        .run(
            &session,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(first.status, Status::Partial);
    let (a, _, _) = setup(&["case:spec", "done"]);
    let out = a
        .run(
            &session,
            &worker,
            Some("Stop work. Just read and explain import-spec.md.".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(a.backend.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn normal_answer_cannot_claim_a_test_for_a_file_that_changed_since() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut h) = setup(&["case:retry", "done"]);
    h.require_verification = false;
    let out = agent
        .run(
            &Session::new(h, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "tool_end" && event.data["name"] == "bash" {
                    fs::write(
                        root.path().join("orders.py"),
                        "def count(rows): return -1\n",
                    )
                    .unwrap();
                }
            },
        )
        .await?;
    assert_eq!(out.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn resume_warns_about_a_stale_result_before_the_next_inference() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut history) = setup(&["case:retry", "done"]);
    history.require_verification = false;
    let session = Session::new(history, state.path())?;
    let first = agent
        .run(
            &session,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(first.status, Status::Complete);
    fs::write(
        root.path().join("import-spec.md"),
        "A revised specification.",
    )?;
    let (next, _, _) = setup(&["case:retry", "done"]);
    next.run(
        &session,
        &worker,
        Some("Review the previous change.".into()),
        &CancellationToken::new(),
        &mut |_| {},
    )
    .await?;
    let sent = next.backend.sent.lock().unwrap();
    assert!(sent[0]["messages"].to_string().contains("stale"));
    assert_eq!(
        sent[0]["messages"].as_array().unwrap().last().unwrap()["content"],
        "Review the previous change."
    );
    Ok(())
}

#[tokio::test]
async fn unread_retries_are_blocked_until_a_read_changes_the_precondition() -> Result<()> {
    let run = run(&[
        "case:fix",
        "case:fix",
        "case:module",
        "case:fix",
        "case:distinct",
        "done",
    ])
    .await?;
    assert!(
        run.sent[2]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("blocked before execution")
    );
    assert_eq!(run.checks, [(0, true)]);
    assert_eq!(run.status, Status::Complete);
    Ok(())
}

#[tokio::test]
async fn an_explicit_ban_on_extra_checks_does_not_trigger_a_retry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (agent, tools, h) = setup(&["write", "done", "verify", "done"]);
    let out = agent
        .run(
            &Session::new(h, dir.path())?,
            &tools,
            Some("Write the file. Do not run additional commands.".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.status, Status::Partial);
    assert_eq!(*tools.calls.lock().unwrap(), ["write"]);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_search_without_matches_is_not_a_required_failing_test() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut h) = setup(&["grep", "done"]);
    fs::write(root.path().join("file"), "nothing matches")?;
    h.require_verification = false;
    let out = agent
        .run(
            &Session::new(h, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(out.status, Status::Complete);
    assert_eq!(agent.backend.sent.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_proposed_extra_check_is_refused_before_execution() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (agent, tools, h) = setup(&["write verify", "done"]);
    let outcome = agent
        .run(
            &Session::new(h, state.path())?,
            &tools,
            Some("Write once. Do not run additional commands.".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(*tools.calls.lock().unwrap(), ["write"]);
    assert_eq!(outcome.status, Status::Partial);
    Ok(())
}

#[tokio::test]
async fn a_nonempty_check_is_invalidated_if_the_file_is_emptied() -> Result<()> {
    let root = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let worker = workspace(root.path())?;
    let (agent, _, mut h) = setup(&["case:exists", "done"]);
    h.require_verification = false;
    let out = agent
        .run(
            &Session::new(h, state.path())?,
            &worker,
            None,
            &CancellationToken::new(),
            &mut |event| {
                if event.kind == "tool_end" {
                    fs::write(root.path().join("orders.py"), "").unwrap();
                }
            },
        )
        .await?;
    assert_eq!(out.status, Status::Partial);
    Ok(())
}

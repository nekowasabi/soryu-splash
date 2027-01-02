use super::SearchOrchestrator;
use crate::{
    agent::{Agent, History, Session},
    splash::{InferenceBackend, Observer},
    stream_guard::{Reply, ToolCall},
    tools::{ToolExecutor, ToolOutput, TransactionalWorkspace, WsCheckpointId},
    types::{SessionId, TurnEnvelope},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex, time::Duration};
use tokio_util::sync::CancellationToken;

mod comparison;
mod handoff;
mod isolation;
mod progress;
mod repair;

struct Script(Mutex<VecDeque<String>>, Mutex<Vec<Value>>);

impl InferenceBackend for Script {
    async fn count(&self, _: &Value) -> Result<u32> {
        Ok(100)
    }

    async fn infer(
        &self,
        request: Value,
        _: &mut TurnEnvelope,
        _: &CancellationToken,
        _: &mut Observer<'_>,
    ) -> Result<Reply> {
        self.1.lock().unwrap().push(request.clone());
        let answer = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected inference");
        if answer == "stall" {
            return std::future::pending().await;
        }
        if answer == "generation failure" {
            anyhow::bail!("private backend diagnostic");
        }
        if answer.contains("bad-checker") && answer.contains("distinguish") {
            let prompt = request["messages"].to_string();
            assert!(prompt.contains("public parse error"));
            assert!(!prompt.contains("candidate-only log"));
        }
        if answer == suite("shared") {
            let prompt = &request["messages"];
            assert!(!prompt.to_string().contains("submit primary"));
            assert!(!prompt.to_string().contains("private strategy"));
            assert!(prompt.to_string().contains("produce answer"));
        }
        let mut calls = vec![];
        let mut message = json!({"role":"assistant", "content":answer});
        if answer == suite("final") {
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages.iter().filter(|m| m["role"] == "tool").count(), 5);
            assert!(
                messages.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("Do not call tools")
            );
        }
        if answer == "private strategy" || answer.starts_with("inspect ") {
            calls.push(ToolCall {
                id: "probe".into(),
                name: "ls".into(),
                arguments: json!({"path":answer}),
            });
            if answer == "private strategy" {
                message["reasoning_content"] = json!("private algorithm");
                calls.push(ToolCall {
                    id: "private id".into(),
                    name: "todolist".into(),
                    arguments: json!({"todos":[{"content":"private plan","status":"pending"}]}),
                });
                calls.push(ToolCall {
                    id: "read".into(),
                    name: "read".into(),
                    arguments: json!({"path":"private missing path"}),
                });
            }
            message["tool_calls"] = json!(calls);
        }
        if answer == "mixed write" {
            calls.push(ToolCall {
                id: "read".into(),
                name: "ls".into(),
                arguments: json!({"path":"other"}),
            });
            calls.push(ToolCall {
                id: "write".into(),
                name: "write".into(),
                arguments: json!({"path":"answer","content":"4"}),
            });
            message["tool_calls"] = json!(calls);
        }
        if let Some(value) = answer.strip_prefix("draft ") {
            calls.push(ToolCall {
                id: "draft".into(),
                name: "write".into(),
                arguments: json!({"path":"answer","content":value}),
            });
            message["tool_calls"] = json!(calls);
        }
        if answer == "verify draft" {
            calls.push(ToolCall {
                id: "verify".into(),
                name: "bash".into(),
                arguments: json!({"command":"cargo test","verify":true}),
            });
            message["tool_calls"] = json!(calls);
        }
        if let Some((action @ ("measure" | "fail" | "submit"), content)) = answer.split_once(' ') {
            if action == "measure" {
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
            let check = if action == "submit" {
                "test -s answer"
            } else {
                "cargo test"
            };
            for (name, arguments) in [
                ("write", json!({"path":"answer","content":content})),
                ("bash", json!({"command":check,"verify":true})),
            ] {
                calls.push(ToolCall {
                    id: name.into(),
                    name: name.into(),
                    arguments,
                });
            }
            message["tool_calls"] = json!(calls);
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
            continuation: None,
        })
    }
}

#[derive(Default)]
struct Workspace {
    answer: Mutex<String>,
    restores: Mutex<Vec<String>>,
    isolated: bool,
    checks: std::sync::Arc<Mutex<Vec<String>>>,
    activity: std::sync::Arc<Mutex<Vec<&'static str>>>,
}

impl ToolExecutor for Workspace {
    fn shared_read(&self, name: &str, _: &Value) -> bool {
        matches!(name, "ls" | "read")
    }

    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        if name == "bash" && args["command"] == "slow" {
            tokio::task::yield_now().await;
            return Ok(ToolOutput::text("first"));
        }
        let mut answer = self.answer.lock().unwrap();
        match (name, args["command"].as_str()) {
            ("_digest", _) => return Ok(ToolOutput::text(format!("tree-{answer}"))),
            ("ls", _) => {
                self.activity.lock().unwrap().push(if self.isolated {
                    "isolated read"
                } else {
                    "shared read"
                });
                return Ok(ToolOutput::text("public input"));
            }
            ("read", _) => return Ok(ToolOutput::failure("private failure")),
            ("todolist", _) => return Ok(ToolOutput::text(args.to_string())),
            ("write", _) => {
                assert!(self.isolated, "a proposal wrote to the shared workspace");
                self.activity.lock().unwrap().push("write");
                *answer = args["content"].as_str().unwrap().into();
            }
            ("bash", Some("test -f receipt.csv")) => {
                return Ok(ToolOutput::failure("missing receipt"));
            }
            ("bash", Some("test -f answer")) if answer.is_empty() => {
                return Ok(ToolOutput::failure("missing"));
            }
            ("bash", Some("test -f answer")) => return Ok(ToolOutput::text("")),
            ("bash", Some(script)) if script.starts_with("python3 -I -B -c ") => {
                return comparison::execute(script, &answer);
            }
            ("bash", Some("bad-checker")) => {
                return Ok(ToolOutput {
                    code: 42,
                    ..ToolOutput::text(if answer.is_empty() {
                        "public parse error"
                    } else {
                        "candidate-only log"
                    })
                });
            }
            ("bash", Some("timeout")) => {
                return Ok(ToolOutput {
                    code: 124,
                    ..ToolOutput::text("timeout")
                });
            }
            ("bash", Some("cargo test")) => {
                let passed: u32 = answer.parse().unwrap_or_default();
                if passed < 4 {
                    return Ok(ToolOutput::failure(format!(
                        "test result: FAILED. {passed} passed; {} failed; 0 ignored",
                        4 - passed
                    )));
                }
            }
            ("bash", Some("test -s answer")) => assert!(!answer.is_empty()),
            ("bash", Some(value @ ("OR" | "ValueError"))) => {
                if answer.is_empty() {
                    return Ok(ToolOutput::failure("missing answer"));
                }
                return Ok(ToolOutput::text(
                    json!({"input":if value=="OR"{"dom"}else{"2月30日"},"target":"answer","expected":value,"actual":value})
                        .to_string(),
                ));
            }
            (
                "bash",
                Some(command @ ("shared" | "distinguish" | "repair" | "given" | "interrupted")),
            ) => {
                assert!(self.isolated);
                if answer.is_empty() {
                    return Ok(ToolOutput::failure("missing answer"));
                }
                let mut checks = self.checks.lock().unwrap();
                let first = !checks.iter().any(|check| check == command);
                checks.push(command.into());
                if command == "interrupted" && first {
                    return Ok(ToolOutput {
                        code: 124,
                        ..ToolOutput::failure("timeout")
                    });
                }
                if matches!(
                    (command, answer.as_str()),
                    ("shared", _) | ("repair", "primary") | ("distinguish", "branch")
                ) {
                    return Ok(ToolOutput {
                        code: 42,
                        ..ToolOutput::text(
                            json!({"input":"produce","target":"answer","expected":"answer","actual":"other"})
                                .to_string(),
                        )
                    });
                }
                return Ok(ToolOutput::text(
                    json!({"input":"produce","target":"answer","expected":"answer","actual":"answer"})
                        .to_string(),
                ));
            }
            _ => panic!("unexpected tool {name} {args}"),
        }
        Ok(ToolOutput::text("ok"))
    }
}

impl TransactionalWorkspace for Workspace {
    type Isolated = Self;

    async fn checkpoint(&self) -> Result<WsCheckpointId> {
        self.activity.lock().unwrap().push("checkpoint");
        Ok(WsCheckpointId(self.answer.lock().unwrap().clone()))
    }

    async fn public_checkpoint(
        &self,
        base: &WsCheckpointId,
        _: &[String],
    ) -> Result<WsCheckpointId> {
        self.activity.lock().unwrap().push("public");
        Ok(base.clone())
    }

    async fn commit_cas(&self, base: &WsCheckpointId, id: &WsCheckpointId) -> Result<()> {
        self.activity.lock().unwrap().push("commit");
        let mut answer = self.answer.lock().unwrap();
        anyhow::ensure!(*answer == base.0, "concurrent edit");
        *answer = id.0.clone();
        self.restores.lock().unwrap().push(id.0.clone());
        Ok(())
    }

    async fn spawn_isolated(&self, id: &WsCheckpointId) -> Result<Self> {
        self.activity.lock().unwrap().push("isolate");
        Ok(Self {
            answer: Mutex::new(id.0.clone()),
            isolated: true,
            checks: self.checks.clone(),
            activity: self.activity.clone(),
            ..Self::default()
        })
    }

    async fn diff_text(&self, _: &WsCheckpointId, target: &WsCheckpointId) -> Result<String> {
        self.activity.lock().unwrap().push("diff");
        Ok(if target.0.is_empty() {
            String::new()
        } else {
            format!("+{}", target.0)
        })
    }
}

fn suite(command: &str) -> String {
    json!({"checks":[{"id":command,"tier":"HardInvariant","basis":"produce answer","artifact":"answer","command":command,"timeout_secs":10}]})
        .to_string()
}

#[tokio::test]
async fn concurrent_checks_keep_the_scheduled_order_in_memory() -> Result<()> {
    use super::{Candidate, gate};
    let workspace = Workspace::default();
    let root = tempfile::tempdir()?;
    let base = workspace.checkpoint().await?;
    let mut checks: gate::FalsifierSuite = serde_json::from_str(&suite("slow"))?;
    let mut second = checks.checks[0].clone();
    second.id = "fast".to_owned();
    second.command = "shared".to_owned();
    checks.checks.push(second);
    checks.controls(&workspace, &base).await?;
    *workspace.answer.lock().unwrap() = "answer".into();
    let mut results = vec![];
    for n in [1, 2] {
        let history = History::new(SessionId(format!("trial-{n}")), "scope".into(), vec![]);
        let snap = Session::new(history, root.path())?.snapshot();
        let outcome = snap.outcome(crate::agent::Status::Complete, "test", "answer");
        let mut candidate =
            Candidate::new(&workspace, &base, snap, outcome, "trial".into()).await?;
        let gate = gate::verify(&workspace, &mut candidate, &checks, n).await?;
        let memory = &candidate.snapshot.memory;
        let mut observed = vec![];
        for check in gate.checks {
            observed.push((check.id, check.segment, memory.read(check.segment, 0)?));
        }
        results.push(observed);
    }
    assert_eq!(results[0].len(), 2);
    assert_eq!(results[0], results[1]);
    Ok(())
}

async fn solve(
    seconds: u64,
    after_primary: Vec<String>,
    winner: &str,
) -> Result<(Vec<String>, Vec<Value>)> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(
            SessionId("main".into()),
            "salt".into(),
            vec![json!({"role":"system","content":"solve"})],
        ),
        root.path(),
    )?;
    let workspace = Workspace::default();
    let mut steps = VecDeque::from([
        "private strategy".into(),
        "submit primary".into(),
        "primary".into(),
    ]);
    steps.extend(after_primary);
    let mut agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    agent.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(seconds));
    let events = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = events.clone();
    let mut solver = SearchOrchestrator::new(&agent);
    solver.attempts = Some(std::sync::Arc::new(move |data| {
        log.lock().unwrap().push(data)
    }));
    let result = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer\nproduce → answer".into()),
            &CancellationToken::new(),
            &mut |event| events.lock().unwrap().push(event.data),
        )
        .await?;
    let events = events.lock().unwrap().clone();
    let count = |phase| events.iter().filter(|e| e["phase"] == phase).count();
    assert_eq!(count("candidate_start"), 1 + count("rewind"));
    assert_eq!(count("candidate_end"), count("candidate_start"));
    for start in events.iter().filter(|e| e["phase"] == "candidate_start") {
        uuid::Uuid::parse_str(start["candidate_id"].as_str().unwrap())?;
        let ends: Vec<_> = events
            .iter()
            .filter(|e| e["phase"] == "candidate_end" && e["candidate_id"] == start["candidate_id"])
            .collect();
        assert_eq!(ends.len(), 1);
        assert!(ends[0]["stop_reason"].is_string());
        assert!(ends[0]["remaining_ms"].is_u64());
    }
    assert!(
        !events.iter().any(|data| data["phase"] == "search_error"),
        "{events:?}"
    );
    assert!(agent.backend.0.lock().unwrap().is_empty(), "{events:?}");
    assert_eq!(result.status, crate::agent::Status::Complete);
    assert_eq!(result.text, winner);
    assert_eq!(workspace.answer.into_inner().unwrap(), winner);
    assert_eq!(
        session.snapshot().history.messages.last().unwrap()["content"],
        winner
    );
    Ok((workspace.restores.into_inner().unwrap(), events))
}

#[tokio::test]
async fn a_spent_validation_budget_never_opens_a_candidate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("spent".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let mut agent = Agent::new(Script(Mutex::default(), Mutex::default()));
    agent.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(120));
    let workspace = Workspace::default();
    let mut events = vec![];
    let result = SearchOrchestrator::new(&agent)
        .solve(
            &session,
            &workspace,
            Some("solve".into()),
            &CancellationToken::new(),
            &mut |event| events.push(event.data),
        )
        .await?;
    assert_eq!(result.status, crate::agent::Status::Partial);
    assert_eq!(result.stop_reason, "freeze");
    assert_eq!(events[0]["stop_reason"], "freeze");
    assert!(events[0]["remaining_ms"].as_u64().unwrap() > 0);
    assert!(workspace.restores.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_probe_alone_cannot_authorize_an_alternative() -> Result<()> {
    let mut property: Value = serde_json::from_str(&suite("shared"))?;
    property["checks"][0]["kind"] = json!("property");
    for checks in [
        suite("shared").replace("HardInvariant", "GeneralizationProbe"),
        property.to_string(),
    ] {
        let (published, events) = solve(1200, vec![checks], "primary").await?;
        assert_eq!(published, ["primary"]);
        assert!(
            events
                .iter()
                .any(|e| e["phase"] == "gate" && e["verdict"]["checks"][0]["code"] == 42)
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e["phase"].as_str(), Some("plan" | "rewind" | "distinguish")))
        );
        assert!(
            events
                .iter()
                .any(|e| e["phase"] == "search_end" && e["stop_reason"] == "advisory_only")
        );
    }
    Ok(())
}

fn probe_with_required_example() -> String {
    json!({"checks":[
        {"id":"given","tier":"HardInvariant","kind":"example","basis":"produce → answer","artifact":"answer","command":"given"},
        {"id":"shared","tier":"GeneralizationProbe","kind":"property","basis":"produce answer","artifact":"answer","command":"shared"}
    ]}).to_string()
}

#[tokio::test]
async fn a_shared_probe_disagreement_cannot_displace_the_primary() -> Result<()> {
    let (restores, events) = solve(
        1200,
        vec![
            probe_with_required_example(),
            json!([{"family_id":"other","directive":"try another method","warm":false}])
                .to_string(),
            "submit branch".into(),
            "branch".into(),
            suite("distinguish"),
        ],
        "primary",
    )
    .await?;
    assert!(events.iter().all(|data| data["phase"] != "demote"));
    assert!(
        events
            .iter()
            .any(|e| e["phase"] == "rewind" && e["warm"] == true && e["mode"] == "Deeper")
    );
    for (family, score) in [("primary", 1.0), ("other", 0.0)] {
        assert!(events.iter().any(|data| data["phase"] == "rank"
            && data["family"] == family
            && data["distinction"] == score));
    }
    assert_eq!(restores, ["primary"]);
    Ok(())
}

#[tokio::test]
async fn an_inconclusive_contrast_neither_ranks_nor_rejects_candidates() -> Result<()> {
    let (_, events) = solve(
        1200,
        vec![
            probe_with_required_example(),
            json!([{"family_id":"other","directive":"try another method"}]).to_string(),
            "submit branch".into(),
            "branch".into(),
            suite("timeout"),
            json!({"checks":[]}).to_string(),
        ],
        "primary",
    )
    .await?;
    let ranks: Vec<_> = events.iter().filter(|e| e["phase"] == "rank").collect();
    assert_eq!(ranks.len(), 2);
    assert!(
        ranks
            .iter()
            .all(|e| e["comparable"] == false && e["distinction"] == 0.0)
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e["phase"] == "repair_checks")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn agreement_between_failed_candidates_cannot_override_a_cited_example() -> Result<()> {
    use super::{Candidate, gate};
    use crate::agent::{Outcome, Status};
    let workspace = Workspace::default();
    let root = tempfile::tempdir()?;
    let base = workspace.checkpoint().await?;
    let mut checks: gate::FalsifierSuite = serde_json::from_str(&suite("shared"))?;
    checks.checks[0].quoted = Some("produce → answer".into());
    checks.controls(&workspace, &base).await?;
    let mut candidates = vec![];
    for name in ["first", "second"] {
        let session_id = SessionId(name.into());
        let history = History::new(session_id.clone(), "salt".into(), vec![]);
        let outcome = Outcome {
            stop_reason: "fixture",
            session_id,
            status: Status::Complete,
            version: history.version,
            text: name.into(),
        };
        *workspace.answer.lock().unwrap() = name.into();
        let mut candidate = Candidate::new(
            &workspace,
            &base,
            Session::new(history, root.path())?.snapshot(),
            outcome,
            "same".into(),
        )
        .await?;
        candidate.gate = gate::verify(&workspace, &mut candidate, &checks, 1).await?;
        assert_eq!(candidate.gate.hard_failures().count(), 1);
        candidates.push(candidate);
    }
    assert!(!candidates[1].gate.preserves(&candidates[0].gate));
    candidates[1].family = "different".into();
    assert!(!candidates[1].gate.preserves(&candidates[0].gate));
    candidates[1].gate.checks[0].code = 0;
    assert!(candidates[1].gate.preserves(&candidates[0].gate));
    candidates[1].gate.checks[0].tier = gate::CheckTier::GeneralizationProbe;
    assert!(!candidates[1].gate.preserves(&candidates[0].gate));
    Ok(())
}

#[tokio::test]
async fn checker_errors_are_neither_rejections_nor_passes() -> Result<()> {
    use super::{Candidate, gate};
    use crate::agent::{Outcome, Status};
    let workspace = Workspace::default();
    let root = tempfile::tempdir()?;
    let base = workspace.checkpoint().await?;
    let session_id = SessionId("checker".into());
    let history = History::new(session_id.clone(), "salt".into(), vec![]);
    let outcome = Outcome {
        stop_reason: "fixture",
        session_id,
        status: Status::Complete,
        version: history.version,
        text: "done".into(),
    };
    let mut c = Candidate::new(
        &workspace,
        &base,
        Session::new(history, root.path())?.snapshot(),
        outcome,
        "primary".into(),
    )
    .await?;
    for command in ["timeout", "bad-checker"] {
        let checks = serde_json::from_str(&suite(command))?;
        c.gate = gate::verify(&workspace, &mut c, &checks, 1).await?;
        assert!(!c.passed());
        assert!(!c.gate.conclusive());
        assert_eq!(c.gate.hard_failures().count(), 0);
        let record = c.snapshot.memory.read(c.gate.checks[0].segment, 0)?;
        assert!(record.contains(command));
    }
    Ok(())
}

#[test]
fn unsupported_assumptions_are_only_probes() -> Result<()> {
    use super::gate::{CheckTier, FalsifierSuite};
    let root = tempfile::tempdir()?;
    let history = History::new(
        SessionId("blind".into()),
        "salt".into(),
        vec![json!({"role":"user","content":"produce answer"})],
    );
    let snapshot = Session::new(history, root.path())?.snapshot();
    for (basis, hard) in [
        ("produce answer", true),
        ("calc:mean=sum/n", false),
        ("calc:", false),
        ("calc:result must be positive", false),
        ("verbatim requirement:", false),
        ("verbatim requirement: assumptions only", false),
        ("verbatim requirement: assume; calc:mean=sum/n", false),
        ("verbatim requirement: assume; calc:positive", false),
        (
            "verbatim requirement: produce answer; unsupported guess",
            false,
        ),
        ("result must be positive", false),
        ("", false),
    ] {
        let mut checks: FalsifierSuite = serde_json::from_str(&suite("probe"))?;
        checks.checks[0].basis = basis.into();
        checks.validate(&snapshot.history)?;
        assert_eq!(checks.checks[0].tier == CheckTier::HardInvariant, hard);
    }
    for (calculation, hard) in [
        ("mean=sum/n", false),
        ("x=2, y=3 => x+y=5", false),
        ("positivity is assumed", false),
        ("=>", false),
    ] {
        let mut checks: FalsifierSuite = serde_json::from_str(&suite("probe"))?;
        checks.checks[0].basis.clear();
        checks.checks[0].calculation = calculation.into();
        checks.validate(&snapshot.history)?;
        assert_eq!(checks.checks[0].tier == CheckTier::HardInvariant, hard);
    }
    Ok(())
}

#[tokio::test]
async fn repairs_checker_once_from_public_diagnostics() -> Result<()> {
    let broken = suite("bad-checker");
    let corrected = broken.replace("\"command\":\"bad-checker\"", "\"command\":\"distinguish\"");
    let (_, events) = solve(1200, vec![broken, corrected], "primary").await?;
    assert_eq!(
        events
            .iter()
            .filter(|e| e["phase"] == "repair_checks")
            .count(),
        1
    );
    let checks: Vec<_> = events
        .iter()
        .filter(|e| e["phase"] == "gate")
        .map(|e| &e["verdict"]["checks"][0])
        .collect();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["inconclusive"], true);
    assert_eq!(checks[1]["inconclusive"], false);
    assert_ne!(checks[0]["segment"], checks[1]["segment"]);
    assert!(!events.iter().any(|e| e["phase"] == "rewind"));
    Ok(())
}

#[tokio::test]
async fn repeated_checker_error_stops_without_rewriting_a_complete_submission() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let steps = VecDeque::from([
        "submit primary".into(),
        "primary".into(),
        suite("timeout"),
        suite("timeout"),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let workspace = Workspace::default();
    let mut events = vec![];
    let outcome = SearchOrchestrator::new(&agent)
        .solve(
            &session,
            &workspace,
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    assert_eq!(outcome.status, crate::agent::Status::Partial);
    assert_eq!(workspace.answer.into_inner().unwrap(), "primary");
    assert_eq!(agent.backend.1.lock().unwrap().len(), 4);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["phase"] == "repair_checks")
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|e| e["phase"] == "rewind" || e["phase"] == "search_error")
    );
    Ok(())
}

#[tokio::test]
async fn restores_partial_outputs_instead_of_the_smallest_empty_branch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let mut checks: Value = serde_json::from_str(&suite("distinguish"))?;
    checks["outputs"] = json!(["answer", "receipt.csv"]);
    let steps = VecDeque::from([
        "submit primary".into(),
        checks.to_string(),
        json!([{"family_id":"continue","directive":"finish outputs"},{"family_id":"empty","directive":"try again"}]).to_string(),
        "inspect 1".into(),
        "inspect 1".into(),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.primary_max_turns = 1;
    solver.config.branch_max_turns = 1;
    let mut events = vec![];
    let workspace = Workspace::default();
    let result = solver
        .solve(
            &session,
            &workspace,
            Some("produce answer and receipt.csv".into()),
            &CancellationToken::new(),
            &mut |event| events.push(event.data),
        )
        .await?;
    assert_eq!(result.status, crate::agent::Status::Partial);
    assert!(result.text.contains("receipt.csv"));
    let gates: Vec<_> = events.iter().filter(|e| e["phase"] == "gate").collect();
    let modes: Vec<_> = events
        .iter()
        .filter(|e| e["phase"] == "rewind")
        .map(|e| (&e["mode"], &e["warm"]))
        .collect();
    assert_eq!(
        modes,
        [
            (&json!("Continue"), &json!(true)),
            (&json!("Wider"), &json!(false))
        ]
    );
    assert_eq!(gates.len(), 3);
    assert_eq!(
        gates[0]["verdict"]["outputs"],
        json!({"answer":true,"receipt.csv":false})
    );
    assert_eq!(
        gates[2]["verdict"]["outputs"],
        json!({"answer":false,"receipt.csv":false})
    );
    assert_eq!(gates[2]["verdict"]["complexity"], 0);
    assert_eq!(workspace.answer.into_inner().unwrap(), "primary");
    Ok(())
}

#[tokio::test]
async fn replay_records_contain_only_checks_and_results_and_bypass_ui_events() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let mut repaired: Value = serde_json::from_str(&suite("bad-checker"))?;
    repaired["checks"][0]["command"] = json!("distinguish");
    let steps = VecDeque::from([
        "private strategy".into(),
        "submit primary".into(),
        "primary".into(),
        suite("bad-checker"),
        repaired.to_string(),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let evidence = Mutex::new(Vec::<Value>::new());
    let record = |data| evidence.lock().unwrap().push(data);
    let mut solver = SearchOrchestrator::new(&agent);
    assert!(solver.evidence.is_none());
    solver.evidence = Some(&record);
    solver.attempts = Some(std::sync::Arc::new(|_| {}));
    let mut events = vec![];
    solver
        .solve(
            &session,
            &Workspace::default(),
            Some("produce answer".into()),
            &CancellationToken::new(),
            &mut |e| events.push(e.data),
        )
        .await?;
    let rows = evidence.into_inner().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["phase"], "blind");
    assert_eq!(rows[0]["results"][0]["code"], 42);
    assert_eq!(rows[1]["phase"], "repair");
    assert!(rows[0]["candidate_id"].is_string());
    assert_eq!(rows[1]["candidate_id"], rows[0]["candidate_id"]);
    assert_eq!(rows[1]["results"][0]["code"], 0);
    assert_eq!(rows[1]["suite"]["checks"], repaired["checks"]);
    let replay: super::FalsifierSuite = serde_json::from_value(rows[1]["suite"].clone())?;
    assert_eq!(replay.checks[0].command, "distinguish");
    let archive = serde_json::to_string(&rows)?;
    for private in [
        "private strategy",
        "private plan",
        "submit primary",
        "candidate-only log",
        "public parse error",
        "reasoning_content",
    ] {
        assert!(!archive.contains(private));
    }
    assert!(!serde_json::to_string(&events)?.contains("distinguish"));
    Ok(())
}

#[tokio::test]
async fn matching_public_quotes_skip_unnecessary_checker_repair() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let request = "日(dom)と曜日(dow)が**両方とも `*` でない**場合、どちらか一方が一致すれば一致(OR)。dom → OR。\n4 年以内に一致しない場合（例: 2月30日）は `ValueError`。2月30日 → ValueError。";
    let mut checks = vec![];
    for (id, basis) in [
        (
            "first",
            "verbatim requirement: 日(dom)と曜日(dow)が両方とも*でない場合、どちらか一方が一致すれば一致(OR)。dom → OR",
        ),
        (
            "second",
            "verbatim requirement: 4年以内に一致しない場合（例: 2月30日）はValueError。2月30日 → ValueError",
        ),
        (
            "summary",
            "verbatim requirement: afterより厳密に後、秒・マイクロ秒は0に切り捨てて次の分以降、afterのtzinfoは保持、*/step",
        ),
    ] {
        let mut check = serde_json::from_str::<Value>(&suite("distinguish"))?["checks"][0].clone();
        check["id"] = json!(id);
        if id == "first" {
            check["command"] = json!("OR");
        }
        if id == "second" {
            check["command"] = json!("ValueError");
        }
        check["basis"] = json!(basis);
        checks.push(check);
    }
    let steps = VecDeque::from([
        "submit primary".into(),
        "primary".into(),
        json!({"checks":checks}).to_string(),
    ]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let mut events = vec![];
    let result = SearchOrchestrator::new(&agent)
        .solve(
            &session,
            &Workspace::default(),
            Some(request.into()),
            &CancellationToken::new(),
            &mut |event| events.push(event.data),
        )
        .await?;
    assert_eq!(result.status, crate::agent::Status::Complete);
    assert_eq!(agent.backend.1.lock().unwrap().len(), 3);
    assert!(!events.iter().any(|e| e["phase"] == "repair_checks"));
    let verdict = &events.iter().find(|e| e["phase"] == "gate").unwrap()["verdict"];
    assert_eq!(verdict["checks"][0]["tier"], "HardInvariant");
    assert_eq!(verdict["checks"][1]["tier"], "HardInvariant");
    assert_eq!(verdict["checks"][2]["tier"], "GeneralizationProbe");
    Ok(())
}

#[test]
fn references_resolve_only_to_real_nonempty_request_lines() -> Result<()> {
    use super::gate::{CheckTier, FalsifierSuite};
    let root = tempfile::tempdir()?;
    let text = "Public task\n  \n- Return **valid** answers.";
    let mut h = History::new(
        SessionId("trial".into()),
        "salt".into(),
        vec![json!({"role":"user","content":text})],
    );
    h.set_roles(super::ROLES);
    let request = h.request(&[], false);
    assert_eq!(
        request["messages"][1]["content"],
        "[L1] Public task\n  \n[L3] - Return **valid** answers."
    );
    assert_eq!(h.messages[1]["content"], text);
    let snapshot = Session::new(h, root.path())?.snapshot();
    for line in [0, 2, 3, 4] {
        let mut checks: FalsifierSuite = serde_json::from_str(&suite("test"))?;
        let c = &mut checks.checks[0];
        c.line = Some(line);
        c.basis.clear();
        checks.validate(&snapshot.history)?;
        assert_eq!(checks.checks[0].tier == CheckTier::HardInvariant, line == 3);
        if line == 3 {
            assert_eq!(checks.checks[0].basis, "- Return **valid** answers.");
        }
    }
    Ok(())
}

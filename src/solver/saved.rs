use super::*;
use crate::{agent::History, harbor_bridge::HarborBridgeExecutor, splash::Splash};
use std::{env, fs};

fn evidence(suite: &FalsifierSuite) -> Value {
    let mut record = json!(suite);
    for (i, check) in suite.checks.iter().enumerate() {
        if let Some(control) = &check.control {
            let row = &mut record["checks"][i];
            row["public_run"] = json!(control.diagnostic);
            row["reference_expected"] = json!(control.expected);
            row["reference_error"] = json!(control.reference_error);
        }
    }
    record
}

#[tokio::test]
#[ignore = "bench/tbench41/replay_afbr.py requires Docker and isolated Splash"]
async fn replay() -> Result<()> {
    let token = env::var("REPLAY_TOKEN")?;
    let salt = blake3::hash(token.as_bytes()).to_hex().to_string();
    let workspace = HarborBridgeExecutor::new(env::var("REPLAY_PORT")?.parse()?, token)?;
    let base = workspace.checkpoint().await?;
    let private = tempfile::tempdir()?;
    let mut history = History::new(
        SessionId("trial".into()),
        salt,
        crate::harbor::messages(
            "/app",
            &fs::read_to_string(env::var("REPLAY_INSTRUCTION")?)?,
            &env::var("REPLAY_CAPABILITIES").unwrap_or_default(),
            30,
        ),
    );
    history.set_roles(ROLES);
    let snapshot = Session::new(history, private.path())?.snapshot();
    let agent = Agent::new(Splash::new(env::var("SORYU_SPLASH_SOCKET")?));
    let mut tools = tools::definitions();
    tools.extend(vcm::definitions());
    // Measure only the initial V0 fork. No solution history is replayed.
    let mut body = snapshot.history.request(&tools, false);
    body["max_tokens"] = json!(32);
    body["thinking_token_budget"] = json!(16);
    let n = agent.backend.count(&body).await?;
    let warm = agent
        .backend
        .json("/v1/chat/completions", Some(&body))
        .await?;
    ensure!(
        n > 0
            && warm["usage"]["prompt_tokens"] == n
            && warm["usage"]["prompt_tokens_details"]["cached_tokens"] == 0,
        "expected a cold V0"
    );
    let solver = SearchOrchestrator::new(&agent);
    let mut usage = vec![];
    let output = env::var("REPLAY_OUTPUT")?;
    let suite = solver
        .falsify(
            &snapshot,
            &workspace,
            &base,
            &CancellationToken::new(),
            &mut |event| match event.kind {
                "solver" => usage.push(event.data),
                "usage" | "tool_end" => usage.push(json!({
                    "phase":event.kind,"turn":event.turn.turn_id,"data":event.data
                })),
                _ => {}
            },
        )
        .await;
    let mut suite = match suite {
        Ok(suite) => suite,
        Err(error) => {
            let row = json!({"v0_tokens":n,"events":usage,"error":error.to_string()});
            fs::write(output, serde_json::to_vec_pretty(&row)?)?;
            return Err(error);
        }
    };
    let content = fs::read_to_string(env::var("REPLAY_FILE")?)?;
    let result = workspace
        .execute(
            "write",
            &json!({"path":env::var("REPLAY_DEST")?,"content":content}),
        )
        .await?;
    ensure!(result.code == 0, "{}", result.content());
    let outcome = Outcome {
        stop_reason: "fixture",
        session_id: snapshot.history.id.clone(),
        version: snapshot.history.version,
        status: Status::Complete,
        text: String::new(),
    };
    let mut candidate =
        Candidate::new(&workspace, &base, snapshot.clone(), outcome, "saved".into()).await?;
    let mut turn = TurnEnvelope::new(
        snapshot.history.id.clone(),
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
    let original = evidence(&suite);
    let repair = search
        .verify_primary(&mut candidate, &mut suite, &mut |event| {
            if event.kind == "solver" {
                usage.push(event.data)
            }
        })
        .await;
    let row = json!({
        "v0_tokens": n,
        "events": usage,
        "repair_error":repair.err().map(|e|e.to_string()),
        "original": original,
        "suite": evidence(&suite),
        "verdict": candidate.gate,
        "rejected": candidate.gate.hard_failures().next().is_some(),
        "conclusive": candidate.gate.conclusive(),
    });
    fs::write(output, serde_json::to_vec_pretty(&row)?)?;
    Ok(())
}

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use soryu::{
    sandbox::LocalSandboxExecutor,
    skills::{Catalog, initial_messages},
    splash::{InferenceBackend, Splash},
    tools::definitions,
    types::{HistoryVersion, SessionId, TurnEnvelope},
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let global = Catalog::global()?;
    let count = global.0.values().filter(|s| !s.manual).count();
    eprintln!("{} skills, {} automatic", global.0.len(), count);
    let mut args = std::env::args().skip(1);
    let exe = args.next().context("worker required")?;
    let paths = args.collect::<Vec<_>>();
    ensure!(
        paths.len() == 2 && paths[0] != paths[1],
        "two different worktrees required"
    );
    let server = Splash::new(std::env::var("SORYU_SPLASH_SOCKET")?);
    let mut expected = None;
    let salt = std::env::var("SORYU_PROBE_SCOPE")?;
    for (i, path) in paths.iter().enumerate() {
        let local = LocalSandboxExecutor::new(Path::new(path), Path::new(&exe), &global, true)?;
        let project = local.catalog().await?;
        let expanded = local
            .prompt(&global, &project, "/skill:poteto-mode example")
            .await?;
        ensure!(
            expanded.starts_with("You are working for the operator.")
                && expanded.contains("SKILL.md"),
            "worker preamble missing"
        );
        let messages = initial_messages(&global, &project, local.work(), "Reply only with OK.");
        let req = json!({"model":"glimmer_1_5","messages":messages,"tools":definitions(),"max_tokens":256,"reasoning_effort":"high","temperature":0,"cache_salt":salt});
        let rendered = server.json("/apply-template", Some(&req)).await?;
        let head = rendered["prompt"]
            .as_str()
            .and_then(|s| s.split_once("<|start|>user<|message|>"))
            .context("missing user boundary")?
            .0;
        let ids = server
            .json("/tokenize", Some(&json!({"content":head})))
            .await?;
        let n = ids["tokens"].as_array().context("no tokens")?.len();
        ensure!(
            n > 0 && expected.as_ref().is_none_or(|v: &Value| v == &ids),
            "head differs"
        );
        expected = Some(ids);
        let mut turn =
            TurnEnvelope::new(SessionId(i.to_string()), HistoryVersion(0), 1, salt.clone());
        let r = server
            .infer(req, &mut turn, &CancellationToken::new(), &mut |_| {})
            .await?;
        let cached = r.usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .context("no hits")?;
        // Why: Instead of counting a shared worktree path as head tokens, intersect hits with the rendered head.
        let rate = cached.min(n as u64) as f64 / n as f64;
        let ms = r.timings["prompt_ms"].as_f64().context("no timing")?;
        println!(
            "{}",
            json!({"tree":i,"skills":global.0.len(),"advertised":count,"project":project.0.len(),"head":n,"cached":cached,"share":rate,"prompt_ms":ms,"tokens":r.usage["prompt_tokens"],"finish":r.finish_reason})
        );
        ensure!(
            r.finish_reason == "stop"
                && r.message["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("OK")),
            "invalid answer"
        );
        if i == 0 {
            ensure!(cached == 0, "cold trial reused cache")
        } else {
            ensure!(rate >= 0.98 && ms <= 250., "head gate failed")
        }
    }
    Ok(())
}

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use soryu::{
    sandbox::LocalSandboxExecutor,
    skills::{Catalog, initial_messages},
    splash::{InferenceBackend, Splash},
    tools::{ToolExecutor, definitions},
    types::{HistoryVersion, SessionId, TurnEnvelope},
};
use std::{env, path::Path};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<()> {
    let global = Catalog::global()?;
    let work = env::current_dir()?;
    let exec = LocalSandboxExecutor::new(&work, Path::new("target/release/soryu"), &global, true)?;
    let server = Splash::new(env::var("SORYU_SPLASH_SOCKET")?);
    let scope = env::var("SORYU_PROBE_SCOPE")?;
    let token = CancellationToken::new();
    let mut obs = |_| {};
    for run in 0..5 {
        for fork in [false, true] {
            for keep in [run % 2 == 0, run % 2 != 0] {
                let prompt = if fork {
                    "Explain in three sentences how to test a Rust iterator that can return an empty result. Do not use tools."
                } else {
                    "Use the read tool once with path Cargo.toml. Do not call bash. Then give the package name."
                };
                let mut t = TurnEnvelope::new(
                    SessionId("parent".into()),
                    HistoryVersion(0),
                    1,
                    format!("{scope}-{run}-{fork}-{keep}"),
                );
                let mut messages = initial_messages(&global, &Catalog::default(), &work, prompt);
                let request = |m: &[Value]| json!({"messages":m,"tools":definitions(),"reasoning_effort":"high","max_tokens":2048});
                let r = server
                    .infer(request(&messages), &mut t, &token, &mut obs)
                    .await?;
                ensure!(
                    r.usage["prompt_tokens_details"]["cached_tokens"] == 0,
                    "not cold"
                );
                let reasoning = r.usage["completion_tokens_details"]["reasoning_tokens"]
                    .as_u64()
                    .context("missing reasoning")?;
                let mut message = r.message;
                if !keep {
                    message.as_object_mut().unwrap().remove("reasoning_content");
                }
                messages.push(message);
                if fork {
                    ensure!(r.finish_reason == "stop", "expected stop");
                    messages.push(json!({"role":"user","content":"Conclude in five words."}));
                    t = t.child(SessionId("child".into()));
                } else {
                    ensure!(
                        r.calls.len() == 1 && r.calls[0].name == "read",
                        "unexpected tool"
                    );
                    let call = &r.calls[0];
                    let result = exec.execute(&call.name, &call.arguments).await?;
                    ensure!(result.code == 0, "read failed");
                    messages.push(json!({"role":"tool","tool_call_id":call.id,"name":call.name,"content":result.stdout}));
                }
                t.turn_id += 1;
                let next = server
                    .infer(request(&messages), &mut t, &token, &mut obs)
                    .await?;
                ensure!(next.finish_reason == "stop", "incomplete reply");
                println!(
                    "{}",
                    json!({"run":run,"fork":fork,"keep":keep,"reasoning":reasoning,"prompt":next.usage["prompt_tokens"],"cached":next.usage["prompt_tokens_details"]["cached_tokens"],"prompt_ms":next.timings["prompt_ms"]})
                );
            }
        }
    }
    Ok(())
}

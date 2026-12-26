use anyhow::Result;
use serde_json::{Value, json};
use soryu::{
    splash::{InferenceBackend, Splash},
    types::{HistoryVersion, SessionId, TurnEnvelope},
};
use std::{
    io::{self, BufRead},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let backend = Splash::new(std::env::var("SORYU_SPLASH_SOCKET")?);
    for line in io::stdin().lock().lines() {
        let body: Value = serde_json::from_str(&line?)?;
        let mut turn = TurnEnvelope::new(
            SessionId("probe".into()),
            HistoryVersion(0),
            1,
            body["cache_salt"].as_str().unwrap_or_default().into(),
        );
        let start = Instant::now();
        let mut guards = Vec::new();
        let mut first_after_retry = None;
        let mut retry_accepted = None;
        let reply = backend
            .infer(body, &mut turn, &CancellationToken::new(), &mut |e| {
                let ms = start.elapsed().as_secs_f64() * 1000.;
                if e.kind == "guard" {
                    guards.push(json!({"ms":ms,"event":e.data}));
                }
                if e.kind == "retry_accepted" {
                    retry_accepted = Some(ms);
                }
                if e.kind == "text" && e.turn.attempt_id > 0 {
                    first_after_retry.get_or_insert(ms);
                }
            })
            .await?;
        let seconds = start.elapsed().as_secs_f64();
        println!(
            "{}",
            json!({"choices":[{"message":reply.message,"finish_reason":reply.finish_reason}],
            "usage":reply.usage,"timings":reply.timings,"metrics":reply.metrics,
            "seconds":seconds,"guards":guards,"retry_text_ms":first_after_retry,"retry_accepted_ms":retry_accepted})
        );
    }
    Ok(())
}

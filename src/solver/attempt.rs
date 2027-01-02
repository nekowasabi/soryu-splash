use super::*;
use std::sync::Arc;

pub(crate) type Recorder = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Disposition {
    Interrupted,
    Unverified,
    Evaluated,
    Selected,
}

pub(super) struct Attempt {
    pub id: String,
    pub disposition: Disposition,
    pub stop_reason: &'static str,
    pub checkpoint: Option<WsCheckpointId>,
    record: Recorder,
    started: Instant,
    wall: Option<Instant>,
    elapsed_ms: Option<u128>,
}

impl Attempt {
    pub fn start(
        record: Option<&Recorder>,
        parent: Option<&Candidate>,
        family: &str,
        mode: &str,
        episode: Episode,
        budget: &Budget,
    ) -> Option<Self> {
        let record = record?.clone();
        let id = uuid::Uuid::new_v4().to_string();
        let started = Instant::now();
        record(json!({
            "phase":"candidate_start","candidate_id":id,
            "parent_id":parent.and_then(Candidate::attempt_id),
            "family":family,"mode":mode,"max_turns":episode.max_turns,
            "remaining_ms":episode.deadline.map(|t|t.saturating_duration_since(started).as_millis()),
            "remaining_turns":budget.remaining(),
            "thinking_token_budget":episode.thinking_token_budget,
            "max_tokens":episode.max_tokens,
        }));
        Some(Self {
            id,
            record,
            started,
            wall: budget.wall,
            elapsed_ms: None,
            checkpoint: None,
            stop_reason: "interrupted",
            disposition: Disposition::Interrupted,
        })
    }

    pub async fn generated<W: TransactionalWorkspace>(
        attempt: &mut Option<Self>,
        workspace: Option<&W>,
        result: Result<Outcome>,
        cancel: &CancellationToken,
    ) -> Result<Outcome> {
        if let Some(a) = attempt {
            a.elapsed_ms = Some(a.started.elapsed().as_millis());
            a.disposition = Disposition::Unverified;
            a.stop_reason = match &result {
                Ok(outcome) => outcome.stop_reason,
                Err(_) if cancel.is_cancelled() => "cancelled",
                Err(_) => "generation_error",
            };
            if result.is_err()
                && let Some(workspace) = workspace
            {
                // Why: A missing checkpoint invalidates replay, but must not replace the generation error.
                a.checkpoint = workspace.checkpoint().await.ok();
            }
        }
        result
    }

    pub fn selected(mut self) -> String {
        self.disposition = Disposition::Selected;
        self.id.clone()
    }
}

// Why: Freeze and speculative cancellation drop futures without returning a result.
impl Drop for Attempt {
    fn drop(&mut self) {
        (self.record)(json!({
            "phase":"candidate_end","candidate_id":self.id,
            "remaining_ms":self.wall.map(|end|end.saturating_duration_since(Instant::now()).as_millis()),
            "checkpoint":self.checkpoint,"stop_reason":self.stop_reason,
            "elapsed_ms":self.elapsed_ms.unwrap_or_else(|| self.started.elapsed().as_millis()),
            "disposition":self.disposition,
        }));
    }
}

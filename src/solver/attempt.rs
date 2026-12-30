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
}

impl Attempt {
    pub fn start(
        record: Option<&Recorder>,
        parent: Option<&Candidate>,
        family: &str,
        mode: &str,
        episode: Episode,
    ) -> Option<Self> {
        let record = record?.clone();
        let id = uuid::Uuid::new_v4().to_string();
        record(json!({
            "phase":"candidate_start","candidate_id":id,
            "parent_id":parent.and_then(Candidate::attempt_id),
            "family":family,"mode":mode,"max_turns":episode.max_turns,
            "remaining_ms":episode.deadline.map(|t|t.saturating_duration_since(Instant::now()).as_millis()),
            "thinking_token_budget":episode.thinking_token_budget,
            "max_tokens":episode.max_tokens,
        }));
        Some(Self {
            id,
            record,
            checkpoint: None,
            stop_reason: "interrupted",
            disposition: Disposition::Interrupted,
        })
    }
}

// Why: Freeze and speculative cancellation drop futures without returning a result.
impl Drop for Attempt {
    fn drop(&mut self) {
        (self.record)(json!({
            "phase":"candidate_end","candidate_id":self.id,
            "checkpoint":self.checkpoint,"stop_reason":self.stop_reason,
            "disposition":self.disposition,
        }));
    }
}

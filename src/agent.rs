use crate::{
    action_guard::ActionLoopGuard,
    epistemic::{Decision, EvidenceLedger, Proposal, decide},
    ooda::{self, Step},
    scheduler::TurnScheduler,
    splash::{InferenceBackend, Observer, emit},
    stream_guard::ToolCall,
    tools::ToolExecutor,
    types::{Effort, HistoryVersion, Priority, Sampling, SessionId, TurnEnvelope},
    vcm::{self, HIGH_WATER, OUTPUT, VcmStore, WINDOW, WorkingMemory},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

mod adoption;
pub(crate) use adoption::PendingCommit;
mod budget;
pub(crate) use budget::{Budget, EpisodeExit, MAX_SEARCH_TURNS, Run, Stage};
mod inspections;
mod operations;
use inspections::{REPEAT_INSTRUCTION, compact_repeat};
pub(crate) use operations::workspace_digest;
// Why: Reserve headroom so a summary request can be appended to the counted body without overflowing the window.
const HANDOFF_HEADROOM: u32 = 4096;
const THINKING_BUDGET: u32 = 12288;
const SUMMARY_MAX_TOKENS: u32 = 2048;
const SUMMARY_THINKING_BUDGET: u32 = 1024;
pub(crate) const UNVERIFIED_PREFIX: &str = "【未検証】";
// Why: Prompt-heavy turns predict little, so rebuild early before the window fills.
const PROMPT_RATIO_TOKENS: u32 = 64_000;
const PROMPT_RATIO_SAMPLES: usize = 8;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningPolicy {
    Lean,
    #[default]
    KeepRecentReasoning,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct History {
    pub id: SessionId,
    pub salt: String,
    pub version: HistoryVersion,
    pub messages: Vec<Value>,
    pub effort: Effort,
    pub priority: Priority,
    pub reasoning: ReasoningPolicy,
    pub require_verification: bool,
    // Why: Saved sessions predate this field, so restore them with an empty sampling.
    #[serde(default)]
    pub sampling: Sampling,
    guard: ActionLoopGuard,
    todos: Value,
    pub(crate) turn: u64,
    // Why: Saved sessions predate this field, so restore them with an empty sample window.
    #[serde(default)]
    recent_timings: Vec<(u64, u64)>,
}
impl History {
    pub(crate) fn user_request(message: &Value) -> Option<&str> {
        if message["role"] != "user" || message["internal"] == true {
            return None;
        }
        message["original_request"]
            .as_str()
            .or_else(|| message["content"].as_str())
    }

    pub fn new(id: SessionId, salt: String, messages: Vec<Value>) -> Self {
        Self {
            id,
            salt,
            messages,
            version: HistoryVersion(0),
            effort: Effort::default(),
            priority: Priority::Normal,
            reasoning: ReasoningPolicy::default(),
            require_verification: true,
            sampling: Sampling::default(),
            guard: ActionLoopGuard::default(),
            todos: Value::Null,
            turn: 0,
            recent_timings: Vec::new(),
        }
    }
    pub(crate) fn set_roles(&mut self, roles: &str) {
        if let Some(task) = self
            .messages
            .iter_mut()
            .rev()
            .find(|m| m["role"] == "user" && m["internal"] != true)
        {
            task["numbered_task"] = json!(true);
        }
        if let Some(system) = self.messages.first_mut().filter(|m| m["role"] == "system") {
            let content = system["content"].as_str().unwrap_or_default();
            if !content.ends_with(roles) {
                system["content"] = json!(format!("{content}\n{roles}"));
            }
        } else {
            self.messages
                .insert(0, json!({"role":"system","content":roles}));
        }
    }
    pub(crate) fn requirement_line(&self, line: usize) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find(|m| m["numbered_task"] == true)?["content"]
            .as_str()?
            .lines()
            .nth(line.checked_sub(1)?)
            .filter(|s| !s.trim().is_empty())
    }

    pub(crate) fn input_messages(&self) -> Vec<Value> {
        // Why: Many short repeated messages make input counting slow, so aggregate only old identical repeats and keep recent ones intact.
        let mut messages = compact_repeat(&self.messages);
        for m in &mut messages {
            if let Some(obj) = m.as_object_mut() {
                // Why: Number the shared request only on the wire. Stored text remains the source for exact citations.
                if obj.remove("numbered_task") == Some(Value::Bool(true))
                    && let Some(text) = obj["content"].as_str()
                {
                    let numbered: String = text
                        .split_inclusive('\n')
                        .enumerate()
                        .map(|(i, line)| {
                            if line.trim().is_empty() {
                                line.to_owned()
                            } else {
                                format!("[L{}] {line}", i + 1)
                            }
                        })
                        .collect();
                    obj.insert("content".into(), Value::String(numbered));
                }
                obj.remove("internal");
                obj.remove("original_request");
                obj.remove("tool_notes");
                obj.remove("handoff_note");
            }
        }
        messages
    }

    pub(crate) fn request(&self, defs: &[Value], penalty: bool) -> Value {
        let messages = self.input_messages();
        let mut body = json!({"model":"glimmer_1_5","messages":messages,"tools":defs,"cache_salt":self.salt,
            "reasoning_effort":self.effort,"priority":self.priority,"max_tokens":OUTPUT,"thinking_token_budget":THINKING_BUDGET,"temperature":0});
        self.sampling.apply(&mut body);
        if penalty {
            body["repetition_penalty"] = json!(1.08)
        }
        body
    }
    pub(crate) fn retain_interventions(&mut self, turn: &TurnEnvelope) {
        for note in crate::splash::RETRIES.iter().take(turn.attempt_id as usize) {
            self.instruct(note);
        }
    }
    pub(crate) fn instruct(&mut self, text: &str) {
        self.messages
            .push(json!({"role":"user","content":text,"internal":true}))
    }
    pub(crate) fn append(&mut self, role: &str, text: String) {
        if role == "user" && self.repeats_inspection(&text) {
            self.instruct(REPEAT_INSTRUCTION);
        }
        self.messages.push(json!({"role":role,"content":text}));
    }
    fn record_timings(&mut self, timings: &Value) {
        // Why: Only numeric timings are comparable; a missing or non-numeric pair must not count as a sample.
        let (Some(prompt), Some(predicted)) = (
            timings["prompt_ms"].as_f64(),
            timings["predicted_ms"].as_f64(),
        ) else {
            return;
        };
        if prompt < 0.0 || predicted < 0.0 {
            return;
        }
        self.recent_timings.push((prompt as u64, predicted as u64));
        if self.recent_timings.len() > PROMPT_RATIO_SAMPLES {
            self.recent_timings
                .drain(0..self.recent_timings.len() - PROMPT_RATIO_SAMPLES);
        }
    }
    fn clear_timings(&mut self) {
        // Why: A rebuild resets the sample window so the next prefill does not fire again immediately.
        self.recent_timings.clear();
    }
    fn prompt_ratio_trigger(&self, tokens: u32) -> bool {
        if self.recent_timings.len() < PROMPT_RATIO_SAMPLES || tokens < PROMPT_RATIO_TOKENS {
            return false;
        }
        let (prompt, predicted) = self
            .recent_timings
            .iter()
            .fold((0u128, 0u128), |(p, d), (a, b)| {
                (p + u128::from(*a), d + u128::from(*b))
            });
        let total = prompt + predicted;
        // Why: Exactly 25% is not a trigger, and an empty total has no ratio.
        total != 0 && prompt * 4 > total
    }
    fn repeats_inspection(&self, text: &str) -> bool {
        let mut inspected = false;
        for (i, m) in self.messages.iter().enumerate().rev() {
            match m["role"].as_str() {
                Some("tool") => {
                    if !matches!(m["name"].as_str(), Some("read" | "ls" | "glob" | "grep")) {
                        return false;
                    }
                    inspected = true;
                }
                Some("user") if m["internal"] != true => {
                    let old = m["content"].as_str().unwrap_or_default();
                    let prefix = old
                        .trim_end_matches('\n')
                        .strip_suffix(text.trim_end_matches('\n'));
                    // Why: The first request is prefixed with the working directory and project skills.
                    return inspected
                        && prefix.is_some_and(|p| p.is_empty() || (i == 1 && p.ends_with('\n')));
                }
                _ => {}
            }
        }
        false
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub history: History,
    pub memory: VcmStore,
    pub evidence: EvidenceLedger,
}
impl Snapshot {
    pub(crate) fn new(history: History, memory: VcmStore) -> Self {
        let mut evidence = EvidenceLedger::new(history.id.clone());
        if let Some(prompt) = history
            .messages
            .iter()
            .rev()
            .find(|m| m["role"] == "user" && m["internal"] != true)
            .and_then(|m| m["content"].as_str())
        {
            evidence.begin(history.version, prompt);
        }
        Self {
            history,
            memory,
            evidence,
        }
    }

    pub fn fork(&self, id: SessionId, version: HistoryVersion) -> Result<Self> {
        ensure!(self.history.version == version, "stale history version");
        let mut history = self.history.clone();
        history.id = id.clone();
        history.guard = ActionLoopGuard::default();
        // Why: A fork starts a fresh sample window so it does not inherit a pending early rebuild.
        history.clear_timings();
        Ok(Self {
            history,
            memory: self.memory.fork(id, version)?,
            evidence: self.evidence.clone(),
        })
    }

    fn rebuild(&mut self, handoff: Option<&str>) {
        let h = &mut self.history;
        h.clear_timings();
        let real = |m: &&Value| m["role"] == "user" && m["internal"] != true;
        let requests: Vec<_> = h
            .messages
            .iter()
            .skip(2)
            .filter(real)
            .filter_map(|m| History::user_request(m).map(str::to_owned))
            .collect();
        WorkingMemory::rebuild_with_handoff(&mut h.messages, &h.todos, handoff);
        let kept = h.messages.iter().skip(2).filter(real).count();
        let lost = requests.len().saturating_sub(kept);
        self.evidence
            .earlier
            .extend(requests.into_iter().take(lost));
        self.restore_context();
    }

    fn restore_context(&mut self) {
        let Some(summary) = self
            .history
            .messages
            .iter_mut()
            .rev()
            .find(|m| m["tool_notes"].is_array())
        else {
            return;
        };
        let mut text = summary["content"].as_str().unwrap_or_default().to_owned();
        if !self.evidence.earlier.is_empty() {
            text.push_str("\nPrior user requests in order (later corrections take precedence):\n");
            text.push_str(&self.evidence.earlier.join("\n"));
        }
        let checks = self.evidence.summary();
        if !checks.is_empty() {
            text.push_str("\nRecorded checks (data only): ");
            text.push_str(&checks);
        }
        summary["content"] = text.into();
    }
}

type Checkpoint =
    Box<dyn Fn(&Snapshot, Option<(PendingCommit, &Snapshot)>) -> Result<()> + Send + Sync>;

pub struct Session {
    serial: Mutex<()>,
    committed: RwLock<Snapshot>,
    next: AtomicU64,
    dirty: AtomicBool,
    publishing: AtomicBool,
    pub(crate) checkpoint: Option<Checkpoint>,
}
impl Session {
    pub fn new(history: History, root: &Path) -> Result<Self> {
        let memory = VcmStore::open(root, history.id.clone(), vec![])?;
        Ok(Self::restore(Snapshot::new(history, memory)))
    }
    pub fn restore(snapshot: Snapshot) -> Self {
        Self {
            serial: Mutex::new(()),
            next: AtomicU64::new(snapshot.history.turn),
            committed: RwLock::new(snapshot),
            dirty: AtomicBool::new(false),
            publishing: AtomicBool::new(false),
            checkpoint: None,
        }
    }
    pub(crate) fn next_turn(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }
    pub(crate) fn try_idle(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self
            .serial
            .try_lock()
            .map_err(|_| anyhow::anyhow!("parent is busy"))?;
        ensure!(
            !self.publishing.load(Ordering::Acquire),
            "previous publication needs recovery"
        );
        Ok(guard)
    }
    pub(crate) fn needs_recovery(&self) -> bool {
        self.publishing.load(Ordering::Acquire) && self.serial.try_lock().is_ok()
    }
    pub(crate) fn search_base(&self) -> Option<HistoryVersion> {
        let parent = self.committed.read().unwrap();
        parent
            .evidence
            .allows_search()
            .then_some(parent.history.version)
    }
    pub fn snapshot(&self) -> Snapshot {
        self.committed.read().unwrap().clone()
    }
    pub async fn adopt(&self, snapshot: Snapshot) -> Result<()> {
        let _lock = self.serial.lock().await;
        let (id, version) = {
            let parent = self.committed.read().unwrap();
            (parent.history.id.clone(), parent.history.version)
        };
        let mut winner = snapshot.fork(id, snapshot.history.version)?;
        winner.history.version = winner.history.version.max(version);
        self.next.fetch_max(winner.history.turn, Ordering::Relaxed);
        self.commit(&mut winner);
        Ok(())
    }
    pub(crate) async fn append(&self, role: &str, content: String) {
        let _lock = self.serial.lock().await;
        let mut s = self.snapshot();
        if role == "user" {
            s.history.instruct(&content);
        } else {
            s.history.append(role, content);
        }
        self.commit(&mut s);
    }
    pub(crate) async fn submit(
        &self,
        raw: &str,
        expanded: String,
        expected: Option<HistoryVersion>,
    ) -> Result<()> {
        let _lock = self.serial.lock().await;
        ensure!(
            !self.publishing.load(Ordering::Acquire),
            "previous publication needs recovery"
        );
        let mut s = self.snapshot();
        ensure!(
            expected.is_none_or(|v| v == s.history.version),
            "stale history version"
        );
        s.evidence
            .begin(HistoryVersion(s.history.version.0 + 1), raw);
        let original = (expanded != raw).then(|| Value::from(raw));
        s.history.append("user", expanded);
        if let Some(original) = original {
            s.history.messages.last_mut().unwrap()["original_request"] = original;
        }
        self.commit(&mut s);
        Ok(())
    }
    pub(crate) fn commit(&self, s: &mut Snapshot) {
        s.history.turn = self.next.load(Ordering::Relaxed);
        s.history.version.0 += 1;
        *self.committed.write().unwrap() = s.clone();
        self.dirty.store(true, Ordering::Relaxed);
    }
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed) || self.publishing.load(Ordering::Acquire)
    }
    pub(crate) fn mark_saved(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Complete,
    Partial,
    Blocked,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Outcome {
    #[serde(skip)]
    pub stop_reason: &'static str,
    pub session_id: SessionId,
    pub version: HistoryVersion,
    pub status: Status,
    pub text: String,
}
impl Snapshot {
    pub(crate) fn outcome(
        &self,
        status: Status,
        stop_reason: &'static str,
        text: impl Into<String>,
    ) -> Outcome {
        Outcome {
            stop_reason,
            session_id: self.history.id.clone(),
            version: self.history.version,
            status,
            text: text.into(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Episode {
    pub max_turns: usize,
    pub deadline: Option<tokio::time::Instant>,
    pub max_tokens: u32,
    pub thinking_token_budget: u32,
    pub shared_roles: Option<&'static str>,
    pub final_instruction: Option<&'static str>,
}

impl Default for Episode {
    fn default() -> Self {
        Self {
            max_turns: 256,
            deadline: None,
            max_tokens: OUTPUT,
            thinking_token_budget: THINKING_BUDGET,
            shared_roles: None,
            final_instruction: None,
        }
    }
}

fn may_mutate(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "write" | "edit" => true,
        "bash" if call.arguments["probe"] == true => false,
        "bash" => !crate::commands::read_only_inspection(
            call.arguments["command"]
                .as_str()
                .unwrap_or_default()
                .trim(),
        ),
        _ => false,
    }
}

pub struct Agent<B> {
    pub backend: B,
    pub scheduler: Arc<TurnScheduler>,
    pub max_turns: usize,
    pub deadline: Option<tokio::time::Instant>,
}

pub(crate) struct Prepared<'a> {
    pub body: Value,
    tokens: u32,
    context: Option<(&'a Snapshot, bool)>,
}

impl From<(Value, u32)> for Prepared<'_> {
    fn from((body, tokens): (Value, u32)) -> Self {
        Self {
            body,
            tokens,
            context: None,
        }
    }
}
impl<B: InferenceBackend> Agent<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            scheduler: Arc::new(TurnScheduler::default()),
            max_turns: Episode::default().max_turns,
            deadline: None,
        }
    }

    async fn count_with_cancel(&self, body: &Value, cancel: &CancellationToken) -> Result<u32> {
        Ok(tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            result = self.backend.count(body) => result?,
        })
    }

    async fn try_handoff(
        &self,
        h: &History,
        body: &Value,
        tokens: u32,
        cancel: &CancellationToken,
        turn: &TurnEnvelope,
    ) -> Result<(Option<String>, Value, Value, String, Value)> {
        let mut summary_body = body.clone();
        summary_body["messages"].as_array_mut().context("invalid summary body")?.push(json!({
            "role": "user",
            "content": "Summarize the current work as a handoff note for the next turn. Do not call any tools and do not answer the unfinished request. Write only these four items concisely: (1) confirmed facts and current work state; (2) changed files and their intent; (3) hypotheses tried and discarded and the reason for failure, so they are not retried; (4) tool result numbers (#N) to consult and the next step. If a previous handoff note exists, include any of its content that is still valid."
        }));
        summary_body["max_tokens"] = json!(SUMMARY_MAX_TOKENS);
        summary_body["thinking_token_budget"] = json!(SUMMARY_THINKING_BUDGET);
        let mut summary_turn =
            TurnEnvelope::new(h.id.clone(), h.version, turn.turn_id, h.salt.clone());
        let summary_result = self
            .infer_turn(
                cancel,
                h.priority,
                SUMMARY_MAX_TOKENS,
                &mut summary_turn,
                &mut |_| {},
                async move { Ok::<_, anyhow::Error>((summary_body, tokens)) },
            )
            .await;
        match summary_result {
            Ok(reply)
                if reply.finish_reason == "stop"
                    && reply.calls.is_empty()
                    && reply.message["content"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()) =>
            {
                Ok((
                    Some(
                        reply.message["content"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    ),
                    reply.usage,
                    reply.timings,
                    "ok".to_owned(),
                    Value::Null,
                ))
            }
            Ok(reply) => Ok((
                None,
                reply.usage,
                reply.timings,
                reply.finish_reason.clone(),
                Value::Null,
            )),
            Err(e) if cancel.is_cancelled() => Err(e),
            Err(e) => Ok((
                None,
                Value::Null,
                Value::Null,
                "error".to_owned(),
                json!(e.to_string()),
            )),
        }
    }

    pub(crate) async fn prepare<'s>(
        &self,
        s: &'s mut Snapshot,
        defs: &[Value],
        progress: &Progress,
        cancel: &CancellationToken,
        turn: &mut TurnEnvelope,
        observer: &mut Observer<'_>,
    ) -> Result<Prepared<'s>> {
        let request = |h: &History| {
            let mut body = h.request(defs, progress.penalty);
            body["max_tokens"] = json!(progress.episode.max_tokens);
            body["thinking_token_budget"] = json!(progress.episode.thinking_token_budget);
            body
        };
        let h = &s.history;
        let available = WINDOW - OUTPUT.max(progress.episode.max_tokens);
        let mut body = request(h);
        let mut tokens = self.count_with_cancel(&body, cancel).await?;
        // Why: High water takes priority over the early prompt-ratio trigger.
        let reason = if tokens >= HIGH_WATER {
            Some("high_water")
        } else if h.prompt_ratio_trigger(tokens) {
            Some("prompt_ratio")
        } else {
            None
        };
        if let Some(reason) = reason {
            if h.messages.len() > 2 {
                let (handoff, usage, timings, handoff_reason, error) =
                    if u64::from(tokens) + u64::from(HANDOFF_HEADROOM) <= u64::from(WINDOW) {
                        self.try_handoff(h, &body, tokens, cancel, turn).await?
                    } else {
                        (
                            None,
                            Value::Null,
                            Value::Null,
                            "window".to_owned(),
                            Value::Null,
                        )
                    };
                s.rebuild(handoff.as_deref());
                emit(
                    turn,
                    observer,
                    "memory_rebuild",
                    json!({"reason": reason, "handoff": handoff_reason, "usage": usage, "timings": timings, "error": error}),
                );
            }
            let h = &mut s.history;
            body = request(h);
            tokens = self.count_with_cancel(&body, cancel).await?;
            if tokens > available && h.messages.len() > 4 {
                let removed = h
                    .messages
                    .drain(2..h.messages.len() - 2)
                    .filter_map(|m| History::user_request(&m).map(str::to_owned))
                    .collect::<Vec<_>>();
                s.evidence.earlier.extend(removed.iter().cloned());
                if let Some(summary) = h.messages.iter_mut().find(|m| m["tool_notes"].is_array()) {
                    summary["content"] = format!(
                        "{}\n{}",
                        summary["content"].as_str().unwrap_or_default(),
                        removed.join("\n")
                    )
                    .into();
                }
                body = request(h);
                tokens = self.count_with_cancel(&body, cancel).await?;
            }
        }
        ensure!(
            tokens <= available,
            "prompt plus reserved output exceeds window"
        );
        let rebuilt = reason.is_some()
            || body["messages"]
                .as_array()
                .is_some_and(|m| m.len() != s.history.messages.len());
        Ok(Prepared {
            body,
            tokens,
            context: Some((s, rebuilt)),
        })
    }

    pub(crate) async fn infer_turn<'s, P: Into<Prepared<'s>>>(
        &self,
        cancel: &CancellationToken,
        priority: Priority,
        output: u32,
        turn: &mut TurnEnvelope,
        observer: &mut Observer<'_>,
        prepare: impl std::future::Future<Output = Result<P>>,
    ) -> Result<crate::stream_guard::Reply> {
        let pending = async move {
            let input = prepare.await?.into();
            let lane = self.scheduler.admit(priority, input.tokens, output).await?;
            Ok::<_, anyhow::Error>((input, lane))
        };
        let (prepared, _lane) = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            result = pending => result?,
        };
        if let Some((s, rebuilt)) = prepared.context {
            ooda::event(s, Step::Infer(&prepared.body, prepared.tokens, rebuilt));
        }
        self.backend
            .infer(prepared.body, turn, cancel, observer)
            .await
    }

    pub async fn run<E: ToolExecutor>(
        &self,
        session: &Session,
        tools: &E,
        prompt: Option<String>,
        cancel: &CancellationToken,
        observer: &mut Observer<'_>,
    ) -> Result<Outcome> {
        type NoHook = fn(Snapshot) -> std::future::Ready<Result<()>>;
        self.run_episode(
            session,
            tools,
            prompt,
            cancel,
            observer,
            None::<(Episode, NoHook)>,
        )
        .await
    }

    pub async fn run_episode<E, F, Fut>(
        &self,
        session: &Session,
        tools: &E,
        prompt: Option<String>,
        cancel: &CancellationToken,
        observer: &mut Observer<'_>,
        search: Option<(Episode, F)>,
    ) -> Result<Outcome>
    where
        E: ToolExecutor,
        F: FnOnce(Snapshot) -> Fut + Send,
        Fut: Future<Output = Result<()>> + Send,
    {
        let run = search.map(|(episode, hook)| Run {
            episode,
            anchor: Some(move |s: &Snapshot| hook(s.clone())),
            limit: None,
        });
        Ok(self
            .drive(session, tools, prompt, cancel, observer, run)
            .await?
            .finished())
    }

    pub(crate) async fn drive<E, F, Fut>(
        &self,
        session: &Session,
        tools: &E,
        prompt: Option<String>,
        cancel: &CancellationToken,
        observer: &mut Observer<'_>,
        search: Option<Run<'_, F>>,
    ) -> Result<EpisodeExit>
    where
        E: ToolExecutor,
        F: FnOnce(&Snapshot) -> Fut + Send,
        Fut: Future<Output = Result<()>> + Send,
    {
        let isolated = search.is_some();
        let uniform = isolated
            && !matches!(
                search.as_ref().and_then(|run| run.limit),
                Some((_, Stage::Automatic | Stage::Confirm))
            );
        let Run {
            episode,
            mut anchor,
            limit,
        } = search.unwrap_or_else(|| Run {
            episode: Episode {
                max_turns: self.max_turns,
                deadline: self.deadline,
                ..Episode::default()
            },
            anchor: None,
            limit: None,
        });
        ensure!(
            (1..=vcm::MAX_OUTPUT).contains(&episode.max_tokens)
                && episode.thinking_token_budget <= episode.max_tokens,
            "invalid episode token budget"
        );
        let _serial = tokio::select! {
            _=cancel.cancelled()=>bail!("cancelled"),
            guard=session.serial.lock()=>guard
        };
        let mut s = session.snapshot();
        s.history.guard.begin_request();
        if uniform {
            s.evidence = s.evidence.independent();
        }
        if let Some(text) = prompt {
            s.evidence
                .begin(HistoryVersion(s.history.version.0 + 1), &text);
            s.history.append("user", text);
        }
        if let Some(previous) = s.evidence.previous_tree() {
            let current = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("cancelled"),
                result = workspace_digest(tools) => result?
            };
            if previous != current {
                let last = s.history.messages.len().saturating_sub(1);
                s.history.messages.insert(last,json!({"role":"user","internal":true,
                    "content":"The workspace changed since the previous verification. Its results are stale. Recheck any claim that depends on them."}));
            }
        }
        if let Some(roles) = episode.shared_roles {
            s.history.set_roles(roles);
        }
        let confirming = matches!(limit, Some((_, Stage::Confirm)));
        let mut defs = tools.tool_definitions();
        if confirming {
            defs.retain(|tool| tool["function"]["name"] == "bash" && !s.evidence.verified());
        } else {
            defs.extend(vcm::definitions());
        }
        if !isolated {
            defs.extend(tools.extra_tools());
        }
        let mut progress = Progress {
            episode,
            search: uniform,
            isolated,
            ..Default::default()
        };
        let mut turns = 0;
        loop {
            ensure!(!cancel.is_cancelled(), "cancelled");
            let mut checking_draft = None;
            let deadline = if let Some((budget, stage)) = limit {
                if stage.primary() && turns < episode.max_turns {
                    match decide(
                        &s.evidence,
                        Proposal::Next {
                            can_branch: budget.can_branch(tokio::time::Instant::now()),
                            can_recheck: progress.unverified == 0 && turns + 1 < episode.max_turns,
                        },
                    ) {
                        Decision::CheckDraft(reason) => {
                            ooda::event(&s, Step::Recheck);
                            checking_draft = Some(reason);
                            progress.unverified += 1;
                            s.history.instruct(&format!(
                                "Verify only the missing conditions on the saved work using bash verify=true. Do not edit files or repeat successful checks or one-shot actions. Use a standalone test or a top-level assertion.\n{}",
                                s.evidence.remaining_checks()
                            ));
                        }
                        Decision::YieldSearch(reason) => {
                            ooda::event(&s, Step::Yield);
                            return Ok(EpisodeExit::YieldSearch {
                                base: s.history.version,
                                reason,
                            });
                        }
                        Decision::Finish(status) => {
                            return Ok(s
                                .outcome(
                                    status,
                                    "verification_only",
                                    "探索を終了し、最終検証に移ります。",
                                )
                                .into());
                        }
                        Decision::Continue => {}
                        _ => unreachable!(),
                    }
                }
                match budget.next(stage, &episode, turns, &s.evidence.progress) {
                    Ok(deadline) => deadline,
                    Err(reason) => return Ok(s.outcome(Status::Partial, reason, reason).into()),
                }
            } else {
                if turns >= episode.max_turns {
                    return Ok(s
                        .outcome(Status::Partial, "turn_limit", "turn limit reached")
                        .into());
                }
                episode.deadline
            };
            turns += 1;
            s.evidence.progress.turn();
            s.history.turn = session.next_turn();
            ooda::event(&s, Step::Observe);
            let h = &mut s.history;
            let mut turn = TurnEnvelope::new(h.id.clone(), h.version, h.turn, h.salt.clone());
            if let Some(deadline) = deadline {
                let seconds = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_secs();
                if seconds == 0 {
                    return Ok(s
                        .outcome(Status::Partial, "deadline", "deadline reached")
                        .into());
                }
                let stage = if seconds <= 180 {
                    2
                } else if seconds <= 600 {
                    1
                } else {
                    0
                };
                if stage > progress.warning {
                    progress.warning = stage;
                    if uniform {
                        emit(
                            &mut turn,
                            observer,
                            "solver",
                            json!({"phase":"time_warning","episode_turn":turns,"seconds_left":seconds}),
                        );
                    }
                    if episode.final_instruction.is_none() {
                        h.instruct(&format!("Only {seconds} seconds remain. Preserve a working submission and verify it now. Avoid broad exploration or long runs."));
                    }
                }
            }
            let remaining = episode.max_turns.saturating_sub(turns - 1);
            if uniform
                && episode.final_instruction.is_none()
                && (remaining == episode.max_turns / 2 || remaining == 4)
            {
                emit(
                    &mut turn,
                    observer,
                    "solver",
                    json!({"phase":"turn_warning","episode_turn":turns,"turns_left":remaining}),
                );
                h.instruct(&format!("{remaining} turns left including this one. Stop exploring. Produce every requested file now from the actual inputs, then verify the saved files. Never fabricate missing results."));
            }
            let final_instruction = episode
                .final_instruction
                .filter(|_| turns == episode.max_turns);
            if let Some(instruction) = final_instruction {
                h.instruct(instruction);
            }
            let infer = async {
                let priority = s.history.priority;
                let prepared = self
                    .prepare(&mut s, &defs, &progress, cancel, &mut turn, observer)
                    .await?;
                self.infer_turn(
                    cancel,
                    priority,
                    episode.max_tokens,
                    &mut turn,
                    observer,
                    async move { Ok::<_, anyhow::Error>(prepared) },
                )
                .await
            };
            let reply = if let Some(end) = deadline {
                match tokio::time::timeout_at(end, infer).await {
                    Ok(result) => result,
                    Err(_) => {
                        return Ok(s
                            .outcome(Status::Partial, "deadline", "deadline reached")
                            .into());
                    }
                }
            } else {
                infer.await
            };
            let h = &mut s.history;
            let reply = match reply {
                Err(e)
                    if e.is::<crate::splash::RepeatedGeneration>()
                        && !progress.rebuilt
                        && h.messages.len() > 2 =>
                {
                    progress.rebuilt = true;
                    progress.penalty = true;
                    s.rebuild(None);
                    ooda::event(&s, Step::Rebuild);
                    s.history.instruct("Do not reproduce long sequences. Inspect the workspace and use a program to derive the answer. No interrupted tool call was executed.");
                    emit(
                        &mut turn,
                        observer,
                        "memory_rebuild",
                        json!({"reason":"repetition"}),
                    );
                    session.commit(&mut s);
                    continue;
                }
                r => r?,
            };
            if let Some(reason) = checking_draft
                && !s.evidence.checks_current_draft(&reply.calls)
            {
                ooda::event(&s, Step::Yield);
                return Ok(EpisodeExit::YieldSearch {
                    base: s.history.version,
                    reason,
                });
            }
            if confirming
                && !reply.calls.is_empty()
                && !s.evidence.checks_current_draft(&reply.calls)
            {
                return Ok(s
                    .outcome(
                        Status::Partial,
                        "verification_only",
                        "検証以外の操作は実行しません。",
                    )
                    .into());
            }
            // Why: Only the main inference counts toward the early trigger; summary inferences are handled inside prepare.
            h.record_timings(&reply.timings);
            h.retain_interventions(&turn);
            if matches!(reply.finish_reason.as_str(), "empty" | "invalid_tool") {
                progress.invalid += 1;
                if reply.finish_reason == "empty" {
                    h.instruct("Previous output ended without a visible action or answer. No tool ran. Return a single valid tool call or a concise answer with verification evidence.");
                } else {
                    let error = reply.message["content"].as_str().unwrap_or("bad call");
                    emit(&mut turn, observer, "tool_rejected", json!({"error":error}));
                    h.instruct(&format!("No tool was executed: {error}. Check the schema and retry only with valid arguments. For edit use path and an array edits of oldText, newText pairs."));
                }
                progress.penalty = true;
                session.commit(&mut s);
                if progress.invalid >= 3 {
                    bail!("repeated empty or invalid responses")
                }
                continue;
            }
            progress.invalid = 0;
            progress.penalty = false;
            if reply.finish_reason == "length" {
                progress.cuts += 1;
                h.instruct("Output was truncated. Break the next action into smaller steps. No partial tool was run.");
                progress.penalty = true;
                session.commit(&mut s);
                if progress.cuts >= 2 {
                    return Ok(s
                        .outcome(Status::Partial, "output_limit", "output limit reached")
                        .into());
                }
                continue;
            }
            if final_instruction.is_some() && !reply.calls.is_empty() {
                return Ok(s
                    .outcome(
                        Status::Partial,
                        "answer_only_tool_call",
                        "tool call on answer-only turn",
                    )
                    .into());
            }
            let mut message = reply.message;
            if h.reasoning == ReasoningPolicy::Lean {
                message
                    .as_object_mut()
                    .context("invalid message")?
                    .remove("reasoning_content");
            }
            // Why: Capture before the entire assistant message so mixed batches cannot leak a proposed edit or dangling tool calls.
            if anchor.is_some()
                && reply.calls.iter().any(|call| {
                    if matches!(limit, Some((_, Stage::Automatic))) {
                        !matches!(call.name.as_str(), "mem_read" | "mem_grep")
                            && !tools.shared_read(&call.name, &call.arguments)
                    } else {
                        may_mutate(call)
                    }
                })
                && let Some(capture) = anchor.take()
            {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("cancelled"),
                    result = capture(&s) => result?,
                }
                if matches!(limit, Some((_, Stage::Automatic))) {
                    ooda::event(&s, Step::Isolate);
                }
            }
            let h = &mut s.history;
            let calls = reply.calls;
            if calls.is_empty() {
                h.messages.push(message);
                if s.evidence.verified() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("cancelled"),
                        result = operations::recheck(&mut s.evidence, tools, h.require_verification || uniform) => result?
                    }
                }
                let decision = decide(
                    &s.evidence,
                    Proposal::Answer {
                        required: h.require_verification,
                        retries: progress.unverified,
                    },
                );
                if matches!(decision, Decision::Reobserve) {
                    ooda::event(&s, Step::Recheck);
                    progress.unverified += 1;
                    s.history.instruct(&format!(
                        "{}\nBefore finishing, respect all user constraints. Never repeat a one-shot command. \
                         If the user forbids additional tools, commands, or verification, call no additional tools and return the final answer immediately from the results already observed, even if unverified, preserving the specified format. \
                         Otherwise, use bash with verify=true only for unresolved conditions. Keep passing checks and rerun stale or failed checks on the current version. To report an observed result, \
                         corroborate the recorded exit status by inspecting the script, logs or artifacts without rerunning it. \
                         For changes, test actual behavior and edge cases against the requirements and fix failures. \
                         Unrelated search is not verification. A printed claim or a build alone is insufficient. The previous answer was not delivered to the user. \
                         After verification, give a self-contained answer including all requested details and failures.",
                        s.evidence.remaining_checks(),
                    ));
                    session.commit(&mut s);
                    ooda::event(&s, Step::Commit);
                    continue;
                }
                let Decision::Finish(status) = decision else {
                    unreachable!()
                };
                let unverified = status == Status::Partial;
                let text = {
                    let last = s.history.messages.last_mut().context("empty final reply")?;
                    let text = last["content"]
                        .as_str()
                        .context("empty final reply")?
                        .to_owned();
                    ensure!(!text.trim().is_empty(), "empty final reply");
                    if unverified {
                        let prefixed = format!("{UNVERIFIED_PREFIX}{text}");
                        last["content"] = json!(prefixed);
                        prefixed
                    } else {
                        text
                    }
                };
                ooda::event(&s, if unverified { Step::Hold } else { Step::Answer });
                session.commit(&mut s);
                ooda::event(&s, Step::Commit);
                return Ok(s
                    .outcome(
                        status,
                        if unverified { "unverified" } else { "answer" },
                        text,
                    )
                    .into());
            }
            let checkpoint = session
                .checkpoint
                .as_ref()
                .filter(|_| calls.iter().any(may_mutate));
            s.evidence.watch(&turn, &calls)?;
            if let Some(save) = checkpoint {
                save(&s, None)?;
            }
            s.history.messages.push(message);
            let mut error = None;
            let mut read_tree = None;
            progress.executed = false;
            for call in &calls {
                let result = if error.is_some() || progress.blocked.is_some() {
                    Ok("Skipped after tool failure.".to_owned())
                } else {
                    tokio::select! {
                        biased;
                        _=cancel.cancelled()=>Err(anyhow::anyhow!("cancelled")),
                        result=progress.execute(&mut s,tools,call,&mut turn,observer,&mut read_tree)=>result
                    }
                };
                s.evidence.receive(&turn, call)?;
                let text = result.unwrap_or_else(|e| {
                    if may_mutate(call) && !e.is::<crate::tasks::Approval>() {
                        s.evidence.unverified_action();
                    }
                    error = Some(e);
                    "Tool interrupted. Check the workspace before retrying.".to_owned()
                });
                s.history.messages.push(
                    json!({"role":"tool","name":call.name,"tool_call_id":call.id,"content":text}),
                );
            }
            // Why: Only a turn that actually ran a tool resets the cut count; blocked or memory-only turns do not.
            if progress.executed {
                progress.cuts = 0;
            }
            if progress.penalty {
                if !uniform {
                    s.history.effort = match s.history.effort {
                        Effort::Low | Effort::Medium => Effort::High,
                        _ => Effort::XHigh,
                    };
                }
                s.history.instruct("Switch strategy. Do not repeat blocked operations. Make progress using a different hypothesis, change, or test.");
            }
            session.commit(&mut s);
            ooda::event(&s, Step::Commit);
            if let Some(save) = checkpoint {
                save(&s, None)?;
            }
            if let Some(reason) = progress.blocked {
                return Ok(s.outcome(Status::Blocked, "blocked", reason).into());
            }
            if let Some(e) = error {
                return Err(e);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Progress {
    episode: Episode,
    search: bool,
    isolated: bool,
    blocked: Option<String>,
    penalty: bool,
    cuts: u32,
    unverified: u32,
    invalid: u32,
    warning: u8,
    rebuilt: bool,
    executed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_keeps_default_when_sampling_unset_and_reflects_all_three_when_set() {
        let mut history = History::new(SessionId("test".to_owned()), "salt".to_owned(), vec![]);
        let body = history.request(&[], false);
        assert_eq!(body["temperature"], json!(0));
        assert!(!body.as_object().unwrap().contains_key("top_p"));
        assert!(!body.as_object().unwrap().contains_key("top_k"));
        history.sampling = Sampling {
            temperature: Some(1.0),
            top_p: Some(0.95),
            top_k: Some(64),
        };
        let body = history.request(&[], false);
        assert_eq!(body["temperature"], json!(1.0));
        assert_eq!(body["top_p"], json!(0.95));
        assert_eq!(body["top_k"], json!(64));
    }
    #[test]
    fn old_history_restores_with_default_sampling() {
        let history = History::new(SessionId("test".to_owned()), "salt".to_owned(), vec![]);
        let mut value = serde_json::to_value(&history).unwrap();
        value.as_object_mut().unwrap().remove("sampling");
        let restored: History = serde_json::from_value(value).unwrap();
        assert_eq!(restored.sampling, Sampling::default());
    }
    #[test]
    fn fork_inherits_parent_sampling() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::new(SessionId("parent".to_owned()), "salt".to_owned(), vec![]);
        history.sampling = Sampling {
            temperature: Some(1.0),
            top_p: Some(0.95),
            top_k: Some(64),
        };
        let memory = VcmStore::open(dir.path(), SessionId("parent".to_owned()), vec![]).unwrap();
        let snap = Snapshot::new(history, memory);
        let child = snap
            .fork(SessionId("child".to_owned()), HistoryVersion(0))
            .unwrap();
        assert_eq!(child.history.sampling, snap.history.sampling);
    }
    #[test]
    fn commit_marks_dirty_and_mark_saved_clears() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::new(SessionId("test".to_owned()), "salt".to_owned(), vec![]);
        let memory = VcmStore::open(dir.path(), SessionId("test".to_owned()), vec![]).unwrap();
        let session = Session::restore(Snapshot::new(history, memory));
        assert!(!session.is_dirty());
        let mut s = session.snapshot();
        session.commit(&mut s);
        assert!(session.is_dirty());
        session.mark_saved();
        assert!(!session.is_dirty());
    }
}

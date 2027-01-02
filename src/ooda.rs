use crate::{
    agent::{Session, Snapshot, Status},
    tasks::Events,
    types::SessionId,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Clone, Copy, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    #[default]
    Main,
    Primary,
    Branch,
    Review,
    Plan,
    Worker,
    Arena,
}

#[derive(Clone, Copy)]
pub(crate) enum Step<'a> {
    Start,
    Fork(&'a Snapshot, Role),
    Isolate,
    Observe,
    Infer(&'a Value, u32, bool),
    Tools,
    Answer,
    Recheck,
    Yield,
    Act,
    Commit,
    Verify,
    Publish(&'a Snapshot),
    Hold,
    Rebuild,
}

impl Step<'_> {
    fn label(self, resumed: bool) -> (&'static str, &'static str) {
        match self {
            Self::Start if resumed => ("context", "resume"),
            Self::Start => ("context", "start"),
            Self::Fork(_, Role::Review | Role::Plan) | Self::Isolate => ("context", "isolate"),
            Self::Fork(..) => ("context", "fork"),
            Self::Observe => ("observe", "prepare"),
            Self::Infer(..) => ("orient", "infer"),
            Self::Tools => ("decide", "tools"),
            Self::Answer => ("decide", "answer"),
            Self::Recheck => ("decide", "recheck"),
            Self::Yield => ("decide", "yield"),
            Self::Act => ("act", "tools"),
            Self::Commit => ("act", "commit"),
            Self::Verify => ("context", "verify"),
            Self::Publish(_) => ("context", "publish"),
            Self::Hold => ("decide", "hold"),
            Self::Rebuild => ("context", "prepare"),
        }
    }
}

#[derive(Clone)]
struct Frame {
    version: u64,
    messages: Vec<u64>,
    segments: Vec<u64>,
}

impl Frame {
    fn capture(key: &RandomState, s: &Snapshot, messages: &[Value]) -> Self {
        Self {
            version: s.history.version.0,
            messages: messages.iter().map(|m| key.hash_one(m)).collect(),
            segments: s
                .memory
                .refs()
                .iter()
                .map(|r| key.hash_one((&r.owner, r.id, r.version, &r.checksum)))
                .collect(),
        }
    }

    fn compare(&self, source: &Self) -> (&'static str, usize, usize) {
        let prefix = |a: &[u64], b: &[u64]| a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let messages = prefix(&self.messages, &source.messages);
        let segments = prefix(&self.segments, &source.segments);
        let matched = self.version >= source.version
            && messages == source.messages.len()
            && segments == source.segments.len();
        (
            if matched { "shared" } else { "mismatch" },
            messages,
            segments,
        )
    }
}

#[derive(Default)]
struct Track {
    id: usize,
    parent: Option<usize>,
    role: Role,
    last: Option<Frame>,
    input: Option<Frame>,
    resuming: bool,
    rebuilt: bool,
}

struct Trace {
    send: Events,
    key: RandomState,
    start: Instant,
    seq: u64,
    tracks: HashMap<SessionId, Track>,
    last_main: Option<Value>,
}

tokio::task_local! {
    static ACTIVE: Arc<Mutex<Trace>>;
}

pub(crate) async fn scope<F: Future>(send: Events, run: F) -> F::Output {
    let state = Trace {
        send,
        key: RandomState::new(),
        start: Instant::now(),
        seq: 0,
        tracks: HashMap::new(),
        last_main: None,
    };
    ACTIVE.scope(Arc::new(Mutex::new(state)), run).await
}

pub(crate) fn inherit<F: Future>(run: F) -> impl Future<Output = F::Output> {
    let state = ACTIVE.try_with(Arc::clone).ok();
    async move {
        match state {
            Some(state) => ACTIVE.scope(state, run).await,
            None => run.await,
        }
    }
}

pub(crate) fn event(snapshot: &Snapshot, step: Step<'_>) {
    let _ = ACTIVE.try_with(|state| state.lock().unwrap().record(snapshot, step));
}

pub(crate) fn saved(session: &Session, step: Step<'_>) {
    let _ = ACTIVE.try_with(|state| state.lock().unwrap().record(&session.snapshot(), step));
}

pub(crate) fn finish(status: Option<Status>) {
    let _ = ACTIVE.try_with(|state| {
        let mut trace = state.lock().unwrap();
        let mut row = trace.last_main.take().unwrap_or_else(|| {
            json!({
                "type":"ooda","session":1,"role":"main","parent":null,"version":0,"turn":0,
                "messages":0,"segments":0,"tokens":0,"checks":0,"pending":0,"verified":false,
                "context":"unknown","shared_messages":0,"shared_segments":0
            })
        });
        row["seq"] = json!(trace.seq + 1);
        row["elapsed_ms"] = json!(trace.start.elapsed().as_millis());
        row["phase"] = json!("result");
        row["action"] = json!("finish");
        row["status"] = status.map_or_else(|| json!("error"), |s| json!(s));
        if matches!(status, None | Some(Status::Blocked)) {
            row["context"] = json!("unknown");
            row["verified"] = json!(false);
            for name in ["checks", "pending", "shared_messages", "shared_segments"] {
                row[name] = json!(0);
            }
        }
        let _ = trace.send.send(row);
    });
}

impl Trace {
    fn record(&mut self, s: &Snapshot, step: Step<'_>) {
        let id = &s.history.id;
        let mut track = self.tracks.remove(id).unwrap_or_else(|| Track {
            id: self.tracks.len() + 1,
            ..Track::default()
        });
        let (messages, tokens, rebuilt) = match step {
            Step::Infer(body, tokens, rebuilt) => (
                body["messages"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                tokens,
                rebuilt || track.rebuilt,
            ),
            _ => (s.history.messages.as_slice(), 0, false),
        };
        let frame = Frame::capture(&self.key, s, messages);
        let resumed = frame.version > 0;
        let (phase, action) = step.label(resumed);
        let mut parent = track.parent;
        let (mut context, common, refs) = match step {
            Step::Start => {
                if resumed {
                    track.input = Some(Frame::capture(&self.key, s, &s.history.input_messages()));
                    track.resuming = true;
                }
                (if resumed { "resumed" } else { "initial" }, 0, 0)
            }
            Step::Fork(from, role) => {
                parent = self.tracks.get(&from.history.id).map(|s| s.id);
                track.parent = parent;
                track.role = role;
                if matches!(role, Role::Review | Role::Plan) {
                    let public = frame.segments.is_empty()
                        && messages.iter().all(|m| {
                            matches!(m["role"].as_str(), Some("user" | "system"))
                                && m["internal"] != true
                        });
                    (if public { "isolated" } else { "mismatch" }, 0, 0)
                } else {
                    if let Some(origin) = self.tracks.get(&from.history.id)
                        && origin.resuming
                    {
                        track.input = origin.input.clone();
                        track.resuming = true;
                    } else {
                        track.input = Some(Frame::capture(
                            &self.key,
                            from,
                            &from.history.input_messages(),
                        ));
                    }
                    frame.compare(&Frame::capture(&self.key, from, &from.history.messages))
                }
            }
            Step::Publish(winner) => {
                parent = self.tracks.get(&winner.history.id).map(|t| t.id);
                frame.compare(&Frame::capture(&self.key, winner, &winner.history.messages))
            }
            Step::Rebuild => {
                track.rebuilt = true;
                let (_, common, refs) = track
                    .last
                    .as_ref()
                    .map_or(("unknown", 0, 0), |f| frame.compare(f));
                ("rebuilt", common, refs)
            }
            Step::Infer(..) => match &track.input {
                Some(prior) => frame.compare(prior),
                None if matches!(track.role, Role::Review | Role::Plan) => {
                    let public = frame.segments.is_empty()
                        && messages
                            .iter()
                            .all(|m| matches!(m["role"].as_str(), Some("user" | "system")));
                    (if public { "isolated" } else { "mismatch" }, 0, 0)
                }
                None => ("initial", 0, 0),
            },
            _ => track
                .last
                .as_ref()
                .map_or(("unknown", 0, 0), |f| frame.compare(f)),
        };
        if matches!(step, Step::Infer(..)) && messages != s.history.input_messages() {
            context = "mismatch";
        } else if rebuilt
            && context == "mismatch"
            && track
                .input
                .as_ref()
                .is_some_and(|old| refs == old.segments.len() && frame.version >= old.version)
        {
            context = "rebuilt";
        } else if track.resuming && context == "shared" && matches!(step, Step::Infer(..)) {
            context = "resumed";
        }
        self.seq += 1;
        let (checks, pending) = s.evidence.counts();
        let row = json!({
            "type":"ooda","seq":self.seq,"elapsed_ms":self.start.elapsed().as_millis(),
            "session":track.id,"parent":parent,"role":track.role,"turn":s.history.turn,
            "version":frame.version,"phase":phase,"action":action,
            "messages":frame.messages.len(),"segments":frame.segments.len(),
            "checks":checks,"pending":pending,"verified":s.evidence.verified(),
            "context":context,"shared_messages":common,"shared_segments":refs,
            "tokens":tokens,"status":null
        });
        if matches!(track.role, Role::Main) {
            self.last_main = Some(row.clone());
        }
        let _ = self.send.send(row);
        if matches!(step, Step::Infer(..)) {
            track.rebuilt = false;
            track.resuming = false;
            track.input = Some(frame);
            if rebuilt {
                track.last = Some(Frame::capture(&self.key, s, &s.history.messages));
            }
        } else {
            track.last = Some(frame);
        }
        self.tracks.insert(id.clone(), track);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::History;
    use crate::types::HistoryVersion;
    use tokio::sync::mpsc::unbounded_channel;

    #[tokio::test]
    async fn equal_counts_do_not_prove_shared_history_or_segment_identity() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Session::new(
            History::new(
                SessionId("private".into()),
                "salt".into(),
                vec![json!({"role":"user","content":"private input"})],
            ),
            dir.path(),
        )?
        .snapshot();
        let mut other = s.fork(SessionId("other".into()), HistoryVersion(0))?;
        s.memory.save(HistoryVersion(0), b"private observation")?;
        other
            .memory
            .save(HistoryVersion(0), b"different observation")?;
        let (send, mut rx) = unbounded_channel();
        scope(send, async {
            event(&s, Step::Start);
            event(
                &s,
                Step::Infer(&json!({"messages":s.history.messages}), 20, false),
            );
            event(
                &s,
                Step::Infer(
                    &json!({"messages":[{"role":"user","content":"changed input"}]}),
                    20,
                    false,
                ),
            );
            s.memory = other.memory;
            event(&s, Step::Observe);
        })
        .await;
        let mut rows = vec![];
        while let Some(row) = rx.recv().await {
            rows.push(row);
        }
        assert_eq!(rows[2]["context"], "mismatch");
        assert_eq!(rows[2]["shared_messages"], 0);
        assert_eq!(rows[3]["context"], "mismatch");
        assert_eq!(rows[3]["shared_segments"], 0);
        assert!(!format!("{rows:?}").contains("private"));
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn missing_current_tool_result_is_not_a_shared_prompt() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut s = Session::new(
        crate::agent::History::new(
            SessionId("a".into()),
            "scope".into(),
            vec![json!({"role":"user","content":"question"})],
        ),
        dir.path(),
    )?
    .snapshot();
    let (send, mut rx) = tokio::sync::mpsc::unbounded_channel();
    scope(send, async {
        let request = json!({"messages":s.history.input_messages()});
        event(&s, Step::Start);
        event(&s, Step::Infer(&request, 10, false));
        s.history
            .messages
            .push(json!({"role":"tool","content":"observation"}));
        event(&s, Step::Commit);
        event(&s, Step::Infer(&request, 10, false));
    })
    .await;
    let mut last = Value::Null;
    while let Some(row) = rx.recv().await {
        last = row;
    }
    assert_eq!(last["context"], "mismatch");
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn worker_tasks_share_only_their_own_request_stream() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let run = async |name: &'static str, role| {
        let parent = Session::new(
            crate::agent::History::new(
                SessionId(name.into()),
                "scope".into(),
                vec![json!({"role":"user","content":name})],
            ),
            dir.path(),
        )?
        .snapshot();
        let child = parent.fork(SessionId(format!("child-{name}")), parent.history.version)?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        scope(tx, async {
            event(&parent, Step::Start);
            event(&child, Step::Fork(&parent, role));
            tokio::spawn(inherit(async move {
                event(&child, Step::Observe);
            }))
            .await
            .unwrap();
            finish(Some(Status::Complete));
        })
        .await;
        let mut rows = Vec::new();
        while let Some(row) = rx.recv().await {
            rows.push(row);
        }
        let action = rows.iter().find(|r| r["phase"] == "observe").unwrap();
        assert_eq!(action["role"], json!(role));
        assert_eq!(action["parent"], 1);
        assert_eq!(action["session"], 2);
        assert_eq!(action["context"], "shared");
        assert_eq!(rows.last().unwrap()["session"], 1);
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(run("one", Role::Worker), run("two", Role::Arena))?;
    Ok(())
}

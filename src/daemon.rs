mod idle;
#[cfg(test)]
mod publication;

use crate::{
    agent::{Agent, History, Outcome, PendingCommit, ReasoningPolicy, Session, Snapshot, Status},
    contracts,
    sandbox::{LocalSandboxExecutor, allowed},
    skills::{self, Catalog},
    splash::{InferenceBackend, Splash},
    tasks::{Approval, Events, GatedTools, Workers, forward, parse_arena_prefix},
    types::{Effort, HistoryVersion, Priority, Sampling, SessionId, TurnEnvelope},
    vcm::{SegmentRef, VcmStore},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Path as Param, Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::{
    collections::HashMap,
    convert::Infallible,
    env,
    ffi::OsStr,
    fs,
    io::{BufReader, BufWriter, Write},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{
    net::UnixListener,
    sync::{Mutex as AsyncMutex, mpsc::unbounded_channel},
};
use tokio_stream::{StreamExt, wrappers::UnboundedReceiverStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub struct Endpoint {
    pub home: PathBuf,
    pub socket: PathBuf,
    pub token: String,
}
impl Endpoint {
    pub(crate) fn paths(create: bool) -> Result<(PathBuf, PathBuf)> {
        let home = env::var_os("SORYU_HOME").map(PathBuf::from).unwrap_or(
            env::home_dir()
                .context("no home")?
                .join(".local/state/soryu"),
        );
        if create {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&home)?;
        }
        let home = home.canonicalize()?;
        ensure!(
            home.is_dir() && home.metadata()?.permissions().mode() & 0o077 == 0,
            "SORYU_HOME must be private (0700)"
        );
        let socket = env::var_os("SORYU_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("api.sock"));
        Ok((home, socket))
    }
    pub fn load(server: bool) -> Result<Self> {
        let (home, socket) = Self::paths(server)?;
        let file = home.join("token");
        let token = if let Ok(value) = env::var("SORYU_TOKEN") {
            value
        } else if server && !file.try_exists()? {
            let value = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let mut f = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(file)?;
            f.write_all(value.as_bytes())?;
            value
        } else {
            fs::read_to_string(file)?.trim().to_owned()
        };
        ensure!(
            token.len() >= 32 && token.bytes().all(|b| b.is_ascii_graphic()),
            "bad SORYU_TOKEN"
        );
        Ok(Self {
            home,
            socket,
            token,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Saved<'a> {
    #[serde(default)]
    schema: u8,
    workdir: PathBuf,
    history: Cow<'a, History>,
    refs: Vec<SegmentRef>,
    evidence: Option<Cow<'a, crate::epistemic::EvidenceLedger>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<(PendingCommit, Box<Saved<'a>>)>,
}
impl<'a> Saved<'a> {
    fn capture(workdir: &Path, snap: &'a Snapshot) -> Self {
        Self {
            schema: 1,
            workdir: workdir.to_owned(),
            history: Cow::Borrowed(&snap.history),
            refs: snap.memory.refs(),
            evidence: Some(Cow::Borrowed(&snap.evidence)),
            pending: None,
        }
    }

    fn write(
        data: &Path,
        workdir: &Path,
        snap: &Snapshot,
        pending: Option<(PendingCommit, &Snapshot)>,
    ) -> Result<()> {
        let path = data.join(format!("{}.json", snap.history.id.0));
        let mut temp = tempfile::NamedTempFile::new_in(data)?;
        let mut saved = Saved::capture(workdir, snap);
        if let Some((commit, next)) = pending {
            saved.schema = 2;
            saved.pending = Some((commit, Box::new(Saved::capture(workdir, next))));
        }
        {
            let mut writer = BufWriter::new(&mut temp);
            serde_json::to_writer(&mut writer, &saved)?;
            writer.flush()?;
        }
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }
}
struct Entry {
    session: Arc<Session>,
    tools: GatedTools,
    serial: AsyncMutex<()>,
    cancel: Mutex<CancellationToken>,
}
impl Entry {
    fn info(&self) -> Value {
        let h = self.session.snapshot().history;
        json!({"id":h.id,"history_version":h.version,"workdir":self.tools.local.work(),"effort":h.effort,"priority":h.priority})
    }
}
pub(crate) const IDLE_SHUTDOWN_HEADER: &str = "x-soryu-idle-shutdown";
pub(crate) const WORKDIR_HEADER: &str = "x-soryu-workdir";

struct Service {
    idle: idle::Idle,
    agent: Arc<Agent<Splash>>,
    secret: blake3::Hash,
    projects: Vec<Arc<Project>>,
}
type Shared = Arc<Service>;

impl Service {
    fn resolve(&self, work: &Path) -> Result<&Arc<Project>> {
        let work = allowed(work)?;
        self.projects
            .iter()
            .find(|p| work.starts_with(&p.root))
            .context("workdir outside authorized root")
    }

    fn header_project(&self, headers: &HeaderMap) -> Result<Option<&Arc<Project>>> {
        let mut values = headers.get_all(WORKDIR_HEADER).iter();
        let Some(value) = values.next() else {
            return Ok(None);
        };
        ensure!(values.next().is_none(), "duplicate workdir header");
        let bytes = URL_SAFE_NO_PAD
            .decode(value.as_bytes())
            .context("invalid workdir header")?;
        let path = Path::new(OsStr::from_bytes(&bytes));
        ensure!(path.is_absolute(), "absolute workdir required");
        self.resolve(path).map(Some)
    }
}

struct Selected(Arc<Project>);

impl FromRequestParts<Shared> for Selected {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, s: &Shared) -> Result<Self, Response> {
        let project = match s.header_project(&parts.headers) {
            Ok(Some(project)) => project,
            Ok(None) if s.projects.len() == 1 => &s.projects[0],
            Ok(None) => return Err(error(StatusCode::BAD_REQUEST, "project workdir required")),
            Err(e) => return Err(error(StatusCode::BAD_REQUEST, e)),
        };
        Ok(Selected(Arc::clone(project)))
    }
}

// Why: Cap resident sessions so a long-lived daemon does not retain every history and mmap ever created.
const SESSION_LIMIT: usize = 64;

struct Project {
    agent: Arc<Agent<Splash>>,
    global: Arc<Catalog>,
    root: PathBuf,
    data: PathBuf,
    secret: blake3::Hash,
    hook: Option<PathBuf>,
    sessions: Mutex<HashMap<String, Arc<Entry>>>,
    contracts: AsyncMutex<()>,
}
impl Project {
    fn local(&self, work: &Path) -> Result<LocalSandboxExecutor> {
        let work = allowed(work)?;
        ensure!(
            work.starts_with(&self.root),
            "workdir outside authorized root"
        );
        let local = LocalSandboxExecutor::new(&work, &env::current_exe()?, &self.global, false)?;
        ensure!(
            local.work().starts_with(&self.root),
            "workdir outside authorized root"
        );
        Ok(local)
    }
    fn scope(&self, local: &LocalSandboxExecutor) -> String {
        blake3::keyed_hash(
            self.secret.as_bytes(),
            local.trust_root().as_os_str().as_encoded_bytes(),
        )
        .to_hex()
        .to_string()
    }
    fn save(&self, e: &Entry) -> Result<()> {
        let _guard = e.session.try_idle()?;
        let snap = e.session.snapshot();
        let version = snap.history.version;
        Saved::write(&self.data, e.tools.local.work(), &snap, None)?;
        if e.session.snapshot().history.version == version {
            e.session.mark_saved();
        }
        Ok(())
    }
    fn entry(&self, local: LocalSandboxExecutor, mut session: Session) -> Arc<Entry> {
        let data = self.data.clone();
        let workdir = local.work().to_owned();
        session.checkpoint = Some(Box::new(move |snap, pending| {
            Saved::write(&data, &workdir, snap, pending)?;
            fs::File::open(&data)?.sync_all()?;
            Ok(())
        }));
        Arc::new(Entry {
            session: Arc::new(session),
            tools: GatedTools {
                local,
                hook: self.hook.clone(),
            },
            serial: AsyncMutex::new(()),
            cancel: Mutex::new(CancellationToken::new()),
        })
    }
    fn insert(&self, local: LocalSandboxExecutor, session: Session) -> Result<Arc<Entry>> {
        let id = session.snapshot().history.id.0;
        let mut sessions = self.sessions.lock().unwrap();
        ensure!(
            !sessions.contains_key(&id) && !self.data.join(format!("{id}.json")).try_exists()?,
            "session already exists"
        );
        let entry = self.entry(local, session);
        self.save(&entry)?;
        sessions.insert(id.clone(), entry.clone());
        evict(&mut sessions, &id);
        Ok(entry)
    }
    fn find(&self, id: &str) -> Result<Arc<Entry>> {
        Uuid::parse_str(id)?;
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(entry) = sessions.get(id)
            && !entry.session.needs_recovery()
        {
            let entry = entry.clone();
            evict(&mut sessions, id);
            return Ok(entry);
        }
        let file = fs::File::open(self.data.join(format!("{id}.json")))?;
        let mut saved: Saved = serde_json::from_reader(BufReader::new(file))?;
        let local = self.local(&saved.workdir)?;
        ensure!(
            saved.history.id.0 == id && saved.history.salt == self.scope(&local),
            "session scope mismatch"
        );
        let recovering = saved.schema == 2;
        if let Some((commit, next)) = saved.pending.take() {
            ensure!(
                recovering
                    && saved.history.version == commit.version
                    && next.history.version > commit.version
                    && next.history.id == saved.history.id
                    && next.history.salt == saved.history.salt
                    && next.workdir == saved.workdir
                    && next.schema == 1
                    && next.pending.is_none(),
                "invalid pending publication"
            );
            if commit.confirm(local.work())? {
                saved = *next;
            } else {
                saved.schema = 1;
                saved
                    .evidence
                    .as_mut()
                    .context("missing prior evidence")?
                    .to_mut()
                    .unverified_action();
                saved.history.to_mut().instruct("Publication was interrupted or the workspace changed. Inspect files before retrying.");
            }
        }
        if saved.schema != 0 {
            ensure!(
                saved
                    .refs
                    .iter()
                    .all(|r| r.version <= saved.history.version && r.checksum.is_some()),
                "invalid saved evidence reference"
            );
        }
        let memory = VcmStore::open(&self.data, saved.history.id.clone(), saved.refs)?;
        let mut snapshot = Snapshot::new(saved.history.into_owned(), memory);
        match (saved.schema, saved.evidence) {
            (0, None) => {}
            (1, Some(evidence)) => {
                snapshot.evidence = evidence.into_owned();
                if snapshot
                    .evidence
                    .recover(snapshot.history.version, &snapshot.memory)?
                {
                    snapshot.history.instruct("Previous operations were interrupted. Their outcome is unknown. Inspect the workspace first. Never repeat a one-time action.");
                }
            }
            _ => anyhow::bail!("unsupported or incomplete saved session"),
        }
        let e = self.entry(local, Session::restore(snapshot));
        if recovering {
            self.save(&e)?;
        }
        sessions.insert(id.to_owned(), e.clone());
        evict(&mut sessions, id);
        Ok(e)
    }
}

fn evict(sessions: &mut HashMap<String, Arc<Entry>>, current: &str) {
    while sessions.len() > SESSION_LIMIT {
        let Some(id) = sessions
            .iter()
            .find(|(id, entry)| {
                id.as_str() != current && Arc::strong_count(entry) == 1 && !entry.session.is_dirty()
            })
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        sessions.remove(&id);
    }
}

fn error(code: StatusCode, e: impl std::fmt::Display) -> Response {
    (code, Json(json!({"error":{"message":e.to_string()}}))).into_response()
}
async fn auth(State(s): State<Shared>, request: Request, next: Next) -> Response {
    let bearer = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    if !bearer.is_some_and(|key| blake3::hash(key.as_bytes()) == s.secret) {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct Create {
    workdir: PathBuf,
    session_id: Option<String>,
    #[serde(default)]
    effort: Effort,
    #[serde(default)]
    priority: Priority,
    #[serde(default)]
    reasoning: ReasoningPolicy,
    #[serde(default)]
    require_verification: bool,
    #[serde(flatten)]
    sampling: Sampling,
}
async fn create(
    State(service): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<Create>,
) -> Response {
    let result = (|| -> Result<Value> {
        let s = service.resolve(&req.workdir)?;
        if let Some(selected) = service.header_project(&headers)? {
            ensure!(
                Arc::ptr_eq(s, selected),
                "session workdir belongs to a different project"
            );
        }
        let local = s.local(&req.workdir)?;
        req.sampling.validate()?;
        let sampling = req.sampling;
        let id = if let Some(id) = req.session_id {
            Uuid::parse_str(&id)?
        } else {
            Uuid::new_v4()
        };
        let mut history = History::new(
            SessionId(id.to_string()),
            s.scope(&local),
            vec![json!({"role":"system","content":skills::head(&s.global)})],
        );
        history.effort = req.effort;
        history.priority = req.priority;
        history.reasoning = req.reasoning;
        history.require_verification = req.require_verification;
        history.sampling = sampling;
        Ok(s.insert(local, Session::new(history, &s.data)?)?.info())
    })();
    match result {
        Ok(value) => (StatusCode::CREATED, Json(value)).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}
async fn list(Selected(s): Selected) -> Response {
    let entries = match fs::read_dir(&s.data) {
        Ok(dir) => dir,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut ids = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            Some(
                Uuid::parse_str(path.file_stem()?.to_str()?)
                    .ok()?
                    .to_string(),
            )
        })
        .collect::<Vec<_>>();
    ids.sort();
    Json(json!({"sessions":ids})).into_response()
}
async fn info(Selected(s): Selected, Param(id): Param<String>) -> Response {
    match s.find(&id) {
        Ok(e) => Json(e.info()).into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "session not found"),
    }
}
#[derive(Deserialize)]
struct Fork {
    history_version: HistoryVersion,
    #[serde(flatten)]
    sampling: Sampling,
}
async fn fork(Selected(s): Selected, Param(id): Param<String>, Json(req): Json<Fork>) -> Response {
    let Ok(parent) = s.find(&id) else {
        return error(StatusCode::NOT_FOUND, "session not found");
    };
    if let Err(e) = req.sampling.validate() {
        return error(StatusCode::BAD_REQUEST, e);
    }
    let override_sampling = req.sampling;
    let snap = parent.session.snapshot();
    let result = snap
        .fork(SessionId(Uuid::new_v4().to_string()), req.history_version)
        .map(|mut child| {
            child.history.sampling = child.history.sampling.overlay(&override_sampling);
            child
        })
        .and_then(|child| s.insert(parent.tools.local.clone(), Session::restore(child)));
    match result {
        Ok(e) => (StatusCode::CREATED, Json(e.info())).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
async fn input(Selected(s): Selected, Param(id): Param<String>) -> Response {
    let Ok(entry) = s.find(&id) else {
        return error(StatusCode::NOT_FOUND, "session not found");
    };
    let project = match entry.tools.local.catalog().await {
        Ok(catalog) => catalog,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut merged = s.global.0.clone();
    for (name, skill) in project.0 {
        merged.insert(name, skill);
    }
    let skills: Vec<Value> = merged
        .values()
        .map(|skill| json!({"name": skill.name, "description": skill.description}))
        .collect();
    Json(json!({"skills": skills, "history": s.data.join("input_history").display().to_string()}))
        .into_response()
}
async fn cancel(Selected(s): Selected, Param(id): Param<String>) -> Response {
    let Ok(e) = s.find(&id) else {
        return error(StatusCode::NOT_FOUND, "session not found");
    };
    let mut current = e.cancel.lock().unwrap();
    current.cancel();
    *current = CancellationToken::new();
    Json(json!({"cancelled":true})).into_response()
}

pub(crate) fn stream(rx: tokio::sync::mpsc::UnboundedReceiver<Value>) -> Response {
    Sse::new(UnboundedReceiverStream::new(rx).map(|v| {
        let data = if v.is_null() {
            "[DONE]".into()
        } else {
            v.to_string()
        };
        Ok::<_, Infallible>(Event::default().data(data))
    }))
    .into_response()
}
#[derive(Deserialize)]
struct Message {
    content: String,
    base_version: Option<HistoryVersion>,
    #[serde(default)]
    contract: bool,
}

async fn drive(
    s: Arc<Project>,
    e: Arc<Entry>,
    req: Message,
    cancel: CancellationToken,
    tx: Events,
) -> Result<Outcome> {
    let _lock = tokio::select! {
        _=cancel.cancelled()=>anyhow::bail!("cancelled"),
        lock=e.serial.lock()=>lock,
    };
    let h = e.session.snapshot().history;
    crate::ooda::saved(&e.session, crate::ooda::Step::Start);
    ensure!(
        req.base_version.is_none_or(|v| v == h.version),
        "stale history version"
    );
    ensure!(!req.content.trim().is_empty(), "empty message");
    let _ = tx.send(json!({"type":"session","data":e.info()}));
    if req.contract {
        let _contract = tokio::select! {
            _=cancel.cancelled()=>anyhow::bail!("cancelled"),
            lock=s.contracts.lock()=>lock,
        };
        let mut turn = TurnEnvelope::new(h.id.clone(), h.version, 0, h.salt.clone());
        let (status, text) = contracts::run(
            &s.agent,
            &e.tools.local,
            &req.content,
            &mut turn,
            &cancel,
            &mut forward(tx),
        )
        .await?;
        return Ok(Outcome {
            stop_reason: "command",
            session_id: h.id,
            version: h.version,
            status,
            text,
        });
    }
    let first = h.messages.len() == 1;
    let project = if first || req.content.trim_start().starts_with('/') {
        tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("cancelled"),
            catalog = e.tools.local.catalog() => catalog?,
        }
    } else {
        Catalog::default()
    };
    let command = project
        .command(&req.content)
        .or_else(|| s.global.command(&req.content));
    // Why: Determine the execution kind once, before expanding, appending, or saving, so an invalid arena option leaves no history behind.
    enum DriveKind {
        Arena(Sampling, String),
        Interrogate(String),
        Normal,
    }
    let kind = match command.as_ref() {
        Some(c) if c.name == "arena" => {
            let (sampling, task) = parse_arena_prefix(&req.content)?;
            DriveKind::Arena(sampling, task)
        }
        Some(c) if c.name == "interrogate" => DriveKind::Interrogate(
            req.content
                .trim_start()
                .split_once(char::is_whitespace)
                .map_or(String::new(), |(_, t)| t.to_owned()),
        ),
        _ => DriveKind::Normal,
    };
    let prompt_content: std::borrow::Cow<'_, str> = match &kind {
        DriveKind::Arena(_, task) => Cow::Owned(if task.is_empty() {
            "/arena".to_owned()
        } else {
            format!("/arena {task}")
        }),
        _ => Cow::Borrowed(&req.content),
    };
    let expanded = tokio::select! {
        _ = cancel.cancelled() => anyhow::bail!("cancelled"),
        prompt = e.tools.local.prompt(&s.global, &project, &prompt_content) => prompt?,
    };
    let text = if first {
        format!(
            "Working directory: {}\nProject skills:\n{}\n{}",
            e.tools.local.work().display(),
            project.advertised(),
            expanded
        )
    } else {
        expanded
    };
    e.session
        .submit(&req.content, text, req.base_version)
        .await?;
    s.save(&e)?;
    let automatic = matches!(kind, DriveKind::Normal)
        && env::var_os("SORYU_SEARCH_ON_STALL").as_deref() == Some(OsStr::new("1"));
    let base = automatic.then(|| e.session.search_base()).flatten();
    let _serial = if base.is_some() {
        drop(_lock);
        None
    } else {
        Some(_lock)
    };
    let workers = Workers {
        agent: s.agent.clone(),
        global: s.global.clone(),
        parent: e.session.clone(),
        tools: e.tools.clone(),
        cancel: cancel.clone(),
        events: tx.clone(),
        pending: AsyncMutex::new(Default::default()),
    };
    let result = match kind {
        DriveKind::Arena(sampling, task) => workers.arena(&task, sampling).await,
        DriveKind::Interrogate(task) => workers.group("interrogate", &task).await,
        DriveKind::Normal if base.is_some() => {
            let mut solver = crate::solver::SearchOrchestrator::new(&s.agent);
            solver.on_stall = base;
            solver
                .solve(
                    &e.session,
                    &e.tools,
                    None,
                    &cancel,
                    &mut forward(tx.clone()),
                )
                .await
        }
        DriveKind::Normal => {
            s.agent
                .run(
                    &e.session,
                    &workers,
                    None,
                    &cancel,
                    &mut forward(tx.clone()),
                )
                .await
        }
    };
    let remaining = workers.collect().await;
    if cancel.is_cancelled()
        && result.is_err()
        && let Some(_guard) = _serial.or_else(|| e.serial.try_lock().ok())
        && base.is_none_or(|v| e.session.snapshot().history.version == v)
    {
        // Why: The request was saved before inference. Its interruption must survive resume and compaction too.
        e.session
            .append(
                "user",
                "[soryu] The previous request was interrupted. Do not resume it unless asked. Check the workspace before retrying.".into(),
            )
            .await;
        s.save(&e)?;
    } else if base.is_none() {
        s.save(&e)?;
    }
    if base.is_some() && result.as_ref().is_err_and(|e| e.is::<Approval>()) {
        e.tools.record_approval().await?;
    }
    match result {
        Err(err) if err.is::<Approval>() => Ok(Outcome {
            stop_reason: "command",
            status: Status::Blocked,
            session_id: h.id,
            version: e.session.snapshot().history.version,
            text: err.to_string(),
        }),
        other => {
            let mut outcome = other?;
            let children = remaining?;
            if !children.is_empty() {
                if children.iter().any(|c| c["status"] != "complete") {
                    outcome.status = Status::Partial;
                }
                outcome.text += &format!("\n{}", serde_json::to_string(&children)?);
            }
            Ok(outcome)
        }
    }
}
async fn messages(
    State(service): State<Shared>,
    Selected(s): Selected,
    Param(id): Param<String>,
    Json(req): Json<Message>,
) -> Response {
    run_message(service, s, id, req, false)
}

async fn trace_ooda(
    State(service): State<Shared>,
    Selected(s): Selected,
    Param(id): Param<String>,
    Json(req): Json<Message>,
) -> Response {
    if req.contract {
        return error(StatusCode::BAD_REQUEST, "unsupported contract");
    }
    run_message(service, s, id, req, true)
}

fn run_message(
    service: Shared,
    s: Arc<Project>,
    id: String,
    req: Message,
    tracing: bool,
) -> Response {
    let Ok(e) = s.find(&id) else {
        return error(StatusCode::NOT_FOUND, "session not found");
    };
    let Some(turn) = service.idle.begin() else {
        return idle_shutdown();
    };
    let cancel = e.cancel.lock().unwrap().child_token();
    let (tx, rx) = unbounded_channel();
    tokio::spawn(async move {
        let _turn = turn;
        let run = async {
            let events = if tracing {
                unbounded_channel().0
            } else {
                tx.clone()
            };
            let task = drive(s, e.clone(), req, cancel.clone(), events);
            tokio::pin!(task);
            let result = tokio::select! {
                res=&mut task=>res,
                _=tx.closed()=>{cancel.cancel();task.await}
            };
            if tracing {
                crate::ooda::finish(result.ok().map(|out| out.status));
            } else {
                let event = match result {
                    Ok(out) => json!({"type":"result","data":out}),
                    Err(e) => json!({"type":"error","message":e.to_string()}),
                };
                let _ = tx.send(event);
            }
        };
        if tracing {
            crate::ooda::scope(tx.clone(), run).await;
        } else {
            run.await;
        }
        let _ = tx.send(Value::Null);
    });
    stream(rx)
}

pub(crate) fn allowed_root(home: &Path, root: &Path) -> Result<PathBuf> {
    let root = allowed(root)?;
    ensure!(
        !home.starts_with(&root) && !root.starts_with(home),
        "private state and workspace must be separate"
    );
    Ok(root)
}

pub(crate) fn allowed_roots(home: &Path, roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    ensure!(!roots.is_empty(), "at least one authorized root required");
    let mut checked = Vec::<PathBuf>::with_capacity(roots.len());
    for path in roots {
        let root = allowed_root(home, path)?;
        ensure!(
            !checked
                .iter()
                .any(|other| root.starts_with(other) || other.starts_with(&root)),
            "authorized roots must not overlap: {}",
            root.display()
        );
        checked.push(root);
    }
    Ok(checked)
}

pub async fn serve(endpoint: Endpoint, root: &Path, splash: &Path) -> Result<()> {
    serve_projects(endpoint, &[root.to_owned()], splash).await
}

pub async fn serve_projects(endpoint: Endpoint, roots: &[PathBuf], splash: &Path) -> Result<()> {
    let roots = allowed_roots(&endpoint.home, roots)?;
    let secret = blake3::hash(endpoint.token.as_bytes());
    let lock = fs::File::create(endpoint.home.join("daemon.lock"))?;
    lock.try_lock()
        .context("another daemon holds this state directory")?;
    if let Ok(meta) = endpoint.socket.symlink_metadata() {
        ensure!(
            meta.file_type().is_socket()
                && endpoint.socket.parent() == Some(endpoint.home.as_path())
                && tokio::net::UnixStream::connect(&endpoint.socket)
                    .await
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused),
            "address in use"
        );
        fs::remove_file(&endpoint.socket)?;
    }
    let mut hook = env::var_os("SORYU_PRE_TOOL_USE").map(PathBuf::from);
    if let Some(path) = &hook {
        let canonical = path.canonicalize()?;
        ensure!(
            path.is_absolute() && !roots.iter().any(|r| canonical.starts_with(r)),
            "hook must be trusted and outside the worktree"
        );
        hook = Some(canonical);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(env::home_dir().context("no home")?.join(".soryu/skills"))?;
    let agent = Arc::new(Agent::new(Splash::new(splash)));
    let global = Arc::new(Catalog::global()?);
    let mut projects = Vec::with_capacity(roots.len());
    for root in roots {
        let scope = blake3::keyed_hash(secret.as_bytes(), root.as_os_str().as_encoded_bytes());
        let data = endpoint.home.join(scope.to_hex().as_str());
        fs::create_dir_all(&data)?;
        projects.push(Arc::new(Project {
            agent: agent.clone(),
            root,
            data,
            secret,
            hook: hook.clone(),
            global: global.clone(),
            sessions: Mutex::new(HashMap::new()),
            contracts: AsyncMutex::new(()),
        }));
    }
    let service = Arc::new(Service {
        idle: idle::Idle::new(),
        agent,
        secret,
        projects,
    });
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let app = Router::new()
        .route(
            "/v1/shutdown",
            post(move || async move {
                stop.cancel();
                Json(json!({"stopping":true}))
            }),
        )
        .route("/v1/sessions", post(create).get(list))
        .route("/v1/sessions/{id}", get(info))
        .route("/v1/sessions/{id}/fork", post(fork))
        .route("/v1/sessions/{id}/messages", post(messages))
        .route("/v1/sessions/{id}/ooda", post(trace_ooda))
        .route("/v1/sessions/{id}/cancel", post(cancel))
        .route("/v1/sessions/{id}/input", get(input))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(service.clone(), auth))
        .with_state(service.clone());
    let socket = UnixListener::bind(&endpoint.socket)?;
    fs::set_permissions(&endpoint.socket, fs::Permissions::from_mode(0o600))?;
    use std::os::unix::fs::MetadataExt;
    let inode = endpoint.socket.symlink_metadata()?.ino();
    eprintln!("soryu ready: {}", endpoint.socket.display());
    let result = axum::serve(socket, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _=crate::cli::signal_exit()=>{},
                _=shutdown.cancelled()=>{},
                _=service.idle.wait(idle::IDLE_TIMEOUT)=>eprintln!("soryu idle shutdown"),
            }
        })
        .await;
    if endpoint
        .socket
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_socket() && m.ino() == inode)
    {
        fs::remove_file(endpoint.socket)?;
    }
    result?;
    Ok(())
}

async fn completion(
    s: Shared,
    mut body: Value,
    tx: Option<&Events>,
    token: &CancellationToken,
) -> Result<Value> {
    ensure!(
        body.is_object() && body["messages"].is_array(),
        "expected chat messages"
    );
    let max = body
        .get("max_tokens")
        .map_or(Some(16384), Value::as_u64)
        .context("bad output limit")?;
    ensure!((1..=16384).contains(&max), "output limit exceeded");
    let salt = blake3::keyed_hash(
        s.secret.as_bytes(),
        body["cache_salt"].as_str().unwrap_or("chat").as_bytes(),
    )
    .to_hex()
    .to_string();
    body["cache_salt"] = salt.clone().into();
    if body["reasoning_effort"].is_null() {
        body["reasoning_effort"] = json!(Effort::default());
    }
    let priority = if body["priority"].is_null() {
        Priority::Normal
    } else {
        serde_json::from_value(body["priority"].clone())?
    };
    let input = s.agent.backend.count(&body).await?;
    ensure!(input <= crate::vcm::WINDOW - max as u32, "input too long");
    let _lane = s.agent.scheduler.admit(priority, input, max as u32).await?;
    let id = Uuid::new_v4().to_string();
    let mut turn = TurnEnvelope::new(SessionId(id.clone()), HistoryVersion(0), 1, salt);
    let chunk = |delta: Value, reason: Value| json!({"id":id,"object":"chat.completion.chunk","model":"glimmer_1_5","choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    if let Some(sender) = tx {
        let _ = sender.send(chunk(json!({"role":"assistant"}), Value::Null));
    }
    let mut send = |e: crate::splash::Event| {
        let Some(sender) = tx else { return };
        let key = match e.kind {
            "text" => "content",
            "reasoning" => "reasoning_content",
            _ => return,
        };
        let mut delta = serde_json::Map::new();
        delta.insert(key.into(), e.data);
        let _ = sender.send(chunk(Value::Object(delta), Value::Null));
    };
    let include = body["stream_options"]["include_usage"] == true;
    let reply = s
        .agent
        .backend
        .infer(body, &mut turn, token, &mut send)
        .await?;
    ensure!(
        !matches!(reply.finish_reason.as_str(), "empty" | "invalid_tool"),
        "empty or invalid response"
    );
    if let Some(sender) = tx {
        if let Some(mut calls) = reply.message["tool_calls"].as_array().cloned() {
            for (i, c) in calls.iter_mut().enumerate() {
                c["index"] = i.into()
            }
            let _ = sender.send(chunk(json!({"tool_calls":calls}), Value::Null));
        }
        let mut last = chunk(json!({}), reply.finish_reason.into());
        last["timings"] = reply.timings;
        let _ = sender.send(last);
        if include {
            let _=sender.send(json!({"id":id,"object":"chat.completion.chunk","model":"glimmer_1_5","choices":[],"usage":reply.usage,"metrics":reply.metrics}));
        }
        return Ok(Value::Null);
    }
    Ok(
        json!({"id":id,"object":"chat.completion","model":"glimmer_1_5","choices":[{"index":0,"message":reply.message,"finish_reason":reply.finish_reason}],"usage":reply.usage,"timings":reply.timings,"metrics":reply.metrics}),
    )
}

fn idle_shutdown() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(IDLE_SHUTDOWN_HEADER, "1")],
        "soryu idle shutdown",
    )
        .into_response()
}

async fn chat(State(s): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(turn) = s.idle.begin() else {
        return idle_shutdown();
    };
    let cancel = CancellationToken::new();
    if body["stream"] != true {
        return match completion(s, body, None, &cancel).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => error(StatusCode::BAD_GATEWAY, e),
        };
    }
    let (tx, rx) = unbounded_channel();
    tokio::spawn(async move {
        let _turn = turn;
        tokio::select! {
            _=tx.closed()=>cancel.cancel(),
            r=completion(s,body,Some(&tx),&cancel)=>{
                if let Err(e)=r{let _=tx.send(json!({"error":{"message":e.to_string()}}));}
                let _=tx.send(Value::Null);
            }
        }
    });
    stream(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry_for(root: &Path, id: &str, dirty: bool) -> Arc<Entry> {
        let history = History::new(SessionId(id.to_owned()), "salt".to_owned(), vec![]);
        let memory = VcmStore::open(root, SessionId(id.to_owned()), vec![]).unwrap();
        let session = Session::restore(Snapshot::new(history, memory));
        if dirty {
            let mut s = session.snapshot();
            session.commit(&mut s);
        }
        Arc::new(Entry {
            session: Arc::new(session),
            tools: GatedTools {
                local: LocalSandboxExecutor::dummy(),
                hook: None,
            },
            serial: AsyncMutex::new(()),
            cancel: Mutex::new(CancellationToken::new()),
        })
    }
    fn push(map: &mut HashMap<String, Arc<Entry>>, root: &Path, id: &str, dirty: bool) {
        map.insert(id.to_owned(), entry_for(root, id, dirty));
    }
    fn fill(root: &Path, count: usize, dirty_id: Option<&str>) -> HashMap<String, Arc<Entry>> {
        let mut map = HashMap::new();
        for i in 0..count {
            let id = format!("id-{i}");
            push(&mut map, root, &id, dirty_id == Some(&id));
        }
        map
    }

    #[test]
    fn evicts_unused_over_limit_keeping_current() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 65, None);
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 64);
        assert!(map.contains_key("id-64"));
    }

    #[test]
    fn keeps_in_use_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 65, None);
        let held = map.get("id-1").unwrap().clone();
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 64);
        assert!(map.contains_key("id-1"));
        assert!(map.contains_key("id-64"));
        drop(held);
    }

    #[test]
    fn keeps_dirty_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 65, Some("id-2"));
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 64);
        assert!(map.contains_key("id-2"));
        assert!(map.contains_key("id-64"));
    }

    #[test]
    fn no_eviction_at_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 64, None);
        evict(&mut map, "id-63");
        assert_eq!(map.len(), 64);
    }

    fn fill_all_dirty_except(
        root: &Path,
        count: usize,
        except_id: &str,
    ) -> HashMap<String, Arc<Entry>> {
        let mut map = HashMap::new();
        for i in 0..count {
            let id = format!("id-{i}");
            push(&mut map, root, &id, id != except_id);
        }
        map
    }
    pub(super) fn project_for(root: &Path) -> Project {
        Project {
            agent: Arc::new(Agent::new(Splash::new(PathBuf::from("/")))),
            global: Arc::new(Catalog::default()),
            root: root.to_path_buf(),
            data: root.to_path_buf(),
            secret: blake3::hash(b"test"),
            hook: None,
            sessions: Mutex::new(HashMap::new()),
            contracts: AsyncMutex::new(()),
        }
    }

    #[test]
    fn keeps_all_in_use_except_one_evictable() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 65, None);
        let held: Vec<Arc<Entry>> = map
            .iter()
            .filter(|(id, _)| id.as_str() != "id-10")
            .map(|(_, entry)| entry.clone())
            .collect();
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 64);
        assert!(!map.contains_key("id-10"));
        for i in 0..65 {
            if i != 10 {
                assert!(map.contains_key(&format!("id-{i}")), "id-{i} should remain");
            }
        }
        drop(held);
    }

    #[test]
    fn keeps_all_dirty_except_one_evictable() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill_all_dirty_except(dir.path(), 65, "id-10");
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 64);
        assert!(!map.contains_key("id-10"));
        for i in 0..65 {
            if i != 10 {
                assert!(map.contains_key(&format!("id-{i}")), "id-{i} should remain");
            }
        }
    }

    #[test]
    fn evicts_many_over_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 100, None);
        evict(&mut map, "id-99");
        assert_eq!(map.len(), 64);
        assert!(map.contains_key("id-99"));
    }

    #[test]
    fn keeps_current_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill(dir.path(), 65, Some("id-64"));
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 64);
        assert!(map.contains_key("id-64"));
    }

    #[test]
    fn no_eviction_when_all_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = fill_all_dirty_except(dir.path(), 65, "none");
        evict(&mut map, "id-64");
        assert_eq!(map.len(), 65);
    }

    #[test]
    fn create_and_fork_flatten_sampling_and_reject_invalid() {
        let create: Create = serde_json::from_value(json!({
            "workdir": "/tmp",
            "temperature": 1.0,
            "top_p": 0.95,
            "top_k": 64
        }))
        .unwrap();
        assert_eq!(create.sampling.temperature, Some(1.0));
        assert_eq!(create.sampling.top_p, Some(0.95));
        assert_eq!(create.sampling.top_k, Some(64));
        assert!(create.sampling.validate().is_ok());
        let bad: Create =
            serde_json::from_value(json!({"workdir": "/tmp", "temperature": -0.1})).unwrap();
        assert!(bad.sampling.validate().is_err());
        let fork: Fork =
            serde_json::from_value(json!({"history_version": 1, "temperature": 1.0})).unwrap();
        assert_eq!(fork.sampling.temperature, Some(1.0));
        assert!(fork.sampling.top_p.is_none() && fork.sampling.top_k.is_none());
        let bad: Fork =
            serde_json::from_value(json!({"history_version": 1, "top_p": 1.5})).unwrap();
        assert!(bad.sampling.validate().is_err());
        // Why: A wrong JSON type for top_k is a deserialization (422) failure, not a value (400) failure.
        assert!(
            serde_json::from_value::<Fork>(json!({"history_version": 1, "top_k": "64"})).is_err()
        );
    }
    #[test]
    fn save_clears_dirty_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let project = project_for(dir.path());
        let entry = entry_for(dir.path(), "id-1", true);
        assert!(entry.session.is_dirty());
        project.save(&entry).unwrap();
        assert!(!entry.session.is_dirty());
        assert!(dir.path().join("id-1.json").try_exists().unwrap());
        let mut s = entry.session.snapshot();
        entry.session.commit(&mut s);
        assert!(entry.session.is_dirty());
        project.save(&entry).unwrap();
        assert!(!entry.session.is_dirty());
    }
}

use crate::{
    stream_guard::{InvalidRequestError, Reply, StreamGuard, Trip},
    types::{Effort, TurnEnvelope},
};
use anyhow::{Context, Result, bail, ensure};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::{Request, StatusCode, body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde_json::{Value, json};
use std::{net::Shutdown, os::unix::net::UnixStream as Socket, path::PathBuf, time::Duration};
use tokio::{
    net::UnixStream,
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

const CHAT: &str = "/v1/chat/completions";
// Why: Instead of matching the HTTP error message text, carry the status code
// as a typed error so a continuation rejection can be distinguished from
// timeouts, 5xx failures and disconnects. Reason: string matching would
// conflate 408/504 and server errors with client rejections.
#[derive(Debug)]
pub struct HttpClientError {
    pub code: StatusCode,
    pub message: String,
}
impl std::fmt::Display for HttpClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Splash HTTP {}: {}", self.code, self.message)
    }
}
impl std::error::Error for HttpClientError {}

#[derive(Debug)]
pub struct RepeatedGeneration;
impl std::fmt::Display for RepeatedGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("repetition persisted after intervention")
    }
}
impl std::error::Error for RepeatedGeneration {}

const MAX_FRAME: usize = 8 * 1024 * 1024;
const LIMIT: Duration = Duration::from_secs(1200);
pub const MAX_CONTINUATIONS: usize = 2;

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    #[serde(flatten)]
    pub turn: TurnEnvelope,
    pub kind: &'static str,
    pub data: Value,
}
pub type Observer<'a> = dyn FnMut(Event) + Send + 'a;
pub(crate) fn emit(
    turn: &mut TurnEnvelope,
    observer: &mut Observer<'_>,
    kind: &'static str,
    data: Value,
) {
    turn.event_seq += 1;
    observer(Event {
        turn: turn.clone(),
        kind,
        data,
    });
}

pub trait InferenceBackend: Send + Sync {
    fn count(&self, body: &Value) -> impl Future<Output = Result<u32>> + Send;
    fn infer(
        &self,
        body: Value,
        turn: &mut TurnEnvelope,
        cancel: &CancellationToken,
        observer: &mut Observer<'_>,
    ) -> impl Future<Output = Result<Reply>> + Send;
}

#[derive(Clone)]
pub struct Splash {
    path: PathBuf,
}

#[derive(Clone, Copy, Default)]
struct Skip {
    reasoning: usize,
    text: usize,
}

struct Exchange {
    socket: Socket,
    body: Incoming,
}
impl Drop for Exchange {
    fn drop(&mut self) {
        // Why: Instead of waiting for the HTTP driver to drop, shut down the socket synchronously on cancellation.
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}
impl Splash {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    async fn send(&self, path: &str, body: Option<&Value>) -> Result<Exchange> {
        let payload = body
            .map(serde_json::to_vec)
            .transpose()?
            .unwrap_or_default();
        let payload = Bytes::from(payload);
        for retry in 0..=5 {
            // Why: Name the socket and keep the original error visible in Display, so callers using to_string() can tell what failed to connect.
            let socket = match UnixStream::connect(&self.path).await {
                Ok(socket) => socket,
                Err(e) => {
                    let msg = format!("Splash に接続できません {}: {}", self.path.display(), e);
                    return Err(anyhow::Error::new(e).context(msg));
                }
            };
            let socket = socket.into_std()?;
            let io = UnixStream::from_std(socket.try_clone()?)?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(io)).await?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let request = Request::builder()
                .method(if body.is_some() { "POST" } else { "GET" })
                .uri(path)
                .header("Host", "localhost")
                .header("Content-Type", "application/json")
                .header("Connection", "close")
                .body(Full::new(payload.clone()))?;
            let response = sender.send_request(request).await?;
            let code = response.status();
            if code == StatusCode::SERVICE_UNAVAILABLE && retry < 5 {
                drop(response);
                sleep(Duration::from_millis(20 * (retry + 1))).await;
                continue;
            }
            let mut exchange = Exchange {
                socket,
                body: response.into_body(),
            };
            if !code.is_success() {
                let mut msg = String::new();
                if let Some(Ok(f)) = exchange.body.frame().await
                    && let Some(bytes) = f.data_ref()
                {
                    msg = String::from_utf8_lossy(&bytes[..bytes.len().min(500)]).into_owned();
                }
                return Err(anyhow::Error::new(HttpClientError { code, message: msg }));
            }
            return Ok(exchange);
        }
        unreachable!()
    }

    pub async fn json(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        self.json_with_timeout(path, body, Duration::from_secs(120))
            .await
    }

    // Why: Wrap only the timeout, so inner send errors propagate unchanged and typed-error downcasts stay intact.
    pub(crate) async fn json_with_timeout(
        &self,
        path: &str,
        body: Option<&Value>,
        limit: Duration,
    ) -> Result<Value> {
        match timeout(limit, async {
            let mut response = self.send(path, body).await?;
            let mut buf = BytesMut::new();
            while let Some(frame) = response.body.frame().await {
                if let Some(data) = frame?.data_ref() {
                    ensure!(buf.len() + data.len() <= MAX_FRAME, "oversize response");
                    buf.extend_from_slice(data)
                }
            }
            Ok(serde_json::from_slice(&buf)?)
        })
        .await
        {
            Ok(result) => result,
            Err(e) => Err(anyhow::Error::new(e).context(format!(
                "{} への応答ボディを {} 秒待ったが、ソケット {} から応答が来なかった",
                path,
                limit.as_secs(),
                self.path.display()
            ))),
        }
    }

    async fn settle(&self) -> Option<f64> {
        let start = Instant::now();
        timeout(Duration::from_millis(500), async {
            loop {
                let status = self.json("/status", None).await.ok()?;
                if status["state"]["active_lanes"] == 0
                    && status["active_requests"].as_array()?.is_empty()
                {
                    return Some(start.elapsed().as_secs_f64() * 1000.);
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .ok()
        .flatten()
    }

    async fn attempt(
        &self,
        body: &Value,
        turn: &mut TurnEnvelope,
        observer: &mut Observer<'_>,
        mut skip: Skip,
    ) -> Result<std::result::Result<Reply, Trip>> {
        let mut stream = self.send(CHAT, Some(body)).await?;
        if turn.attempt_id > 0 {
            emit(turn, observer, "retry_accepted", Value::Null);
        }
        let mut buf = BytesMut::new();
        let mut guard = StreamGuard::default();
        let trip = 'frames: loop {
            let next = stream.body.frame();
            let frame = if let Some(deadline) = guard.deadline() {
                match timeout_at(deadline, next).await {
                    Ok(f) => f,
                    Err(_) => break Trip::Silence,
                }
            } else {
                next.await
            };
            let frame = frame.context("missing [DONE]")??;
            let Some(data) = frame.data_ref() else {
                continue;
            };
            buf.extend_from_slice(data);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                ensure!(i <= MAX_FRAME, "oversize SSE frame");
                let line = buf.split_to(i + 1);
                let Some(data) = line.strip_prefix(b"data:") else {
                    continue;
                };
                if data.trim_ascii() == b"[DONE]" {
                    let reply = guard.complete(&body["tools"])?;
                    ensure!(
                        reply.usage["completion_tokens"].as_u64() <= body["max_tokens"].as_u64(),
                        "over output limit"
                    );
                    return Ok(Ok(reply));
                }
                let event: Value = serde_json::from_slice(data)?;
                if let Some(t) = guard.push(&event, Instant::now())? {
                    break 'frames t;
                }
                let delta = &event["choices"][0]["delta"];
                // Why: Reasoning must reach the client before the answer it precedes, so it is emitted first when a delta carries both.
                if let Some(reasoning) = delta["reasoning_content"]
                    .as_str()
                    .map(|s| unsent(s, &mut skip.reasoning))
                    .filter(|s| !s.is_empty())
                {
                    emit(turn, observer, "reasoning", Value::String(reasoning.into()));
                }
                if let Some(text) = delta["content"]
                    .as_str()
                    .map(|s| unsent(s, &mut skip.text))
                    .filter(|s| !s.is_empty())
                {
                    emit(turn, observer, "text", Value::String(text.into()));
                }
            }
            ensure!(buf.len() <= MAX_FRAME, "unterminated SSE frame");
        };
        let detected = Instant::now();
        drop(stream);
        let disconnect_ms = detected.elapsed().as_secs_f64() * 1000.;
        let settle_ms = self.settle().await;
        // Why: Keep any usage and timings already received before the trip, so an interrupted turn is not recorded as zero tokens.
        emit(
            turn,
            observer,
            "guard",
            json!({"trip":trip,"usage_incomplete":true,"disconnect_ms":disconnect_ms,"settle_ms":settle_ms,"usage":guard.usage,"timings":guard.timings}),
        );
        Ok(Err(trip))
    }
}

// Why: A continued reply replays the whole output, so the part already sent must not reach the client twice.
fn unsent<'a>(text: &'a str, skip: &mut usize) -> &'a str {
    let mut idx = text.len().min(*skip);
    while !text.is_char_boundary(idx) {
        idx += 1;
    }
    *skip = skip.saturating_sub(text.len());
    &text[idx..]
}

fn prepare(body: &mut Value, turn: &TurnEnvelope) -> Result<()> {
    ensure!(!turn.cache_salt.is_empty(), "empty trust scope");
    ensure!(
        body["messages"].as_array().is_some_and(|a| !a.is_empty()),
        "messages required"
    );
    body["cache_salt"] = turn.cache_salt.clone().into();
    body["stream"] = true.into();
    body["stream_options"] = json!({"include_usage":true});
    let obj = body.as_object_mut().context("expected request")?;
    obj.entry("model").or_insert(json!("glimmer_1_5"));
    obj.entry("reasoning_effort")
        .or_insert_with(|| json!(Effort::default()));
    obj.entry("temperature").or_insert(json!(0));
    let max = obj
        .entry("max_tokens")
        .or_insert(json!(16384))
        .as_u64()
        .context("invalid output limit")?;
    ensure!(
        (1..=u64::from(crate::vcm::MAX_OUTPUT)).contains(&max),
        "invalid output limit"
    );
    if max == 16384 && matches!(obj["reasoning_effort"].as_str(), Some("high" | "xhigh")) {
        obj.entry("thinking_token_budget").or_insert(json!(12288));
    }
    Ok(())
}

pub const RETRIES: [&str; 2] = [
    "Repeated or stalled output was interrupted. Change strategy and continue briefly without repeating earlier text.",
    "No partial tool ran. Abandon the previous approach. Compute repeated data with a short script instead of listing it. Use a single small action and inspect its result before continuing.",
];

pub fn intervene(body: &mut Value, note: &str) -> Result<()> {
    body["messages"]
        .as_array_mut()
        .context("messages required")?
        .push(json!({"role":"user","content":note}));
    body["repetition_penalty"] = json!(1.08);
    Ok(())
}

// Why: Instead of matching error text, use typed errors to recognise a
// continuation rejection. Reason: only HTTP 4xx except 408 and an
// invalid_request_error before output are rejections; timeouts, 5xx,
// disconnects and later SSE errors must not fall back.
fn is_continuation_rejection(e: &anyhow::Error) -> bool {
    if let Some(http) = e.downcast_ref::<HttpClientError>() {
        return (400..=499).contains(&http.code.as_u16())
            && http.code != StatusCode::REQUEST_TIMEOUT;
    }
    e.downcast_ref::<InvalidRequestError>().is_some()
}

impl InferenceBackend for Splash {
    async fn count(&self, body: &Value) -> Result<u32> {
        let v = self
            .json("/v1/chat/completions/count_tokens", Some(body))
            .await?;
        Ok(u32::try_from(
            v["input_tokens"].as_u64().context("invalid token count")?,
        )?)
    }
    async fn infer(
        &self,
        mut body: Value,
        turn: &mut TurnEnvelope,
        cancel: &CancellationToken,
        observer: &mut Observer<'_>,
    ) -> Result<Reply> {
        prepare(&mut body, turn)?;
        let mut continuations = 0usize;
        let mut skip = Skip::default();
        let mut deadline = Instant::now() + LIMIT;
        // Why: Instead of discarding a completed length reply when its
        // continuation is rejected, keep it so the client can fall back to
        // the already-sent output. Reason: the continuation request may be
        // refused after the first reply was already delivered.
        let mut last_length: Option<Reply> = None;
        loop {
            let result = tokio::select! {
                biased;
                _=cancel.cancelled()=>Err(anyhow::anyhow!("cancelled")),
                r=timeout_at(deadline,self.attempt(&body,turn,observer,skip))=>r.context("turn timed out").and_then(|v|v)
            };
            match result {
                Ok(Ok(reply)) => {
                    emit(
                        turn,
                        observer,
                        "usage",
                        json!({"usage":reply.usage,"timings":reply.timings,"finish_reason":reply.finish_reason,
                        "effort":body["reasoning_effort"],"temperature":body["temperature"],
                        "top_p":body["top_p"],"top_k":body["top_k"],"max_tokens":body["max_tokens"],"thinking_token_budget":body["thinking_token_budget"]}),
                    );
                    if reply.finish_reason == "length"
                        && turn.attempt_id == 0
                        && continuations < MAX_CONTINUATIONS
                        && let Some(tokens) = &reply.continuation
                    {
                        let mut base = body.clone();
                        if let Some(obj) = base.as_object_mut() {
                            obj.remove("continuation");
                        }
                        let counted = tokio::select! {
                            biased;
                            _=cancel.cancelled()=>Err(anyhow::anyhow!("cancelled")),
                            result=timeout_at(deadline,self.count(&base))=>result.context("turn timed out").and_then(|v| v)
                        };
                        match counted {
                            Ok(count)
                                if u64::from(count)
                                    + tokens.len() as u64
                                    + body["max_tokens"].as_u64().unwrap()
                                    <= 262144 =>
                            {
                                emit(
                                    turn,
                                    observer,
                                    "continuation",
                                    json!({"count":continuations + 1,"tokens":tokens.len()}),
                                );
                                body["continuation"] = json!(tokens.clone());
                                let sent =
                                    |key: &str| reply.message[key].as_str().map_or(0, str::len);
                                skip = Skip {
                                    reasoning: sent("reasoning_content"),
                                    text: sent("content"),
                                };
                                last_length = Some(reply.clone());
                                continuations += 1;
                                deadline = Instant::now() + LIMIT;
                                continue;
                            }
                            Err(e) if cancel.is_cancelled() => return Err(e),
                            _ => {}
                        }
                    }
                    return Ok(reply);
                }
                Ok(Err(t)) => {
                    // Why: Instead of keeping a previous length reply after a
                    // guard trip, clear it when intervention removes
                    // continuation. Reason: GuardRetry sets attached = FALSE,
                    // so a later non-continuation request must not fall back
                    // to the stale length reply.
                    if let Some(obj) = body.as_object_mut() {
                        obj.remove("continuation");
                    }
                    last_length = None;
                    if turn.attempt_id as usize >= RETRIES.len() {
                        if t == Trip::Repetition {
                            return Err(RepeatedGeneration.into());
                        }
                        bail!("stream guard repeated: {t:?}")
                    }
                    intervene(&mut body, RETRIES[turn.attempt_id as usize])?;
                    turn.attempt_id += 1;
                    let tokens = tokio::select! {
                        _=cancel.cancelled()=>bail!("cancelled"),
                        result=timeout_at(deadline,self.count(&body))=>result.context("turn timed out")??
                    };
                    ensure!(
                        u64::from(tokens) + body["max_tokens"].as_u64().unwrap() <= 262144,
                        "retry would overflow context"
                    );
                    skip = Skip::default();
                }
                Err(e) => {
                    // Why: Instead of reporting a rejected continuation as an
                    // incomplete turn, return the previous length reply so
                    // Agent::run can switch to the truncated-output
                    // instruction. Reason: only a client rejection before new
                    // output is safe to fall back on; cancellation, timeouts,
                    // 5xx and disconnects must still fail.
                    if !cancel.is_cancelled()
                        && let Some(previous) = &last_length
                        && is_continuation_rejection(&e)
                    {
                        return Ok(previous.clone());
                    }
                    emit(
                        turn,
                        observer,
                        "incomplete",
                        json!({"usage_incomplete":true}),
                    );
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn json_timeout_reports_request_and_socket_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let client = Splash::new(path.clone());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // Hold the connection without writing, so the client times out.
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(stream);
        });
        let err = client
            .json_with_timeout("/status", None, Duration::from_secs(1))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/status"), "expected request path in: {msg}");
        assert!(
            msg.contains(&path.display().to_string()),
            "expected socket path in: {msg}"
        );
        assert!(
            msg.contains("応答ボディを 1 秒待った"),
            "expected waited-for wording in: {msg}"
        );
        server.abort();
    }
}

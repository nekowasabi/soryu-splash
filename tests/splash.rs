use serde_json::{Value, json};
use soryu::{
    splash::{InferenceBackend, Splash, intervene},
    types::{HistoryVersion, SessionId, TurnEnvelope},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::{Duration, Instant, timeout},
};
use tokio_util::sync::CancellationToken;

fn setup() -> (tempfile::TempDir, UnixListener, Splash, TurnEnvelope, Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let sock = UnixListener::bind(&path).unwrap();
    let turn = TurnEnvelope::new(SessionId("a".into()), HistoryVersion(7), 10, "scope".into());
    let body = json!({"cache_salt":"wrong","messages":[{"role":"user","content":"<think>"}]});
    (dir, sock, Splash::new(path), turn, body)
}
async fn receive(listener: &UnixListener) -> (UnixStream, Value) {
    let (c, _) = listener.accept().await.unwrap();
    let mut f = BufReader::new(c);
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(f.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = len.trim().parse().unwrap()
        }
    }
    let mut data = vec![0; length];
    f.read_exact(&mut data).await.unwrap();
    (f.into_inner(), serde_json::from_slice(&data).unwrap())
}
#[tokio::test]
async fn fragmented_sse_after_busy_includes_usage() {
    let (_dir, sock, client, mut turn, body) = setup();
    let responder = tokio::spawn(async move {
        let (mut c, body) = receive(&sock).await;
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["cache_salt"], "scope");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["thinking_token_budget"], 12288);
        c.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let (mut c, again) = receive(&sock).await;
        assert_eq!(body, again);
        let data = concat!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            ": hello\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"<think>日本\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"timings\":{\"prompt_ms\":2,\"predicted_ms\":5}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n"
        );
        for chunk in data.as_bytes().chunks(7) {
            c.write_all(chunk).await.unwrap();
        }
    });
    let start = Instant::now();
    let reply = client
        .infer(body, &mut turn, &CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    responder.await.unwrap();
    assert!(start.elapsed() >= Duration::from_millis(20));
    assert_eq!(reply.message["content"], "<think>日本");
    assert_eq!(reply.usage["completion_tokens"], 4);
}
#[tokio::test]
async fn cancellation_closes_body_and_marks_usage_unknown() {
    let (_dir, sock, client, mut turn, body) = setup();
    let token = CancellationToken::new();
    let mut events = Vec::new();
    let serve = async {
        let (mut c, _) = receive(&sock).await;
        c.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n").await.unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), c.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let mut watch = |e: soryu::splash::Event| {
        if e.kind == "text" {
            token.cancel();
        }
        events.push(e);
    };
    let ((), r) = tokio::join!(serve, client.infer(body, &mut turn, &token, &mut watch));
    assert!(r.is_err());
    assert_eq!(events.last().unwrap().data["usage_incomplete"], true);
}
#[tokio::test]
async fn retry_is_tail_only_and_fork_inherits_scope() {
    let (_dir, _, _, turn, mut body) = setup();
    let first = body["messages"].clone();
    intervene(&mut body, soryu::splash::RETRIES[0]).unwrap();
    assert_eq!(body["messages"][0], first[0]);
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(body["repetition_penalty"], 1.08);
    assert_eq!(
        turn.child(SessionId("b".into())).cache_salt,
        turn.cache_salt
    );
}

#[tokio::test]
async fn incomplete_and_error_events_never_commit() {
    for end in [
        "",
        "data: {\"error\":{\"message\":\"failed\"}}\n\ndata: [DONE]\n\n",
        "data: [DONE]\n\n",
    ] {
        let (_dir, sock, client, mut turn, body) = setup();
        let responder = async {
            let (mut c, _) = receive(&sock).await;
            c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\"}},\"finish_reason\":\"stop\"}}]}}\n\n{end}").as_bytes()).await.unwrap();
        };
        let mut kinds = Vec::new();
        let mut observe = |e: soryu::splash::Event| kinds.push(e.kind);
        let token = CancellationToken::new();
        let ((), r) = tokio::join!(
            responder,
            client.infer(body, &mut turn, &token, &mut observe)
        );
        assert!(r.is_err());
        assert_eq!(kinds, ["text", "incomplete"]);
    }
}

#[tokio::test]
async fn reasoning_deltas_arrive_in_order_before_text() {
    let (_dir, sock, client, mut turn, body) = setup();
    let responder = tokio::spawn(async move {
        let (mut c, _) = receive(&sock).await;
        let data = concat!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"first\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"second\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"third\",\"content\":\"answer\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"timings\":{\"prompt_ms\":2,\"predicted_ms\":5}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n"
        );
        c.write_all(data.as_bytes()).await.unwrap();
    });
    let mut events = Vec::new();
    let mut observe = |e: soryu::splash::Event| events.push((e.kind, e.data));
    let reply = client
        .infer(body, &mut turn, &CancellationToken::new(), &mut observe)
        .await
        .unwrap();
    responder.await.unwrap();
    // Why: The purpose is the order of reasoning and text, so only those events are compared; a successful infer also emits a usage event.
    let relevant: Vec<(&str, Value)> = events
        .iter()
        .filter(|(kind, _)| matches!(*kind, "reasoning" | "text"))
        .map(|(kind, data)| (*kind, data.clone()))
        .collect();
    assert_eq!(
        relevant,
        [
            ("reasoning", json!("first")),
            ("reasoning", json!("second")),
            ("reasoning", json!("third")),
            ("text", json!("answer")),
        ]
    );
    assert_eq!(reply.message["reasoning_content"], "firstsecondthird");
    assert_eq!(reply.message["content"], "answer");
}

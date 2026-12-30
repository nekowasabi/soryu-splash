use anyhow::Result;
use serde_json::{Value, json};
use soryu::{
    agent::{Agent, History, Session, Status},
    splash::{InferenceBackend, Splash, intervene},
    tools::{ToolExecutor, ToolOutput},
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
        assert_eq!(body["reasoning_effort"], "xhigh");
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

async fn receive_req(listener: &UnixListener) -> (UnixStream, String, Value) {
    let (c, _) = listener.accept().await.unwrap();
    let mut f = BufReader::new(c);
    let mut first = String::new();
    assert!(f.read_line(&mut first).await.unwrap() > 0);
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
    if length == 0 {
        return (f.into_inner(), first, Value::Null);
    }
    let mut data = vec![0; length];
    f.read_exact(&mut data).await.unwrap();
    (
        f.into_inner(),
        first,
        serde_json::from_slice(&data).unwrap(),
    )
}
fn sse_line(v: Value) -> String {
    format!("data: {}\n\n", v)
}
fn http_error_response(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}
fn status_response() -> Vec<u8> {
    let body = json!({"state":{"active_lanes":0},"active_requests":[]}).to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes()
}
fn count_response(input: u64) -> Vec<u8> {
    let body = json!({"input_tokens": input}).to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes()
}
fn length_script(content: &str, continuation: Option<Value>) -> String {
    let mut s = sse_line(json!({"choices":[{"delta":{"content":content}}]}));
    s += &sse_line(
        json!({"choices":[{"delta":{},"finish_reason":"length"}],"timings":{"prompt_ms":2,"predicted_ms":5}}),
    );
    let usage = if let Some(c) = continuation {
        json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":4},"metrics":{"continuation":c}})
    } else {
        json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":4}})
    };
    s += &sse_line(usage);
    s += "data: [DONE]\n\n";
    s
}
fn stop_script(content: &str) -> String {
    let mut s = sse_line(json!({"choices":[{"delta":{"content":content}}]}));
    s += &sse_line(
        json!({"choices":[{"delta":{},"finish_reason":"stop"}],"timings":{"prompt_ms":2,"predicted_ms":5}}),
    );
    s += &sse_line(json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":4}}));
    s += "data: [DONE]\n\n";
    s
}
fn repeated_script() -> String {
    let mut s = String::new();
    for _ in 0..200 {
        s += &sse_line(json!({"choices":[{"delta":{"content":"repeat\n"}}]}));
    }
    s
}

#[tokio::test]
async fn continuation_twice_then_tool_calls() {
    let (_dir, sock, client, mut turn, mut body) = setup();
    body["tools"] = json!([{"type":"function","function":{"name":"edit","parameters":{"type":"object","properties":{"edits":{"type":"array"}},"required":["edits"]}}}]);
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let second = length_script("Hello world", Some(json!([1, 2, 3, 4])));
    let mut third = sse_line(
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"edit","arguments":"{\"edits\":[{\"from\":\"a\""}}]}}]}),
    );
    third += &sse_line(
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":",\"to\":\"b\"}]}"}}]}}]}),
    );
    third += &sse_line(
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],"timings":{"prompt_ms":2,"predicted_ms":5}}),
    );
    third += &sse_line(json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":6}}));
    third += "data: [DONE]\n\n";
    let server = async {
        let mut chats = Vec::new();
        let mut counts = Vec::new();
        for (script, count) in [(first, 100), (second, 100)] {
            let (mut c, path, req) = receive_req(&sock).await;
            assert!(path.contains("/v1/chat/completions"));
            assert!(!path.contains("count_tokens"));
            chats.push(req);
            c.write_all(
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}", script).as_bytes(),
            )
            .await
            .unwrap();
            let (mut c, path, req) = receive_req(&sock).await;
            assert!(path.contains("count_tokens"));
            counts.push(req);
            c.write_all(&count_response(count)).await.unwrap();
        }
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}", third).as_bytes())
            .await
            .unwrap();
        (chats, counts)
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let ((chats, counts), reply) =
        tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "tool_calls");
    assert_eq!(reply.calls.len(), 1);
    assert_eq!(reply.calls[0].name, "edit");
    assert_eq!(
        reply.calls[0].arguments,
        json!({"edits":[{"from":"a","to":"b"}]})
    );
    assert_eq!(chats.len(), 3);
    assert_eq!(counts.len(), 2);
    assert!(chats[0].get("continuation").is_none());
    assert_eq!(chats[1]["continuation"], json!([1, 2, 3]));
    assert_eq!(chats[2]["continuation"], json!([1, 2, 3, 4]));
    assert_eq!(chats[0]["messages"], chats[1]["messages"]);
    assert_eq!(chats[0]["messages"], chats[2]["messages"]);
    assert_eq!(chats[0]["cache_salt"], chats[1]["cache_salt"]);
    assert_eq!(chats[0]["cache_salt"], chats[2]["cache_salt"]);
    assert!(counts[0].get("continuation").is_none());
    assert!(counts[1].get("continuation").is_none());
    let text: String = events
        .iter()
        .filter(|e| e.kind == "text")
        .map(|e| e.data.as_str().unwrap())
        .collect();
    assert_eq!(text, "Hello world");
    let conts: Vec<_> = events.iter().filter(|e| e.kind == "continuation").collect();
    assert_eq!(conts.len(), 2);
    assert_eq!(conts[0].data, json!({"count":1,"tokens":3}));
    assert_eq!(conts[1].data, json!({"count":2,"tokens":4}));
    assert_eq!(events.iter().filter(|e| e.kind == "usage").count(), 3);
}

#[tokio::test]
async fn third_length_returns_without_a_fourth_request() {
    let (_dir, sock, client, mut turn, body) = setup();
    let server = async {
        let mut chats = Vec::new();
        for (content, cont) in [
            ("one", json!([1])),
            ("one two", json!([1, 2])),
            ("one two three", json!([1, 2, 3])),
        ] {
            let (mut c, _, req) = receive_req(&sock).await;
            chats.push(req);
            c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    length_script(content, Some(cont))
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            if chats.len() < 3 {
                let (mut c, _, req) = receive_req(&sock).await;
                assert!(req.get("continuation").is_none());
                c.write_all(&count_response(100)).await.unwrap();
            }
        }
        chats
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (chats, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "length");
    assert_eq!(reply.continuation, Some(vec![1, 2, 3]));
    assert!(reply.metrics.get("continuation").is_none());
    assert_eq!(chats.len(), 3);
    assert_eq!(chats[1]["continuation"], json!([1]));
    assert_eq!(chats[2]["continuation"], json!([1, 2]));
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        2
    );
    assert_eq!(events.iter().filter(|e| e.kind == "usage").count(), 3);
}

#[tokio::test]
async fn window_exceeded_and_broken_continuation_do_not_continue() {
    for (content, cont, count) in [
        ("cut", Some(json!([1])), 262_000),
        ("cut", None, 100),
        ("cut", Some(json!([1, "x"])), 100),
        ("cut", Some(json!([4294967296_i64])), 100),
        ("cut", Some(json!([])), 100),
    ] {
        let (_dir, sock, client, mut turn, body) = setup();
        let window = cont.is_some() && count == 262_000;
        let server = async {
            let (mut c, _, req) = receive_req(&sock).await;
            c.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    length_script(content, cont)
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            if window {
                let (mut c, _, _) = receive_req(&sock).await;
                c.write_all(&count_response(count)).await.unwrap();
            }
            req
        };
        let token = CancellationToken::new();
        let mut observe = |_: soryu::splash::Event| {};
        let (req, reply) =
            tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
        let reply = reply.unwrap();
        assert_eq!(reply.finish_reason, "length");
        assert_eq!(
            reply.continuation,
            if count == 262_000 {
                Some(vec![1])
            } else {
                None
            }
        );
        assert!(reply.metrics.get("continuation").is_none());
        assert!(req.get("continuation").is_none());
    }
}

#[tokio::test]
async fn intervention_after_a_trip_does_not_continue() {
    let (_dir, sock, client, mut turn, body) = setup();
    let server = async {
        let mut chats = Vec::new();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        let _ = c
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    repeated_script()
                )
                .as_bytes(),
            )
            .await;
        let (mut c, path, _) = receive_req(&sock).await;
        assert!(path.contains("/status"));
        c.write_all(&status_response()).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                length_script("cut", Some(json!([1, 2])))
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        chats
    };
    let token = CancellationToken::new();
    let mut observe = |_: soryu::splash::Event| {};
    let (chats, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "length");
    assert_eq!(chats.len(), 2);
    assert!(chats[1].get("continuation").is_none());
    assert_eq!(chats[1]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        chats[1]["messages"][1]["content"],
        soryu::splash::RETRIES[0]
    );
    assert_eq!(chats[1]["repetition_penalty"], 1.08);
    assert_eq!(turn.attempt_id, 1);
}

#[tokio::test]
async fn repetition_during_continuation_removes_continuation_before_intervention() {
    let (_dir, sock, client, mut turn, body) = setup();
    let server = async {
        let mut chats = Vec::new();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                length_script("Hello ", Some(json!([1, 2, 3])))
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        let _ = c
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    repeated_script()
                )
                .as_bytes(),
            )
            .await;
        let (mut c, path, _) = receive_req(&sock).await;
        assert!(path.contains("/status"));
        c.write_all(&status_response()).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                stop_script("done")
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        chats
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (chats, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "stop");
    assert_eq!(chats.len(), 3);
    assert_eq!(chats[1]["continuation"], json!([1, 2, 3]));
    assert!(chats[2].get("continuation").is_none());
    assert_eq!(chats[2]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        chats[2]["messages"][1]["content"],
        soryu::splash::RETRIES[0]
    );
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        1
    );
}

#[tokio::test]
async fn intervention_after_continuation_trip_then_http_400_does_not_fallback() {
    let (_dir, sock, client, mut turn, body) = setup();
    let server = async {
        let mut chats = Vec::new();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                length_script("Hello ", Some(json!([1, 2, 3])))
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        let _ = c
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    repeated_script()
                )
                .as_bytes(),
            )
            .await;
        let (mut c, path, _) = receive_req(&sock).await;
        assert!(path.contains("/status"));
        c.write_all(&status_response()).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        chats.push(req);
        c.write_all(&http_error_response("400 Bad Request"))
            .await
            .unwrap();
        chats
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (chats, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    assert!(reply.is_err());
    assert_eq!(chats.len(), 3);
    assert_eq!(chats[1]["continuation"], json!([1, 2, 3]));
    assert!(chats[2].get("continuation").is_none());
    assert_eq!(chats[2]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        chats[2]["messages"][1]["content"],
        soryu::splash::RETRIES[0]
    );
    assert_eq!(chats[2]["repetition_penalty"], 1.08);
    assert_eq!(turn.attempt_id, 1);
    assert_eq!(events.iter().filter(|e| e.kind == "incomplete").count(), 1);
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        1
    );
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

#[tokio::test]
async fn continuation_does_not_repeat_reasoning() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = sse_line(json!({"choices":[{"delta":{"reasoning_content":"思考"}}]}))
        + &length_script("Hello ", Some(json!([1, 2, 3])));
    let second = sse_line(json!({"choices":[{"delta":{"reasoning_content":"思"}}]}))
        + &sse_line(json!({"choices":[{"delta":{"reasoning_content":"考の続き"}}]}))
        + &stop_script("Hello world");
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{second}").as_bytes())
            .await
            .unwrap();
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (_, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    assert_eq!(reply.unwrap().message["reasoning_content"], "思考の続き");
    let joined = |kind: &str| -> String {
        events
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.data.as_str().unwrap())
            .collect()
    };
    assert_eq!(joined("reasoning"), "思考の続き");
    assert_eq!(joined("text"), "Hello world");
}

#[tokio::test]
async fn first_continuation_http_400_returns_initial_length() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, second) = receive_req(&sock).await;
        c.write_all(&http_error_response("400 Bad Request"))
            .await
            .unwrap();
        second
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (second, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "length");
    assert_eq!(reply.continuation, Some(vec![1, 2, 3]));
    assert_eq!(reply.message["content"], "Hello ");
    assert_eq!(second["continuation"], json!([1, 2, 3]));
    assert!(events.iter().filter(|e| e.kind == "incomplete").count() == 0);
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        1
    );
}

#[tokio::test]
async fn second_continuation_http_400_returns_first_continuation_length() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let second = length_script("Hello world", Some(json!([1, 2, 3, 4])));
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{second}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, third) = receive_req(&sock).await;
        c.write_all(&http_error_response("400 Bad Request"))
            .await
            .unwrap();
        third
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (third, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "length");
    assert_eq!(reply.continuation, Some(vec![1, 2, 3, 4]));
    assert_eq!(reply.message["content"], "Hello world");
    assert_eq!(third["continuation"], json!([1, 2, 3, 4]));
    assert!(events.iter().filter(|e| e.kind == "incomplete").count() == 0);
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        2
    );
    let joined: String = events
        .iter()
        .filter(|e| e.kind == "text")
        .map(|e| e.data.as_str().unwrap())
        .collect();
    assert_eq!(joined, "Hello world");
}

#[tokio::test]
async fn continuation_sse_invalid_request_before_output_returns_previous_length() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let error =
        sse_line(json!({"error":{"type":"invalid_request_error","message":"bad continuation"}}))
            + "data: [DONE]\n\n";
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, second) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{error}").as_bytes())
            .await
            .unwrap();
        second
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (second, reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    let reply = reply.unwrap();
    assert_eq!(reply.finish_reason, "length");
    assert_eq!(reply.continuation, Some(vec![1, 2, 3]));
    assert_eq!(second["continuation"], json!([1, 2, 3]));
    assert!(events.iter().filter(|e| e.kind == "incomplete").count() == 0);
}

#[tokio::test]
async fn continuation_http_500_does_not_fallback() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&http_error_response("500 Internal Error"))
            .await
            .unwrap();
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let ((), reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    assert!(reply.is_err());
    assert_eq!(events.iter().filter(|e| e.kind == "incomplete").count(), 1);
}

#[tokio::test]
async fn continuation_disconnect_does_not_fallback() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                sse_line(json!({"choices":[{"delta":{"content":"world"}}]}))
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        drop(c);
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let ((), reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    assert!(reply.is_err());
    assert_eq!(events.iter().filter(|e| e.kind == "incomplete").count(), 1);
}

#[tokio::test]
async fn continuation_cancel_does_not_fallback() {
    let (_dir, sock, client, mut turn, body) = setup();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                sse_line(json!({"choices":[{"delta":{"content":"Hello world"}}]}))
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), c.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| {
        if e.kind == "text" && e.data.as_str() == Some("world") {
            token.cancel();
        }
        events.push(e);
    };
    let ((), reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    assert!(reply.is_err());
    assert_eq!(events.iter().filter(|e| e.kind == "incomplete").count(), 1);
}

#[tokio::test]
async fn initial_http_400_does_not_fallback() {
    let (_dir, sock, client, mut turn, body) = setup();
    let server = async {
        let (mut c, _, _) = receive_req(&sock).await;
        c.write_all(&http_error_response("400 Bad Request"))
            .await
            .unwrap();
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let ((), reply) = tokio::join!(server, client.infer(body, &mut turn, &token, &mut observe));
    assert!(reply.is_err());
    assert_eq!(events.iter().filter(|e| e.kind == "incomplete").count(), 1);
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        0
    );
}

struct NoopExecutor;
impl ToolExecutor for NoopExecutor {
    async fn execute(&self, _name: &str, _args: &Value) -> Result<ToolOutput> {
        Ok(ToolOutput::text("ok"))
    }
}

#[tokio::test]
async fn agent_run_falls_back_to_truncated_instruction_after_continuation_http_400() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let sock = UnixListener::bind(&path).unwrap();
    let agent = Agent::new(Splash::new(path));
    let mut history = History::new(
        SessionId("agent".into()),
        "scope".into(),
        vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":"goal"}),
        ],
    );
    history.require_verification = false;
    let session = Session::new(history, dir.path()).unwrap();
    let first = length_script("Hello ", Some(json!([1, 2, 3])));
    let server = async {
        let mut requests = Vec::new();
        let (mut c, _, req) = receive_req(&sock).await;
        requests.push(req);
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        requests.push(req);
        c.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{first}").as_bytes())
            .await
            .unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        requests.push(req);
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        requests.push(req);
        c.write_all(&http_error_response("400 Bad Request"))
            .await
            .unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        requests.push(req);
        c.write_all(&count_response(100)).await.unwrap();
        let (mut c, _, req) = receive_req(&sock).await;
        requests.push(req);
        c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                stop_script("done")
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        requests
    };
    let mut events = Vec::new();
    let token = CancellationToken::new();
    let mut observe = |e: soryu::splash::Event| events.push(e);
    let (requests, outcome) = tokio::join!(
        server,
        agent.run(&session, &NoopExecutor, None, &token, &mut observe)
    );
    let outcome = outcome.unwrap();
    assert_eq!(outcome.status, Status::Complete);
    assert_eq!(outcome.text, "done");
    assert_eq!(requests.len(), 6);
    assert!(requests[1].get("continuation").is_none());
    assert_eq!(requests[3]["continuation"], json!([1, 2, 3]));
    assert!(requests[5].get("continuation").is_none());
    assert_eq!(requests[5]["repetition_penalty"], 1.08);
    assert_eq!(
        requests[5]["messages"].as_array().unwrap().last().unwrap()["content"],
        "Output was truncated. Break the next action into smaller steps. No partial tool was run."
    );
    assert!(events.iter().filter(|e| e.kind == "incomplete").count() == 0);
    assert_eq!(
        events.iter().filter(|e| e.kind == "continuation").count(),
        1
    );
}

#[tokio::test]
async fn json_missing_socket_reports_path_and_connection_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing-s");
    let client = Splash::new(path.clone());
    let err = client.json("/status", None).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&path.display().to_string()),
        "expected socket path in: {msg}"
    );
    assert!(
        msg.contains("Splash に接続できません"),
        "expected connection wording in: {msg}"
    );
    assert!(
        msg.contains("No such file or directory") || msg.contains("os error 2"),
        "expected original io error in: {msg}"
    );
}

#[tokio::test]
async fn json_stale_socket_reports_path_and_connection_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let sock = UnixListener::bind(&path).unwrap();
    drop(sock);
    assert!(
        path.exists(),
        "stale socket file should remain after listener drop"
    );
    let client = Splash::new(path.clone());
    let err = client.json("/status", None).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&path.display().to_string()),
        "expected socket path in: {msg}"
    );
    assert!(
        msg.contains("Splash に接続できません"),
        "expected connection wording in: {msg}"
    );
    assert!(
        msg.contains("Connection refused")
            || msg.contains("os error 61")
            || msg.contains("os error 111"),
        "expected original io error in: {msg}"
    );
}

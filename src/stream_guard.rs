use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use tokio::time::Instant;

pub const SILENCE: Duration = Duration::from_secs(90);
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trip {
    Repetition,
    Silence,
    OutputLimit,
}
#[derive(Debug, Clone, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}
#[derive(Debug, Clone, Serialize)]
pub struct Reply {
    pub message: Value,
    pub calls: Vec<ToolCall>,
    pub finish_reason: String,
    pub usage: Value,
    pub timings: Value,
    pub metrics: Value,
    pub continuation: Option<Vec<u32>>,
}
#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
pub struct StreamGuard {
    content: String,
    reasoning: String,
    calls: BTreeMap<u64, PartialCall>,
    finish: Option<String>,
    usage: Value,
    timings: Value,
    metrics: Value,
    last: Option<Instant>,
    bytes: usize,
}

fn repeated(text: &str) -> bool {
    let s = text.as_bytes();
    if s.len() < 512 {
        return false;
    }
    let n = s.len();
    for period in 1..=256.min(n / 8) {
        let len = 512.max(period * 8);
        if s[n - 1] == s[n - 1 - period] && s[n - len + period..] == s[n - len..n - period] {
            return true;
        }
    }
    false
}

fn validate_calls(
    partial: BTreeMap<u64, PartialCall>,
    tools: &Value,
) -> Result<(Vec<ToolCall>, Vec<Value>)> {
    let mut calls = Vec::new();
    ensure!(!partial.is_empty(), "empty calls");
    let mut seen = HashSet::new();
    let mut wire = Vec::new();
    for (index, c) in partial {
        ensure!(
            index == calls.len() as u64 && !c.id.is_empty() && seen.insert(c.id.clone()),
            "invalid call id or index"
        );
        let args: Value = serde_json::from_str(&c.args).context("unfinished arguments")?;
        let schema = tools
            .as_array()
            .and_then(|tools| tools.iter().find(|t| t["function"]["name"] == c.name))
            .context("unknown tool")?["function"]
            .get("parameters")
            .context("missing tool schema")?;
        ensure!(
            args.is_object(),
            "expected an argument object for {}",
            c.name
        );
        if let Err(error) = jsonschema::validator_for(schema)?.validate(&args) {
            bail!(
                "invalid arguments for {} at {} (schema {})",
                c.name,
                error.instance_path(),
                error.schema_path()
            );
        }
        wire.push(
            json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.args}}),
        );
        calls.push(ToolCall {
            id: c.id,
            name: c.name,
            arguments: args,
        });
    }
    Ok((calls, wire))
}

fn extract_continuation(metrics: &mut Value) -> Option<Vec<u32>> {
    let obj = metrics.as_object_mut()?;
    let value = obj.remove("continuation")?;
    let arr = value.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut tokens = Vec::with_capacity(arr.len());
    for item in arr {
        let n = item.as_u64()?;
        tokens.push(u32::try_from(n).ok()?);
    }
    Some(tokens)
}

impl StreamGuard {
    pub fn deadline(&self) -> Option<Instant> {
        self.last.map(|t| t + SILENCE)
    }
    pub fn push(&mut self, event: &Value, now: Instant) -> Result<Option<Trip>> {
        if let Some(error) = event.get("error") {
            bail!("Splash SSE error: {error}")
        }
        if self.deadline().is_some_and(|t| now >= t) {
            return Ok(Some(Trip::Silence));
        }
        for (key, target) in [
            ("usage", &mut self.usage),
            ("timings", &mut self.timings),
            ("metrics", &mut self.metrics),
        ] {
            if let Some(v) = event.get(key).filter(|v| !v.is_null()) {
                *target = v.clone()
            }
        }
        let parts = event["choices"].as_array().context("missing choices")?;
        ensure!(parts.len() <= 1, "multiple choices");
        let Some(part) = parts.first() else {
            return Ok(None);
        };
        let delta = &part["delta"];
        if let Some(reason) = part["finish_reason"].as_str() {
            ensure!(
                self.finish.replace(reason.into()).is_none(),
                "multiple finishes"
            )
        }
        let mut progress = 0;
        for (key, text) in [
            ("content", &mut self.content),
            ("reasoning_content", &mut self.reasoning),
        ] {
            if let Some(s) = delta[key].as_str().filter(|s| !s.is_empty()) {
                progress += s.len();
                text.push_str(s);
                if repeated(text) {
                    return Ok(Some(Trip::Repetition));
                }
            }
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for c in calls {
                let i = c["index"].as_u64().context("missing tool index")?;
                ensure!(i < 128, "too many calls");
                let b = self.calls.entry(i).or_default();
                for (v, dst) in [
                    (&c["id"], &mut b.id),
                    (&c["function"]["name"], &mut b.name),
                    (&c["function"]["arguments"], &mut b.args),
                ] {
                    if let Some(s) = v.as_str() {
                        progress += s.len();
                        dst.push_str(s);
                    }
                }
                if repeated(&b.args) {
                    return Ok(Some(Trip::Repetition));
                }
            }
        }
        if progress > 0 {
            ensure!(
                self.finish.is_none() || part["finish_reason"].is_string(),
                "data after finish"
            );
            self.last = Some(now);
        }
        self.bytes += progress;
        Ok((self.bytes > MAX_BYTES).then_some(Trip::OutputLimit))
    }

    pub fn complete(self, tools: &Value) -> Result<Reply> {
        let mut reason = self.finish.context("missing finish_reason")?;
        ensure!(
            matches!(reason.as_str(), "stop" | "tool_calls" | "length"),
            "unexpected finish: {reason}"
        );
        ensure!(
            self.usage["prompt_tokens"].is_u64()
                && self.usage["completion_tokens"].is_u64()
                && self.timings["prompt_ms"].is_number()
                && self.timings["predicted_ms"].is_number(),
            "missing usage or timings"
        );
        let mut message = json!({"role":"assistant","content":self.content});
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = self.reasoning.into()
        }
        let mut calls = Vec::new();
        if reason == "tool_calls" {
            match validate_calls(self.calls, tools) {
                Ok((batch, wire)) => {
                    calls = batch;
                    message["tool_calls"] = wire.into();
                }
                Err(e) => {
                    return Ok(Reply {
                        message: json!({"role":"assistant","content":e.to_string()}),
                        calls,
                        finish_reason: "invalid_tool".into(),
                        usage: self.usage,
                        timings: self.timings,
                        metrics: self.metrics,
                        continuation: None,
                    });
                }
            }
        } else if reason == "stop" {
            ensure!(self.calls.is_empty(), "tool without tool_calls finish");
            if self.content.trim().is_empty() {
                reason = "empty".into();
            }
        }
        let mut metrics = self.metrics;
        let continuation = if reason == "length" {
            extract_continuation(&mut metrics)
        } else {
            None
        };
        Ok(Reply {
            message,
            calls,
            finish_reason: reason,
            usage: self.usage,
            timings: self.timings,
            metrics,
            continuation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(delta: Value) -> Value {
        json!({"choices":[{"delta":delta,"finish_reason":null}]})
    }
    fn finish(g: &mut StreamGuard, reason: &str) {
        g.push(&json!({"choices":[{"delta":{},"finish_reason":reason}],"timings":{"prompt_ms":5,"predicted_ms":15}}),Instant::now()).unwrap();
        g.push(
            &json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
            Instant::now(),
        )
        .unwrap();
    }
    fn tool(args: &str) -> Value {
        event(
            json!({"tool_calls":[{"index":0,"id":"call","function":{"name":"edit","arguments":args}}]}),
        )
    }
    fn tools() -> Value {
        json!([{"type":"function","function":{"name":"edit","parameters":{"type":"object","properties":{"edits":{"type":"array"}},"required":["edits"]}}}])
    }
    #[test]
    fn repeating_text_reasoning_and_string_arguments() {
        for channel in ["content", "reasoning_content", "args"] {
            let mut guard = StreamGuard::default();
            let mut detected = None;
            for i in 0..552 {
                let d = if channel == "args" {
                    json!({"tool_calls":[{"index":0,"function":{"arguments":"repeat\\n"}}]})
                } else {
                    json!({(channel):"repeat\n"})
                };
                if guard.push(&event(d), Instant::now()).unwrap() == Some(Trip::Repetition) {
                    detected = Some(i);
                    break;
                }
            }
            assert!(detected.is_some_and(|i| i < 100));
        }
    }
    #[test]
    fn table_and_literal_are_not_loops() {
        let mut guard = StreamGuard::default();
        for i in 0..500 {
            let chunk = format!("| test_{i} | <think> | 1234567890 |\n");
            assert_eq!(
                guard
                    .push(&event(json!({"content":chunk})), Instant::now())
                    .unwrap(),
                None
            )
        }
        finish(&mut guard, "stop");
        assert!(
            guard.complete(&Value::Null).unwrap().message["content"]
                .as_str()
                .unwrap()
                .contains("<think>")
        )
    }
    #[test]
    fn slow_prefill_does_not_count_as_a_stalled_tool() {
        let mut g = StreamGuard::default();
        let t = Instant::now();
        g.push(&event(json!({"role":"assistant"})), t).unwrap();
        assert_eq!(
            g.push(
                &event(json!({"content":"started"})),
                t + Duration::from_secs(200)
            )
            .unwrap(),
            None
        );
    }
    #[test]
    fn empty_keepalives_do_not_reset_stall_timer() {
        let mut g = StreamGuard::default();
        let start = Instant::now();
        g.push(&tool(""), start).unwrap();
        for sec in 1..90 {
            assert_eq!(
                g.push(
                    &event(json!({"content":""})),
                    start + Duration::from_secs(sec)
                )
                .unwrap(),
                None
            )
        }
        assert_eq!(
            g.push(&event(json!({})), start + SILENCE).unwrap(),
            Some(Trip::Silence)
        );
    }
    #[test]
    fn malformed_second_call_rejects_whole_batch_but_keeps_usage() {
        let mut guard = StreamGuard::default();
        let args = json!({"edits":[]}).to_string();
        guard.push(&tool(&args), Instant::now()).unwrap();
        guard.push(&event(json!({"tool_calls":[{"index":1,"id":"next","function":{"name":"edit","arguments":"{}"}}]})),Instant::now()).unwrap();
        finish(&mut guard, "tool_calls");
        let r = guard.complete(&tools()).unwrap();
        assert_eq!(r.finish_reason, "invalid_tool");
        assert_eq!(r.usage["prompt_tokens"], 30);
        assert!(r.calls.is_empty());
    }
    #[test]
    fn buffered_edits_and_firing_boundary() {
        let edits: Vec<_> = (0..500)
            .map(|i| json!({"from":format!("row-{i}"),"to":format!("new-{i}")}))
            .collect();
        let args = json!({"edits":edits}).to_string();
        for (s, reason, ok) in [
            (&args[..], "tool_calls", true),
            (&args, "stop", false),
            ("{}", "tool_calls", false),
            ("{", "tool_calls", false),
        ] {
            let mut g = StreamGuard::default();
            let t = Instant::now();
            g.push(&tool(""), t).unwrap();
            g.push(&event(json!({})), t + Duration::from_secs(30))
                .unwrap();
            assert_eq!(
                g.push(
                    &event(json!({"tool_calls":[{"index":0,"function":{"arguments":s}}]})),
                    t + Duration::from_secs(75)
                )
                .unwrap(),
                None
            );
            finish(&mut g, reason);
            let reply = g.complete(&tools());
            if reason == "stop" {
                assert!(reply.is_err());
                continue;
            }
            let r = reply.unwrap();
            assert_eq!(!r.calls.is_empty(), ok);
            if !ok {
                assert_eq!(r.finish_reason, "invalid_tool");
                assert_eq!(r.usage["completion_tokens"], 5);
            }
        }
        let mut g = StreamGuard::default();
        g.push(&tool(&args), Instant::now()).unwrap();
        finish(&mut g, "length");
        assert!(g.complete(&tools()).unwrap().calls.is_empty());
    }
}

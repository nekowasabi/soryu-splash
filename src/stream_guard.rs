use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use tokio::time::Instant;

pub const SILENCE: Duration = Duration::from_secs(90);
// Why: A buffered tool header alone should not stall for the full silence window.
pub const BUFFERED_CALL_SILENCE: Duration = Duration::from_secs(40);
const MAX_BYTES: usize = 8 * 1024 * 1024;
const QUASI_FIRST_BYTES: usize = 4096;
const QUASI_STEP_BYTES: usize = 512;
const LINE_TAIL_BYTES: usize = 16384;
const PAIR_WINDOW: usize = 48;
const PAIR_REPEAT_THRESHOLD: usize = 32;
const RUN_LENGTH: usize = 8;
const RUN_MIN_BYTES: usize = 64;
const SHINGLE_TAIL_BYTES: usize = 4096;
const SHINGLE_SIZE: usize = 16;
const SHINGLE_UNIQUE_PERCENT: usize = 12;

// Why: Instead of treating every SSE error as a stream failure, distinguish an
// invalid_request_error before any output so a rejected continuation can fall
// back to the previous length reply. Reason: only a rejection before token
// output is safe to discard; later errors may already have sent output.
#[derive(Debug)]
pub struct InvalidRequestError {
    pub message: String,
}
impl std::fmt::Display for InvalidRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Splash SSE error: invalid_request_error: {}",
            self.message
        )
    }
}
impl std::error::Error for InvalidRequestError {}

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
    checked: usize,
}

#[derive(Default)]
pub struct StreamGuard {
    content: String,
    content_checked: usize,
    reasoning: String,
    reasoning_checked: usize,
    calls: BTreeMap<u64, PartialCall>,
    finish: Option<String>,
    pub(crate) usage: Value,
    pub(crate) timings: Value,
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
    // Fast path for the smallest periods, where the original scalar check
    // avoids iterator overhead and every period uses a 512-byte window.
    for period in 1..=8 {
        if s[n - 1] == s[n - 1 - period] && s[n - 512 + period..] == s[n - 512..n - period] {
            return true;
        }
    }
    // The final byte must also occur one period earlier. Search only those
    // candidates, in increasing period order, rather than visiting 4096
    // periods on every streamed delta. The exact suffix test stays unchanged.
    let end = n - 1;
    let start = end - 4096.min(n / 4);
    for pos in memchr::memrchr_iter(s[end], &s[start..end - 8]) {
        let period = end - (start + pos);
        // Why: Long periods need fewer repetitions than short ones to prove a loop.
        let len = if period <= 256 {
            512.max(period * 8)
        } else {
            1024.max(period * 4)
        };
        if len > n {
            continue;
        }
        if s[n - len + period..] == s[n - len..n - period] {
            return true;
        }
    }
    false
}

fn quasi_triggered(len: usize, checked: usize) -> bool {
    len > QUASI_FIRST_BYTES && len >= checked + QUASI_STEP_BYTES
}

fn normalize_line(bytes: &[u8]) -> Vec<u8> {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && matches!(bytes[start], b' ' | b'\t' | b'\r') {
        start += 1;
    }
    while end > start && matches!(bytes[end - 1], b' ' | b'\t' | b'\r') {
        end -= 1;
    }
    let mut out = Vec::with_capacity(end - start);
    let mut i = start;
    while i < end {
        if bytes[i].is_ascii_digit() {
            out.push(b'#');
            while i < end && bytes[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn line_repetition(text: &str) -> bool {
    // Why: Tool arguments are compact JSON, so embedded newlines are \n escapes and line checks do not apply there.
    let s = text.as_bytes();
    let start = if s.len() > LINE_TAIL_BYTES {
        s.len() - LINE_TAIL_BYTES
    } else {
        0
    };
    let tail = &s[start..];
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut seg_start = 0;
    let mut first = true;
    for (idx, &b) in tail.iter().enumerate() {
        if b == b'\n' {
            if !(first && start > 0 && s[start - 1] != b'\n') {
                let normalized = normalize_line(&tail[seg_start..idx]);
                if !normalized.is_empty() {
                    lines.push(normalized);
                }
            }
            first = false;
            seg_start = idx + 1;
        }
    }
    if lines.len() >= RUN_LENGTH
        && lines[lines.len() - RUN_LENGTH..]
            .iter()
            .all(|line| *line == lines[lines.len() - 1])
        && lines[lines.len() - 1].len() >= RUN_MIN_BYTES
    {
        return true;
    }
    if lines.len() < PAIR_WINDOW + 1 {
        return false;
    }
    let window_start = lines.len() - PAIR_WINDOW - 1;
    let mut seen: HashSet<(&[u8], &[u8])> = HashSet::new();
    let mut repeats = 0;
    for i in window_start..window_start + PAIR_WINDOW {
        let pair = (lines[i].as_slice(), lines[i + 1].as_slice());
        if pair.0 != pair.1 && !seen.insert(pair) {
            repeats += 1;
            if repeats >= PAIR_REPEAT_THRESHOLD {
                return true;
            }
        }
    }
    false
}

fn shingle_repetition(text: &str) -> bool {
    let s = text.as_bytes();
    let start = if s.len() > SHINGLE_TAIL_BYTES {
        s.len() - SHINGLE_TAIL_BYTES
    } else {
        0
    };
    let tail = &s[start..];
    if tail.len() < SHINGLE_SIZE {
        return false;
    }
    let total = tail.len() - SHINGLE_SIZE + 1;
    let mut seen: HashSet<&[u8]> = HashSet::new();
    let min_unique = (total * SHINGLE_UNIQUE_PERCENT).div_ceil(100);
    for i in 0..total {
        // Cardinality can only increase; once the threshold is met the
        // remaining hashes cannot change the non-repetitive result.
        if seen.insert(&tail[i..i + SHINGLE_SIZE]) && seen.len() >= min_unique {
            return false;
        }
    }
    true
}

fn quasi_repetition(text: &str) -> bool {
    line_repetition(text) || shingle_repetition(text)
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
        self.last.map(|t| {
            // Why: A header without arguments or finish should trip sooner than plain text.
            if self.finish.is_none()
                && self
                    .calls
                    .values()
                    .any(|c| !c.id.is_empty() || !c.name.is_empty())
            {
                t + BUFFERED_CALL_SILENCE
            } else {
                t + SILENCE
            }
        })
    }
    pub fn push(&mut self, event: &Value, now: Instant) -> Result<Option<Trip>> {
        if let Some(error) = event.get("error") {
            if error["type"].as_str() == Some("invalid_request_error")
                && self.bytes == 0
                && self.finish.is_none()
            {
                return Err(anyhow::Error::new(InvalidRequestError {
                    message: error["message"].as_str().unwrap_or_default().to_owned(),
                }));
            }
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
        for (key, text, checked) in [
            ("content", &mut self.content, &mut self.content_checked),
            (
                "reasoning_content",
                &mut self.reasoning,
                &mut self.reasoning_checked,
            ),
        ] {
            if let Some(s) = delta[key].as_str().filter(|s| !s.is_empty()) {
                progress += s.len();
                text.push_str(s);
                if repeated(text) {
                    return Ok(Some(Trip::Repetition));
                }
                if quasi_triggered(text.len(), *checked) {
                    *checked = text.len();
                    if quasi_repetition(text) {
                        return Ok(Some(Trip::Repetition));
                    }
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
                if quasi_triggered(b.args.len(), b.checked) {
                    b.checked = b.args.len();
                    if quasi_repetition(&b.args) {
                        return Ok(Some(Trip::Repetition));
                    }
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
    // Frozen pre-optimization predicate: compare every period.
    fn repeated_reference(text: &str) -> bool {
        let s = text.as_bytes();
        let n = s.len();
        if n < 512 {
            return false;
        }
        (1..=4096).any(|period| {
            let len = if period <= 256 {
                512.max(period * 8)
            } else {
                1024.max(period * 4)
            };
            len <= n
                && s[n - 1] == s[n - 1 - period]
                && s[n - len + period..] == s[n - len..n - period]
        })
    }

    fn shingle_reference(text: &str) -> bool {
        let s = text.as_bytes();
        let tail = &s[s.len().saturating_sub(SHINGLE_TAIL_BYTES)..];
        if tail.len() < SHINGLE_SIZE {
            return false;
        }
        let total = tail.len() - SHINGLE_SIZE + 1;
        let unique = tail.windows(SHINGLE_SIZE).collect::<HashSet<_>>().len();
        unique * 100 < total * SHINGLE_UNIQUE_PERCENT
    }

    #[test]
    fn optimized_repetition_checks_match_exhaustive_reference() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let unique: String = (0..20_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (b' ' + (state % 95) as u8) as char
            })
            .collect();
        let compare = |text: &str| {
            assert_eq!(
                repeated(text),
                repeated_reference(text),
                "length {}",
                text.len()
            );
            assert_eq!(
                shingle_repetition(text),
                shingle_reference(text),
                "length {}",
                text.len()
            );
        };
        for n in [
            0, 1, 15, 16, 511, 512, 513, 1023, 1024, 1027, 1028, 2048, 4095, 4096, 4097, 8192,
            16383, 16384, 16385, 20000,
        ] {
            compare(&unique[..n]);
            compare(&"a".repeat(n));
        }
        for period in [
            1, 2, 7, 8, 9, 63, 64, 65, 255, 256, 257, 258, 1024, 4095, 4096, 4097,
        ] {
            let cycles = if period <= 256 { 8 } else { 4 };
            let len = (period * cycles).max(if period <= 256 { 512 } else { 1024 });
            let looped = unique[..period].repeat(len / period + 2);
            for n in [len - 1, len, len + 1] {
                compare(&looped[..n]);
                compare(&format!("{}!", &looped[..n - 1]));
            }
        }
        compare(&"日本語のテキスト🙂、改行も\n".repeat(1024));
        // The first matching byte may be much closer than the actual period.
        compare(&"aabaaaabaaaac".repeat(160));
    }
    #[test]
    fn line_pair_repetition_preserves_exact_threshold() {
        // Among 48 adjacent pairs, the first two alternating pairs are
        // distinct; pairs 3 through 34 contribute exactly 32 duplicates.
        for (alternating_pairs, expect) in [(33, false), (34, true)] {
            let mut lines = (0..=alternating_pairs)
                .map(|i| {
                    if i % 2 == 0 {
                        "alpha".into()
                    } else {
                        "beta".into()
                    }
                })
                .collect::<Vec<String>>();
            while lines.len() < PAIR_WINDOW + 1 {
                let suffix = (b'A' + (lines.len() - alternating_pairs - 1) as u8) as char;
                lines.push(format!("unique {suffix}"));
            }
            assert_eq!(line_repetition(&(lines.join("\n") + "\n")), expect);
        }
    }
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
        for sec in 1..40 {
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
            g.push(&event(json!({})), start + BUFFERED_CALL_SILENCE)
                .unwrap(),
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
                    t + Duration::from_secs(35)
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
    fn split_chunks(text: &str, size: usize) -> Vec<String> {
        let mut chunks = Vec::new();
        let mut start = 0;
        let mut current = 0;
        for (idx, ch) in text.char_indices() {
            if current + ch.len_utf8() > size && start < idx {
                chunks.push(text[start..idx].to_string());
                start = idx;
                current = 0;
            }
            current += ch.len_utf8();
        }
        if start < text.len() {
            chunks.push(text[start..].to_string());
        }
        chunks
    }
    fn long_period_unit(period: usize) -> String {
        let mut unit = String::new();
        let mut i = 0;
        while unit.len() < period {
            unit.push_str(&format!("{:04}~", i));
            i += 1;
        }
        unit
    }
    #[test]
    fn long_periods_fire_within_one_chunk_and_three_repetitions_do_not() {
        for period in [600, 1000, 2000] {
            let unit = long_period_unit(period);
            assert_eq!(unit.len(), period);
            for channel in ["content", "reasoning_content", "args"] {
                let mut guard = StreamGuard::default();
                for chunk in split_chunks(&unit.repeat(3), 16) {
                    let d = if channel == "args" {
                        json!({"tool_calls":[{"index":0,"function":{"arguments":chunk}}]})
                    } else {
                        json!({(channel):chunk})
                    };
                    assert_eq!(guard.push(&event(d), Instant::now()).unwrap(), None);
                }
                let mut guard = StreamGuard::default();
                let mut detected_at = None;
                let mut accumulated = 0;
                let text = format!("{}{}", unit.repeat(4), &unit[..16]);
                for chunk in split_chunks(&text, 16) {
                    accumulated += chunk.len();
                    let d = if channel == "args" {
                        json!({"tool_calls":[{"index":0,"function":{"arguments":chunk}}]})
                    } else {
                        json!({(channel):chunk})
                    };
                    if guard.push(&event(d), Instant::now()).unwrap() == Some(Trip::Repetition) {
                        detected_at = Some(accumulated);
                        break;
                    }
                }
                assert!(
                    detected_at.is_some_and(|at| at >= period * 4 && at <= period * 4 + 16),
                    "period {period} channel {channel} detected_at {detected_at:?}"
                );
            }
        }
    }
    #[test]
    fn japanese_long_period_fires_within_one_chunk() {
        let mut unit = String::new();
        for i in 0..20 {
            unit.push_str(&format!("第{i}行の日本語です。"));
        }
        assert_eq!(unit.len(), 570);
        let mut guard = StreamGuard::default();
        for chunk in split_chunks(&unit.repeat(3), 16) {
            assert_eq!(
                guard
                    .push(&event(json!({"content":chunk})), Instant::now())
                    .unwrap(),
                None
            );
        }
        let mut guard = StreamGuard::default();
        let mut detected_at = None;
        let mut accumulated = 0;
        let text = format!("{}{}", unit.repeat(4), &unit[..16]);
        for chunk in split_chunks(&text, 16) {
            accumulated += chunk.len();
            if guard
                .push(&event(json!({"content":chunk})), Instant::now())
                .unwrap()
                == Some(Trip::Repetition)
            {
                detected_at = Some(accumulated);
                break;
            }
        }
        assert!(
            detected_at.is_some_and(|at| (570 * 4..=570 * 4 + 16).contains(&at)),
            "detected_at {detected_at:?}"
        );
    }
    #[test]
    fn buffered_call_silence_boundary() {
        let mut g = StreamGuard::default();
        let start = Instant::now();
        assert_eq!(g.deadline(), None);
        g.push(&tool(""), start).unwrap();
        assert_eq!(g.deadline(), Some(start + BUFFERED_CALL_SILENCE));
        assert_eq!(
            g.push(&event(json!({})), start + Duration::from_secs(39))
                .unwrap(),
            None
        );
        assert_eq!(
            g.push(&event(json!({})), start + BUFFERED_CALL_SILENCE)
                .unwrap(),
            Some(Trip::Silence)
        );
    }
    #[test]
    fn buffered_call_deadline_extends_on_argument_data() {
        let mut g = StreamGuard::default();
        let t = Instant::now();
        g.push(&tool(""), t).unwrap();
        assert_eq!(
            g.push(
                &event(json!({"tool_calls":[{"index":0,"function":{"arguments":"{"}}]})),
                t + Duration::from_secs(30)
            )
            .unwrap(),
            None
        );
        assert_eq!(g.deadline(), Some(t + Duration::from_secs(70)));
        assert_eq!(
            g.push(&event(json!({})), t + Duration::from_secs(40))
                .unwrap(),
            None
        );
        assert_eq!(
            g.push(&event(json!({})), t + Duration::from_secs(69))
                .unwrap(),
            None
        );
        assert_eq!(
            g.push(&event(json!({})), t + Duration::from_secs(70))
                .unwrap(),
            Some(Trip::Silence)
        );
    }
    #[test]
    fn content_only_silence_uses_ninety_seconds() {
        let mut g = StreamGuard::default();
        let t = Instant::now();
        g.push(&event(json!({"content":"started"})), t).unwrap();
        assert_eq!(g.deadline(), Some(t + SILENCE));
        assert_eq!(
            g.push(&event(json!({})), t + Duration::from_secs(89))
                .unwrap(),
            None
        );
        assert_eq!(
            g.push(&event(json!({})), t + SILENCE).unwrap(),
            Some(Trip::Silence)
        );
    }
    #[test]
    fn finish_reason_restores_ninety_second_deadline() {
        let mut g = StreamGuard::default();
        let t = Instant::now();
        g.push(&tool(""), t).unwrap();
        g.push(
            &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            t + Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(g.deadline(), Some(t + SILENCE));
        assert_eq!(
            g.push(&event(json!({})), t + Duration::from_secs(40))
                .unwrap(),
            None
        );
        assert_eq!(
            g.push(&event(json!({})), t + Duration::from_secs(89))
                .unwrap(),
            None
        );
        assert_eq!(
            g.push(&event(json!({})), t + SILENCE).unwrap(),
            Some(Trip::Silence)
        );
    }
    #[test]
    fn quasi_numbered_multiline_thinking_fires_in_reasoning_and_content() {
        for channel in ["reasoning_content", "content"] {
            let mut text = String::new();
            for i in 0..60 {
                text.push_str(&format!("Attempt {i}: checking the work again\n"));
                text.push_str("The previous attempt did not finish the task\n");
                text.push_str("Retry with the same approach and the same words\n");
            }
            let mut guard = StreamGuard::default();
            let mut detected_at = None;
            let mut accumulated = 0;
            for chunk in split_chunks(&text, 16) {
                accumulated += chunk.len();
                if guard
                    .push(&event(json!({(channel): chunk})), Instant::now())
                    .unwrap()
                    == Some(Trip::Repetition)
                {
                    detected_at = Some(accumulated);
                    break;
                }
            }
            assert!(
                detected_at.is_some_and(|at| at > QUASI_FIRST_BYTES && at <= 8192),
                "channel {channel} detected_at {detected_at:?}"
            );
        }
    }
    #[test]
    fn quasi_numbered_single_line_fires() {
        for text in [
            (0..60)
                .map(|i| format!("Attempt {i}: this is a long numbered line with enough bytes to pass the run threshold\n"))
                .collect::<String>(),
            (0..60)
                .map(|i| format!("第{i}回の日本語の長い行です。ここは反復する行のテストです。\n"))
                .collect::<String>(),
        ] {
            let mut guard = StreamGuard::default();
            let mut detected_at = None;
            let mut accumulated = 0;
            for chunk in split_chunks(&text, 16) {
                accumulated += chunk.len();
                if guard
                    .push(&event(json!({"content": chunk})), Instant::now())
                    .unwrap()
                    == Some(Trip::Repetition)
                {
                    detected_at = Some(accumulated);
                    break;
                }
            }
            assert!(
                detected_at.is_some_and(|at| at > QUASI_FIRST_BYTES && at <= 8192),
                "detected_at {detected_at:?}"
            );
        }
    }
    #[test]
    fn quasi_shingle_fires_without_newlines_or_period() {
        let sentences = [
            "red blue green yellow ",
            "one two three four ",
            "apple banana cherry date ",
            "north south east west ",
        ];
        let mut state: u64 = 123456789;
        let mut text = String::new();
        for _ in 0..200 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442692011266949393);
            text.push_str(sentences[(state >> 32) as usize % 4]);
        }
        let mut guard = StreamGuard::default();
        let mut detected_at = None;
        let mut accumulated = 0;
        for chunk in split_chunks(&text, 16) {
            accumulated += chunk.len();
            if guard
                .push(&event(json!({"content": chunk})), Instant::now())
                .unwrap()
                == Some(Trip::Repetition)
            {
                detected_at = Some(accumulated);
                break;
            }
        }
        assert!(
            detected_at.is_some_and(|at| at > QUASI_FIRST_BYTES && at <= 8192),
            "detected_at {detected_at:?}"
        );
    }
    #[test]
    fn real_files_do_not_fire_in_content_or_tool_arguments() {
        for text in [
            include_str!("agent.rs"),
            include_str!("splash.rs"),
            include_str!("action_guard.rs"),
            include_str!("../README.md"),
        ] {
            let mut guard = StreamGuard::default();
            for chunk in split_chunks(text, 16) {
                assert_eq!(
                    guard
                        .push(&event(json!({"content": chunk})), Instant::now())
                        .unwrap(),
                    None
                );
            }
            let args = json!({"data": text}).to_string();
            let mut guard = StreamGuard::default();
            for chunk in split_chunks(&args, 16) {
                assert_eq!(
                    guard
                        .push(
                            &event(json!({"tool_calls": [{"index": 0, "function": {"arguments": chunk}}]})),
                            Instant::now()
                        )
                        .unwrap(),
                    None
                );
            }
        }
    }
    #[test]
    fn numbered_records_json_does_not_fire_in_tool_arguments() {
        let records: Vec<Value> = (0..500)
            .map(|i| json!({"id": i, "name": format!("record-{i}"), "value": format!("data-{i}")}))
            .collect();
        let pretty = serde_json::to_string_pretty(&json!({"records": records})).unwrap();
        let args = json!(pretty).to_string();
        let mut guard = StreamGuard::default();
        for chunk in split_chunks(&args, 16) {
            assert_eq!(
                guard
                    .push(
                        &event(json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "call",
                                "function": {"name": "write", "arguments": chunk}
                            }]
                        })),
                        Instant::now()
                    )
                    .unwrap(),
                None
            );
        }
    }
}

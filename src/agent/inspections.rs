use serde_json::{Value, json};
use std::str::FromStr;

pub(super) const REPEAT_INSTRUCTION: &str = "The workspace may have changed. For the repeated request below, use fresh read-only tool results instead of the earlier answer.";
const REPEAT_BLOCK: usize = 32;

fn parse_digits<T: FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn repeat_chunk(chunk: &[Value]) -> Option<(&str, &str, u32, &str)> {
    let [marker, question, action, output, answer] = chunk else {
        return None;
    };
    if marker["role"] != "user"
        || marker["internal"] != true
        || marker["content"].as_str() != Some(REPEAT_INSTRUCTION)
        || question["role"] != "user"
        || question["internal"] == true
        || action["role"] != "assistant"
        || output["role"] != "tool"
        || answer["role"] != "assistant"
    {
        return None;
    }
    let question_text = question["content"].as_str()?;
    if question_text.is_empty() {
        return None;
    }
    let calls = action["tool_calls"].as_array()?;
    let [call] = calls.as_slice() else {
        return None;
    };
    let function = call.get("function")?;
    if function["name"] != "read" {
        return None;
    }
    let id = call["id"].as_str()?;
    if id.is_empty() {
        return None;
    }
    let arguments = function["arguments"].as_str()?;
    if arguments.is_empty() {
        return None;
    }
    let (head, body) = output["content"].as_str()?.split_once('\n')?;
    if output["name"] != "read" || output["tool_call_id"].as_str() != Some(id) {
        return None;
    }
    let (num, rest) = head.split_once(' ')?;
    let number = parse_digits(num.strip_prefix('#')?)?;
    if number == 0 {
        return None;
    }
    let declared: usize = parse_digits(rest.strip_prefix('(')?.strip_suffix(" bytes)")?)?;
    if declared == 0 || declared != body.len() {
        return None;
    }
    let trimmed = body.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("Tool interrupted")
        || trimmed.starts_with("Skipped after")
        || trimmed.starts_with("exit ")
        || trimmed.starts_with("Wrote ")
    {
        return None;
    }
    let answer_text = answer["content"].as_str()?;
    let answer_trimmed = answer_text.trim();
    if answer_trimmed.is_empty() || answer_trimmed != trimmed || answer.get("tool_calls").is_some()
    {
        return None;
    }
    Some((question_text, arguments, number, answer_text))
}

pub(super) fn compact_repeat(messages: &[Value]) -> Vec<Value> {
    if messages.len() < 5 * REPEAT_BLOCK * 2 {
        return messages.to_vec();
    }
    let mut result = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let mut entries: Vec<(u32, &str)> = Vec::new();
        let mut key: Option<(&str, &str)> = None;
        for chunk in messages[i..].as_chunks::<5>().0 {
            let Some((question, arguments, number, answer)) = repeat_chunk(chunk) else {
                break;
            };
            match key {
                Some((first_question, first_arguments))
                    if question != first_question || arguments != first_arguments =>
                {
                    break;
                }
                Some(_) => {}
                None => key = Some((question, arguments)),
            }
            entries.push((number, answer));
        }
        let Some((_, arguments)) = key else {
            result.push(messages[i].clone());
            i += 1;
            continue;
        };
        let count = entries.len();
        let aggregate = count.saturating_sub(REPEAT_BLOCK) / REPEAT_BLOCK * REPEAT_BLOCK;
        for block_start in (0..aggregate).step_by(REPEAT_BLOCK) {
            result.push(messages[i + block_start * 5 + 1].clone());
            let data = json!({
                "arguments": arguments,
                "entries": &entries[block_start..block_start + REPEAT_BLOCK]
            });
            result.push(json!({
                "role": "assistant",
                "content": format!(
                    "Earlier answers to the same question. Original tool results are available via mem_read.\n{}",
                    data
                )
            }));
        }
        result.extend_from_slice(&messages[i + aggregate * 5..i + count * 5]);
        i += count * 5;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::History;
    use super::*;
    use crate::types::SessionId;

    const Q: &str = "same question";
    const NEXT: &str = "different question";

    fn stripped(msgs: &[Value]) -> Vec<Value> {
        let mut out = msgs.to_vec();
        out.iter_mut().for_each(|m| {
            if let Some(m) = m.as_object_mut() {
                m.remove("internal");
                m.remove("tool_notes");
            }
        });
        out
    }

    fn sent(h: &History) -> Vec<Value> {
        h.request(&[], false)["messages"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn build(n: usize) -> History {
        let mut h = History::new(SessionId("test".into()), "salt".into(), vec![]);
        h.messages
            .push(json!({"role": "system", "content": "system"}));
        for num in 1..=n {
            h.append("user", Q.to_owned());
            h.messages.push(json!({"role": "assistant", "content": "", "tool_calls": [{"id": format!("call-{num}"), "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"file.txt\",\"offset\":1,\"limit\":10}"}}]}));
            let body = format!("file content {num}");
            h.messages.push(json!({"role": "tool", "name": "read", "tool_call_id": format!("call-{num}"), "content": format!("#{num} ({} bytes)\n{body}", body.len())}));
            h.messages
                .push(json!({"role": "assistant", "content": body}));
        }
        h.append("user", NEXT.to_owned());
        h
    }

    fn entries(msg: &Value) -> Vec<Value> {
        let data: Value = serde_json::from_str(
            msg["content"]
                .as_str()
                .unwrap()
                .split('\n')
                .next_back()
                .unwrap(),
        )
        .unwrap();
        data["entries"].as_array().unwrap().clone()
    }

    fn expected(start: u32) -> Vec<Value> {
        (0..REPEAT_BLOCK as u32)
            .map(|j| json!([start + j, format!("file content {}", start + j)]))
            .collect()
    }

    fn aggregates(s: &[Value]) -> Vec<&Value> {
        s.iter()
            .filter(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("Earlier answers"))
            })
            .collect()
    }

    fn chunk(h: &mut History, num: usize) -> &mut [Value] {
        let start = 5 * num - 5;
        &mut h.messages[start..start + 5]
    }

    fn mutate(h: &mut History, case: &str) {
        let [marker, question, action, output, answer] = chunk(h, 11) else {
            panic!("chunk length")
        };
        match case {
            "question" => question["content"] = json!(NEXT),
            "args" => {
                action["tool_calls"][0]["function"]["arguments"] =
                    json!("{\"path\":\"other.txt\",\"offset\":1,\"limit\":10}")
            }
            "edit" => action["tool_calls"][0]["function"]["name"] = json!("edit"),
            "answer" => answer["content"] = json!("different answer"),
            "error" => {
                output["content"] =
                    json!("#11 (999 bytes)\nTool interrupted. Check the workspace before retrying.")
            }
            "id" => output["tool_call_id"] = json!("call-other"),
            "internal" => {
                let _ = marker.as_object_mut().unwrap().remove("internal");
            }
            "trimmed" => {
                let excerpt = "file content 11\n… errors …\nfile content 11";
                output["content"] = json!(format!("#11 (9999 bytes)\n{excerpt}"));
                answer["content"] = json!(excerpt);
            }
            "exit_error" => {
                output["content"] = json!("#11 (6 bytes)\nexit 1");
                answer["content"] = json!("exit 1");
            }
            _ => {}
        }
    }

    #[test]
    fn short_history_is_unchanged() {
        let h = build(40);
        let s = sent(&h);
        assert_eq!(s.len(), h.messages.len());
        assert_eq!(s, stripped(&h.messages));
    }

    #[test]
    fn long_history_aggregates_cycles_two_to_thirty_three_only() {
        let n = 70;
        let h = build(n);
        let s = sent(&h);
        assert_eq!(h.messages.len(), 5 * n + 1);
        assert_eq!(s[..5], stripped(&h.messages[..5]));
        let tail = (n - REPEAT_BLOCK - 1) * 5 + 1;
        assert_eq!(
            s[s.len() - tail..],
            stripped(&h.messages[h.messages.len() - tail..])
        );
        let aggs = aggregates(&s);
        assert_eq!(aggs.len(), 1);
        assert_eq!(entries(aggs[0]), expected(2));
        assert!(s.iter().all(|m| m.get("internal").is_none()));
    }

    #[test]
    fn mid_break_aggregates_both_long_runs() {
        let n = 140;
        let break_cycle = 71;
        let mut h = build(n);
        h.messages[5 * break_cycle - 4]["content"] = json!(NEXT);
        let s = sent(&h);
        assert_eq!(h.messages.len() - s.len(), 2 * (REPEAT_BLOCK * 5 - 2));
        let tail = (n - break_cycle - REPEAT_BLOCK) * 5 + 1;
        assert_eq!(
            s[s.len() - tail..],
            stripped(&h.messages[h.messages.len() - tail..])
        );
        let aggs = aggregates(&s);
        assert_eq!(aggs.len(), 2);
        assert_eq!(entries(aggs[0]), expected(2));
        assert_eq!(entries(aggs[1]), expected(72));
        assert_eq!(
            s.iter()
                .filter(|m| m["content"].as_str() == Some(NEXT))
                .count(),
            2
        );
        assert!(s.iter().all(|m| m.get("internal").is_none()));
    }

    #[test]
    fn mid_breaks_do_not_aggregate() {
        for case in [
            "question",
            "args",
            "edit",
            "answer",
            "error",
            "id",
            "internal",
            "trimmed",
            "exit_error",
        ] {
            let mut h = build(70);
            mutate(&mut h, case);
            assert_eq!(sent(&h).len(), h.messages.len(), "{case}");
        }
    }
}

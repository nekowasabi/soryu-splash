// Answers one JSON request per line with what the Rust modules return. Built by pure.sh as the
// main.rs of a copy of src/, so it can call items that are private to the crate.
MODS
use serde_json::{Value, json};
use std::io::BufRead;
use std::time::Duration;

fn outcome<T>(r: anyhow::Result<T>, f: impl FnOnce(T) -> Value) -> Value {
    match r {
        Ok(v) => json!({"ok": f(v)}),
        Err(e) => json!({"err": e.to_string()}),
    }
}

fn commands_op(q: &Value) -> Value {
    let line = q["line"].as_str().unwrap();
    let auth = |allow: bool| {
        let config: commands::Config =
            serde_yaml_ng::from_str(&format!("allow_git_commit: {allow}")).unwrap();
        outcome(config.authorize(line), |v| json!(v))
    };
    json!({"check": commands::has_check(line), "read_only": commands::read_only_inspection(line), "plain": auth(false), "git": auth(true)})
}

fn config_op(q: &Value) -> Value {
    match serde_yaml_ng::from_str::<commands::Config>(q["text"].as_str().unwrap()) {
        Ok(c) => json!({"deny": c.deny, "git": c.authorize("git add x").is_ok_and(|v| v.is_some())}),
        Err(_) => json!("err"),
    }
}

fn stream_op(q: &Value) -> Value {
    let base = tokio::time::Instant::now();
    let mut guard = stream_guard::StreamGuard::default();
    let mut trace = vec![];
    for step in q["events"].as_array().unwrap() {
        let now = base + Duration::from_millis(step[0].as_u64().unwrap());
        let r = guard.push(&step[1], now);
        let stop = !matches!(r, Ok(None));
        let typed = r.as_ref().is_err_and(|e| e.is::<stream_guard::InvalidRequestError>());
        trace.push(json!([outcome(r, |t| json!(t)), typed, guard.deadline().map(|d| (d - base).as_millis() as u64)]));
        if stop {
            return json!({"trace": trace});
        }
    }
    json!({"trace": trace, "reply": outcome(guard.complete(&q["tools"]), |r| json!(r))})
}

fn memory_op(q: &Value) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let mut store = vcm::VcmStore::open(dir.path(), types::SessionId("a".into()), vec![]).unwrap();
    let mut out = vec![];
    for step in q["steps"].as_array().unwrap() {
        out.push(match step["do"].as_str().unwrap() {
            "save" => outcome(store.save(types::HistoryVersion(1), step["data"].as_str().unwrap().as_bytes()), |v| json!([v.0, v.1])),
            _ => outcome(store.recall(step["do"].as_str().unwrap(), &step["args"]), |v| json!(v)),
        });
    }
    json!(out)
}

fn action_op(q: &Value) -> Value {
    let mut guard = action_guard::ActionLoopGuard::default();
    let mut out = vec![];
    for (i, s) in q["steps"].as_array().unwrap().iter().enumerate() {
        let id = types::SegmentId(i as u32 + 1);
        let (turn, tool, tree) = (s["turn"].as_u64().unwrap(), s["tool"].as_str().unwrap(), s["tree"].as_str().unwrap());
        out.push(match s["do"].as_str().unwrap() {
            "check" => match guard.check(turn, tool, &s["args"], tree.into(), id) {
                action_guard::Action::Run => json!("run"),
                action_guard::Action::Block { source, escalate } => json!([source, escalate]),
            },
            "share" => json!(guard.share_read(turn, tool, &s["args"], tree, id)),
            "undo" => { guard.unexecuted(types::SegmentId(i as u32)); json!(guard) }
            "begin" => { guard.begin_request(); Value::Null }
            _ => { guard = serde_json::from_value(json!(guard)).unwrap(); json!(guard) }
        });
    }
    json!(out)
}

fn main() {
    for line in std::io::stdin().lock().lines() {
        let q: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let a = match q["op"].as_str().unwrap() {
            "commands" => commands_op(&q),
            "config" => config_op(&q),
            "stream" => stream_op(&q),
            "memory" => memory_op(&q),
            "action" => action_op(&q),
            "rebuild" => {
                let mut messages = q["messages"].as_array().unwrap().clone();
                vcm::WorkingMemory::rebuild_with_handoff(&mut messages, &q["todos"], q["handoff"].as_str());
                json!(messages)
            }
            "request" => {
                let h = agent::History::new(types::SessionId("a".into()), "salt".into(), q["messages"].as_array().unwrap().clone());
                h.request(&[], q["penalty"] == true)
            }
            "gate" => solver::oracle(&q),
            "tools" => json!([tools::definitions(), vcm::definitions()]),
            other => panic!("{other}"),
        };
        println!("{a}");
    }
}

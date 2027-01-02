use anyhow::Result;
use serde_json::{Value, json};
use soryu::{
    agent::{Agent, History, Session, Status},
    sandbox::LocalSandboxExecutor,
    skills::Catalog,
    solver::SearchOrchestrator,
    splash::{InferenceBackend, Observer},
    stream_guard::{Reply, ToolCall},
    types::{SessionId, TurnEnvelope},
};
use std::{fs, os::unix::fs::symlink, path::Path, sync::Mutex};
use tokio_util::sync::CancellationToken;

#[path = "independent/authority.rs"]
mod authority;

#[derive(Default)]
struct Independent {
    requests: Mutex<Vec<Value>>,
    secret: String,
}

impl InferenceBackend for Independent {
    async fn count(&self, _: &Value) -> Result<u32> {
        Ok(600)
    }

    async fn infer(
        &self,
        body: Value,
        _: &mut TurnEnvelope,
        _: &CancellationToken,
        _: &mut Observer<'_>,
    ) -> Result<Reply> {
        let mut requests = self.requests.lock().unwrap();
        requests.push(body);
        let mut calls = Vec::new();
        let mut call = |name: &str, arguments| {
            calls.push(ToolCall {
                id: format!("step-{}", calls.len()),
                name: name.into(),
                arguments,
            })
        };
        let mut content = String::new();
        match requests.len() {
            1 => call("read", json!({"path":format!("{}.txt",self.secret)})),
            2 => {
                call("write", json!({"path":"answer.txt","content":"7"}));
                call("write", json!({"path":"spec.md","content":self.secret}));
                call(
                    "bash",
                    json!({"command":"test -s answer.txt","verify":true}),
                );
            }
            3 => content = self.secret.clone(),
            4 => {
                call("read", json!({"path":"spec.md"}));
                call("mem_read", json!({"id":1}));
                call("mem_grep", json!({"query":"SECRET_"}));
                call("mem_grep", json!({"query":"ORIGINAL"}));
                call("ls", json!({"path":"."}));
                call("glob", json!({"pattern":"*"}));
                call("grep", json!({"pattern":"SECRET_"}));
                call("read", json!({"path":"link.md"}));
                call("read", json!({"path":"../private.txt"}));
                call("read", json!({"path":"/etc/hosts"}));
            }
            5 => {
                content = json!({"outputs":["answer.txt"],"checks":[{
                    "id":"value","tier":"HardInvariant","artifact":"answer.txt","line":1,
                    "python":"compare('example','answer',7,int(open('answer.txt').read()),unit='1')"
                }]})
                .to_string()
            }
            _ => anyhow::bail!("unexpected model call"),
        }
        let mut message = json!({"role":"assistant","content":content});
        let finish_reason = if calls.is_empty() {
            "stop"
        } else {
            message["tool_calls"] = json!(calls);
            "tool_calls"
        };
        Ok(Reply {
            message,
            calls,
            finish_reason: finish_reason.into(),
            usage: Value::Null,
            timings: Value::Null,
            metrics: Value::Null,
            continuation: None,
        })
    }
}

async fn run(secret: &str, count: u32) -> Result<Vec<Value>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("app");
    fs::create_dir(&root)?;
    fs::write(root.join("spec.md"), "ORIGINAL")?;
    fs::create_dir(root.join("public"))?;
    fs::write(root.join("public/my data.md"), "readable")?;
    fs::write(root.join("data.md"), secret)?;
    fs::write(root.join(format!("{secret}.txt")), secret)?;
    fs::write(root.join("checker-not-public.txt"), secret)?;
    symlink("checker-not-public.txt", root.join("link.md"))?;
    fs::write(dir.path().join("private.txt"), secret)?;
    let tools = LocalSandboxExecutor::new(
        &root,
        Path::new(env!("CARGO_BIN_EXE_soryu")),
        &Catalog::default(),
        false,
    )?;
    let agent = Agent::new(Independent {
        secret: secret.into(),
        ..Default::default()
    });
    let mut messages = vec![
        json!({"role":"system","content":secret}),
        json!({"role":"user","content":"Read spec.md. Include \"public/my data.md\" as input."}),
        json!({"role":"assistant","content":secret,"reasoning_content":secret}),
        json!({"role":"user","internal":true,"content":secret}),
        json!({"role":"user","content":"Correction: retain the original ordering."}),
    ];
    for _ in 0..count {
        messages.push(json!({"role":"assistant","content":secret}));
    }
    let h = History::new(SessionId("root".into()), "same-scope".into(), messages);
    let mut snapshot = Session::new(h, &dir.path().join("state"))?.snapshot();
    for _ in 0..count {
        snapshot
            .memory
            .save(snapshot.history.version, secret.as_bytes())?;
    }
    let session = Session::restore(snapshot);
    let mut solver = SearchOrchestrator::new(&agent);
    solver.config.max_branches = 1;
    let result = solver
        .solve(
            &session,
            &tools,
            Some("Write 7 to answer.txt for input 'example' using spec.md and link.md.".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(result.status, Status::Complete, "{}", result.text);
    assert_eq!(fs::read_to_string(root.join("answer.txt"))?, "7");
    let requests = agent.backend.requests.into_inner().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[2].to_string().contains(secret));
    Ok(requests.into_iter().skip(3).collect())
}

#[tokio::test]
async fn independent_checks_only_see_frozen_public_inputs() -> Result<()> {
    let a = run("SECRET_FIRST", 1).await?;
    let b = run("SECRET_SECOND", 9).await?;
    let raw = serde_json::to_string(&a)?;
    assert!(!raw.contains("SECRET_FIRST"), "private observation leaked");
    assert!(!raw.contains("checker-not-public.txt"));
    assert_eq!(serde_json::to_vec(&a)?, serde_json::to_vec(&b)?);
    let prefix = a[0]["messages"].to_string();
    assert!(prefix.contains("Read spec.md.") && prefix.contains("Correction: retain"));
    let names: Vec<_> = a[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["read", "grep", "glob", "ls", "mem_read", "mem_grep"]
    );
    let observations: Vec<_> = a[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(observations.len(), 10);
    assert!(observations[0].contains("ORIGINAL"));
    assert_eq!(observations[1], "ORIGINAL");
    assert_eq!(observations[2], "No matches.");
    assert!(observations[3].contains("ORIGINAL"));
    assert!(observations[4].contains("spec.md") && observations[5].contains("spec.md"));
    assert!(observations[5].ends_with("./public/my data.md\n./spec.md\n"));
    assert!(observations[6].contains("No matches."));
    assert!(!observations[9].contains("localhost"));
    Ok(())
}

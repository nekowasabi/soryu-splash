use super::{Progress, Snapshot};
use crate::{
    action_guard::Action,
    epistemic::{Decision, EffectClass, OneShotLedger, Proposal, decide, file_key},
    splash::{Observer, emit},
    stream_guard::ToolCall,
    tools::{FileRevision, ToolExecutor, ToolOutput},
    types::{HistoryVersion, TurnEnvelope},
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::borrow::Cow;

pub(crate) async fn workspace_digest(executor: &impl ToolExecutor) -> Result<String> {
    let scan = executor.execute("_digest", &Value::Null).await?;
    ensure!(
        scan.code == 0 && !scan.stdout.trim().is_empty(),
        "workspace digest failed: {}",
        scan.stderr
    );
    Ok(scan.stdout.trim().to_owned())
}

pub(super) async fn recheck(
    evidence: &mut crate::epistemic::EvidenceLedger,
    executor: &impl ToolExecutor,
    whole_tree: bool,
) -> Result<()> {
    if let Some(path) = evidence.nonempty_target(whole_tree) {
        let result = executor.execute("_nonempty", &json!({"path":path})).await?;
        if result.code != 0 {
            evidence.unverified_action();
        }
        if !whole_tree || result.code != 0 {
            return Ok(());
        }
    }
    evidence.reconcile(&workspace_digest(executor).await?);
    Ok(())
}

impl Progress {
    async fn dispatch(
        &self,
        executor: &impl ToolExecutor,
        s: &Snapshot,
        name: &str,
        args: &Value,
        effect: EffectClass,
    ) -> Result<Option<ToolOutput>> {
        if name == "bash" {
            let once = OneShotLedger::new(
                &s.evidence,
                &s.memory,
                args,
                effect == EffectClass::ExternalOrOneShot,
            )?;
            if once.required() && self.isolated {
                Ok(None)
            } else {
                executor.execute_bash(args, &once).await
            }
        } else {
            executor.execute(name, args).await.map(Some)
        }
    }

    pub(super) async fn execute<E: ToolExecutor>(
        &mut self,
        s: &mut Snapshot,
        executor: &E,
        call: &ToolCall,
        turn: &mut TurnEnvelope,
        observer: &mut Observer<'_>,
        read_tree: &mut Option<String>,
    ) -> Result<String> {
        let effect = match decide(&s.evidence, Proposal::Tool(call)) {
            Decision::Execute(effect) => effect,
            Decision::Refuse(reason) => {
                crate::ooda::event(s, crate::ooda::Step::Hold);
                return Ok(reason.to_owned());
            }
            _ => unreachable!(),
        };
        crate::ooda::event(s, crate::ooda::Step::Tools);
        let name = call.name.as_str();
        let args = &call.arguments;
        let path = file_key(call);
        let update = !self.search && matches!(name, "edit" | "write");
        let mut input = Cow::Borrowed(args);
        if update {
            input.to_mut()["_expected"] = json!(s.evidence.expected_revision(call));
        } else if name == "read" && !self.search {
            input.to_mut()["_expected"] = Value::Null;
        }
        let read = matches!(name, "read" | "grep" | "glob" | "ls");
        if !read {
            *read_tree = None;
        }
        if matches!(name, "mem_read" | "mem_grep") {
            return Ok(s
                .memory
                .recall(name, args)
                .unwrap_or_else(|e| format!("memory error: {e}")));
        }
        let id = s.memory.next_id()?;
        let h = &mut s.history;
        let mut digest = None;
        if !s.evidence.verified()
            && let Some(tree) = read_tree.as_deref()
            && h.guard.share_read(h.turn, name, args, tree, id)
        {
            digest = Some(tree.to_owned());
        } else if read || name == "bash" || matches!(name, "edit" | "write") {
            let tree = workspace_digest(executor).await?;
            if read {
                *read_tree = Some(tree.clone());
            }
            digest = Some(tree.clone());
            s.evidence.reconcile(&tree);
            let key = if update { input.as_ref() } else { args };
            if let Action::Block { source, escalate } = h.guard.check(h.turn, name, key, tree, id) {
                self.penalty |= escalate;
                emit(
                    turn,
                    observer,
                    "blocked_repeat",
                    json!({"name":name,"source":source,"escalate":escalate}),
                );
                return Ok(format!(
                    "Unchanged workspace. Call blocked before execution. See #{} and use a different hypothesis or test.",
                    source.0
                ));
            }
        }
        emit(
            turn,
            observer,
            "tool_start",
            json!({"name":name,"segment":id,"tree_digest":digest,"args_hash":blake3::hash(args.to_string().as_bytes()).to_hex().as_str(),"verify":args["verify"] == true}),
        );
        if update && !s.evidence.indexed {
            input.to_mut()["_read"] = json!(s.evidence.files.keys().collect::<Vec<_>>());
            s.evidence.indexed = true;
        }
        crate::ooda::event(s, crate::ooda::Step::Act);
        let output = self
            .dispatch(executor, s, name, &input, effect)
            .await
            .inspect_err(|e| {
                if e.is::<crate::tasks::Approval>() {
                    s.history.guard.unexecuted(id);
                }
            })?;
        let Some(output) = output else {
            s.history.guard.unexecuted(id);
            let reason = "One-shot operation blocked. It may have already run. Inspect existing results; never repeat it.".to_owned();
            self.blocked = Some(reason.clone());
            return Ok(reason);
        };
        self.executed = true;
        let effect = match (effect, output.read_only) {
            (EffectClass::ReadOnly, false) if name == "bash" => EffectClass::WorkspaceWrite,
            (EffectClass::WorkspaceWrite, true) if name == "bash" => EffectClass::EphemeralProbe,
            _ => effect,
        };
        let code = output.code;
        let data = output.as_content();
        let (id, mut preview) = s
            .memory
            .save(HistoryVersion(s.history.version.0 + 1), data.as_bytes())?;
        let mut guidance = String::new();
        match &output.revision {
            Some(FileRevision::Current(stamp)) => {
                s.evidence.files.insert(path.to_owned(), stamp.clone());
            }
            Some(FileRevision::Conflict) => {
                s.evidence.files.remove(path);
                self.blocked = Some(output.stderr.clone());
            }
            Some(FileRevision::Unread) | None => {}
        }
        match name {
            "edit" | "write" if matches!(output.code, 0 | 124) => {
                s.evidence.record_edit(path, self.search);
                guidance = s.evidence.summary();
            }
            "edit" | "write"
                if !self.search
                    && (output.revision == Some(FileRevision::Unread)
                        || !s.evidence.verified()) =>
            {
                s.evidence.unverified_action();
            }
            "task" => s.evidence.record_task(output.code != 0),
            "bash" if args["probe"] == true => {
                guidance =
                    "Disposable experiment. The original workspace was not verified or modified."
                        .into();
            }
            "bash"
                if args["verify"] == true
                    || output.code != 0 && !output.read_only && !self.search =>
            {
                let tree = if output.read_only {
                    digest.clone()
                } else if output.code == 0 || s.evidence.verified() {
                    Some(workspace_digest(executor).await?)
                } else {
                    None
                };
                guidance = s.evidence.observe_check(
                    args["command"].as_str().unwrap_or_default().trim(),
                    &output,
                    digest.as_deref().expect("bash has a pre-execution digest"),
                    tree,
                    id,
                );
                if s.evidence.verified() {
                    self.unverified = 0;
                }
            }
            "bash" if !output.read_only => {
                if output.code != 0 {
                    s.evidence.progress.failed_command(
                        args["command"].as_str().unwrap_or_default().trim(),
                        &output,
                    );
                }
                if s.evidence.verified() {
                    s.evidence.reconcile(&workspace_digest(executor).await?);
                } else {
                    s.evidence.unverified_action();
                }
            }
            _ => {}
        }
        if name == "todolist" && output.code == 0 {
            s.history.todos = args["todos"].clone()
        }
        emit(
            turn,
            observer,
            "tool_end",
            json!({"name":name,"segment":id,"code":code,"verified":s.evidence.verified(),"effect":effect}),
        );
        if !guidance.is_empty() {
            preview.push_str("\n[soryu] ");
            preview.push_str(&guidance);
        }
        Ok(preview)
    }
}

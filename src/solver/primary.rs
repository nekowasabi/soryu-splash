use super::*;
use crate::{agent::workspace_digest, epistemic::OneShotLedger, tools::FileRevision};
use std::{
    collections::BTreeMap,
    sync::{Mutex, OnceLock},
};
use tokio::sync::OnceCell;

#[derive(Debug)]
pub(super) struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("読み取り後に作業場所が変更されました。最新の内容を確認してください。")
    }
}

impl std::error::Error for Changed {}

pub(super) struct Isolated<W> {
    pub tools: W,
    pub base: WsCheckpointId,
    pub input: BlindInput,
}

pub(super) struct Primary<'a, W> {
    source: &'a W,
    start: &'a Snapshot,
    budget: &'a Budget,
    scope: OnceCell<Isolated<W>>,
    tree: OnceLock<String>,
    read_revisions: Mutex<BTreeMap<String, String>>,
}

pub(super) struct Draft {
    pub snapshot: Snapshot,
    pub outcome: Outcome,
    pub step: NextStep,
    pub attempt: Option<Attempt>,
}

impl<W: TransactionalWorkspace<Isolated = W>> ToolExecutor for Primary<'_, W> {
    fn tool_definitions(&self) -> Vec<Value> {
        self.active().tool_definitions()
    }

    fn shared_read(&self, name: &str, args: &Value) -> bool {
        self.source.shared_read(name, args)
    }

    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        if let Some(scope) = self.scope.get() {
            return scope.tools.execute(name, args).await;
        }
        ensure!(
            matches!(name, "_digest" | "_nonempty") || self.shared_read(name, args),
            "unisolated tool"
        );
        let output = self.source.execute(name, args).await?;
        if name == "_digest" && output.code == 0 {
            let tree = output.stdout.trim();
            ensure!(self.tree.get_or_init(|| tree.to_owned()) == tree, Changed);
        }
        if let Some(FileRevision::Current(stamp)) = &output.revision
            && let Some(path) = args["path"].as_str()
        {
            let mut reads = self.read_revisions.lock().unwrap();
            let first = reads.entry(path.into()).or_insert_with(|| stamp.clone());
            ensure!(first == stamp, Changed);
        }
        Ok(output)
    }

    async fn execute_bash(&self, args: &Value, once: &OneShotLedger) -> Result<Option<ToolOutput>> {
        ensure!(
            self.scope.initialized() || self.shared_read("bash", args),
            "unisolated command"
        );
        self.active().execute_bash(args, once).await
    }
}

impl<'a, W: TransactionalWorkspace<Isolated = W>> Primary<'a, W> {
    pub fn new(source: &'a W, start: &'a Snapshot, budget: &'a Budget) -> Self {
        Self {
            source,
            start,
            budget,
            scope: OnceCell::new(),
            tree: OnceLock::new(),
            read_revisions: Mutex::default(),
        }
    }

    fn active(&self) -> &W {
        self.scope.get().map_or(self.source, |s| &s.tools)
    }

    pub fn into_scope(self) -> Option<Isolated<W>> {
        self.scope.into_inner()
    }

    async fn revalidate_reads(&self, tools: &W) -> Result<()> {
        let revisions = std::mem::take(&mut *self.read_revisions.lock().unwrap());
        for (path, stamp) in revisions {
            let output = tools
                .execute("read", &json!({"path":path,"limit":1,"_expected":null}))
                .await?;
            ensure!(
                output.revision == Some(FileRevision::Current(stamp)),
                Changed
            );
        }
        Ok(())
    }

    async fn isolate(&self) -> Result<()> {
        self.scope
            .get_or_try_init(|| async {
                let base = self.source.checkpoint().await?;
                let mut tools = self.source.spawn_isolated(&base).await?;
                tools.set_deadline(self.budget.generate_until);
                if let Some(tree) = self.tree.get() {
                    ensure!(*tree == workspace_digest(&tools).await?, Changed);
                }
                self.revalidate_reads(&tools).await?;
                let input = BlindInput::capture(self.start, None, self.source, &base).await?;
                Ok::<_, anyhow::Error>(Isolated { tools, base, input })
            })
            .await?;
        Ok(())
    }

    pub async fn run<B: InferenceBackend>(
        &self,
        solver: &SearchOrchestrator<'_, B>,
        cancel: &CancellationToken,
        turn: &mut TurnEnvelope,
        observer: &mut Observer<'_>,
    ) -> Result<Draft> {
        let automatic = solver.on_stall.is_some();
        if !automatic {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => anyhow::bail!("cancelled"),
                result = self.isolate() => result?,
            }
        }
        let mut initial = self.start.fork(
            SessionId(uuid::Uuid::new_v4().to_string()),
            self.start.history.version,
        )?;
        if automatic && blind::requests_test(&initial.history) {
            initial.evidence.require_behavior();
        }
        let child = Session::restore(initial);
        crate::ooda::saved(
            &child,
            crate::ooda::Step::Fork(self.start, crate::ooda::Role::Primary),
        );
        let (stage, turns) = if automatic {
            (Stage::Automatic, solver.agent.max_turns)
        } else {
            (Stage::Primary, solver.config.primary_max_turns)
        };
        let episode = solver.config.candidate_episode(Episode {
            max_turns: turns.min(MAX_SEARCH_TURNS),
            deadline: self.budget.primary,
            ..Episode::default()
        });
        let mut attempt = Attempt::start(
            solver.attempts.as_ref(),
            None,
            "primary",
            "Primary",
            episode,
            self.budget,
        );
        let run = Run {
            episode,
            limit: Some((self.budget, stage)),
            anchor: automatic.then_some(|_: &Snapshot| self.isolate()),
        };
        let result = {
            let mut tagged = tag_attempt(observer, attempt.as_ref());
            let drive = solver
                .agent
                .drive(&child, self, None, cancel, &mut tagged, Some(run));
            super::branch::until(&child, self.budget.generate_until, drive).await
        };
        let snapshot = child.snapshot();
        let yielded = matches!(result, Ok(EpisodeExit::YieldSearch { .. }));
        let result = result.and_then(|exit| match exit {
            EpisodeExit::Finish(result) => Ok(result),
            EpisodeExit::YieldSearch { base, reason } => {
                ensure!(base == snapshot.history.version, "stale search handoff");
                emit(turn, observer, "solver", json!({"phase":"yield_search",
                    "base":base,"stop_reason":reason.name(),"remaining_turns":self.budget.remaining(),
                    "remaining_ms":self.budget.wall.map(|end|end.saturating_duration_since(Instant::now()).as_millis())}));
                Ok(snapshot.outcome(Status::Partial, reason.name(), "探索を切り替えました。"))
            }
        });
        if yielded && !self.scope.initialized() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => anyhow::bail!("cancelled"),
                result = self.isolate() => result?,
            }
            crate::ooda::event(&snapshot, crate::ooda::Step::Isolate);
        }
        let outcome = Attempt::generated(
            &mut attempt,
            self.scope.get().map(|s| &s.tools),
            result,
            cancel,
        )
        .await?;
        ensure!(!cancel.is_cancelled(), "cancelled");
        let step = if !snapshot.evidence.allows_search() || outcome.status == Status::Blocked {
            NextStep::Answer
        } else if !automatic || yielded {
            if outcome.stop_reason == "verification_only" {
                NextStep::Verify
            } else {
                NextStep::Explore
            }
        } else if matches!(
            outcome.stop_reason,
            "turn_limit" | "deadline" | "verification_only"
        ) || self.scope.get().is_some_and(|s| s.input.requires_tests())
        {
            NextStep::Verify
        } else {
            NextStep::Answer
        };
        Ok(Draft {
            snapshot,
            outcome,
            step,
            attempt,
        })
    }
}

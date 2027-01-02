use super::{HistoryVersion, Outcome, Session, Snapshot, Status, operations};
use crate::tools::{TransactionalWorkspace, WsCheckpointId};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
pub(crate) struct PendingCommit {
    pub store: PathBuf,
    pub version: HistoryVersion,
    pub base: WsCheckpointId,
    pub winner: WsCheckpointId,
}

impl PendingCommit {
    pub(crate) fn confirm(&self, work: &std::path::Path) -> Result<bool> {
        ensure!(self.store.is_dir(), "missing publication checkpoints");
        ensure!(
            self.store.canonicalize()? == self.store && !self.store.starts_with(work),
            "invalid recovery store"
        );
        let result = std::process::Command::new("/bin/bash")
            .current_dir(work)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("operation", "recover")
            .env("store", &self.store)
            .env("key", self.base.key()?.to_string())
            .env("other", self.winner.key()?.to_string())
            .env("results", "")
            .args(["-c", crate::tools::workspace::transaction("recover")])
            .output()?;
        match result.status.code() {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => anyhow::bail!(
                "workspace recovery unfinished: {}",
                String::from_utf8_lossy(&result.stderr)
            ),
        }
    }
}

impl Session {
    fn prepare_publication(
        &self,
        expected: HistoryVersion,
        snapshot: &Snapshot,
    ) -> Result<(Snapshot, Snapshot)> {
        let parent = self.snapshot();
        ensure!(parent.history.version == expected, "parent history changed");
        let mut next = snapshot.fork(parent.history.id.clone(), snapshot.history.version)?;
        next.history.version.0 = next.history.version.max(expected).0 + 1;
        next.history.turn = next
            .history
            .turn
            .max(self.next.load(super::Ordering::Relaxed));
        Ok((parent, next))
    }

    pub(crate) fn publish_read(
        &self,
        expected: HistoryVersion,
        snapshot: Snapshot,
        outcome: &mut Outcome,
    ) -> Result<()> {
        let _guard = self.try_idle()?;
        let (_, next) = self.prepare_publication(expected, &snapshot)?;
        self.finish_publication(&snapshot, next, outcome)
    }

    pub(crate) async fn publish<W: TransactionalWorkspace>(
        &self,
        expected: HistoryVersion,
        snapshot: Snapshot,
        workspace: &W,
        base: &WsCheckpointId,
        winner: &WsCheckpointId,
        outcome: &mut Outcome,
    ) -> Result<()> {
        let _guard = self.try_idle()?;
        let (parent, mut next) = self.prepare_publication(expected, &snapshot)?;
        if let Some(save) = &self.checkpoint {
            let pending = PendingCommit {
                store: workspace
                    .recovery_store()
                    .ok_or_else(|| anyhow::anyhow!("no recovery store"))?
                    .canonicalize()?,
                version: expected,
                base: base.clone(),
                winner: winner.clone(),
            };
            save(&parent, Some((pending, &next)))?;
            self.publishing.store(true, super::Ordering::Release);
        }
        if let Err(error) = workspace.commit_cas(base, winner).await {
            if let Some(save) = &self.checkpoint
                && let Some(store) = workspace.recovery_store()
            {
                let journal = store.join(format!(".cas-{}-{}", base.0, winner.0));
                if !journal.join("pending").try_exists()?
                    && !journal.join("committed").try_exists()?
                    && !journal.join("scratch").try_exists()?
                {
                    save(&parent, None)?;
                    self.publishing.store(false, super::Ordering::Release);
                }
            }
            return Err(error);
        }
        let was_verified = next.evidence.verified();
        if was_verified
            && operations::recheck(&mut next.evidence, workspace, true)
                .await
                .is_err()
        {
            next.evidence.unverified_action();
        }
        if was_verified && !next.evidence.verified() {
            if outcome.status == Status::Complete {
                outcome.status = Status::Partial;
                outcome.text = format!("【反映後に再検証が必要】{}", outcome.text);
                if let Some(last) = next
                    .history
                    .messages
                    .last_mut()
                    .filter(|m| m["role"] == "assistant")
                {
                    last["content"] = serde_json::json!(outcome.text);
                }
            }
            next.history.instruct("The published workspace differs from the checked candidate. Recheck before claiming completion.");
        }
        self.finish_publication(&snapshot, next, outcome)
    }

    fn finish_publication(
        &self,
        source: &Snapshot,
        next: Snapshot,
        outcome: &mut Outcome,
    ) -> Result<()> {
        outcome.version = next.history.version;
        outcome.session_id = next.history.id.clone();
        self.next
            .fetch_max(next.history.turn, super::Ordering::Relaxed);
        if let Some(save) = &self.checkpoint {
            if let Err(error) = save(&next, None) {
                if !self.publishing.load(super::Ordering::Acquire) {
                    return Err(error);
                }
                outcome.status = Status::Partial;
                outcome.text =
                    format!("ファイルを反映しました。履歴の確定に再開が必要です。{error}");
                return Ok(());
            }
            self.publishing.store(false, super::Ordering::Release);
        }
        crate::ooda::event(&next, crate::ooda::Step::Publish(source));
        *self.committed.write().unwrap() = next;
        self.dirty
            .store(self.checkpoint.is_none(), super::Ordering::Relaxed);
        Ok(())
    }
}

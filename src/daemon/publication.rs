use super::*;
use crate::tools::TransactionalWorkspace;

#[tokio::test]
async fn recovery_only_adopts_the_confirmed_revision() -> Result<()> {
    for stage in ["before", "committed", "edited", "stale"] {
        let dir = tempfile::tempdir()?;
        let mut project = super::tests::project_for(&dir.path().canonicalize()?);
        project.data = project.root.join("state");
        let work = project.root.join("project");
        fs::create_dir(&work)?;
        fs::create_dir(&project.data)?;
        fs::write(work.join("output"), "base")?;
        let local = project.local(&work)?;
        let base = local.checkpoint().await?;
        let isolation = local.spawn_isolated(&base).await?;
        fs::write(isolation.work().join("output"), "candidate")?;
        let winner = isolation.checkpoint().await?;
        let id = SessionId(Uuid::new_v4().to_string());
        let history = History::new(id.clone(), project.scope(&local), vec![]);
        let before = Session::new(history, &project.data)?.snapshot();
        let mut after = before.clone();
        after.history.version = HistoryVersion(1);
        after.history.append("assistant", "delivered".into());
        let (segment, _) = after.memory.save(after.history.version, b"observed")?;
        after.evidence.observe_check(
            "cargo test",
            &crate::tools::ToolOutput::text("ok"),
            "tree",
            Some("tree".into()),
            segment,
        );
        let commit = PendingCommit {
            version: if stage == "stale" {
                HistoryVersion(9)
            } else {
                before.history.version
            },
            store: local.recovery_store().unwrap().canonicalize()?,
            base: base.clone(),
            winner: winner.clone(),
        };
        if stage == "committed" {
            let entry = project.entry(local.clone(), Session::restore(before.clone()));
            let _busy = local.gate.lock().await;
            let mut outcome = after.outcome(Status::Complete, "answer", "delivered");
            let publish = entry.session.publish(
                before.history.version,
                after.clone(),
                &entry.tools,
                &base,
                &winner,
                &mut outcome,
            );
            tokio::pin!(publish);
            tokio::select! {
                biased;
                done = &mut publish => panic!("publication passed a busy workspace {done:?}"),
                _ = std::future::ready(()) => {}
            }
            assert!(project.save(&entry).is_err());
            let path = project.data.join(format!("{}.json", id.0));
            let pending = fs::read(&path)?;
            assert_eq!(serde_json::from_slice::<Value>(&pending)?["schema"], 2);
            let journal = commit.store.join(format!(".cas-{}-{}", base.0, winner.0));
            fs::create_dir(&journal)?;
            let lock = fs::File::open(journal)?;
            lock.try_lock()?;
            assert!(project.find(&id.0).is_err());
            assert_eq!(fs::read(path)?, pending);
            project
                .sessions
                .lock()
                .unwrap()
                .insert(id.0.clone(), entry.clone());
        } else {
            Saved::write(&project.data, &work, &before, Some((commit, &after)))?;
        }
        if stage != "before" {
            local.commit_cas(&base, &winner).await?;
        }
        if stage == "edited" {
            fs::write(work.join("output"), "user")?;
        }
        if stage == "stale" {
            assert!(project.find(&id.0).is_err());
            continue;
        }
        for _ in 0..2 {
            let restored = project.find(&id.0)?.session.snapshot();
            assert_eq!(restored.evidence.verified(), stage == "committed");
            assert_eq!(
                restored.history.version.0,
                if stage == "committed" { 2 } else { 0 }
            );
            if stage == "committed" {
                assert_eq!(
                    restored.history.messages.last().unwrap()["content"],
                    "delivered"
                );
                assert!(restored.memory.read(segment, 0)?.contains("observed"));
            } else {
                assert!(restored.memory.read(segment, 0).is_err());
            }
            project.sessions.lock().unwrap().clear();
        }
        let expected = match stage {
            "edited" => "user",
            "before" => "base",
            _ => "candidate",
        };
        assert_eq!(fs::read_to_string(work.join("output"))?, expected);
    }
    Ok(())
}

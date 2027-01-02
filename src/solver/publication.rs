use super::*;

impl Candidate {
    pub(super) fn awaiting_proof(&self) -> bool {
        self.outcome.status == Status::Partial
            && self.outcome.stop_reason == "unverified"
            && self.snapshot.evidence.can_confirm()
    }

    pub(super) async fn confirm_originals<W: TransactionalWorkspace>(
        &mut self,
        input: &BlindInput,
        workspace: &W,
    ) -> Result<()> {
        if !self.awaiting_proof() || !input.requires_tests() || !self.meets_requirements() {
            return Ok(());
        }
        let Some(proofs) = input
            .required_ids()
            .map(|id| {
                self.gate.successes().find(|e| {
                    e.id == id
                        && e.deterministic
                        && e.kind == CheckKind::ExistingTest
                        && e.tier == CheckTier::HardInvariant
                })
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let work = workspace.spawn_isolated(&self.id).await?;
        let tree = crate::agent::workspace_digest(&work).await?;
        let snapshot = &mut self.snapshot;
        for proof in proofs {
            snapshot
                .evidence
                .accept_original_test(&proof.id, proof.segment, &tree);
        }
        if matches!(
            decide(
                &snapshot.evidence,
                Proposal::Answer {
                    required: snapshot.history.require_verification,
                    retries: 2,
                }
            ),
            Decision::Finish(Status::Complete)
        ) && let Some(last) = snapshot.history.messages.last()
            && last["role"] == "assistant"
            && last["content"] == self.outcome.text
            && let Some(text) = self
                .outcome
                .text
                .strip_prefix(crate::agent::UNVERIFIED_PREFIX)
        {
            self.outcome.text = text.to_owned();
            self.outcome.status = Status::Complete;
            self.outcome.stop_reason = "answer";
        }
        Ok(())
    }

    pub(super) fn adoption_status(&self, review: bool) -> Status {
        let Decision::Finish(status) = decide(
            &self.snapshot.evidence,
            Proposal::Adopt {
                required: self.snapshot.history.require_verification,
                status: self.outcome.status,
                independent: !review || self.gate.satisfies_requirements(),
            },
        ) else {
            unreachable!()
        };
        status
    }

    fn assess(&mut self, review: bool) {
        let status = self.adoption_status(review);
        if !self.gate.skipped.is_empty() {
            self.outcome.text = format!(
                "【未実施の検査】{}\n{}",
                self.gate.skipped.join("、"),
                self.outcome.text
            );
        } else if let Some(path) = self.gate.missing() {
            self.outcome.text = format!("【成果物未確認】{path}\n{}", self.outcome.text);
        } else if let Some(failure) = self.gate.hard_failures().next() {
            self.outcome.text = format!(
                "【反証あり】{} #{}: {}\n{}",
                failure.id, failure.segment.0, failure.detail, self.outcome.text
            );
        } else if status == Status::Partial && self.outcome.status == Status::Complete {
            self.outcome.text = format!("【独立検査は判定不能】{}", self.outcome.text);
        }
        self.outcome.status = status;
        if self.outcome.status != Status::Blocked
            && let Some(last) = self.snapshot.history.messages.last_mut()
            && last["role"] == "assistant"
            && last.get("tool_calls").is_none()
            && last["content"] != self.outcome.text
        {
            last["content"] = json!(self.outcome.text);
        }
    }
}

impl<B: InferenceBackend, W: TransactionalWorkspace<Isolated = W> + 'static> Search<'_, '_, B, W> {
    pub(super) async fn finish_saved(
        &mut self,
        winner: &mut Candidate,
        observer: &mut Observer<'_>,
    ) -> Result<()> {
        let turns = if winner.snapshot.evidence.verified() {
            1
        } else {
            2
        };
        if !winner.confirmable_draft()
            || !matches!(winner.distinction, Contrast::Score(1.0))
            || !winner.gate.perfect()
            || self.budget.remaining() < turns
            || self.budget.freeze.is_some_and(|t| t <= Instant::now())
        {
            return Ok(());
        }
        emit(
            self.turn,
            observer,
            "solver",
            json!({"phase":"confirm_saved","family":winner.family,"max_turns":turns}),
        );
        let work = async {
            let mut draft = winner.snapshot.clone();
            let mut tools = self.workspace.spawn_isolated(&winner.id).await?;
            tools.set_deadline(self.budget.freeze);
            let tree = crate::agent::workspace_digest(&tools).await?;
            if turns == 2 {
                draft.history.instruct(&format!(
                    "Verify the saved submission without editing it. Use bash verify=true only for the remaining requirements. Never repeat a one-shot operation.\n{}",
                    draft.evidence.remaining_checks()
                ));
            }
            let child = Session::restore(draft);
            let episode = self.solver.config.candidate_episode(Episode {
                max_turns: turns,
                deadline: self.budget.freeze,
                final_instruction: Some(
                    "Answer the original request now from the verified results. Do not call tools.",
                ),
                ..Episode::default()
            });
            let out = self
                .solver
                .agent
                .drive(
                    &child,
                    &tools,
                    None,
                    self.cancel,
                    observer,
                    Some(Run::bounded(episode, &self.budget, Stage::Confirm)),
                )
                .await?
                .finished();
            let checked = child.snapshot();
            if out.status == Status::Complete
                && checked.evidence.verified()
                && tree == crate::agent::workspace_digest(&tools).await?
            {
                winner.snapshot = checked;
                winner.outcome = out;
            }
            Ok::<_, anyhow::Error>(())
        };
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => anyhow::bail!("cancelled"),
            _ = wait_until_freeze(self.budget.freeze) => Err(anyhow::anyhow!("confirmation deadline")),
            result = work => result,
        };
        if let Err(error) = result {
            if error.is::<crate::tasks::Approval>() || self.cancel.is_cancelled() {
                return Err(error);
            }
            emit(
                self.turn,
                observer,
                "solver",
                json!({"phase":"confirmation_unavailable"}),
            );
        }
        Ok(())
    }

    pub(super) async fn publish(
        &mut self,
        session: &Session,
        mut winner: Candidate,
        review: bool,
        observer: &mut Observer<'_>,
    ) -> Result<Outcome> {
        winner.assess(review);
        ensure!(!self.cancel.is_cancelled(), "cancelled");
        let applied = if winner.outcome.status == Status::Blocked {
            Err(anyhow::anyhow!("{}", winner.outcome.text))
        } else {
            session
                .publish(
                    self.v0.history.version,
                    winner.snapshot,
                    self.workspace,
                    self.base,
                    &winner.id,
                    &mut winner.outcome,
                )
                .await
        };
        if let Err(error) = applied {
            let saved = self.workspace.preserve(self.base, &winner.id).await?;
            let reason = if winner.outcome.status == Status::Blocked {
                winner.outcome.stop_reason
            } else {
                "conflict"
            };
            emit(
                self.turn,
                observer,
                "solver",
                json!({"phase":"commit_blocked",
                "candidate_id":winner.attempt.as_ref().map(|a|&a.id),
                "stop_reason":reason,"base":self.base,"winner":winner.id,"saved":saved}),
            );
            return Ok(session.snapshot().outcome(
                Status::Blocked,
                reason,
                format!("候補の反映を保留しました。{error}\n開始時と候補の保存先 {saved}"),
            ));
        }
        // Why: Consumers use restore as the terminal solver event.
        let selected = winner.attempt.map(Attempt::selected);
        emit(
            self.turn,
            observer,
            "solver",
            json!({"phase":"restore","candidate_id":selected,"family":winner.family,"outputs":winner.gate.outputs,"status":winner.outcome.status,"conclusive":winner.gate.conclusive()}),
        );
        Ok(winner.outcome)
    }
}

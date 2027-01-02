use crate::vcm::VcmStore;
use crate::{
    agent::Status,
    commands::{CheckStrength, classify_bash, read_only_inspection},
    stream_guard::ToolCall,
    tools::ToolOutput,
    types::{HistoryVersion, SegmentId, SessionId, TurnEnvelope},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod once;
mod progress;
pub use once::OneShotLedger;
pub(crate) use progress::{ProgressMark, StallReason};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Finding {
    Passed,
    Failed,
    Inconclusive,
    Stale,
}

#[derive(Clone, Serialize, Deserialize)]
struct Condition {
    request: HistoryVersion,
    tree: String,
    segment: SegmentId,
    strength: CheckStrength,
    finding: Finding,
    #[serde(default)]
    confirmed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    session: SessionId,
    base: HistoryVersion,
    turn: u64,
    attempt: u32,
    call: String,
    tool: String,
    expected: Option<String>,
}

pub(crate) fn file_key(call: &ToolCall) -> &str {
    call.arguments["path"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches("./")
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Need {
    #[default]
    None,
    Check,
    Content,
    Behavior,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EvidenceLedger {
    lineage: SessionId,
    request: HistoryVersion,
    one_shot: bool,
    no_extra_checks: bool,
    need: Need,
    tree: Option<String>,
    checks: BTreeMap<String, Condition>,
    pending: Vec<Pending>,
    task_failed: bool,
    #[serde(default)]
    pub(crate) progress: ProgressMark,
    pub(crate) files: BTreeMap<String, String>,
    pub(crate) indexed: bool,
    pub(crate) earlier: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EffectClass {
    ReadOnly,
    EphemeralProbe,
    WorkspaceWrite,
    ExternalOrOneShot,
}

enum Verification {
    Verified,
    Missing,
    Refuted,
}

pub(crate) enum Proposal<'a> {
    Tool(&'a ToolCall),
    Next {
        can_branch: bool,
        can_recheck: bool,
    },
    Answer {
        required: bool,
        retries: u32,
    },
    Adopt {
        required: bool,
        status: Status,
        independent: bool,
    },
}

pub(crate) enum Decision {
    Continue,
    CheckDraft(StallReason),
    YieldSearch(StallReason),
    Execute(EffectClass),
    Refuse(&'static str),
    Reobserve,
    Finish(Status),
}

pub(crate) fn decide(ledger: &EvidenceLedger, proposal: Proposal<'_>) -> Decision {
    let satisfied = |required: bool| {
        ledger.pending.is_empty()
            && !ledger.task_failed
            && ((!required && ledger.need == Need::None) || ledger.verified())
    };
    match proposal {
        Proposal::Next {
            can_branch,
            can_recheck,
        } => {
            if ledger.allows_search()
                && let Some(reason) = ledger.progress.stall()
            {
                match ledger.verification() {
                    Verification::Verified => Decision::Continue,
                    _ if !can_branch => Decision::Finish(Status::Partial),
                    Verification::Missing
                        if can_recheck
                            && ledger.need != Need::None
                            && (ledger.indexed || !ledger.checks.is_empty()) =>
                    {
                        Decision::CheckDraft(reason)
                    }
                    _ => Decision::YieldSearch(reason),
                }
            } else {
                Decision::Continue
            }
        }
        Proposal::Tool(call) => {
            let effect = match call.name.as_str() {
                "task" if call.arguments["wait"] == true => EffectClass::ReadOnly,
                "edit" | "write" | "task" => EffectClass::WorkspaceWrite,
                "bash" => {
                    if ledger.no_extra_checks
                        && ledger.need != Need::None
                        && (call.arguments["verify"] == true || call.arguments["probe"] == true)
                    {
                        return Decision::Refuse(
                            "No tool ran. The request forbids additional checks. Answer from the observations already available.",
                        );
                    }
                    let command = call.arguments["command"]
                        .as_str()
                        .unwrap_or_default()
                        .trim();
                    let inspection = read_only_inspection(command);
                    let probe = call.arguments["probe"] == true;
                    if ledger.one_shot && !inspection
                        || call.arguments["one_shot"] == true
                        || call.arguments["operation_id"].is_string()
                        || crate::commands::git_commit(command)
                    {
                        if probe {
                            return Decision::Refuse(
                                "No operation ran. A one-shot action cannot be an experiment.",
                            );
                        }
                        EffectClass::ExternalOrOneShot
                    } else if probe {
                        EffectClass::EphemeralProbe
                    } else if inspection {
                        EffectClass::ReadOnly
                    } else {
                        EffectClass::WorkspaceWrite
                    }
                }
                _ => EffectClass::ReadOnly,
            };
            Decision::Execute(effect)
        }
        Proposal::Adopt {
            required,
            status,
            independent,
        } => {
            if status == Status::Complete && (!independent || !satisfied(required)) {
                Decision::Finish(Status::Partial)
            } else {
                Decision::Finish(status)
            }
        }
        Proposal::Answer { required, retries } => {
            if satisfied(required) {
                Decision::Finish(Status::Complete)
            } else if retries < 2 && !ledger.no_extra_checks {
                Decision::Reobserve
            } else {
                Decision::Finish(Status::Partial)
            }
        }
    }
}

impl EvidenceLedger {
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.checks.len(), self.pending.len())
    }

    pub(crate) fn new(lineage: SessionId) -> Self {
        Self {
            lineage,
            request: HistoryVersion(0),
            one_shot: false,
            no_extra_checks: false,
            need: Need::None,
            tree: None,
            checks: BTreeMap::new(),
            pending: Vec::new(),
            task_failed: false,
            progress: ProgressMark::default(),
            files: BTreeMap::new(),
            indexed: false,
            earlier: Vec::new(),
        }
    }

    pub(crate) fn allows_search(&self) -> bool {
        !self.one_shot && !self.no_extra_checks && self.pending.is_empty()
    }

    pub(crate) fn independent(&self) -> Self {
        Self {
            request: self.request,
            one_shot: self.one_shot,
            no_extra_checks: self.no_extra_checks,
            earlier: self.earlier.clone(),
            ..Self::new(self.lineage.clone())
        }
    }

    pub(crate) fn watch(&mut self, turn: &TurnEnvelope, calls: &[ToolCall]) -> Result<()> {
        ensure!(self.pending.is_empty(), "missing tool results");
        for call in calls {
            ensure!(
                !self.pending.iter().any(|p| p.call == call.id),
                "duplicate tool id"
            );
            self.pending.push(Pending {
                session: turn.session_id.clone(),
                base: turn.base_version,
                turn: turn.turn_id,
                attempt: turn.attempt_id,
                call: call.id.clone(),
                tool: call.name.clone(),
                expected: match call.name.as_str() {
                    "edit" | "write" => self.files.get(file_key(call)).cloned(),
                    _ => None,
                },
            });
        }
        Ok(())
    }

    pub(crate) fn expected_revision(&self, call: &ToolCall) -> Option<&str> {
        self.pending
            .iter()
            .find(|p| p.call == call.id)?
            .expected
            .as_deref()
    }

    pub(crate) fn receive(&mut self, turn: &TurnEnvelope, call: &ToolCall) -> Result<()> {
        let Some(i) = self.pending.iter().position(|p| {
            p.session == turn.session_id
                && p.base == turn.base_version
                && (p.turn, p.attempt) == (turn.turn_id, turn.attempt_id)
                && p.call == call.id
                && p.tool == call.name
        }) else {
            anyhow::bail!("unexpected or duplicate tool result");
        };
        self.pending.swap_remove(i);
        Ok(())
    }

    pub(crate) fn recover(&mut self, version: HistoryVersion, memory: &VcmStore) -> Result<bool> {
        ensure!(self.request <= version, "stale session version");
        memory.owner_dir(&self.lineage)?;
        for check in self.checks.values() {
            let observed = memory.version(check.segment)?;
            ensure!(
                check.request <= self.request
                    && !check.tree.is_empty()
                    && (check.request..=version).contains(&observed),
                "missing verification result"
            );
        }
        let interrupted = !self.pending.is_empty();
        if interrupted {
            self.pending.clear();
            self.unverified_action();
        }
        Ok(interrupted)
    }

    pub(crate) fn begin(&mut self, version: HistoryVersion, request: &str) {
        self.request = version;
        self.progress = ProgressMark::default();
        let lower = request.to_ascii_lowercase();
        self.no_extra_checks = [
            "追加検証禁止",
            "追加の検証は禁止",
            "追加のコマンドは禁止",
            "追加のツールは禁止",
            "do not run additional commands",
            "no additional tools",
            "do not verify",
            "no further verification",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase));
        self.one_shot = lower
            .split(". ")
            .flat_map(|s| s.split(['。', '\n', ';', '；']))
            .any(|clause| {
                let mentions = |words: &[&str]| words.iter().any(|word| clause.contains(word));
                mentions(&["再実行禁止", "do not rerun", "one-shot"])
                    || mentions(&["一度だけ", "一回だけ", "1回だけ", "一度限り"])
                        && mentions(&["実行", "起動", "送信", "コマンド", "操作"])
                    || mentions(&["exactly once", "only once", "once only"])
                        && mentions(&["run ", "execute ", "send ", "command", "operation"])
            });
        self.indexed = false;
        self.task_failed = false;
        if self.verified() {
            self.checks.clear();
        } else {
            self.invalidate();
        }
        self.need = Need::None;
    }

    pub(crate) fn previous_tree(&mut self) -> Option<String> {
        if self.need == Need::None {
            self.tree.take()
        } else {
            None
        }
    }

    pub(crate) fn nonempty_target(&self, whole_tree: bool) -> Option<String> {
        if self.need != Need::Check || self.checks.len() != 1 {
            return None;
        }
        let (command, check) = self.checks.first_key_value()?;
        if check.strength != CheckStrength::Existence
            || whole_tree && self.tree.as_ref() == Some(&check.tree)
        {
            return None;
        }
        crate::commands::nonempty_target(command)
    }

    pub(crate) fn verified(&self) -> bool {
        matches!(self.verification(), Verification::Verified)
    }

    pub(crate) fn require_behavior(&mut self) {
        self.need = Need::Behavior;
    }

    pub(crate) fn can_confirm(&self) -> bool {
        self.allows_search() && !matches!(self.verification(), Verification::Refuted)
    }

    fn verification(&self) -> Verification {
        if self.task_failed {
            return Verification::Refuted;
        }
        let mut unresolved = false;
        let mut covered = false;
        for check in self.checks.values() {
            if matches!(
                check.strength,
                CheckStrength::Behavioral | CheckStrength::Assertion
            ) {
                match check.finding {
                    Finding::Failed => return Verification::Refuted,
                    Finding::Inconclusive | Finding::Stale => unresolved = true,
                    Finding::Passed => {}
                }
            }
            if check.finding == Finding::Passed {
                covered |= match self.need {
                    Need::None | Need::Check => true,
                    Need::Content => matches!(
                        check.strength,
                        CheckStrength::Behavioral | CheckStrength::Assertion
                    ),
                    Need::Behavior => check.strength == CheckStrength::Behavioral,
                };
            }
        }
        if covered && !unresolved && self.tree.is_some() {
            Verification::Verified
        } else {
            Verification::Missing
        }
    }

    pub(crate) fn checks_current_draft(&self, calls: &[ToolCall]) -> bool {
        let required = |c: &Condition| {
            matches!(
                c.strength,
                CheckStrength::Assertion | CheckStrength::Behavioral
            ) && c.finding != Finding::Passed
        };
        let specific = self.checks.values().any(required);
        !calls.is_empty()
            && calls.iter().all(|call| {
                if call.name != "bash"
                    || call.arguments["verify"] != true
                    || !matches!(
                        decide(self, Proposal::Tool(call)),
                        Decision::Execute(EffectClass::ReadOnly | EffectClass::WorkspaceWrite)
                    )
                {
                    return false;
                }
                let Some(command) = call.arguments["command"].as_str() else {
                    return false;
                };
                let check = classify_bash(command);
                matches!(
                    check.strength,
                    CheckStrength::Assertion | CheckStrength::Behavioral
                ) && (self.need != Need::Behavior || check.strength == CheckStrength::Behavioral)
                    && check.subjects.iter().all(|key| match self.checks.get(key) {
                        Some(c) => required(c),
                        None => !specific,
                    })
            })
    }

    pub(crate) fn accept_original_test(&mut self, id: &str, segment: SegmentId, tree: &str) {
        self.reconcile(tree);
        self.tree = Some(tree.to_owned());
        self.checks.insert(
            format!("existing test: {id}"),
            Condition {
                request: self.request,
                tree: tree.to_owned(),
                segment,
                strength: CheckStrength::Behavioral,
                finding: Finding::Passed,
                confirmed: true,
            },
        );
    }

    fn invalidate(&mut self) {
        self.tree = None;
        for check in self.checks.values_mut() {
            if check.finding == Finding::Passed {
                check.finding = Finding::Stale;
            }
        }
    }

    pub(crate) fn reconcile(&mut self, tree: &str) {
        if self.tree.as_deref().is_some_and(|old| old != tree) {
            self.invalidate();
        }
    }

    pub(crate) fn record_edit(&mut self, path: &str, search: bool) {
        self.invalidate();
        self.need = if search {
            Need::Check
        } else if self.need == Need::Behavior || crate::tools::is_source(path.as_ref()) {
            Need::Behavior
        } else {
            Need::Content
        };
    }

    pub(crate) fn record_task(&mut self, failed: bool) {
        self.task_failed = failed;
        if failed {
            self.invalidate();
        }
    }

    pub(crate) fn observe_check(
        &mut self,
        command: &str,
        output: &ToolOutput,
        before: &str,
        tree: Option<String>,
        id: SegmentId,
    ) -> String {
        use CheckStrength::*;
        let check = classify_bash(command);
        let strength = check.strength;
        let moved = tree.as_deref().is_some_and(|stamp| stamp != before);
        if matches!(strength, DisplayOnly | Unknown) {
            self.progress.failed_command(command, output);
            if output.read_only {
                return String::new();
            }
        }
        let inconclusive = inconclusive(output, strength);
        if strength == Behavioral && (output.code != 0 || inconclusive) {
            self.need = Need::Behavior;
        } else if self.need == Need::None {
            self.need = Need::Check;
        }
        if let Some(tree) = tree {
            self.reconcile(&tree);
            self.tree = Some(tree);
        } else {
            self.invalidate();
        }
        if matches!(strength, DisplayOnly | Unknown) {
            if output.code != 0 {
                self.invalidate();
            }
            if self.verified() {
                return String::new();
            }
            return "No assertion or test runner was recognized. Run a separate test with verify=true. For Python use python3 -m unittest or a short python3 -c with top-level assert on actual behavior. Do not combine the check with edits, a pipeline or exit.".into();
        }
        let finding =
            if moved && matches!(strength, Assertion | Behavioral | Syntax) && output.code == 0 {
                Finding::Stale
            } else if inconclusive {
                Finding::Inconclusive
            } else if output.code == 0 {
                Finding::Passed
            } else {
                Finding::Failed
            };
        let passed = finding == Finding::Passed && matches!(strength, Assertion | Behavioral);
        let mut repaired = false;
        for subject in check.subjects {
            let previous = self.checks.get(&subject);
            let gap = previous
                .is_some_and(|c| matches!(c.finding, Finding::Failed | Finding::Inconclusive));
            if finding == Finding::Inconclusive
                && previous.is_some_and(|c| matches!(c.finding, Finding::Failed | Finding::Stale))
            {
                continue;
            }
            let confirmed = previous.is_some_and(|c| c.request == self.request && c.confirmed);
            repaired |= passed && gap && !confirmed;
            self.checks.insert(
                subject,
                Condition {
                    request: self.request,
                    tree: before.to_owned(),
                    segment: id,
                    strength,
                    finding,
                    confirmed: confirmed || passed,
                },
            );
        }
        self.progress.observe(
            command,
            output,
            finding,
            repaired,
            passed && self.verified(),
        );
        match finding {
            Finding::Stale => "Workspace changed while checking. Run a non-mutating check against the current files.".into(),
            Finding::Inconclusive => "The check did not establish a result. Inspect the test setup before changing the implementation.".into(),
            Finding::Failed => format!("Check failed. Inspect the relevant specification and counterexample, repair the cause, then rerun the check. {}",self.summary()),
            _ if !self.verified() => self.summary(),
            _ => String::new(),
        }
    }

    pub(crate) fn unverified_action(&mut self) {
        if self.need != Need::Behavior {
            self.need = Need::Content;
        }
        self.invalidate();
    }

    pub(crate) fn summary(&self) -> String {
        self.describe_checks(false)
    }

    pub(crate) fn remaining_checks(&self) -> String {
        self.describe_checks(true)
    }

    fn describe_checks(&self, only_remaining: bool) -> String {
        use std::fmt::Write;
        let mut text = match self.need {
            Need::Behavior => "Test the changed behavior and edge cases. File existence, display and compilation alone do not count.",
            Need::Content => "Check the requested content or behavior, not only file existence.",
            _ => "",
        }.to_owned();
        if self.task_failed {
            text.push_str(" A child task failed.");
        }
        for (command, check) in &self.checks {
            if only_remaining && check.finding == Finding::Passed {
                continue;
            }
            let status = match check.finding {
                Finding::Stale => "recheck after changes",
                Finding::Passed => "preserve",
                Finding::Inconclusive => "inconclusive",
                Finding::Failed => "failed",
            };
            let label: String = command.chars().take(140).collect();
            let _ = write!(text, "\n#{}, {status}: {label:?}", check.segment.0);
        }
        text
    }
}

fn inconclusive(output: &ToolOutput, strength: CheckStrength) -> bool {
    if matches!(output.code, 124 | 126 | 127 | 130 | 137 | 143) {
        return true;
    }
    if strength != CheckStrength::Behavioral {
        return false;
    }
    let mut tests = None;
    for line in output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .map(str::trim)
    {
        if line.starts_with("Ran 0 tests")
            || line.starts_with("no tests ran")
            || line.starts_with("ModuleNotFoundError:")
            || line.starts_with("SyntaxError:")
        {
            return true;
        }
        if let Some(count) = line
            .strip_prefix("running ")
            .and_then(|s| s.strip_suffix(" tests").or_else(|| s.strip_suffix(" test")))
            .and_then(|s| s.parse::<usize>().ok())
        {
            tests = Some(count.max(tests.unwrap_or_default()));
        }
    }
    tests == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checks_are_bound_to_their_turn_and_cannot_be_substituted() -> Result<()> {
        let id = SessionId("trial".into());
        let mut ledger = EvidenceLedger::new(id.clone());
        let turn = TurnEnvelope::new(id, HistoryVersion(1), 3, "scope".into());
        let calls: Vec<_> = (0..10)
            .map(|n| ToolCall {
                id: n.to_string(),
                name: "bash".into(),
                arguments: json!({"command":"cargo test","verify":true}),
            })
            .collect();
        ledger.watch(&turn, &calls)?;
        let mut late = turn.clone();
        late.attempt_id += 1;
        assert!(ledger.receive(&late, &calls[0]).is_err());
        let mut other = turn.clone();
        other.session_id = SessionId("sibling".into());
        assert!(ledger.receive(&other, &calls[0]).is_err());
        let mut newer = turn.clone();
        newer.base_version.0 += 1;
        assert!(ledger.receive(&newer, &calls[0]).is_err());
        for call in calls[1..].iter().rev() {
            ledger.receive(&turn, call)?;
        }
        assert!(ledger.receive(&turn, &calls[1]).is_err());
        assert!(ledger.watch(&turn, &calls).is_err());
        assert!(!matches!(
            decide(
                &ledger,
                Proposal::Answer {
                    required: false,
                    retries: 0
                }
            ),
            Decision::Finish(Status::Complete)
        ));
        ledger.receive(&turn, &calls[0])?;
        assert!(matches!(
            decide(
                &ledger,
                Proposal::Answer {
                    required: false,
                    retries: 0
                }
            ),
            Decision::Finish(Status::Complete)
        ));
        Ok(())
    }

    #[test]
    fn two_branches_cannot_both_reserve_a_single_effect() -> Result<()> {
        let root = tempfile::tempdir()?;
        let id = SessionId("parent".into());
        let memory = VcmStore::open(root.path(), id.clone(), vec![])?;
        let ledger = EvidenceLedger::new(id);
        let barrier = std::sync::Barrier::new(2);
        let claims = std::thread::scope(|scope| {
            let run = |command: &str| {
                let op = OneShotLedger::new(
                    &ledger,
                    &memory,
                    &json!({"command":command,"operation_id":"demo"}),
                    true,
                )
                .unwrap();
                barrier.wait();
                op.admit().unwrap()
            };
            let first = scope.spawn(move || run("echo 1"));
            let second = scope.spawn(move || run("echo 2"));
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_ne!(claims[0], claims[1]);
        Ok(())
    }

    #[test]
    fn no_op_runner_is_inconclusive() {
        let output = ToolOutput::text("running 0 tests\ntest result: ok. 0 passed; 0 failed;");
        assert!(inconclusive(&output, CheckStrength::Behavioral));
        let output = ToolOutput::text(
            "running 0 tests\nrunning 2 tests\ntest result: ok. 2 passed; 0 failed;",
        );
        assert!(!inconclusive(&output, CheckStrength::Behavioral));
    }
}

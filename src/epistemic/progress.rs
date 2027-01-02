use super::{Finding, ToolOutput};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StallReason {
    RepeatedFailure,
    NoImprovement,
}

impl StallReason {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::RepeatedFailure => "repeated_failure",
            Self::NoImprovement => "no_improvement",
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct ProgressMark {
    idle: u16,
    covered: bool,
    failure: Option<([u8; 32], u8)>,
    measurement: Option<([u8; 32], f64)>,
    improved: bool,
}

impl ProgressMark {
    pub(crate) fn turn(&mut self) {
        self.idle = self.idle.saturating_add(1);
    }

    pub(crate) fn stall(&self) -> Option<StallReason> {
        if self.failure.is_some_and(|(_, n)| n >= 3) {
            Some(StallReason::RepeatedFailure)
        } else if self.idle >= 8 {
            Some(StallReason::NoImprovement)
        } else {
            None
        }
    }

    pub(crate) fn improving(&self) -> bool {
        self.improved && self.stall().is_none()
    }

    fn advance(&mut self) {
        self.idle = 0;
        self.improved = true;
        self.failure = None;
    }

    pub(crate) fn measure(&mut self, key: [u8; 32], value: f64) {
        if !value.is_finite() {
            return;
        }
        if let Some((basis, best)) = self.measurement
            && basis == key
        {
            if value <= best {
                return;
            }
            self.advance();
        }
        self.measurement = Some((key, value));
    }

    pub(super) fn observe(
        &mut self,
        command: &str,
        output: &ToolOutput,
        finding: Finding,
        repaired: bool,
        covered: bool,
    ) {
        if finding == Finding::Failed {
            self.failure(command, output, test_counts(output));
        } else {
            self.failure = None;
            if finding == Finding::Passed && (repaired || (covered && !self.covered)) {
                self.covered |= covered;
                self.advance();
            }
        }
    }

    pub(crate) fn failed_command(&mut self, command: &str, output: &ToolOutput) {
        if super::inconclusive(output, super::CheckStrength::Unknown) {
            self.failure = None;
        } else if output.code != 0 {
            self.failure(command, output, None);
        }
    }

    fn failure(&mut self, command: &str, output: &ToolOutput, counts: Option<(u32, u32)>) {
        let mut key = blake3::Hasher::new();
        key.update(command.as_bytes())
            .update(&output.code.to_le_bytes());
        if let Some((passed, failed)) = counts {
            key.update(&(passed + failed).to_le_bytes());
            self.measure(*key.finalize().as_bytes(), passed as f64);
        }
        for stream in [&output.stdout, &output.stderr] {
            for line in stream.lines() {
                let stable = if line.starts_with("test result: ") {
                    line.split("; finished in ").next().unwrap()
                } else if line.starts_with("Ran ")
                    && (line.contains(" tests in ") || line.contains(" test in "))
                {
                    line.split(" in ").next().unwrap()
                } else {
                    line
                };
                key.update(stable.as_bytes()).update(b"\n");
            }
            key.update(&[0]);
        }
        let stamp = *key.finalize().as_bytes();
        let n = self
            .failure
            .filter(|(prior, _)| *prior == stamp)
            .map_or(0, |(_, n)| n);
        self.failure = Some((stamp, n.saturating_add(1)));
    }
}

fn test_counts(output: &ToolOutput) -> Option<(u32, u32)> {
    for stream in [&output.stderr, &output.stdout] {
        for line in stream.lines().rev() {
            if let Some(summary) = line
                .strip_prefix("FAILED (")
                .and_then(|s| s.strip_suffix(')'))
            {
                let total: u32 = stream
                    .lines()
                    .rev()
                    .find_map(|s| {
                        let line = s.strip_prefix("Ran ")?;
                        line.split_once(" tests in ")
                            .or_else(|| line.split_once(" test in "))
                    })?
                    .0
                    .parse()
                    .ok()?;
                let mut failed = 0u32;
                for item in summary.split(", ") {
                    let (name, count) = item.split_once('=')?;
                    if !matches!(name, "errors" | "failures") {
                        return None;
                    }
                    failed = failed.checked_add(count.parse().ok()?)?;
                }
                return (failed > 0).then_some((total.checked_sub(failed)?, failed));
            }
            if let Some(result) = line.strip_prefix("test result: FAILED. ") {
                let (passed, rest) = result.split_once(" passed; ")?;
                let (failed, _) = rest.split_once(" failed;")?;
                let (passed, failed) = (passed.parse::<u32>().ok()?, failed.parse::<u32>().ok()?);
                passed.checked_add(failed)?;
                return (failed > 0).then_some((passed, failed));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_streak_is_specific_to_the_check_and_the_result() {
        let mut mark = ProgressMark::default();
        let fail = |mark: &mut ProgressMark, command: &str, error: &str| {
            mark.turn();
            mark.observe(
                command,
                &ToolOutput::failure(error),
                Finding::Failed,
                false,
                false,
            );
        };
        fail(&mut mark, "test a", "one");
        fail(&mut mark, "test a", "two");
        fail(&mut mark, "test b", "two");
        fail(&mut mark, "test b", "two");
        assert_eq!(mark.stall(), None);
        let mut mark: ProgressMark = serde_json::from_value(serde_json::json!(mark)).unwrap();
        fail(&mut mark, "test b", "two");
        assert_eq!(mark.stall(), Some(StallReason::RepeatedFailure));
        mark.observe(
            "test b",
            &ToolOutput::text(""),
            Finding::Passed,
            false,
            true,
        );
        assert!(mark.improving());
        for _ in 0..7 {
            mark.turn();
            mark.observe(
                "test b",
                &ToolOutput::text(""),
                Finding::Passed,
                false,
                true,
            );
        }
        assert_eq!(mark.stall(), None);
        mark.turn();
        assert_eq!(mark.stall(), Some(StallReason::NoImprovement));
        mark.observe("test a", &ToolOutput::text(""), Finding::Passed, true, true);
        assert!(mark.improving());
    }

    #[test]
    fn unittest_durations_do_not_change_the_failure_identity() {
        let mut mark = ProgressMark::default();
        assert_eq!(
            test_counts(&ToolOutput::failure(
                "Ran 1 test in 0.01s\nFAILED (failures=1)"
            )),
            Some((0, 1))
        );
        for (i, failures) in [3, 1, 1, 1].into_iter().enumerate() {
            mark.turn();
            let output = ToolOutput::failure(format!(
                "Ran 4 tests in 0.00{i}s\n\nFAILED (failures={failures}, errors=1)"
            ));
            mark.observe(
                "python3 -m unittest",
                &output,
                Finding::Failed,
                false,
                false,
            );
            if i == 1 {
                assert_eq!(mark.idle, 0);
            }
        }
        assert_eq!(mark.stall(), Some(StallReason::RepeatedFailure));
    }

    #[test]
    fn an_unrecognized_command_can_stall_but_cannot_verify() {
        let mut ledger = super::super::EvidenceLedger::new(crate::types::SessionId("main".into()));
        let cmd = "python3 -c 'assert False'";
        for (n, code) in [1, 1, 124, 1, 1, 1].into_iter().enumerate() {
            ledger.progress.turn();
            ledger.observe_check(
                cmd,
                &ToolOutput {
                    code,
                    ..ToolOutput::failure("assertion failed")
                },
                "tree",
                None,
                crate::types::SegmentId(n as u32 + 1),
            );
            assert_eq!(ledger.progress.stall().is_some(), n == 5);
        }
        assert!(!ledger.verified());
        assert!(ledger.checks.is_empty());
    }

    #[test]
    fn repairing_another_condition_counts_once_even_if_the_first_must_be_rechecked() {
        let mut ledger = super::super::EvidenceLedger::new(crate::types::SessionId("main".into()));
        let mut run = |command, passed| {
            ledger.progress.turn();
            let output = if passed {
                ToolOutput::text("ok")
            } else {
                ToolOutput::failure("test failed")
            };
            ledger.observe_check(
                command,
                &output,
                "tree",
                Some("tree".into()),
                crate::types::SegmentId(1),
            );
            ledger.invalidate();
            ledger.progress.idle
        };
        assert_eq!(run("cargo test a", false), 1);
        assert_eq!(run("cargo test b", false), 2);
        assert_eq!(run("cargo test a", true), 0);
        assert_eq!(run("cargo test a", true), 1);
        assert_eq!(run("cargo test b", true), 0);
        assert_eq!(run("cargo test a", false), 1);
        assert_eq!(run("cargo test a", true), 2);
    }

    #[test]
    fn older_ledgers_do_not_invent_a_stall_or_lose_confirmed_results() -> anyhow::Result<()> {
        use crate::{
            epistemic::EvidenceLedger,
            types::{SegmentId, SessionId},
        };
        let mut ledger = EvidenceLedger::new(SessionId("legacy".into()));
        ledger.observe_check(
            "cargo test",
            &ToolOutput::text("ok"),
            "tree",
            Some("tree".into()),
            SegmentId(1),
        );
        let mut saved = serde_json::to_value(ledger)?;
        saved.as_object_mut().unwrap().remove("progress");
        for check in saved["checks"].as_object_mut().unwrap().values_mut() {
            check.as_object_mut().unwrap().remove("confirmed");
        }
        let ledger: EvidenceLedger = serde_json::from_value(saved)?;
        assert!(ledger.verified());
        assert!(!ledger.progress.improving());
        assert_eq!(ledger.progress.stall(), None);
        Ok(())
    }

    #[test]
    fn only_a_new_best_on_the_same_scale_advances_the_clock() {
        let mut mark = ProgressMark::default();
        let mut run = |cmd, passed, failed| {
            mark.turn();
            let output = ToolOutput::failure(format!(
                "test result: FAILED. {passed} passed; {failed} failed; 0 ignored"
            ));
            mark.observe(cmd, &output, Finding::Failed, false, false);
            mark.idle
        };
        assert_eq!(run("cargo test", 1, 4), 1);
        assert_eq!(run("cargo test", 3, 2), 0);
        assert_eq!(run("cargo test", 1, 4), 1);
        assert_eq!(run("cargo test", 3, 2), 2);
        assert_eq!(run("cargo test", 4, 2), 3);
        assert_eq!(run("cargo test --lib", 5, 1), 4);
    }
}

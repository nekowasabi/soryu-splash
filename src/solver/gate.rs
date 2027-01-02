use super::*;
use crate::types::SegmentId;
use std::collections::{BTreeMap, HashSet, VecDeque};
use tokio::task::JoinSet;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum CheckTier {
    HardInvariant,
    GeneralizationProbe,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum CheckKind {
    ExistingTest,
    Example,
    Property,
    Contrast,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct FalsifierCheck {
    #[serde(skip)]
    pub deterministic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CheckKind>,
    pub id: String,
    pub tier: CheckTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default)]
    pub basis: String,
    #[serde(skip)]
    pub quoted: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub calculation: String,
    #[serde(default)]
    pub artifact: String,
    #[serde(skip)]
    pub control: Option<Control>,
    #[serde(default, skip_serializing)]
    pub python: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default)]
    pub command: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    60
}

#[derive(Clone, Default)]
pub(super) struct Control {
    pub(super) expected: Option<Value>,
    literal: bool,
    pub(super) reference_error: Option<i32>,
    present: bool,
    code: Option<i32>,
    measurement: Option<Value>,
    pub diagnostic: String,
}

async fn present(tools: &impl ToolExecutor, path: &str) -> Result<bool> {
    let command = format!("test -f {}", shlex::try_quote(path)?);
    let result = tools
        .execute("bash", &json!({"command":command,"timeout":10}))
        .await?;
    ensure!(
        matches!(result.code, 0 | 1),
        "cannot check artifact presence"
    );
    Ok(result.code == 0)
}

fn normalized_quote(text: &str) -> String {
    // Why: Keep literal wildcards and operators in inline code when stripping Markdown emphasis.
    let mut plain = String::new();
    for (i, part) in text.split('`').enumerate() {
        if i % 2 == 0 {
            plain.push_str(&part.replace("**", ""));
        } else {
            plain.push_str(part);
        }
    }
    plain.retain(|c| !c.is_whitespace());
    plain
}

fn declared_output(path: &str, history: &crate::agent::History) -> bool {
    let path = path.strip_prefix("/app/").unwrap_or(path);
    let member = |c: char| c.is_ascii_alphanumeric() || ".-_/".contains(c);
    !path.trim().is_empty()
        && history
            .messages
            .iter()
            .filter_map(crate::agent::History::user_request)
            .any(|request| {
                request.match_indices(path).any(|(i, _)| {
                    let left = request[..i].strip_suffix("/app/").unwrap_or(&request[..i]);
                    let right = &request[i + path.len()..];
                    let end = right
                        .strip_prefix('.')
                        .is_some_and(|s| s.is_empty() || s.starts_with(char::is_whitespace));
                    !left.ends_with(member) && (!right.starts_with(member) || end)
                })
            })
}

fn stated_pair(citation: &str, input: &Value, expected: &Value) -> bool {
    let exact = |text: &str, value: &Value| {
        let text = text.trim().trim_matches(['`', '*']);
        match serde_json::from_str::<Value>(text) {
            Ok(parsed) => parsed == *value,
            Err(_) => value.as_str() == Some(text),
        }
    };
    citation.split([';', '；', '、', '。', '\n']).any(|part| {
        let normalized = part.replace("->", "→").replace("=>", "→");
        let Some((left, right)) = normalized.split_once(['→', '⇒']) else {
            return false;
        };
        let left = left.trim();
        let last_literal = left.rsplit_once(". ").map_or(left, |(_, v)| v);
        let last_literal = last_literal
            .split_once([':', '：'])
            .map_or(last_literal, |(_, v)| v);
        (exact(left, input) || exact(last_literal, input))
            && exact(right.trim_end().trim_end_matches('.'), expected)
    })
}

fn python_command(source: &str) -> Result<String> {
    let program = format!(
        "{}\n{source}\nunknown('Missing comparison')",
        include_str!("compare.py")
    );
    Ok(shlex::try_join(["python3", "-I", "-B", "-c", &program])?)
}

fn has_observation(value: &Value) -> bool {
    match value {
        Value::Number(_) | Value::Bool(_) => true,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(items) => items.iter().any(has_observation),
        Value::Object(fields) => fields.values().any(has_observation),
        Value::Null => false,
    }
}

impl FalsifierCheck {
    fn authority(&self, result: &Value) -> (CheckKind, CheckTier) {
        use CheckKind::*;
        if self.deterministic {
            return (self.kind.unwrap_or(Property), self.tier);
        }
        let cited = self
            .line
            .map(|_| self.basis.as_str())
            .or(self.quoted.as_deref());
        let example = cited.is_some_and(|s| stated_pair(s, &result["input"], &result["expected"]));
        let kind = self
            .kind
            .unwrap_or(if example { Example } else { Property });
        let tier = if kind == Example && example {
            self.tier
        } else {
            CheckTier::GeneralizationProbe
        };
        (kind, tier)
    }

    pub(super) fn public_problem(&self) -> Option<&'static str> {
        let control = self.control.as_ref()?;
        if self.deterministic {
            return None;
        }
        if let Some(hint) = self.reference_error_hint()
            && (control.reference_error.is_some()
                || !control
                    .expected
                    .as_ref()
                    .is_some_and(|v| stated_example(v, &self.basis)))
        {
            return Some(hint);
        }
        if control.reference_error.is_some() {
            return Some("The public reference did not calculate an expectation.");
        }
        match control.code {
            Some(0 | 42) if control.measurement.as_ref().is_some_and(|v| v.is_object()) => None,
            Some(1) if !control.present && !control.diagnostic.contains("SyntaxError:") => None,
            _ => Some("The public run did not return a valid comparison. Inspect its setup."),
        }
    }

    pub fn source(&self) -> Value {
        let mut source = json!(self);
        if let Some(script) = &self.python {
            source.as_object_mut().unwrap().remove("command");
            source["python"] = json!(script);
        }
        source
    }

    pub fn reference_error_hint(&self) -> Option<&'static str> {
        let control = self.control.as_ref()?;
        if control.reference_error.is_some() && control.diagnostic.contains("_serialize") {
            Some(
                "Use JSON-safe values. Convert mappings with non-string keys to ordered lists of pairs in both reference and python. Preserve key types.",
            )
        } else if control.literal {
            Some("Replace the literal reference with a calculation using the given inputs.")
        } else if control.reference_error.is_some()
            && (control.diagnostic.contains("SyntaxError")
                || self
                    .reference
                    .as_deref()
                    .is_some_and(|s| s.trim_start().starts_with("calc:")))
        {
            Some("The reference is invalid Python. Supply executable code assigning expected.")
        } else {
            None
        }
    }

    fn resolve_basis(&mut self, blind: &crate::agent::History) -> bool {
        if let Some(line) = self.line {
            let Some(text) = blind.requirement_line(line) else {
                self.basis.clear();
                return false;
            };
            self.basis = text.into();
            return true;
        }
        let basis = self.basis.trim();
        let quote = ["; calc:", ";calc:", "\ncalc:"]
            .iter()
            .find_map(|separator| basis.split_once(separator).map(|(s, _)| s))
            .unwrap_or(basis);
        let quote = quote
            .strip_prefix("verbatim requirement:")
            .or_else(|| quote.strip_prefix("verbatim:"))
            .unwrap_or(quote);
        let excerpt = quote.trim();
        let quote = normalized_quote(excerpt.trim_matches('"'));
        if quote.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            return false;
        }
        self.quoted = blind
            .messages
            .iter()
            .filter_map(crate::agent::History::user_request)
            .flat_map(str::lines)
            .find(|line| normalized_quote(line).contains(&quote))
            .map(str::to_owned);
        self.quoted.is_some()
    }

    fn args(&self) -> Value {
        json!({"command":self.command,"timeout":self.timeout_secs,"verify":true})
    }
}

#[derive(Deserialize, Serialize, Default)]
pub(super) struct FalsifierSuite {
    #[serde(skip)]
    pub unverified: Vec<String>,
    pub checks: Vec<FalsifierCheck>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

fn oversized(command: &str) -> bool {
    // Why: Harbor quotes the isolated command twice. Each apostrophe expands to 17 bytes.
    command.len() + 16 * command.matches('\'').count() > 65_536
}

impl FalsifierSuite {
    pub fn patched(&self, edits: Value) -> Result<Self> {
        #[derive(Deserialize)]
        struct Repairs {
            checks: Vec<serde_json::Map<String, Value>>,
        }
        let repairs: Repairs = serde_json::from_value(edits)?;
        let mut updated = Self::default();
        for patch in repairs.checks {
            let id = patch
                .get("id")
                .and_then(Value::as_str)
                .context("missing repair ID")?;
            let original = self
                .checks
                .iter()
                .find(|c| c.id == id)
                .context("unknown repair ID")?;
            ensure!(
                patch.len() > 1
                    && patch.keys().all(|k| matches!(
                        k.as_str(),
                        "id" | "reference"
                            | "python"
                            | "command"
                            | "basis"
                            | "line"
                            | "calculation"
                            | "tier"
                            | "artifact"
                            | "timeout_secs"
                    )),
                "invalid repair fields"
            );
            ensure!(
                patch.get("tier").is_none_or(|s| *s == json!(original.tier))
                    && patch
                        .get("artifact")
                        .is_none_or(|s| *s == original.artifact),
                "repair changes the original authority or target"
            );
            let mut value = original.source();
            let merged = value.as_object_mut().unwrap();
            if patch.contains_key("basis") {
                merged.remove("line");
            }
            if patch.contains_key("python") {
                merged.remove("command");
            }
            if patch.contains_key("command") {
                merged.remove("python");
            }
            merged.extend(patch);
            updated.checks.push(serde_json::from_value(value)?);
        }
        Ok(updated)
    }

    pub async fn controls<W: TransactionalWorkspace>(
        &mut self,
        workspace: &W,
        base: &WsCheckpointId,
    ) -> Result<()> {
        for check in &mut self.checks {
            let public = workspace.spawn_isolated(base).await?;
            let present = present(&public, &check.artifact).await?;
            let mut control = Control {
                present,
                ..Default::default()
            };
            if let Some(source) = &check.reference {
                // Why: An absent submission must not mask a parser or arithmetic error in the public reference.
                let quoted = serde_json::to_string(source)?;
                let observation =
                    serde_json::to_string(check.python.as_deref().unwrap_or_default())?;
                let command = python_command(&format!(
                    "sys.stdout=sys.__stdout__\nprint=_reference_print\nglobals().update(_shared_inputs({quoted},{observation}))\nif _literal_reference({quoted}): _print('soryu:literal',file=sys.stderr)\n{source}\nif 'expected' in globals():\n    _print('\\n'+_serialize(expected),file=sys.__stdout__)\nraise SystemExit(0)"
                ))?;
                if !check.deterministic && oversized(&command) {
                    self.skipped.push(check.id.clone());
                    continue;
                }
                let output = public
                    .execute(
                        "bash",
                        &json!({"command":command,"timeout":check.timeout_secs,"verify":true}),
                    )
                    .await?;
                control.literal = output.stderr.lines().any(|s| s == "soryu:literal");
                let expected = serde_json::from_str::<Value>(&output.stdout)
                    .ok()
                    .filter(|v| output.code == 0 && has_observation(v));
                let Some(expected) = expected else {
                    control.reference_error = Some(output.code);
                    control.diagnostic = clip(&output.content(), 900).to_owned();
                    check.control = Some(control);
                    continue;
                };
                if let Some(script) = &check.python {
                    let encoded = serde_json::to_string(&expected.to_string())?;
                    check.command =
                        python_command(&format!("expected=json.loads({encoded})\n{script}"))?;
                }
                control.expected = Some(expected);
                // Why: Built-in checks include missing-submission failures. Running them on an empty tree would mask that same failure on a candidate.
                if check.deterministic {
                    check.control = Some(control);
                    continue;
                }
            }
            if oversized(&check.command) && !check.deterministic {
                self.skipped.push(check.id.clone());
                continue;
            }
            let baseline = if check.reference.is_some() {
                workspace.spawn_isolated(base).await?
            } else {
                public
            };
            let output = baseline.execute("bash", &check.args()).await?;
            control.code = Some(output.code);
            if !output.stdout.trim().is_empty() {
                control.measurement =
                    Some(serde_json::from_str(&output.stdout).unwrap_or_default());
            }
            control.diagnostic = clip(&output.content(), 900).to_owned();
            check.control = Some(control);
        }
        self.checks
            .retain(|check| !self.skipped.contains(&check.id));
        Ok(())
    }

    pub fn validate(&mut self, blind: &crate::agent::History) -> Result<()> {
        self.outputs.retain(|path| declared_output(path, blind));
        self.outputs.sort();
        self.outputs.dedup();
        let mut ids = HashSet::new();
        ensure!((1..=3).contains(&self.checks.len()), "invalid suite size");
        for c in &mut self.checks {
            ensure!(
                c.deterministic || c.kind != Some(CheckKind::ExistingTest),
                "existing tests require a frozen source"
            );
            if let Some(source) = &c.python {
                ensure!(
                    !source.trim().is_empty() && c.command.is_empty(),
                    "expected exactly one check program"
                );
                c.command = python_command(source)?;
            }
            if !c.resolve_basis(blind)
                || matches!(c.kind, Some(CheckKind::Property | CheckKind::Contrast))
            {
                c.tier = CheckTier::GeneralizationProbe;
            }
            ensure!(
                !c.id.trim().is_empty()
                    && ids.insert(&c.id)
                    && (1..=600).contains(&c.timeout_secs)
                    && !c.command.trim().is_empty(),
                "invalid check"
            );
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub(super) struct Evidence {
    pub deterministic: bool,
    pub kind: CheckKind,
    pub id: String,
    pub tier: CheckTier,
    pub basis: String,
    pub segment: SegmentId,
    pub code: i32,
    pub inconclusive: bool,
    #[serde(skip)]
    pub interrupted_before_observation: bool,
    pub artifact_present: bool,
    pub reference_ok: Option<bool>,
    pub reason: Option<&'static str>,
    pub detail: String,
    #[serde(skip)]
    pub discrepancy: Option<branch::Counterexample>,
    pub fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measurement: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison_id: Option<String>,
    pub score: f64,
}

#[derive(Default, Serialize)]
pub(super) struct GateVerdict {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unverified: Vec<String>,
    pub checks: Vec<Evidence>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    pub outputs: BTreeMap<String, bool>,
    pub complexity: u64,
}

impl GateVerdict {
    pub fn missing(&self) -> Option<&str> {
        self.outputs
            .iter()
            .find_map(|(path, exists)| (!exists).then_some(path.as_str()))
    }
    pub fn successes(&self) -> impl Iterator<Item = &Evidence> {
        self.checks
            .iter()
            .filter(|c| c.code == 0 && !c.inconclusive)
    }

    pub fn hard_failures(&self) -> impl Iterator<Item = &Evidence> {
        self.checks
            .iter()
            .filter(|c| c.tier == CheckTier::HardInvariant && c.code != 0 && !c.inconclusive)
    }

    pub fn probe_score(&self) -> f64 {
        let mut count = 0;
        let mut total = 0.;
        for check in &self.checks {
            if !check.inconclusive && check.tier == CheckTier::GeneralizationProbe {
                count += 1;
                total += check.score;
            }
        }
        if count == 0 {
            1.
        } else {
            total / f64::from(count)
        }
    }

    pub fn conclusive(&self) -> bool {
        self.missing().is_none()
            && self.skipped.is_empty()
            && !self.checks.is_empty()
            && self.checks.iter().all(|c| !c.inconclusive)
    }

    pub fn perfect(&self) -> bool {
        self.conclusive() && self.hard_failures().next().is_none() && self.probe_score() == 1.
    }

    pub(super) fn satisfies_requirements(&self) -> bool {
        self.missing().is_none()
            && self.skipped.is_empty()
            && self.hard_failures().next().is_none()
            && (self.conclusive()
                || (self
                    .successes()
                    .any(|check| check.tier == CheckTier::HardInvariant)
                    && !self
                        .checks
                        .iter()
                        .any(|check| check.tier == CheckTier::HardInvariant && check.inconclusive)))
    }

    pub(super) fn counterexample(&self) -> Option<&Evidence> {
        self.checks
            .iter()
            .find(|c| !c.deterministic && c.code == 42 && !c.inconclusive)
    }

    pub(super) fn can_be_replaced(&self, suite: &FalsifierSuite) -> bool {
        self.counterexample().is_none()
            || suite.checks.iter().any(|check| {
                check.tier == CheckTier::HardInvariant
                    && (check.deterministic
                        || matches!(check.kind, None | Some(CheckKind::Example)))
            })
    }

    pub(super) fn preserves(&self, prior: &Self) -> bool {
        let passes = |check: &Evidence| {
            self.successes().any(|new| {
                new.id == check.id
                    && new.tier == check.tier
                    && new.comparison_id == check.comparison_id
            })
        };
        if !prior
            .successes()
            .filter(|e| e.tier == CheckTier::HardInvariant)
            .all(passes)
            || prior
                .outputs
                .iter()
                .any(|(path, done)| *done && self.outputs.get(path) != Some(&true))
        {
            return false;
        }
        if let Some(failed) = prior.counterexample() {
            return passes(failed)
                && self.hard_failures().next().is_none()
                && self.successes().any(|e| e.tier == CheckTier::HardInvariant);
        }
        true
    }
}

pub(super) async fn verify<W: TransactionalWorkspace>(
    workspace: &W,
    candidate: &mut Candidate,
    suite: &FalsifierSuite,
    parallelism: usize,
) -> Result<GateVerdict> {
    let mut verdict = run_checks(workspace, candidate, suite, parallelism).await?;
    if let Some(remaining) = verdict.interrupted(suite)
        && (candidate.outcome.status == Status::Complete
            || candidate.awaiting_proof()
                && remaining
                    .checks
                    .iter()
                    .all(|c| c.deterministic && c.kind == Some(CheckKind::ExistingTest)))
    {
        let retry = run_checks(workspace, candidate, &remaining, parallelism).await?;
        for result in retry.checks {
            if !result.inconclusive
                && let Some(prior) = verdict.checks.iter_mut().find(|e| e.id == result.id)
            {
                *prior = result;
            }
        }
    }
    verdict.record_progress(candidate);
    Ok(verdict)
}

async fn run_checks<W: TransactionalWorkspace>(
    workspace: &W,
    candidate: &mut Candidate,
    suite: &FalsifierSuite,
    parallelism: usize,
) -> Result<GateVerdict> {
    let mut verdict = GateVerdict {
        complexity: candidate.diff_bytes,
        skipped: suite.skipped.clone(),
        unverified: suite.unverified.clone(),
        ..Default::default()
    };
    let mut jobs = JoinSet::new();
    let mut pending: VecDeque<_> = suite
        .checks
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, check)| (index, check, None))
        .collect();
    let mut completed = Vec::with_capacity(suite.checks.len());
    loop {
        while jobs.len() < parallelism.max(1) {
            let Some((suite_index, check, first_run)) = pending.pop_front() else {
                break;
            };
            let isolated = workspace.spawn_isolated(&candidate.id).await?;
            jobs.spawn(async move {
                let exists = present(&isolated, &check.artifact).await?;
                let output = if let Some(control) = &check.control
                    && let Some(code) = control.reference_error
                {
                    ToolOutput {
                        code,
                        ..ToolOutput::text(control.diagnostic.clone())
                    }
                } else {
                    isolated.execute("bash", &check.args()).await?
                };
                Ok::<_, anyhow::Error>((suite_index, check, exists, output, first_run))
            });
        }
        let Some(job) = jobs.join_next().await else {
            break;
        };
        let (index, check, exists, output, first_run) = job??;
        let interrupted = first_run.is_none() && matches!(output.code, 124 | 137 | 143);
        let comparison = match assess(&check, exists, &output) {
            Ok((_, data)) if !check.deterministic && first_run.is_none() => {
                pending.push_back((index, check, Some(data)));
                continue;
            }
            Ok((_, data)) if first_run.is_some_and(|first| first != data) => {
                Err("comparison changed on a clean replay")
            }
            result => result,
        };
        completed.push((index, check, exists, output, comparison, interrupted));
    }
    completed.sort_unstable_by_key(|(suite_index, ..)| *suite_index);
    for (_, check, exists, output, comparison, interrupted) in completed {
        if !check.artifact.is_empty()
            && (check.deterministic || suite.outputs.contains(&check.artifact))
        {
            verdict.outputs.insert(check.artifact.clone(), exists);
        }
        let code = output.code;
        let reason = comparison.as_ref().err().copied();
        let (score, v) = comparison.unwrap_or_default();
        let (kind, tier) = check.authority(&v);
        let inconclusive = reason.is_some();
        let numeric = v["expected"].is_number() && v["actual"].is_number();
        let comparison_id = if !inconclusive {
            let mut key = blake3::Hasher::new();
            serde_json::to_writer(
                &mut key,
                &(
                    &check.id,
                    &check.command,
                    &check.artifact,
                    kind,
                    tier,
                    comparison_basis(&v),
                ),
            )?;
            Some(key.finalize().to_hex().to_string())
        } else {
            None
        };
        let measurement = numeric.then(|| {
            json!({
                "target":v["target"].as_str().map(|s|clip(s,200)),
                "relation":v.get("relation").map_or(json!("eq"),Clone::clone),
                "expected":v["expected"],"actual":v["actual"],
                "unit":v["unit"].as_str().map(|u|clip(u,64)),"tolerance":v["tolerance"]
            })
        });
        let discrepancy = (code == 42 && !inconclusive).then(|| branch::Counterexample::new(v));
        let detail = output.content();
        let record = json!({
            "check":check, "code":code, "output":detail, "reason":reason,
            "control":check.control.as_ref().map(|c|json!({
                "artifact_present":c.present,"passed":c.code==Some(0),"detail":c.diagnostic
            }))
        });
        let snapshot = &mut candidate.snapshot;
        let (segment, _) = snapshot
            .memory
            .save(snapshot.history.version, &serde_json::to_vec(&record)?)?;
        verdict.checks.push(Evidence {
            deterministic: check.deterministic,
            artifact_present: exists,
            reference_ok: check
                .reference
                .as_ref()
                .and_then(|_| check.control.as_ref().map(|c| c.expected.is_some())),
            id: check.id,
            basis: check.basis,
            kind,
            tier,
            code,
            inconclusive,
            interrupted_before_observation: interrupted,
            reason,
            segment,
            score,
            measurement,
            comparison_id,
            fingerprint: blake3::hash(detail.as_bytes()).to_hex().to_string(),
            detail: clip(&detail, 420).into(),
            discrepancy,
        });
    }
    // Why: A checker may stop at its first missing prerequisite before opening the other deliverables.
    for path in &suite.outputs {
        if !verdict.outputs.contains_key(path) {
            let isolated = workspace.spawn_isolated(&candidate.id).await?;
            verdict
                .outputs
                .insert(path.clone(), present(&isolated, path).await?);
        }
    }
    verdict.checks.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(verdict)
}

fn matches_measurement(
    expected: &Value,
    actual: &Value,
    data: &Value,
) -> Result<bool, &'static str> {
    let relation = match data.get("relation") {
        None => "eq",
        Some(r) => r.as_str().ok_or("invalid relation")?,
    };
    if data["unit"] == "matches" {
        let total = expected
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or("invalid total")?;
        let count = actual
            .as_u64()
            .filter(|n| *n <= total)
            .ok_or("invalid match count")?;
        if relation != "eq" || data["tolerance"].as_f64() != Some(0.) {
            return Err("match counts require exact equality");
        }
        return Ok(count == total);
    }
    if relation != "eq" {
        let (Value::Number(a), Value::Number(b)) = (expected, actual) else {
            return Err("bounds require numeric scalars");
        };
        if data["unit"].as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err("missing measurement unit");
        }
        if data
            .get("tolerance")
            .is_some_and(|v| v.as_f64() != Some(0.))
            || !data["tolerance_basis"].is_null()
        {
            return Err("bounds do not use absolute tolerance");
        }
        let order = match (b.as_i128(), a.as_i128()) {
            (Some(actual), Some(limit)) => actual.cmp(&limit),
            _ => b
                .as_f64()
                .ok_or("invalid measured value")?
                .partial_cmp(&a.as_f64().ok_or("invalid bound")?)
                .ok_or("invalid bound")?,
        };
        return match relation {
            "le" => Ok(order.is_le()),
            "ge" => Ok(order.is_ge()),
            _ => Err("unsupported relation"),
        };
    }
    match (expected, actual) {
        (Value::Number(a), Value::Number(b)) => {
            let tolerance = data["tolerance"]
                .as_f64()
                .filter(|n| *n >= 0.)
                .ok_or("missing absolute tolerance")?;
            if data["unit"].as_str().is_none_or(|s| s.trim().is_empty()) {
                return Err("missing measurement unit");
            }
            if tolerance == 0. && (a.is_u64() || a.is_i64()) && (b.is_u64() || b.is_i64()) {
                return Ok(a == b);
            }
            Ok((a.as_f64().ok_or("invalid expected value")?
                - b.as_f64().ok_or("invalid measured value")?)
            .abs()
                <= tolerance)
        }
        (Value::String(_), Value::String(_))
        | (Value::Bool(_), Value::Bool(_))
        | (Value::Object(_), Value::Object(_))
        | (Value::Array(_), Value::Array(_)) => {
            if data
                .get("tolerance")
                .is_some_and(|v| v.as_f64() != Some(0.))
                || !data["tolerance_basis"].is_null()
            {
                return Err("only numeric scalars support absolute tolerance");
            }
            Ok(expected == actual)
        }
        _ => Err("expected and actual must be comparable typed values"),
    }
}

fn stated_example(value: &Value, source: &str) -> bool {
    match value {
        Value::Number(n) => source
            .replace("10^{", "1e")
            .replace("10^", "1e")
            .split(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '+' | '-' | 'e' | 'E'))
            .any(|part| {
                part.trim_end_matches('.')
                    .parse::<serde_json::Number>()
                    .is_ok_and(|stated| stated == *n)
            }),
        // Why: Finding each element separately cannot establish a particular ordering or grouping.
        Value::Array(_) | Value::Object(_) => source.match_indices(['[', '{']).any(|(i, _)| {
            serde_json::Deserializer::from_str(&source[i..])
                .into_iter::<Value>()
                .next()
                .is_some_and(|item| item.is_ok_and(|array| array == *value))
        }),
        Value::String(text) => {
            source.contains(&value.to_string())
                || (!text.is_empty()
                    && source
                        .split(|c: char| {
                            (!c.is_alphanumeric() || (text.is_ascii() && !c.is_ascii())) && c != '_'
                        })
                        .any(|part| part == text))
        }
        Value::Bool(b) => source
            .split(|c: char| !c.is_alphanumeric())
            .any(|part| part == b.to_string()),
        _ => false,
    }
}

fn comparison_basis(data: &Value) -> [&Value; 7] {
    [
        "input",
        "target",
        "unit",
        "relation",
        "expected",
        "tolerance",
        "tolerance_basis",
    ]
    .map(|key| &data[key])
}

fn assess(
    check: &FalsifierCheck,
    exists: bool,
    output: &ToolOutput,
) -> Result<(f64, Value), &'static str> {
    let control = check.control.as_ref().ok_or("missing control")?;
    if control.reference_error.is_some() {
        return Err(
            "public reference failed; compute a finite expected value before reading any submission",
        );
    }
    if !matches!(output.code, 0 | 42) {
        return Err("checker execution failed");
    }
    // Why: An importable module may be a source file, package or native extension.
    if !exists && !(check.deterministic && check.artifact.is_empty()) {
        return Err("missing measured artifact");
    }
    let v: Value = serde_json::from_str(&output.stdout)
        .map_err(|_| "invalid comparison JSON; call compare instead of printing manually")?;
    if v["input"].is_null()
        || v["input"].as_str().is_some_and(|s| s.trim().is_empty())
        || v["target"].as_str().is_none_or(|s| s.trim().is_empty())
    {
        return Err("missing input or comparison target");
    }
    if !has_observation(&v["expected"]) || !has_observation(&v["actual"]) {
        return Err("missing reference or observation");
    }
    let cited = if check.line.is_some() {
        Some(check.basis.as_str())
    } else {
        check.quoted.as_deref()
    };
    if (!check.deterministic || check.tier == CheckTier::HardInvariant)
        && check.kind != Some(CheckKind::ExistingTest)
        && (control.expected.is_none() || control.literal)
        && !cited.is_some_and(|source| stated_example(&v["expected"], source))
    {
        return Err(
            "compute expected in reference from public rules and inputs; a literal value is not a derivation",
        );
    }
    if v["tolerance"].as_f64().is_some_and(|n| n > 0.) {
        let source = v["tolerance_basis"].as_str().unwrap_or_default().trim();
        let derived = source
            .strip_prefix("calc:")
            .is_some_and(|s| !s.trim().is_empty());
        if !derived
            && (source.is_empty()
                || (!check.basis.contains(source) && !check.calculation.contains(source)))
        {
            return Err("unjustified tolerance");
        }
    }
    let passed = matches_measurement(&v["expected"], &v["actual"], &v)?;
    if passed != (output.code == 0) {
        return Err("exit status contradicts comparison");
    }
    if control
        .expected
        .as_ref()
        .is_some_and(|expected| *expected != v["expected"])
    {
        return Err("reported expectation differs from public reference");
    }
    if !check.deterministic {
        match (&control.measurement, control.code) {
            (None, Some(1)) if !control.present => {}
            (Some(base), Some(0 | 42))
                if comparison_basis(base) == comparison_basis(&v)
                    && matches_measurement(&base["expected"], &base["actual"], base)?
                        == (control.code == Some(0)) => {}
            _ => return Err("missing or incompatible baseline comparison"),
        }
    }
    // Why: A regression test can legitimately pass on an existing implementation.
    if !control.present
        && (control.code == Some(0)
            || control
                .measurement
                .as_ref()
                .is_some_and(|m| m["actual"] == v["actual"]))
    {
        return Err("check succeeds or gives identical observation without artifact");
    }
    if v["unit"] == "matches" {
        let total = v["expected"].as_f64().ok_or("invalid total")?;
        let count = v["actual"].as_f64().ok_or("invalid match count")?;
        return Ok((count / total, v));
    }
    if !passed {
        return Ok((0., v));
    }
    if check.deterministic && check.tier == CheckTier::GeneralizationProbe && !v["score"].is_null()
    {
        let score = v["score"]
            .as_f64()
            .filter(|s| (0.0..=1.0).contains(s))
            .ok_or("invalid probe score")?;
        return Ok((score, v));
    }
    Ok((1., v))
}

#[cfg(test)]
mod tests;

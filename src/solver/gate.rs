use super::*;
use crate::types::SegmentId;
use std::collections::{BTreeMap, HashSet};
use tokio::task::JoinSet;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum CheckTier {
    HardInvariant,
    GeneralizationProbe,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct FalsifierCheck {
    #[serde(skip)]
    pub deterministic: bool,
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
    passed: bool,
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

fn derivation(text: &str) -> bool {
    let text = text.trim();
    ["=>", "→", "="].iter().any(|op| {
        text.split_once(op).is_some_and(|(lhs, rhs)| {
            lhs.chars().any(char::is_alphanumeric)
                && rhs.chars().any(char::is_alphanumeric)
                && (*op != "=" || rhs.contains(['+', '-', '*', '/', '^', '%', '(']))
        })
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

    fn resolve_basis(&mut self, blind: &Snapshot) -> bool {
        if let Some(line) = self.line {
            let Some(text) = blind.history.requirement_line(line) else {
                return false;
            };
            self.basis = text.into();
            return true;
        }
        let basis = self.basis.trim();
        let (quote, legacy_calc) = basis
            .strip_prefix("calc:")
            .map(|value| ("", value))
            .or_else(|| basis.split_once("; calc:"))
            .or_else(|| basis.split_once(";calc:"))
            .or_else(|| basis.split_once("\ncalc:"))
            .unwrap_or((basis, ""));
        let quote = quote
            .strip_prefix("verbatim requirement:")
            .or_else(|| quote.strip_prefix("verbatim:"))
            .unwrap_or(quote);
        let excerpt = quote.trim();
        let quote = normalized_quote(excerpt.trim_matches('"'));
        let quoted = quote.chars().filter(|c| c.is_alphanumeric()).count() >= 2
            && blind.history.messages.iter().any(|m| {
                m["role"] == "user"
                    && m["internal"] != true
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| normalized_quote(s).contains(&quote))
            });
        self.quoted = quoted.then(|| excerpt.to_owned());
        quoted || derivation(&self.calculation) || derivation(legacy_calc)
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
    pub complexity_cmd: Option<String>,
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
            let output = public.execute("bash", &check.args()).await?;
            control.passed = output.code == 0;
            control.measurement = serde_json::from_str(&output.stdout).ok();
            control.diagnostic = clip(&output.content(), 900).to_owned();
            check.control = Some(control);
        }
        self.checks
            .retain(|check| !self.skipped.contains(&check.id));
        Ok(())
    }

    pub fn validate(&mut self, blind: &Snapshot) -> Result<()> {
        self.outputs.retain(|path| {
            !path.trim().is_empty()
                && blind.history.messages.iter().any(|m| {
                    m["role"] == "user"
                        && m["internal"] != true
                        && m["content"].as_str().is_some_and(|s| s.contains(path))
                })
        });
        self.outputs.sort();
        self.outputs.dedup();
        let mut ids = HashSet::new();
        ensure!((1..=3).contains(&self.checks.len()), "invalid suite size");
        for c in &mut self.checks {
            if let Some(source) = &c.python {
                ensure!(
                    !source.trim().is_empty() && c.command.is_empty(),
                    "expected exactly one check program"
                );
                c.command = python_command(source)?;
            }
            if !c.resolve_basis(blind) {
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
    pub id: String,
    pub tier: CheckTier,
    pub basis: String,
    pub segment: SegmentId,
    pub code: i32,
    pub inconclusive: bool,
    pub artifact_present: bool,
    pub reference_ok: Option<bool>,
    pub reason: Option<&'static str>,
    pub detail: String,
    pub fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measurement: Option<Value>,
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
            && self
                .checks
                .iter()
                .any(|c| c.tier == CheckTier::HardInvariant)
            && self.checks.iter().all(|c| !c.inconclusive)
    }

    pub fn perfect(&self) -> bool {
        self.conclusive() && self.hard_failures().next().is_none() && self.probe_score() == 1.
    }

    fn sole_failure(&self) -> Option<(&str, &str)> {
        if !self.conclusive() {
            return None;
        }
        let mut failures = self.hard_failures();
        let check = failures.next()?;
        failures
            .next()
            .is_none()
            .then_some((&check.id, &check.fingerprint))
    }
}

pub(super) fn demote(candidates: &[Candidate], suite: &mut FalsifierSuite) -> Option<String> {
    let last = candidates.last()?;
    let failure = last.gate.sole_failure()?;
    if candidates
        .iter()
        .any(|c| c.family != last.family && c.gate.sole_failure() == Some(failure))
    {
        let check = suite.checks.iter_mut().find(|c| c.id == failure.0)?;
        if check.deterministic {
            return None;
        }
        check.tier = CheckTier::GeneralizationProbe;
        return Some(check.id.clone());
    }
    None
}

pub(super) async fn verify<W: TransactionalWorkspace>(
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
    let mut pending = suite.checks.iter().cloned().enumerate();
    let mut completed = Vec::with_capacity(suite.checks.len());
    loop {
        while jobs.len() < parallelism.max(1) {
            let Some((suite_index, check)) = pending.next() else {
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
                Ok::<_, anyhow::Error>((suite_index, check, exists, output))
            });
        }
        let Some(job) = jobs.join_next().await else {
            break;
        };
        completed.push(job??);
    }
    completed.sort_unstable_by_key(|(suite_index, ..)| *suite_index);
    for (_, check, exists, output) in completed {
        if !check.artifact.is_empty()
            && (suite.outputs.is_empty() || suite.outputs.contains(&check.artifact))
        {
            verdict.outputs.insert(check.artifact.clone(), exists);
        }
        let code = output.code;
        let comparison = assess(&check, exists, &output);
        let reason = comparison.as_ref().err().copied();
        let score = comparison.unwrap_or(0.);
        let inconclusive = reason.is_some();
        let measurement = serde_json::from_str::<Value>(&output.stdout)
            .ok()
            .filter(|v| v["expected"].is_number() && v["actual"].is_number())
            .map(|v| {
                json!({
                    "target":v["target"].as_str().map(|s|clip(s,200)),
                    "relation":v.get("relation").map_or(json!("eq"),Clone::clone),
                    "expected":v["expected"],"actual":v["actual"],
                    "unit":v["unit"].as_str().map(|u|clip(u,64)),"tolerance":v["tolerance"]
                })
            });
        let detail = output.content();
        let record = json!({"check":check,"code":code,"output":detail,"reason":reason,"control":check.control.as_ref().map(|c|json!({"artifact_present":c.present,"passed":c.passed,"detail":c.diagnostic}))});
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
            tier: check.tier,
            code,
            inconclusive,
            reason,
            segment,
            score,
            measurement,
            fingerprint: blake3::hash(detail.as_bytes()).to_hex().to_string(),
            detail: clip(&detail, 420).into(),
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
    if candidate.outcome.status == Status::Complete
        && verdict.conclusive()
        && verdict.hard_failures().next().is_none()
        && let Some(command) = &suite.complexity_cmd
    {
        let isolated = workspace.spawn_isolated(&candidate.id).await?;
        let result = isolated
            .execute(
                "bash",
                &json!({"command":command,"verify":true,"timeout":30}),
            )
            .await?;
        if result.code == 0
            && let Ok(n) = result.stdout.trim().parse()
        {
            verdict.complexity = n;
        }
    }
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
        Value::Array(_) => source.match_indices('[').any(|(i, _)| {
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

fn assess(check: &FalsifierCheck, exists: bool, output: &ToolOutput) -> Result<f64, &'static str> {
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
    if check.tier == CheckTier::HardInvariant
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
    // Why: A regression test can legitimately pass on an existing implementation.
    if !control.present
        && (control.passed
            || control
                .measurement
                .as_ref()
                .is_some_and(|m| m["actual"] == v["actual"]))
    {
        return Err("check succeeds or gives identical observation without artifact");
    }
    if check.deterministic && v["unit"] == "matches" {
        let total = v["expected"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or("invalid total")?;
        let count = v["actual"]
            .as_u64()
            .filter(|n| *n <= total)
            .ok_or("invalid match count")?;
        return Ok(count as f64 / total as f64);
    }
    if !passed {
        return Ok(0.);
    }
    if check.tier == CheckTier::GeneralizationProbe && !v["score"].is_null() {
        return v["score"]
            .as_f64()
            .filter(|s| (0.0..=1.0).contains(s))
            .ok_or("invalid probe score");
    }
    Ok(1.)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check() -> FalsifierCheck {
        FalsifierCheck {
            deterministic: false,
            id: "test".into(),
            tier: CheckTier::HardInvariant,
            line: None,
            basis: "calc:mean=sum/n".into(),
            quoted: Some("\"oracle implementation\" 1.0 a".into()),
            calculation: String::new(),
            artifact: "out".into(),
            python: None,
            reference: None,
            command: "check".into(),
            timeout_secs: 1,
            control: Some(Control {
                present: false,
                passed: false,
                measurement: None,
                diagnostic: String::new(),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn missing_timeout_defaults_but_explicit_invalid_limits_fail() -> Result<()> {
        let root = tempfile::tempdir()?;
        let snapshot = Session::new(
            crate::agent::History::new(SessionId("trial".into()), "salt".into(), vec![]),
            root.path(),
        )?
        .snapshot();
        let mut wire = json!({"checks":[{"id":"case","tier":"HardInvariant","command":"check","artifact":"answer","basis":"calc:mean=sum/n"}]});
        let mut suite: FalsifierSuite = serde_json::from_value(wire.clone())?;
        suite.validate(&snapshot)?;
        assert_eq!(suite.checks[0].args()["timeout"], 60);
        for limit in [0, 601] {
            wire["checks"][0]["timeout_secs"] = json!(limit);
            let mut invalid: FalsifierSuite = serde_json::from_value(wire.clone())?;
            assert!(invalid.validate(&snapshot).is_err());
        }
        Ok(())
    }

    #[test]
    fn both_exits_require_matching_comparison_evidence() {
        let c = check();
        let mut output = ToolOutput::text("");
        assert!(assess(&c, true, &output).is_err());
        let mut v = json!({"input":"sample","target":"mean","expected":"oracle implementation","actual":"not_found_skip"});
        output.stdout = v.to_string();
        assert!(assess(&c, true, &output).is_err());
        v["actual"] = v["expected"].clone();
        output.stdout = v.to_string();
        assert_eq!(assess(&c, true, &output), Ok(1.));
        assert!(assess(&c, false, &output).is_err());
        output.code = 42;
        assert!(assess(&c, true, &output).is_err());
        v["expected"] = json!(1.);
        v["actual"] = json!(1.125);
        output.stdout = v.to_string();
        assert!(assess(&c, true, &output).is_err());
        v["tolerance"] = json!(0.0625);
        output.stdout = v.to_string();
        assert!(assess(&c, true, &output).is_err());
        v["unit"] = json!("m/s");
        output.stdout = v.to_string();
        assert_eq!(assess(&c, true, &output), Err("unjustified tolerance"));
        v["tolerance_basis"] = json!("calc:half the reporting increment");
        output.stdout = v.to_string();
        assert_eq!(assess(&c, true, &output), Ok(0.));
        v["tolerance"] = json!(0.125);
        output.stdout = v.to_string();
        assert!(assess(&c, true, &output).is_err());
        output.code = 0;
        assert_eq!(assess(&c, true, &output), Ok(1.));
    }

    #[test]
    fn inclusive_bounds_compare_observation_to_threshold_without_tolerance() {
        let mut c = check();
        c.line = Some(1);
        c.basis = "The relative error must be at most $ 10^{-7} $.".into();
        for (relation, actual, code) in [
            ("le", 3.77e-16, 0),
            ("le", 1e-7, 0),
            ("le", 1.01e-7, 42),
            ("ge", 3.77e-16, 42),
            ("ge", 1e-7, 0),
            ("ge", 1.01e-7, 0),
        ] {
            let row = json!({"input":"boundary","target":"relative error","unit":"1","expected":1e-7,"actual":actual,"relation":relation});
            let mut output = ToolOutput {
                code,
                ..ToolOutput::text(row.to_string())
            };
            assert_eq!(
                assess(&c, true, &output),
                Ok(if code == 0 { 1. } else { 0. })
            );
            output.code = 42 - code;
            assert!(assess(&c, true, &output).is_err());
        }
        for invalid in [
            json!({"relation":"le","unit":"1","tolerance":0.1}),
            json!({"relation":"lt","unit":"1"}),
            json!({"relation":"le"}),
        ] {
            assert!(matches_measurement(&json!(1.), &json!(1.), &invalid).is_err());
        }
        assert!(matches_measurement(&json!("a"), &json!("b"), &json!({"relation":"ge"})).is_err());
        assert!(
            matches_measurement(&json!(true), &json!(false), &json!({"relation":"le"})).is_err()
        );
    }

    #[test]
    fn a_real_line_reference_is_not_an_oracle_for_an_invented_number() {
        let mut c = check();
        c.line = Some(2);
        c.basis = "Choose 12 items".into();
        let output=ToolOutput::text(json!({"input":"sample","target":"count","unit":"1","tolerance":0,"expected":2,"actual":2}).to_string());
        assert!(assess(&c, true, &output).is_err());
        c.basis = "Choose 2 items".into();
        assert_eq!(assess(&c, true, &output), Ok(1.));
        c.control.as_mut().unwrap().literal = true;
        c.control.as_mut().unwrap().expected = Some(json!(2));
        assert_eq!(assess(&c, true, &output), Ok(1.));
        c.basis = "Pick equally from each bucket".into();
        c.calculation = "per_bucket=12/6".into();
        assert!(assess(&c, true, &output).is_err());
        c.control.as_mut().unwrap().literal = false;
        assert_eq!(assess(&c, true, &output), Ok(1.));
    }

    #[test]
    fn citing_a_priority_rule_cannot_prove_a_synthetic_schedule() {
        let mut c = check();
        c.line = Some(15);
        c.basis="実行可能なタスクが `max_parallel` 個より多いときは、`priority` が**大きい順**、同点ならタスク ID の**辞書昇順**で先頭 `max_parallel` 個を選ぶ。".into();
        c.calculation = "priority => order".into();
        let invented = json!([["a", "b"], ["c", "f"], ["e", "d"]]);
        let observed = json!([["a", "b"], ["c", "e"], ["f", "d"]]);
        let output = ToolOutput {
            code: 42,
            ..ToolOutput::text(
                json!({
                    "input":{
                        "a":{"deps":[],"priority":10},"b":{"deps":[],"priority":5},
                        "c":{"deps":["a"],"priority":20},"d":{"deps":["b"],"priority":1},
                        "e":{"deps":["a","b"],"priority":15},"f":{"deps":[],"priority":5}
                    },
                    "target":"schedule_waves priority wave ordering with max_parallel=2","expected":invented,"actual":observed
                })
                .to_string(),
            )
        };
        assert!(assess(&c, true, &output).is_err());
        c.basis = format!("Example: {observed}");
        assert!(assess(&c, true, &output).is_err());
        c.basis = format!("Example: {invented}");
        assert_eq!(assess(&c, true, &output), Ok(0.));
        c.control.as_mut().unwrap().expected = Some(observed);
        assert!(assess(&c, true, &output).is_err());
    }

    #[test]
    fn a_candidate_cannot_replace_the_public_expectation() {
        let mut c = check();
        c.control.as_mut().unwrap().expected = Some(json!(7));
        let substituted = ToolOutput::text(
            json!({"input":"x","target":"count","unit":"1","tolerance":0,"expected":6,"actual":6})
                .to_string(),
        );
        assert_eq!(
            assess(&c, true, &substituted),
            Err("reported expectation differs from public reference")
        );
    }

    #[test]
    fn control_detects_a_constant_without_penalizing_existing_behavior() {
        let mut c = check();
        let report = json!({"input":"sample","target":"answer","expected":"a","actual":"a"});
        let output = ToolOutput::text(report.to_string());
        c.control.as_mut().unwrap().measurement = Some(report);
        assert!(assess(&c, true, &output).is_err());
        c.control.as_mut().unwrap().present = true;
        assert_eq!(assess(&c, true, &output), Ok(1.));
    }
}

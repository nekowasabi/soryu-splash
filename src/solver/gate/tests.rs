use super::*;
use crate::agent::History;
use std::sync::Mutex;

fn assess(check: &FalsifierCheck, exists: bool, output: &ToolOutput) -> Result<f64, &'static str> {
    super::assess(check, exists, output).map(|(score, _)| score)
}

fn check() -> FalsifierCheck {
    FalsifierCheck {
        deterministic: false,
        kind: None,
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
            code: Some(1),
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
    suite.validate(&snapshot.history)?;
    assert_eq!(suite.checks[0].args()["timeout"], 60);
    for limit in [0, 601] {
        wire["checks"][0]["timeout_secs"] = json!(limit);
        let mut invalid: FalsifierSuite = serde_json::from_value(wire.clone())?;
        assert!(invalid.validate(&snapshot.history).is_err());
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
    assert!(matches_measurement(&json!(true), &json!(false), &json!({"relation":"le"})).is_err());
}

#[test]
fn a_real_line_reference_is_not_an_oracle_for_an_invented_number() {
    let mut c = check();
    c.line = Some(2);
    c.basis = "Choose 12 items".into();
    let output = ToolOutput::text(
        json!({"input":"sample","target":"count","unit":"1","tolerance":0,"expected":2,"actual":2})
            .to_string(),
    );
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
fn an_example_must_pair_an_input_with_its_own_expected_result() {
    let mut c = check();
    c.line = Some(1);
    c.kind = Some(CheckKind::Example);
    c.basis = "1 → 2、3 → 4".into();
    assert!(c.authority(&json!({"input":"1","expected":2})).1 == CheckTier::GeneralizationProbe);
    assert!(c.authority(&json!({"input":1,"expected":2})).1 == CheckTier::HardInvariant);
    assert!(c.authority(&json!({"input":1,"expected":4})).1 == CheckTier::GeneralizationProbe);
    assert!(c.authority(&json!({"input":3,"expected":2})).1 == CheckTier::GeneralizationProbe);
    c.basis = "case 1: 3 -> 4".into();
    assert!(c.authority(&json!({"input":1,"expected":4})).1 == CheckTier::GeneralizationProbe);
    assert!(c.authority(&json!({"input":3,"expected":4})).1 == CheckTier::HardInvariant);
    c.basis = "example: {\"x\": 3} => [4, 5]".into();
    assert!(c.authority(&json!({"input":{"x":3},"expected":[4,5]})).1 == CheckTier::HardInvariant);
}

#[test]
fn a_partial_filename_is_not_an_output_or_an_authority() -> Result<()> {
    let request = History::new(
        SessionId("scope".into()),
        "scope".into(),
        vec![json!({"role":"user","content":"Write answer.csv and log.txt."})],
    );
    let mut suite: FalsifierSuite = serde_json::from_value(
        json!({"outputs":["ans","answer.csv","answer","log.txt","csv"],"checks":[{"id":"short","tier":"HardInvariant","basis":"calc:mean=sum/n","command":"check"}]}),
    )?;
    suite.validate(&request)?;
    assert_eq!(suite.outputs, ["answer.csv", "log.txt"]);
    assert!(suite.checks[0].tier == CheckTier::GeneralizationProbe);
    Ok(())
}

#[test]
fn copying_the_candidate_value_cannot_establish_a_comparison() {
    let mut c = check();
    c.tier = CheckTier::GeneralizationProbe;
    c.kind = Some(CheckKind::Property);
    let report =
        json!({"input":"example","target":"identity","expected":"invented","actual":"invented"});
    assert!(assess(&c, true, &ToolOutput::text(report.to_string())).is_err());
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
    c.control.as_mut().unwrap().code = Some(0);
    assert!(assess(&c, true, &output).is_err());
    c.control.as_mut().unwrap().present = true;
    assert_eq!(assess(&c, true, &output), Ok(1.));
}

struct Trial {
    baseline: ToolOutput,
    candidates: Mutex<Vec<ToolOutput>>,
}

struct Copy(Mutex<Option<ToolOutput>>);

impl ToolExecutor for Copy {
    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        assert_eq!(name, "bash");
        if args["command"] == "test -f answer" {
            return Ok(ToolOutput::text(""));
        }
        let output = self.0.lock().unwrap().take().expect("reused a dirty copy");
        if args["command"]
            .as_str()
            .unwrap()
            .starts_with("python3 -I -B -c ")
        {
            return Ok(ToolOutput::text("4"));
        }
        assert_eq!(args["command"], "measure");
        Ok(output)
    }
}

impl ToolExecutor for Trial {
    async fn execute(&self, _: &str, _: &Value) -> Result<ToolOutput> {
        panic!("the submission must never host the verifier")
    }
}

impl TransactionalWorkspace for Trial {
    type Isolated = Copy;

    async fn checkpoint(&self) -> Result<WsCheckpointId> {
        Ok(WsCheckpointId("candidate".into()))
    }

    async fn commit_cas(&self, _: &WsCheckpointId, _: &WsCheckpointId) -> Result<()> {
        unreachable!()
    }

    async fn spawn_isolated(&self, id: &WsCheckpointId) -> Result<Copy> {
        let output = if id.0 == "base" {
            self.baseline.clone()
        } else {
            assert_eq!(id.0, "candidate");
            self.candidates
                .lock()
                .unwrap()
                .pop()
                .expect("unexpected extra run")
        };
        Ok(Copy(Mutex::new(Some(output))))
    }

    async fn diff_text(&self, _: &WsCheckpointId, _: &WsCheckpointId) -> Result<String> {
        Ok(String::new())
    }
}

fn matches(count: usize) -> Value {
    json!({"input":["A","B","C","D"],"target":"valid rows","expected":4,"actual":count,"unit":"matches","tolerance":0,"score":1.0})
}

fn failure(data: Value) -> ToolOutput {
    ToolOutput {
        code: 42,
        ..ToolOutput::text(data.to_string())
    }
}

async fn run(public: ToolOutput, first: ToolOutput, second: ToolOutput) -> Result<GateVerdict> {
    let root = tempfile::tempdir()?;
    let snapshot = Session::new(
        History::new(
            SessionId("example".into()),
            "scope".into(),
            vec![json!({"role":"user","content":"Keep all 4 valid rows in answer. [\"A\",\"B\",\"C\",\"D\"] → 4"})],
        ),
        root.path(),
    )?
    .snapshot();
    let workspace = Trial {
        baseline: public,
        candidates: Mutex::new(vec![second, first]),
    };
    let base = WsCheckpointId("base".into());
    let mut suite: FalsifierSuite = serde_json::from_value(json!({"checks":[{
        "id":"matches","tier":"HardInvariant","basis":"Keep all 4 valid rows in answer. [\"A\",\"B\",\"C\",\"D\"] → 4",
        "artifact":"answer","reference":"expected=sum([1,3])","command":"measure"
    }]}))?;
    suite.validate(&snapshot.history)?;
    suite.controls(&workspace, &base).await?;
    let outcome = snapshot.outcome(Status::Complete, "test", "done");
    let mut candidate =
        Candidate::new(&workspace, &base, snapshot, outcome, "trial".into()).await?;
    verify(&workspace, &mut candidate, &suite, 1).await
}

#[tokio::test]
async fn generated_matches_need_a_control_and_two_stable_runs() -> Result<()> {
    let baseline = failure(matches(1));
    let observed = failure(matches(3));
    let verdict = run(baseline.clone(), observed.clone(), observed.clone()).await?;
    assert_eq!(verdict.measured_score(), Some(0.75));
    assert_eq!(verdict.hard_failures().count(), 1);
    for replay in [
        failure(matches(2)),
        ToolOutput::text(matches(4).to_string()),
        ToolOutput::failure("timeout"),
        ToolOutput {
            code: 124,
            ..ToolOutput::failure("replay timed out")
        },
    ] {
        let verdict = run(baseline.clone(), observed.clone(), replay).await?;
        assert!(verdict.checks[0].inconclusive);
        assert_eq!(verdict.hard_failures().count(), 0);
        assert_eq!(verdict.measured_score(), None);
    }
    Ok(())
}

#[tokio::test]
async fn a_different_or_broken_control_cannot_supply_a_counterexample() -> Result<()> {
    let observed = failure(matches(3));
    let mut variant = matches(1);
    variant["input"] = json!(["other"]);
    for baseline in [
        failure(variant),
        failure(matches(5)),
        ToolOutput::text(matches(1).to_string()),
        ToolOutput::text("unmeasured"),
        ToolOutput::failure("could not launch"),
    ] {
        let verdict = run(baseline, observed.clone(), observed.clone()).await?;
        assert!(verdict.checks[0].inconclusive);
        assert_eq!(verdict.hard_failures().count(), 0);
        assert_eq!(verdict.measured_score(), None);
    }
    Ok(())
}

#[tokio::test]
async fn progress_compares_only_fixed_inputs_and_uses_the_observed_residual() -> Result<()> {
    let residual = |input: &str, actual: usize| {
        failure(json!({
            "input":input,"target":"error","expected":4,"actual":actual,
            "relation":"le","unit":"ms","score":1.0
        }))
    };
    let trial = |input: &str, actual| {
        run(
            residual(input, 15),
            residual(input, actual),
            residual(input, actual),
        )
    };
    let slow = trial("batch A", 12).await?;
    let faster = trial("batch A", 8).await?;
    let unrelated = trial("batch B", 6).await?;
    assert_eq!(slow.measured_score(), Some(4. / 12.));
    assert_eq!(faster.measured_score(), Some(4. / 8.));
    assert!(slow.same_measurements(&faster));
    assert!(!slow.same_measurements(&unrelated));
    Ok(())
}

#[tokio::test]
async fn a_self_reported_score_is_not_measured_progress() -> Result<()> {
    let mut data = matches(4);
    data["unit"] = json!("ms");
    let result = ToolOutput::text(data.to_string());
    let gate = run(result.clone(), result.clone(), result).await?;
    assert!(!gate.checks[0].inconclusive);
    assert_eq!(gate.measured_score(), None);
    Ok(())
}

use super::super::FalsifierSuite;
use super::*;

pub(super) fn execute(command: &str, answer: &str) -> Result<ToolOutput> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("readings"), "6 8")?;
    if !answer.is_empty() {
        std::fs::write(root.path().join("answer"), answer)?;
    }
    let args = shlex::split(command).unwrap();
    let output = std::process::Command::new("python3")
        .args(&args[1..])
        .current_dir(root.path())
        .output()?;
    Ok(ToolOutput {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout)?,
        stderr: String::from_utf8(output.stderr)?,
        read_only: false,
        revision: None,
    })
}

fn program(reference: &str) -> String {
    json!({"checks":[{
        "id":"measure","tier":"HardInvariant","line":1,"artifact":"answer","calculation":"mean=sum/n",
        "reference":reference,
        "python":"actual=len(open('answer').read())\ncompare('readings','length',expected,actual,unit='1')",
        "timeout_secs":10
    }]}).to_string()
}

#[tokio::test]
async fn public_reference_error_is_diagnosed_before_opening_submission() -> Result<()> {
    let bad = program("raise ValueError('invalid input shape')");
    let good = program(
        "values=list(map(int,open('readings').read().split()))\nexpected=sum(values)/len(values)",
    );
    let (_, events) = solve(1200, vec![bad, good], "primary").await?;
    let gates: Vec<_> = events
        .iter()
        .filter(|e| e["phase"] == "gate")
        .map(|e| &e["verdict"]["checks"][0])
        .collect();
    assert_eq!(gates.len(), 2);
    assert_eq!(gates[0]["inconclusive"], true);
    assert!(
        gates[0]["detail"]
            .as_str()
            .unwrap()
            .contains("invalid input shape")
    );
    assert_eq!(gates[1]["code"], 0);
    let report: Value = serde_json::from_str(gates[1]["detail"].as_str().unwrap())?;
    assert_eq!(report["actual"], 7);
    assert_eq!(report["expected"], 7.0);
    Ok(())
}

#[tokio::test]
async fn invalid_references_cannot_be_replaced_by_a_fallback_value() -> Result<()> {
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let root = tempfile::tempdir()?;
    let mut history = History::new(
        SessionId("blind".into()),
        "salt".into(),
        vec![json!({"role":"user","content":"produce answer"})],
    );
    history.set_roles(super::super::ROLES);
    let snapshot = Session::new(history, root.path())?.snapshot();
    for reference in [
        "expected=None",
        "expected=float('nan')",
        "expected=float('inf')",
        "print(1); print(2)",
        "print(1); expected=1",
        "print(1, end=''); expected=2",
        "print(1); raise RuntimeError('interrupted')",
        "print('NaN')",
        "print('null')",
        "print('[null, null]')",
        "print('[]')",
        "print('{}')",
        "print('[{},[null]]')",
        "expected=''",
        "print('trailing log'); print(42)",
        "print('42 extra')",
        r#"print("[['not JSON']]")"#,
        "pass",
    ] {
        let mut suite: FalsifierSuite = serde_json::from_str(&program(reference))?;
        suite.validate(&snapshot.history)?;
        suite.controls(&workspace, &base).await?;
        let control = suite.checks[0].control.as_ref().unwrap();
        assert!(control.reference_error.is_some(), "{reference}");
        assert!(control.expected.is_none());
        assert!(!control.diagnostic.contains("No such file"));
    }
    Ok(())
}

#[tokio::test]
async fn replay_preserves_numeric_threshold_even_when_detail_is_truncated() -> Result<()> {
    let root = tempfile::tempdir()?;
    let session = Session::new(
        History::new(SessionId("trial".into()), "salt".into(), vec![]),
        root.path(),
    )?;
    let suite = json!({"checks":[{
        "id":"upper","tier":"HardInvariant","line":1,"artifact":"answer","timeout_secs":10,
        "python":"actual=len(open('answer').read())\ncompare('x'*500,'length',8,actual,unit='bytes',relation='le')"
    }]});
    let steps = VecDeque::from(["submit primary".into(), "primary".into(), suite.to_string()]);
    let agent = Agent::new(Script(Mutex::new(steps), Mutex::default()));
    let logs = Mutex::new(Vec::new());
    let record = |row| logs.lock().unwrap().push(row);
    let mut solver = SearchOrchestrator::new(&agent);
    solver.evidence = Some(&record);
    let result = solver
        .solve(
            &session,
            &Workspace::default(),
            Some("Limit: 8 bytes".into()),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await?;
    assert_eq!(result.status, crate::agent::Status::Complete);
    let row: Value = logs.into_inner().unwrap().pop().unwrap();
    assert_eq!(row["suite"]["checks"][0]["basis"], "Limit: 8 bytes");
    let m = &row["results"][0]["measurement"];
    assert_eq!(m["relation"], "le");
    assert_eq!(m["expected"], 8);
    assert_eq!(m["actual"], 7);
    assert_eq!(m["unit"], "bytes");
    Ok(())
}

#[tokio::test]
async fn public_calendar_reference_and_observation_share_iso_encoding() -> Result<()> {
    use super::super::{Candidate, verify};
    use crate::agent::{Outcome, Status};
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let root = tempfile::tempdir()?;
    let id = SessionId("clock".into());
    let mut h = History::new(
        id.clone(),
        "salt".into(),
        vec![
            json!({"role":"user","content":"Preserve timezone; use the first matching minute strictly after start."}),
        ],
    );
    h.set_roles(super::super::ROLES);
    let snapshot = Session::new(h, root.path())?.snapshot();
    let reference = r#"import datetime as dt
start=dt.datetime(2024,1,1,8,59,30,tzinfo=dt.timezone.utc)
cur=start.replace(second=0,microsecond=0)+dt.timedelta(minutes=1)
while not (cur.minute==0 and cur.hour==9 and (cur.day==15 or cur.weekday()==0)):
    cur+=dt.timedelta(minutes=1)
expected=cur"#;
    for (kind, formula, observed, exit) in [
        ("datetime", reference, "2024-01-01T09:00:00+00:00", 0),
        ("datetime", reference, "2024-01-01T09:00:00", 42),
        (
            "date",
            "import datetime as dt\nexpected=dt.date(2024,1,1)",
            "2024-01-01",
            0,
        ),
    ] {
        let mut wire: Value = serde_json::from_str(&program(formula))?;
        wire["checks"][0]["python"] = json!(format!(
            "import datetime as dt\nactual=dt.{kind}.fromisoformat(open('answer').read())\ncompare('0 9 15 * 1','next_run',expected,actual)"
        ));
        let mut checks: FalsifierSuite = serde_json::from_value(wire)?;
        checks.validate(&snapshot.history)?;
        checks.controls(&workspace, &base).await?;
        *workspace.answer.lock().unwrap() = observed.into();
        let outcome = Outcome {
            stop_reason: "fixture",
            session_id: id.clone(),
            version: snapshot.history.version,
            status: Status::Complete,
            text: "ok".into(),
        };
        let mut candidate =
            Candidate::new(&workspace, &base, snapshot.clone(), outcome, "clock".into()).await?;
        let verdict = verify(&workspace, &mut candidate, &checks, 1).await?;
        assert!(verdict.conclusive(), "{}", verdict.checks[0].detail);
        assert_eq!(verdict.checks[0].code, exit);
        assert!(verdict.checks[0].detail.contains(observed));
    }
    Ok(())
}

#[test]
fn a_custom_string_representation_is_not_an_observation() -> Result<()> {
    let command = shlex::try_join([
        "python3",
        "-I",
        "-B",
        "-c",
        &format!(
            "{}\nclass Fake:\n    def __str__(self): return '2024-01-01'\ncompare('x','date','2024-01-01',Fake())",
            include_str!("../compare.py")
        ),
    ])?;
    let output = execute(&command, "")?;
    assert_ne!(output.code, 0);
    assert!(output.stderr.contains("Unsupported measurement type"));
    Ok(())
}

#[tokio::test]
async fn public_reference_accepts_one_json_value_or_expected_binding() -> Result<()> {
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let root = tempfile::tempdir()?;
    let mut history = History::new(
        SessionId("blind".into()),
        "salt".into(),
        vec![json!({"role":"user","content":"produce answer"})],
    );
    history.set_roles(super::super::ROLES);
    let snapshot = Session::new(history, root.path())?.snapshot();
    for (source, expected) in [
        ("expected=7", json!(7)),
        ("print(json.dumps(7))", json!(7)),
        ("sys.stdout.write(json.dumps({'n': 7}))", json!({"n":7})),
        (
            "waves=[['a','b'],['c','e'],['f','d']]\nprint(waves)",
            json!([["a", "b"], ["c", "e"], ["f", "d"]]),
        ),
    ] {
        let mut suite: FalsifierSuite = serde_json::from_str(&program(source))?;
        suite.validate(&snapshot.history)?;
        suite.controls(&workspace, &base).await?;
        let control = suite.checks[0].control.as_ref().unwrap();
        assert_eq!(control.reference_error, None, "{}", control.diagnostic);
        assert_eq!(control.expected.as_ref(), Some(&expected));
    }
    let (_, events) = solve(
        1200,
        vec![program("print(json.dumps(sum([3,4])))")],
        "primary",
    )
    .await?;
    assert!(!events.iter().any(|e| e["phase"] == "repair_checks"));
    Ok(())
}

#[tokio::test]
async fn nested_token_bucket_trace_is_exact_but_a_measurement_needs_units() -> Result<()> {
    use super::super::{Candidate, verify};
    use crate::agent::{Outcome, Status};
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let root = tempfile::tempdir()?;
    let id = SessionId("trace".into());
    let mut h = History::new(
        id.clone(),
        "salt".into(),
        vec![json!({"role":"user","content":"Check the eviction trace."})],
    );
    h.set_roles(super::super::ROLES);
    let snapshot = Session::new(h, root.path())?.snapshot();
    let trace = json!([
        [true, 0.0],
        [true, 0.0],
        [true, 0.0],
        10.0,
        [true, 0.0],
        10.0,
        9.0
    ]);
    let mut wrong = trace.clone();
    wrong[6] = json!(8.0);
    let mut mistyped = trace.clone();
    mistyped[0][0] = json!(1);
    let mut reversed = trace.clone();
    reversed.as_array_mut().unwrap().reverse();
    let ttl = json!([null, 2, 1, null, 1, true, true]);
    let mut wrong_miss = ttl.clone();
    wrong_miss[0] = json!(0);
    for (expected, observed, options, code) in [
        (ttl.clone(), ttl.clone(), ",unit='1'", 0),
        (ttl.clone(), wrong_miss, ",unit='1'", 42),
        (ttl, json!([null, null]), "", 2),
        (
            json!({"miss": null,"value":0}),
            json!({"miss": null,"value":0}),
            "",
            0,
        ),
        (json!([1, 2]), json!([]), "", 2),
        (json!([1, 2]), json!([null, null]), "", 2),
        (trace.clone(), trace.clone(), "", 0),
        (trace.clone(), wrong, "", 42),
        (trace.clone(), mistyped, "", 42),
        (trace.clone(), reversed, "", 42),
        (trace.clone(), trace, " ,unit='1',tolerance=1", 2),
        (json!({"a":[1.0]}), json!({"a":[1]}), "", 42),
        (json!(9.0), json!(9.0), "", 2),
        (json!(9.0), json!(9.0), ",unit='kg'", 0),
    ] {
        let mut wire: Value = serde_json::from_str(&program(&format!(
            "expected=json.loads({})",
            json!(expected.to_string())
        )))?;
        wire["checks"][0]["python"] = json!(format!(
            "actual=json.load(open('answer'))\ncompare(['a','b','c','d'],'eviction trace',expected,actual{options})"
        ));
        let mut checks: FalsifierSuite = serde_json::from_value(wire)?;
        checks.validate(&snapshot.history)?;
        checks.controls(&workspace, &base).await?;
        *workspace.answer.lock().unwrap() = observed.to_string();
        let outcome = Outcome {
            stop_reason: "fixture",
            session_id: id.clone(),
            version: snapshot.history.version,
            status: Status::Complete,
            text: "done".into(),
        };
        let mut candidate =
            Candidate::new(&workspace, &base, snapshot.clone(), outcome, "test".into()).await?;
        let gate = verify(&workspace, &mut candidate, &checks, 1).await?;
        let check = &gate.checks[0];
        assert_eq!(check.code, code, "{}", check.detail);
        assert_eq!(gate.conclusive(), code != 2, "{:?}", check.reason);
        assert_eq!(gate.hard_failures().count(), 0);
        assert!(check.tier == super::super::CheckTier::GeneralizationProbe);
    }
    Ok(())
}

#[tokio::test]
async fn ungrounded_literal_trace_cannot_reject_the_observation() -> Result<()> {
    let make = |reference: &str| {
        let mut check: Value = serde_json::from_str(&program(reference)).unwrap();
        check["checks"][0]["python"] = json!(
            "open('answer').read()\ncompare('expiry','trace',expected,[None,2,1,None,1,True,True])"
        );
        check.to_string()
    };
    let derived = make(
        "expires={'a':5,'b':20,'c':5}\nlive={k for k,t in expires.items() if t>5}\nexpected=[None,2,len(live),None,len(live),True,True]",
    );
    for source in [
        "expected=[None,2,2,None,2,0,True,True]",
        "from math import ceil\nexpected=[None,2,2,None,2,0,True,True]",
        "print([None,2,2,None,2,0,True,True])",
        "import json\nprint(json.dumps([None,2,2,None,2,0,True,True]))",
        "import sys\nsys.stdout.write('[null,2,2,null,2,0,true,true]')",
    ] {
        let (_, events) = solve(1200, vec![make(source), derived.clone()], "primary").await?;
        let gates: Vec<_> = events.iter().filter(|e| e["phase"] == "gate").collect();
        assert_eq!(gates.len(), 2);
        assert_eq!(gates[0]["verdict"]["checks"][0]["code"], 42);
        assert_eq!(gates[0]["verdict"]["checks"][0]["inconclusive"], true);
        assert_eq!(gates[0]["hard_failures"], 0);
        assert_eq!(gates[1]["verdict"]["checks"][0]["code"], 0);
        assert_eq!(gates[1]["verdict"]["checks"][0]["inconclusive"], false);
    }
    Ok(())
}

#[tokio::test]
async fn known_reference_defect_only_needs_one_changed_field_and_no_tools() -> Result<()> {
    for bad in ["expected=9", "calc: this is prose", "expected = "] {
        let patch = json!({"checks":[{"id":"measure","reference":"expected=sum([3,4])"}]});
        let (_, events) = solve(1200, vec![program(bad), patch.to_string()], "primary").await?;
        let repair = events
            .iter()
            .position(|e| e["phase"] == "repair_checks")
            .unwrap();
        assert_eq!(events[repair]["direct"], true);
        assert!(!events[repair..].iter().any(|e| e.get("name").is_some()));
        let gates: Vec<_> = events.iter().filter(|e| e["phase"] == "gate").collect();
        assert_eq!(gates.len(), 2);
        let check = &gates[1]["verdict"]["checks"][0];
        assert_eq!(check["code"], 0);
        assert_eq!(check["id"], "measure");
        assert_eq!(check["measurement"]["actual"], 7);
        assert_eq!(check["measurement"]["expected"], 7);
    }
    Ok(())
}

#[test]
fn patch_keeps_original_fields_and_rechecks_validation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let snapshot = Session::new(
        History::new(SessionId("test".into()), "salt".into(), vec![]),
        root.path(),
    )?
    .snapshot();
    let mut original: FalsifierSuite = serde_json::from_str(&program("expected=1"))?;
    original.validate(&snapshot.history)?;
    let patch = |entry| original.patched(json!({"checks":[entry]}));
    for entry in [
        json!({"id":"missing","reference":"expected=2"}),
        json!({"id":"measure"}),
        json!({"id":"measure","unchecked":true}),
    ] {
        assert!(patch(entry).is_err());
    }
    let mut invalid = patch(json!({"id":"measure","timeout_secs":0}))?;
    assert!(invalid.validate(&snapshot.history).is_err());
    let mut corrected = patch(json!({"id":"measure","reference":"expected=1+2"}))?;
    corrected.validate(&snapshot.history)?;
    let c = &corrected.checks[0];
    assert_eq!(c.artifact, "answer");
    assert_eq!(c.timeout_secs, 10);
    assert_eq!(c.python, original.checks[0].python);
    assert_eq!(c.reference.as_deref(), Some("expected=1+2"));
    assert!(!c.command.is_empty());
    Ok(())
}

#[tokio::test]
async fn repaired_reference_reuses_only_fixed_inputs_from_the_blind_observation() -> Result<()> {
    use super::super::{Candidate, verify};
    use crate::agent::{Outcome, Status};
    let root = tempfile::tempdir()?;
    let session_id = SessionId("patch".into());
    let mut h = History::new(
        session_id.clone(),
        "salt".into(),
        vec![json!({"role":"user","content":"Apply JSON pointer escapes in order."})],
    );
    h.set_roles(super::super::ROLES);
    let snapshot = Session::new(h, root.path())?.snapshot();
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    let mut wire: Value = serde_json::from_str(&program("calc: wrong syntax"))?;
    wire["checks"][0]["python"] = json!(
        r#"ops = [{'op': 'replace', 'path': '/~01', 'value': 100}]
doc = {'~1': 42, '/': 99}
unused = 'private'
expected = {'~1': 100, '/': 99}
actual = json.load(open('answer'))
compare(ops,'unescape_order',expected,actual)"#
    );
    let mut initial: FalsifierSuite = serde_json::from_value(wire)?;
    initial.validate(&snapshot.history)?;
    let reference = r#"def _decode(p):
    return p[1:].replace('~1', '/').replace('~0', '~') if p else ''
key = _decode(ops[0]['path'])
expected = {**doc, key: ops[0]['value']}"#;
    let mut patched =
        initial.patched(json!({"checks":[{"id":"measure","reference":reference}]}))?;
    patched.validate(&snapshot.history)?;
    patched.controls(&workspace, &base).await?;
    let expected = json!({"~1":100,"/":99});
    assert_eq!(
        patched.checks[0]
            .control
            .as_ref()
            .unwrap()
            .expected
            .as_ref(),
        Some(&expected)
    );
    *workspace.answer.lock().unwrap() = expected.to_string();
    let outcome = Outcome {
        stop_reason: "fixture",
        session_id,
        status: Status::Complete,
        version: snapshot.history.version,
        text: "done".into(),
    };
    let mut candidate =
        Candidate::new(&workspace, &base, snapshot, outcome, "trial".into()).await?;
    let gate = verify(&workspace, &mut candidate, &patched, 1).await?;
    assert!(gate.perfect(), "{}", gate.checks[0].detail);
    Ok(())
}

#[test]
fn sharing_literal_inputs_never_runs_or_copies_dynamic_setup() -> Result<()> {
    let observation = r#"from missing_candidate import apply_patch
doc = {'k': 1}
ops = [{'op': 'add'}]
unused = 2
expected = 3
actual = 4
observed_value = 5
output = 6
twice = 1
twice = 2
dynamic = open("answer").read()
def nested():
    hidden = 7
raise RuntimeError("Do not execute")"#;
    let reference =
        "doc={}; print(doc, ops, expected, actual, observed_value, output, twice, dynamic, hidden)";
    let program = format!(
        "{}\nprint(_serialize(_shared_inputs({},{})),file=sys.__stdout__)",
        include_str!("../compare.py"),
        json!(reference),
        json!(observation)
    );
    let cmd = shlex::try_join(["python3", "-I", "-B", "-c", &program])?;
    let output = execute(&cmd, "candidate-only data")?;
    assert_eq!(output.code, 0, "{}", output.stderr);
    assert_eq!(
        serde_json::from_str::<Value>(&output.stdout)?,
        json!({"ops":[{"op":"add"}]})
    );
    Ok(())
}

#[tokio::test]
async fn oversized_generated_checks_are_unmeasured_and_do_not_reach_repair() -> Result<()> {
    let root = tempfile::tempdir()?;
    let snapshot = Session::new(
        History::new(
            SessionId("oversize".into()),
            "salt".into(),
            vec![json!({"role":"user","content":"produce answer"})],
        ),
        root.path(),
    )?
    .snapshot();
    let workspace = Workspace::default();
    let base = workspace.checkpoint().await?;
    for reference in [
        "expected='z' * 70000".into(),
        "expected=chr(39) * 5000".into(),
        format!("expected=42\n#{}", "z".repeat(70000)),
    ] {
        let mut suite: FalsifierSuite = serde_json::from_str(&program(&reference))?;
        suite.validate(&snapshot.history)?;
        suite.controls(&workspace, &base).await?;
        assert!(suite.checks.is_empty());
        assert_eq!(suite.skipped, ["measure"]);
        assert!(serde_json::to_string(&suite)?.len() < 200);
    }
    Ok(())
}

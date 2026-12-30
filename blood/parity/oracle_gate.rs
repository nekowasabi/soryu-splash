
// Appended by pure.sh to the copied src/solver/gate.rs, so that it can reach the private items.
pub(crate) fn oracle(q: &Value) -> Value {
    let text = |k: &str| q[k].as_str().unwrap_or_default().to_owned();
    let blind = || {
        let dir = tempfile::tempdir().unwrap();
        let mut h = crate::agent::History::new(crate::types::SessionId("a".into()), "salt".into(), vec![json!({"role":"system","content":"s"}), json!({"role":"user","content":text("task")})]);
        h.set_roles("roles");
        crate::agent::Session::new(h, dir.path()).unwrap().snapshot()
    };
    let full = |s: &FalsifierSuite| {
        json!({"suite": s, "sources": s.checks.iter().map(|c| c.source()).collect::<Vec<_>>(), "quoted": s.checks.iter().map(|c| c.quoted.clone()).collect::<Vec<_>>(), "deterministic": s.checks.iter().map(|c| c.deterministic).collect::<Vec<_>>()})
    };
    match q["do"].as_str().unwrap() {
        "quote" => shlex::try_quote(&text("text")).map_or(json!("err"), |s| json!(s)),
        "review" => super::parse_review::<Value>(&text("text")).map_or(json!("err"), |v| json!({"ok": v})),
        "words" => json!([normalized_quote(&text("text")), derivation(&text("text"))]),
        "stated" => json!(stated_example(&q["value"], &text("text"))),
        "suite" => match serde_json::from_value::<FalsifierSuite>(q["suite"].clone()) {
            Err(_) => json!("err"),
            Ok(mut s) => match s.validate(&blind()) {
                Err(e) => json!({"err": e.to_string()}),
                Ok(()) => {
                    let after = match s.patched(q["patch"].clone()) {
                        Err(_) => json!("err"),
                        Ok(p) => full(&p),
                    };
                    json!([full(&s), after])
                }
            },
        },
        "fixed" => super::deterministic::suite(&text("task")).or_else(|| super::artifacts::suite(&text("task"))).or_else(|| super::numerical::suite(&text("task"))).map_or(Value::Null, |s| full(&s)),
        "assess" => {
            let mut c: FalsifierCheck = serde_json::from_value(q["check"].clone()).unwrap();
            c.deterministic = q["deterministic"] == true;
            c.quoted = q["quoted"].as_str().map(Into::into);
            let some = |v: &Value| (!v.is_null()).then(|| v.clone());
            let k = &q["control"];
            c.control = Some(Control { expected: some(&k["expected"]), literal: k["literal"] == true, reference_error: k["broken"].as_i64().map(|n| n as i32), present: k["present"] == true, passed: k["passed"] == true, measurement: some(&k["measurement"]), diagnostic: text("diagnostic") });
            let out = ToolOutput { code: q["code"].as_i64().unwrap() as i32, stdout: text("stdout"), stderr: String::new(), read_only: false };
            json!([match assess(&c, q["exists"] == true, &out) { Ok(n) => json!({"ok": n}), Err(e) => json!({"err": e}) }, c.reference_error_hint()])
        }
        other => panic!("{other}"),
    }
}

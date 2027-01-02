use super::gate::{CheckTier, FalsifierCheck, FalsifierSuite, GateVerdict};

impl GateVerdict {
    pub(super) fn record_progress(&self, candidate: &mut super::Candidate) {
        if let Some(score) = self.measured_score() {
            let mut key = blake3::Hasher::new();
            for id in self.checks.iter().filter_map(|e| e.comparison_id.as_ref()) {
                key.update(id.as_bytes());
            }
            candidate
                .snapshot
                .evidence
                .progress
                .measure(*key.finalize().as_bytes(), score);
        }
    }

    pub(super) fn same_measurements(&self, other: &Self) -> bool {
        self.conclusive()
            && other.conclusive()
            && self.outputs.keys().eq(other.outputs.keys())
            && self.checks.len() == other.checks.len()
            && self.checks.iter().zip(&other.checks).all(|(a, b)| {
                a.id == b.id
                    && a.tier == b.tier
                    && a.kind == b.kind
                    && a.comparison_id.is_some()
                    && a.comparison_id == b.comparison_id
            })
    }

    pub(super) fn measured_score(&self) -> Option<f64> {
        // Why: Formatting a valid file earns no additional matched examples.
        let mut total = 0.;
        let mut assessed = 0;
        let mut unknown = self.skipped.len();
        for check in &self.checks {
            if check.inconclusive {
                unknown += 1;
            } else if let Some(m) = &check.measurement {
                if !check.deterministic && check.comparison_id.is_none() {
                    continue;
                }
                // Why: A smaller residual is useful for ranking even when both candidates miss the limit.
                let progress = if m["unit"] == "matches" {
                    check.score
                } else if m["unit"] == "violations"
                    && m["expected"] == 0
                    && m["relation"] == "eq"
                    && m.get("tolerance").is_none_or(|x| x.as_f64() == Some(0.))
                {
                    1. / (1. + m["actual"].as_u64()? as f64)
                } else if m["relation"] == "le"
                    && (!check.deterministic || check.tier == CheckTier::GeneralizationProbe)
                {
                    let limit = m["expected"].as_f64()?;
                    let observed = m["actual"].as_f64()?;
                    if limit <= 0. || observed < 0. {
                        continue;
                    }
                    limit / observed.max(limit)
                } else {
                    continue;
                };
                total += progress;
                assessed += 1;
            }
        }
        (assessed > 0).then(|| total / (assessed + unknown) as f64)
    }
}

pub(super) fn check(
    id: &str,
    tier: CheckTier,
    basis: &str,
    artifact: &str,
    reference: &str,
    python: &str,
) -> FalsifierCheck {
    FalsifierCheck {
        deterministic: true,
        kind: None,
        id: id.into(),
        tier,
        line: None,
        basis: basis.into(),
        quoted: None,
        calculation: String::new(),
        artifact: artifact.into(),
        control: None,
        python: Some(python.into()),
        reference: (!reference.is_empty()).then(|| reference.into()),
        command: String::new(),
        timeout_secs: 60,
    }
}

pub(super) fn suite(task: &str) -> Option<FalsifierSuite> {
    use CheckTier::{GeneralizationProbe, HardInvariant};
    let contains = |terms: &[&str]| terms.iter().all(|s| task.contains(s));
    let rules = "/app/rules.json";
    let ordering = "/app/ordering.txt";
    if contains(&[
        rules,
        ordering,
        "/app/engine/apply.py",
        "/app/data/train.tsv",
        "proto_form",
        "modern_reflex",
        "Each pair must match exactly",
        "All five fields",
        "best partial solution",
    ]) {
        let schema = include_str!("sound_rules.py");
        return Some(FalsifierSuite {
            checks: vec![
                check(
                    "rule-format",
                    HardInvariant,
                    "All five fields",
                    rules,
                    "from engine.apply import load_rules\nexpected = callable(load_rules)",
                    &format!(
                        "{schema}\ncompare(problem or 'rules', 'valid ordered rules', expected, not problem)"
                    ),
                ),
                check(
                    "exact-pairs",
                    GeneralizationProbe,
                    "Each pair must match exactly",
                    ordering,
                    "from engine.apply import apply_cascade\nexpected = sum(bool(line.strip()) for line in open('data/train.tsv'))",
                    &format!("{schema}\n{}", include_str!("sound_pairs.py")),
                ),
            ],
            unverified: vec![
                "generalization beyond training pairs using public inputs only".into(),
            ],
            outputs: vec![rules.into(), ordering.into()],
            ..Default::default()
        });
    }
    if contains(&[
        "import fast_networkx as fnx",
        "fnx.Graph",
        "fnx.DiGraph",
        "NetworkX 3.4.2",
        "fnx.vf2pp_is_isomorphic",
        "fnx.vf2pp_isomorphism",
        "fnx.vf2pp_all_graph_isomorphisms",
        "node_label",
        "default_label",
        "/app",
    ]) {
        let cases = include_str!("vf2_cases.py");
        return Some(FalsifierSuite {
            unverified: vec!["VF2 speed after correctness checks".into()],
            checks: vec![check(
                "graph-mappings",
                HardInvariant,
                "NetworkX 3.4.2",
                "",
                &format!("{cases}\nexpected = len(cases)"),
                &format!("{cases}\n{}", include_str!("vf2_compare.py")),
            )],
            ..Default::default()
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command};

    #[test]
    fn serialized_checks_cannot_request_trusted_scores() {
        let mut wire = serde_json::json!({
            "id":"forged", "tier":"HardInvariant", "deterministic":true
        });
        assert!(
            !serde_json::from_value::<FalsifierCheck>(wire.take())
                .unwrap()
                .deterministic
        );
        assert!(suite("fast_networkx rules.json ordering.txt").is_none());
    }

    fn run(check: &FalsifierCheck, dir: &Path, exit: i32) -> serde_json::Value {
        let source = format!(
            "{}\n{}\n{}",
            include_str!("compare.py"),
            check.reference.as_ref().unwrap(),
            check.python.as_ref().unwrap()
        );
        let output = Command::new("python3")
            .args(["-IB", "-c", &source])
            .current_dir(dir)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[test]
    fn ordered_rules_distinguish_format_from_public_fit() -> anyhow::Result<()> {
        let suite = suite("/app/rules.json /app/ordering.txt /app/engine/apply.py /app/data/train.tsv proto_form modern_reflex Each pair must match exactly All five fields best partial solution").unwrap();
        assert_eq!(
            suite.unverified,
            ["generalization beyond training pairs using public inputs only"]
        );
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join("engine"))?;
        fs::create_dir(dir.join("data"))?;
        fs::write(
            dir.join("engine/apply.py"),
            r#"
import json
def load_rules(path, order):
    rules = {r["name"]:r for r in json.load(open(path))}
    return [rules[name] for name in open(order).read().split()]
def apply_cascade(word, rules):
    for r in rules:
        word = word.replace(r["src"],r["tgt"])
    return word
"#,
        )?;
        fs::write(dir.join("data/train.tsv"), "a\tc\nb\tc\n")?;
        fs::write(
            dir.join("rules.json"),
            r#"[{"name":"x","src":"a","tgt":"b","left":"","right":""},{"name":"y","src":"b","tgt":"c","left":"","right":""}]"#,
        )?;
        fs::write(dir.join("ordering.txt"), "x\ny")?;
        run(&suite.checks[0], dir, 0);
        assert_eq!(run(&suite.checks[1], dir, 0)["actual"], 2);
        fs::write(dir.join("ordering.txt"), "y\nx")?;
        run(&suite.checks[0], dir, 0);
        let report = run(&suite.checks[1], dir, 42);
        assert_eq!(report["actual"], 1);
        assert_eq!(report["input"]["proto"], "a");
        fs::write(dir.join("ordering.txt"), "unknown")?;
        run(&suite.checks[0], dir, 42);
        Ok(())
    }

    #[test]
    #[ignore = "requires NetworkX 3.4.2 in python3"]
    fn compare_with_networkx_and_isolated_mutations() -> anyhow::Result<()> {
        let suite = suite("import fast_networkx as fnx fnx.Graph fnx.DiGraph NetworkX 3.4.2 fnx.vf2pp_is_isomorphic fnx.vf2pp_isomorphism fnx.vf2pp_all_graph_isomorphisms node_label default_label /app").unwrap();
        assert_eq!(suite.unverified, ["VF2 speed after correctness checks"]);
        let root = tempfile::tempdir()?;
        let good = r#"
import networkx as nx
assert nx.__version__ == "3.4.2"
Graph, DiGraph = nx.Graph, nx.DiGraph
vf2pp_is_isomorphic = nx.vf2pp_is_isomorphic
vf2pp_isomorphism = nx.vf2pp_isomorphism
def vf2pp_all_graph_isomorphisms(*args, **kwargs):
    yield from reversed(list(nx.vf2pp_all_isomorphisms(*args, **kwargs)))
"#;
        let module = root.path().join("fast_networkx.py");
        assert_eq!(run(&suite.checks[0], root.path(), 42)["actual"], 0);
        fs::write(&module, good)?;
        run(&suite.checks[0], root.path(), 0);
        for (mutation, failure) in [
            (
                "class Graph(nx.Graph):\n def add_edge(self,u,v):\n  if u!=v: super().add_edge(u,v)",
                "self-loop",
            ),
            (
                "def vf2pp_is_isomorphic(a,b,node_label=None,**kw): return nx.vf2pp_is_isomorphic(a,b,node_label)",
                "default label",
            ),
            (
                "def vf2pp_isomorphism(*a,**k): return {}",
                "invalid single mapping",
            ),
            (
                "def vf2pp_all_graph_isomorphisms(*a,**k): return iter([])",
                "missing, extra or duplicate",
            ),
        ] {
            fs::write(&module, format!("{good}\n{mutation}"))?;
            let report = run(&suite.checks[0], root.path(), 42);
            assert!(report["input"].to_string().contains(failure), "{report}");
        }
        Ok(())
    }
}

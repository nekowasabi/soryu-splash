use super::{
    deterministic::check,
    gate::{CheckTier::HardInvariant, FalsifierSuite},
};
use serde_json::json;

pub(super) fn suite(task: &str) -> Option<FalsifierSuite> {
    let path = |suffix: &str| {
        let mut paths = task
            .split_whitespace()
            .map(|word| word.trim_matches(['`', '.', ',', ':', ';']))
            .filter(|word| word.starts_with('/') && word.ends_with(suffix));
        let first = paths.next()?;
        paths.all(|p| p == first).then_some(first)
    };
    let contains = |terms: &[&str]| terms.iter().all(|s| task.contains(s));
    let body = "exactly one PartDesign Body";
    if contains(&[
        "FreeCAD",
        body,
        "feature tree",
        "named document objects",
        "single solid",
    ]) {
        let model = path(".FCStd")?;
        let script = path(".py")?;
        // Why: A drawing alone supplies no machine-readable axis lengths.
        let mut dimensions = json!({});
        for line in task.lines() {
            if let Some((axis, value)) = line.trim().split_once('=')
                && let Some(axis) = axis.trim().strip_suffix("Length")
                && matches!(axis, "X" | "Y" | "Z")
                && let Some(mm) = value.trim().strip_suffix("mm")
                && let Ok(mm) = mm.trim().parse::<f64>()
                && mm.is_finite()
                && mm > 0.
            {
                dimensions[axis] = json!(mm);
            }
        }
        let source = format!(
            "path={}\ndimensions={dimensions}\n{}",
            json!(model),
            include_str!("freecad.py")
        );
        return Some(FalsifierSuite {
            checks: vec![check(
                "part-design",
                HardInvariant,
                body,
                model,
                &format!("expected=len(['body','feature','solid']) + len({dimensions})"),
                &source,
            )],
            unverified: ["X", "Y", "Z"]
                .into_iter()
                .filter(|axis| dimensions.get(*axis).is_none())
                .map(|axis| format!("drawing: {axis}Length"))
                .collect(),
            outputs: vec![model.into(), script.into()],
            ..Default::default()
        });
    }
    let stats =
        "EXP_group`, `NES`, `NOM_p`, `FDR`, `top_protein`, `n_de_genes`, `leading_edge_size";
    let correlation = "nominal p-value < 1% and a FDR < 25%";
    let intersection = "one protein per line in alphabetical order";
    let headings = [
        "Positive correlation with TAR",
        "Negative correlation with TAR",
    ];
    if !contains(&[
        "GSEA CLI",
        "EXP_A to EXP_H",
        stats,
        correlation,
        intersection,
        headings[0],
        headings[1],
    ]) {
        return None;
    }
    let outputs = vec![
        path(".tsv")?.to_owned(),
        path(".csv")?.to_owned(),
        path(".txt")?.to_owned(),
    ];
    let program = format!(
        "paths={}\nheadings={}\nletters='ABCDEFGH'\nnominal_limit=1/100\nfdr_limit=25/100\n{}",
        json!(outputs),
        json!(headings),
        include_str!("gsea.py")
    );
    let checks = [
        (
            "statistics",
            stats,
            "len('ABCDEFGH') + len(['coverage','set size'])",
        ),
        ("correlations", correlation, "len(['positive','negative'])"),
        ("intersection", intersection, "len(['order','cardinality'])"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (id, basis, total))| {
        check(
            id,
            HardInvariant,
            basis,
            &outputs[index],
            &format!("expected={total}"),
            &format!("index={index}\n{program}"),
        )
    })
    .collect();
    Some(FalsifierSuite {
        unverified: vec!["GSEA statistics recomputed from public inputs with the CLI".into()],
        checks,
        outputs,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn cad_axes_require_explicit_lengths() {
        let task = "FreeCAD /app/build.py /app/model.FCStd exactly one PartDesign Body feature tree named document objects single solid\nXLength = 10 mm\nYLength = 32 degrees";
        let suite = suite(task).unwrap();
        let source = suite.checks[0].python.as_ref().unwrap();
        assert!(source.contains(r#"dimensions={"X":10.0}"#));
        assert_eq!(suite.outputs, ["/app/model.FCStd", "/app/build.py"]);
        assert_eq!(suite.unverified, ["drawing: YLength", "drawing: ZLength"]);
        let explicit = super::suite(&format!("{task}\nYLength = 20 mm\nZLength = 30 mm")).unwrap();
        assert!(explicit.unverified.is_empty());
        assert!(super::suite(&format!("{task} /app/other.FCStd")).is_none());
    }

    #[test]
    fn gsea_checks_thresholds_direction_and_intersection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display();
        let task = format!(
            "GSEA CLI EXP_A to EXP_H {root}/stats.tsv `EXP_group`, `NES`, `NOM_p`, `FDR`, `top_protein`, `n_de_genes`, `leading_edge_size`
             nominal p-value < 1% and a FDR < 25% {root}/answer.csv Positive correlation with TAR Negative correlation with TAR
             {root}/edge.txt one protein per line in alphabetical order"
        );
        let suite = suite(&task).unwrap();
        assert_eq!(
            suite.unverified,
            ["GSEA statistics recomputed from public inputs with the CLI"]
        );
        let report = dir.path().join("gsea_report_for_sample.tsv");
        fs::write(&report, "NES\tNOM p-val\tFDR q-val\n1\t0.001\t0.2\n").unwrap();
        let run = |i: usize| {
            let c = &suite.checks[i];
            let source = format!(
                "{}\n{}\n{}",
                include_str!("compare.py"),
                c.reference.as_ref().unwrap(),
                c.python.as_ref().unwrap()
            );
            let out = Command::new("python3")
                .args(["-IB", "-c", &source])
                .output()
                .unwrap();
            assert!(
                out.stderr.is_empty(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            if i == 0 {
                let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(result["input"]["GSEA reports"], json!([report]));
            }
            out.status.code().unwrap()
        };
        let mut stats =
            "EXP_group\tNES\tNOM_p\tFDR\ttop_protein\tn_de_genes\tleading_edge_size\n".to_owned();
        for letter in 'A'..='H' {
            let values = match letter {
                'A' => "1\t0.001\t0.2",
                'B' => "-1\t0.009\t0.2",
                'C' => "1\t0.01\t0.1",
                _ => "1\t0\t0.25",
            };
            stats.push_str(&format!("EXP_{letter}\t{values}\tP\t3\t2\n"));
        }
        let header = "Positive correlation with TAR,Negative correlation with TAR";
        fs::write(&suite.outputs[0], &stats).unwrap();
        fs::write(&suite.outputs[1], format!("{header}\nEXP_A,EXP_B")).unwrap();
        fs::write(&suite.outputs[2], "Q\n").unwrap();
        assert_eq!([run(0), run(1), run(2)], [0; 3]);
        fs::write(&suite.outputs[1], format!("{header}\nEXP_B,EXP_A")).unwrap();
        fs::write(&suite.outputs[2], "P\nQ\nR\n").unwrap();
        assert_eq!([run(1), run(2)], [42; 2]);
        fs::write(&suite.outputs[0], stats.replace("0.009", "nan")).unwrap();
        assert_eq!(run(0), 42);
    }
}

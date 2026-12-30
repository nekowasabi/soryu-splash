use super::deterministic::check;
use super::gate::{CheckTier::*, FalsifierSuite};

pub(super) fn suite(task: &str) -> Option<FalsifierSuite> {
    let requires = |terms: &[&str]| terms.iter().all(|term| task.contains(term));
    let cpp = "/app/solution.cpp";
    let library = "g++ -O3 -std=c++17 -DKS_SOLVER_LIBRARY -I/app";
    let accuracy = r"relative MSE at hidden evaluation points must be at most $ 10^{-7} $";
    if requires(&[
        cpp,
        library,
        accuracy,
        "Kuramoto-Sivashinsky",
        "unit disk",
        "/app/oracle.hpp",
        "void u_hat(const double* xs, int n, double* out);",
        "oracle_hessian_u",
    ]) {
        let probe = include_str!("ks_probe.cpp");
        let runner = include_str!("ks_probe.py");
        let source = format!("probe = {probe:?}\n{runner}");
        let link = check(
            "link-library",
            HardInvariant,
            library,
            cpp,
            &format!("{source}\nassert build(control=True)\nexpected = True"),
            &format!("{source}\ncompare('solution.cpp', 'C++17 u_hat linkage', expected, build())"),
        );
        let mut accuracy = check(
            "manufactured-pde",
            GeneralizationProbe,
            accuracy,
            cpp,
            "expected = 10 ** -7",
            &format!("{source}\nmeasure()"),
        );
        accuracy.timeout_secs = 180;
        return Some(FalsifierSuite {
            checks: vec![link, accuracy],
            unverified: vec![
                "accuracy on the original equation beyond manufactured solutions".into(),
            ],
            outputs: vec![cpp.into()],
            ..Default::default()
        });
    }
    let outputs = [
        "/app/results/walk.npz",
        "/app/results/jump.npz",
        "/app/results/run.npz",
        "/app/submission/solve.py",
    ];
    let limits = "all entries must stay within ±500";
    let dynamics =
        "both the floating-base and full inverse-dynamics residuals must remain below `30`";
    if requires(&outputs)
        && requires(&[
            limits,
            dynamics,
            "PyDrake",
            "contact_forces",
            "/app/configs/visible.json",
            "0.005",
            "100 N",
            "8000 N/s",
            "3500 N·m/s",
            "25 or more samples",
            "12 or more samples",
        ])
    {
        let schema = include_str!("trajectory.py");
        return Some(FalsifierSuite {
            checks: vec![
                check(
                    "trajectory-limits",
                    HardInvariant,
                    limits,
                    outputs[0],
                    "config = json.load(open('configs/visible.json'))\nexpected = len([config[g] for g in ('walk', 'jump', 'run')])",
                    &format!("{schema}\ncheck_limits()"),
                ),
                check(
                    "contact-dynamics",
                    GeneralizationProbe,
                    dynamics,
                    outputs[0],
                    "expected = 0",
                    &format!("{schema}\n{}", include_str!("contact_dynamics.py")),
                ),
            ],
            unverified: vec!["robustness to perturbations of the public configuration".into()],
            outputs: outputs.map(String::from).into(),
            ..Default::default()
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run(check: &super::super::FalsifierCheck, fixture: &str, code: i32) -> serde_json::Value {
        let root = tempfile::tempdir().unwrap();
        let program = format!(
            "{}\n{fixture}\n{}\n{}",
            include_str!("compare.py"),
            check.reference.as_ref().unwrap(),
            check.python.as_ref().unwrap()
        );
        let output = Command::new("python3")
            .args(["-IB", "-c", &program])
            .current_dir(root.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[test]
    fn numerical_probes_require_public_contracts() {
        assert!(suite("PyDrake /app/results/walk.npz").is_none());
        assert!(suite("/app/solution.cpp Kuramoto-Sivashinsky unit disk").is_none());
    }

    #[test]
    #[ignore = "requires NumPy in python3"]
    fn torque_limit_is_inclusive() {
        let suite = suite("PyDrake /app/results/walk.npz /app/results/jump.npz /app/results/run.npz /app/submission/solve.py /app/configs/visible.json contact_forces all entries must stay within ±500 both the floating-base and full inverse-dynamics residuals must remain below `30` 0.005 100 N 8000 N/s 3500 N·m/s 25 or more samples 12 or more samples").unwrap();
        assert_eq!(
            suite.unverified,
            ["robustness to perturbations of the public configuration"]
        );
        let fixture = r#"
import numpy as np
os.mkdir('configs')
os.mkdir('results')
modes = {'walk':[0,2,1], 'jump':[2]+[3]*25+[2], 'run':([0]+[3]*12+[1]+[3]*12)}
json.dump(modes, open('configs/visible.json','w'))
for gait, mode in modes.items():
    n=len(mode)
    u=np.zeros((n,4))
    if gait == 'jump': u[2,0] = peak
    np.savez(f'results/{gait}.npz', mode=mode, t=np.arange(n), state=np.zeros((n,14)), u=u, contact_forces=np.zeros((n,4)))
"#;
        let check = &suite.checks[0];
        assert_eq!(run(check, &format!("peak=500\n{fixture}"), 0)["actual"], 3);
        assert_eq!(
            run(check, &format!("peak=-501\n{fixture}"), 42)["input"]["jump.peak_torque"],
            501.
        );
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the fourth derivative control requires extended precision long double"
    )]
    fn zero_solution_links_but_fails_manufactured_probe() {
        let suite = suite(r"Kuramoto-Sivashinsky unit disk /app/solution.cpp /app/oracle.hpp oracle_hessian_u void u_hat(const double* xs, int n, double* out); g++ -O3 -std=c++17 -DKS_SOLVER_LIBRARY -I/app relative MSE at hidden evaluation points must be at most $ 10^{-7} $").unwrap();
        assert_eq!(
            suite.unverified,
            ["accuracy on the original equation beyond manufactured solutions"]
        );
        let fixture = r#"
open("oracle.hpp", "w").close()
open("solution.cpp", "w").write('extern "C" void u_hat(const double*,int n,double* out){while(n--) *out++=0;}')
"#;
        assert_eq!(run(&suite.checks[0], fixture, 0)["actual"], true);
        assert!(suite.checks[1].tier == GeneralizationProbe);
        assert_eq!(run(&suite.checks[1], fixture, 42)["actual"], 1.);
    }
}

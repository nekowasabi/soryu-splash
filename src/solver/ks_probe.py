import math
import subprocess
import tempfile
from pathlib import Path


def build(control=False):
    with tempfile.TemporaryDirectory() as directory:
        return compile_probe(Path(directory), control)


def compile_probe(directory, control):
    flags = ["g++", "-O3", "-std=c++17", "-DKS_SOLVER_LIBRARY", "-I", os.getcwd()]
    source = directory / "probe.cpp"
    source.write_text(probe)
    if control:
        flags.append("-DCONTROL")
    else:
        if not Path("solution.cpp").is_file():
            unknown("Missing solution.cpp")
        obj = directory / "solution.o"
        if subprocess.run(
            flags + ["-c", "solution.cpp", "-o", obj], check=False
        ).returncode:
            return False
        symbols = subprocess.check_output(["nm", obj], text=True)
        if any(
            line.endswith((" T u_hat", " W u_hat")) for line in symbols.splitlines()
        ):
            flags.append("-DC_LINK")
        flags.append(obj)
    return (
        subprocess.run(
            flags + ["-DBOUNDARY_SAMPLES", source, "-o", directory / "probe"],
            check=False,
        ).returncode
        == 0
    )


def measure():
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory)
        if not compile_probe(path, False):
            unknown("Cannot link candidate")
        errors = {}
        for case in range(4):
            run = subprocess.run(
                [path / "probe", str(case)], capture_output=True, text=True, check=False
            )
            if run.returncode:
                unknown(run.stderr[-500:] or "Manufactured evaluation failed")
            error = float(run.stdout.rsplit("relative_MSE=", 1)[1])
            if not math.isfinite(error):
                unknown("Nonfinite manufactured error")
            errors[str(case)] = error
        compare(
            {"manufactured_relative_MSE": errors, "seed": 40},
            "Worst manufactured relative MSE (not hidden accuracy)",
            expected,
            max(errors.values()),
            unit="1",
            relation="le",
        )

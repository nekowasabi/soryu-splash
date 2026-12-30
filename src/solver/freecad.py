import math
from pathlib import Path

if not Path(path).is_file():
    unknown("No FCStd file")

# Why: Isolated Python ignores PYTHONPATH; use the public runtime's FreeCAD paths.
sys.path.extend(filter(None, os.getenv("FREECAD_LIB", "").split(os.pathsep)))
import FreeCAD

# Native progress messages would corrupt the comparison JSON.
out = os.dup(1)
os.dup2(2, 1)
try:
    doc = FreeCAD.openDocument(path)
    doc.recompute()
    bodies = [o for o in doc.Objects if o.TypeId == "PartDesign::Body"]
    facts = {"one_body": len(bodies) == 1}
    if len(bodies) == 1:
        body = bodies[0]
        tip = body.Tip
        facts["named_feature_tip"] = bool(
            tip
            and tip in body.Group
            and tip.Name
            and tip.isDerivedFrom("PartDesign::Feature")
            and tip.TypeId not in ("PartDesign::Feature", "PartDesign::FeatureBase")
        )
        shape = body.Shape
        facts["single_solid"] = (
            not shape.isNull()
            and shape.isValid()
            and len(shape.Solids) == 1
            and shape.Volume > 0
        )
        if facts["single_solid"]:
            for axis, mm in dimensions.items():
                facts[axis + "Length"] = math.isclose(
                    getattr(shape.BoundBox, axis + "Length"), mm, abs_tol=1e-7
                )
except (RuntimeError, OSError, ValueError) as error:
    facts = {"invalid_document": False}
    print(error)
finally:
    os.dup2(out, 1)
    os.close(out)
compare(
    {"path": path, "checks": facts},
    "PartDesign body, feature tree and solid",
    expected,
    sum(facts.values()),
    unit="matches",
)

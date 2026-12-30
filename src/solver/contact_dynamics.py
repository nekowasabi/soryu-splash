from biped_model import LEFT_FOOT, RIGHT_FOOT, BipedModel
from pydrake.multibody.all import JacobianWrtVariable, MultibodyForces


def residuals(gait):
    t, state, u, forces, mode = trajectory(gait)
    if (np.diff(t) <= 0).any():
        unknown("Invalid time grid")
    interior = np.zeros(len(t), dtype=bool)
    interior[3:-3] = True
    for i in np.flatnonzero(np.diff(mode)) + 1:
        interior[max(0, i - 5) : i + 5] = False
    indices = np.flatnonzero(interior)
    if not len(indices):
        unknown(f"No smooth interior for {gait}")
    q, v = np.hsplit(state, 2)
    dt = np.diff(t)[:, None]
    trap = np.diff(q, axis=0) - dt * (v[1:] + v[:-1]) / 2
    acceleration = np.gradient(v, t, axis=0)
    residual = []
    com_velocity = []
    for sample in state:
        model.set_state(sample)
        com_velocity.append(plant.CalcCenterOfMassTranslationalVelocityInWorld(context))
    com_acceleration = np.gradient(com_velocity, t, axis=0)
    net_force = model.mass * (com_acceleration - plant.gravity_field().gravity_vector())
    balance = net_force[:, [0, 2]] - forces[:, :2] - forces[:, 2:]
    for i in indices:
        model.set_state(state[i])
        external = MultibodyForces(plant)
        plant.CalcForceElementsContribution(context, external)
        # Why: Drake includes gravity and damping in force elements.
        r = plant.CalcInverseDynamics(context, acceleration[i], external) - B @ u[i]
        for foot, force in zip((LEFT_FOOT, RIGHT_FOOT), forces[i].reshape(2, 2)):
            name, point = foot
            J = plant.CalcJacobianTranslationalVelocity(
                context,
                JacobianWrtVariable.kV,
                plant.GetBodyByName(name).body_frame(),
                point,
                world,
                world,
            )
            r -= J[[0, 2]].T @ force
        residual.append(r)

    def p95(rows):
        return float(np.percentile(np.linalg.norm(rows, axis=1), 95))

    return {
        "com": p95(balance[indices]),
        "integration": p95(trap[indices]),
        "contact_rate": p95((np.diff(forces, axis=0) / dt)[indices]),
        "torque_rate": p95((np.diff(u, axis=0) / dt)[indices]),
        "inverse": p95(residual),
        "base": p95(np.asarray(residual)[:, :3]),
    }


with open("configs/visible.json") as f:
    model = BipedModel(json.load(f)["model_path"])
plant, context = model.plant, model.context
world = plant.world_frame()
B = plant.MakeActuationMatrix()
limits = {
    "com": 100,
    "integration": 0.005,
    "contact_rate": 8000,
    "torque_rate": 3500,
    "inverse": 30,
    "base": 30,
}
values = {gait: residuals(gait) for gait in ("walk", "jump", "run")}
if not all(np.isfinite(v) for row in values.values() for v in row.values()):
    unknown("Nonfinite residual")
failed = {
    f"{gait}.{name}": value
    for gait, row in values.items()
    for name, value in row.items()
    if value >= limits[name]
}
compare(
    failed or values,
    "Smooth interior p95 L2 residuals at or above public limits",
    expected,
    len(failed),
    unit="violations",
)

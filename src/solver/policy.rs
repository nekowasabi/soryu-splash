use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Continue,
    Deeper,
    Wider,
}

pub(super) fn mode(candidates: &[Candidate], plan: &PlanSpec) -> Mode {
    let (latest, earlier) = candidates.split_last().unwrap();
    if earlier.is_empty() && latest.gate.missing().is_some() {
        return Mode::Continue;
    }
    if latest.gate.checks.iter().any(|e| e.deterministic) {
        return if improving(latest, earlier) {
            Mode::Deeper
        } else {
            Mode::Wider
        };
    }
    let passed = latest.gate.successes().count();
    if plan.warm && latest.diff_bytes > 0 && passed > 0 && passed * 2 >= latest.gate.checks.len() {
        Mode::Deeper
    } else {
        Mode::Wider
    }
}

fn improving(latest: &Candidate, earlier: &[Candidate]) -> bool {
    let previous = earlier
        .iter()
        .filter_map(|c| c.gate.measured_score())
        .fold(0., f64::max);
    latest.diff_bytes > 0 && latest.gate.measured_score().is_some_and(|s| s > previous)
}

pub(super) fn extension(
    config: &SolverConfig,
    candidates: &[Candidate],
    freeze: Option<Instant>,
) -> Result<PlanSpec, &'static str> {
    if !config.extend_on_improvement || freeze.is_none() {
        return Err("plans_exhausted");
    }
    if freeze.is_some_and(|end| end <= Instant::now()) {
        return Err("freeze");
    }
    let (latest, earlier) = candidates.split_last().unwrap();
    if latest.gate.perfect() {
        return Err("perfect");
    }
    if !earlier.iter().any(|c| c.gate.measured_score().is_some()) || !improving(latest, earlier) {
        return Err("no_improvement");
    }
    Ok(PlanSpec {
        family_id: format!("extend-{}", uuid::Uuid::new_v4()),
        directive: String::new(),
        warm: true,
    })
}

pub(super) fn primary_deadline(
    now: Instant,
    deadline: Option<Instant>,
    freeze: Option<Instant>,
    single_track: bool,
) -> Option<Instant> {
    if single_track {
        const LAST_TURN: Duration = Duration::from_secs(180);
        const VALIDATION: Duration = Duration::from_secs(240);
        return freeze
            .map(|end| {
                now + end
                    .saturating_duration_since(now)
                    .saturating_sub(LAST_TURN + VALIDATION)
            })
            .or(deadline);
    }
    match freeze {
        Some(end) if end > now + Duration::from_secs(2) => Some(now + (end - now) / 2),
        _ => deadline,
    }
}

pub(super) fn budget(
    mode: Mode,
    limit: usize,
    remaining: usize,
    now: Instant,
    freeze: Option<Instant>,
) -> Episode {
    // Why: Leave one share for validation, and recompute after each episode so unused time carries over.
    let weight = if mode == Mode::Wider { 1 } else { 2 };
    let deadline = freeze.map(|end| {
        let left = end.saturating_duration_since(now);
        now + left.mul_f64(weight as f64 / (remaining + weight) as f64)
    });
    Episode {
        max_turns: if mode == Mode::Wider && remaining > 1 {
            limit.div_ceil(2)
        } else {
            limit
        },
        deadline,
        ..Episode::default()
    }
}

pub(super) fn stalled(candidates: &[Candidate], freeze: Option<Instant>) -> bool {
    let Some((latest, earlier)) = candidates.split_last() else {
        return false;
    };
    freeze.is_some_and(|end| end > Instant::now())
        && !latest.gate.perfect()
        && latest.gate.measured_score().is_some()
        && earlier.iter().any(|c| c.gate.measured_score().is_some())
        && !improving(latest, earlier)
}

impl Candidate {
    pub(super) fn public_summary(&self) -> String {
        let passed: Vec<_> = self
            .gate
            .successes()
            .take(8)
            .map(|check| clip(&check.id, 64))
            .collect();
        let outputs: Vec<_> = self
            .gate
            .outputs
            .iter()
            .take(8)
            .map(|(path, present)| (clip(path, 128), present))
            .collect();
        json!({"passed":passed,"score":self.gate.measured_score(),"outputs":outputs,
            "changed_bytes_zstd":self.diff_bytes,"previous_method":clip(&self.family,64),
            "next":"Inspect the changed submission, repair the first remaining failure and recheck the passing requirements."}).to_string()
    }
}

impl SolverConfig {
    pub(crate) fn deadlines(
        &self,
        deadline: Option<Instant>,
    ) -> (Option<Instant>, Option<Instant>) {
        let freeze = deadline.map(|t| t - Duration::from_secs(self.safety_margin_secs));
        (
            primary_deadline(Instant::now(), deadline, freeze, self.max_branches == 1),
            freeze,
        )
    }
}

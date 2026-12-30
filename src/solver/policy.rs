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
        let previous = earlier
            .iter()
            .filter_map(|c| c.gate.measured_score())
            .fold(0., f64::max);
        return if latest.diff_bytes > 0
            && latest.gate.measured_score().is_some_and(|s| s > previous)
        {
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

pub(super) fn primary_deadline(
    now: Instant,
    deadline: Option<Instant>,
    freeze: Option<Instant>,
) -> Option<Instant> {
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

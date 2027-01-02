use super::{Episode, HistoryVersion, Outcome, Snapshot};
use crate::epistemic::{ProgressMark, StallReason};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::time::Instant;

pub(crate) const MAX_SEARCH_TURNS: usize = 160;

pub(crate) enum EpisodeExit {
    Finish(Outcome),
    YieldSearch {
        base: HistoryVersion,
        reason: StallReason,
    },
}

impl From<Outcome> for EpisodeExit {
    fn from(outcome: Outcome) -> Self {
        Self::Finish(outcome)
    }
}

impl EpisodeExit {
    pub(crate) fn finished(self) -> Outcome {
        match self {
            Self::Finish(outcome) => outcome,
            Self::YieldSearch { .. } => unreachable!("only the primary can yield"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Automatic,
    Primary,
    Branch,
    Review,
    Confirm,
}

pub(crate) struct Run<'a, F> {
    pub episode: Episode,
    pub anchor: Option<F>,
    pub limit: Option<(&'a Budget, Stage)>,
}

impl Stage {
    pub(super) fn primary(self) -> bool {
        matches!(self, Self::Primary | Self::Automatic)
    }
}

type NoHook = fn(&Snapshot) -> std::future::Ready<anyhow::Result<()>>;

impl<'a> Run<'a, NoHook> {
    pub(crate) fn bounded(episode: Episode, budget: &'a Budget, stage: Stage) -> Self {
        Self {
            episode,
            anchor: None,
            limit: Some((budget, stage)),
        }
    }
}

pub(crate) struct Budget {
    pub primary: Option<Instant>,
    pub generate_until: Option<Instant>,
    pub freeze: Option<Instant>,
    pub wall: Option<Instant>,
    remaining: AtomicUsize,
    review: usize,
    single: bool,
}

impl Budget {
    pub(crate) fn new(
        now: Instant,
        wall: Option<Instant>,
        margin: Duration,
        review: usize,
        single: bool,
    ) -> Self {
        let available = wall.map(|end| end.saturating_duration_since(now).saturating_sub(margin));
        let freeze = available.map(|left| now + left);
        let generate_until = available.map(|left| now + left.mul_f64(0.8));
        let primary = available.map(|left| {
            let share = if single {
                left.saturating_sub(Duration::from_secs(180 + 240))
            } else {
                left / 2
            };
            now + share.min(left.mul_f64(0.8))
        });
        Self {
            primary,
            generate_until,
            freeze,
            wall,
            remaining: AtomicUsize::new(MAX_SEARCH_TURNS),
            review,
            single,
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.remaining.load(Ordering::Relaxed)
    }

    pub(crate) fn can_branch(&self, now: Instant) -> bool {
        !self.single
            && self.remaining().saturating_sub(self.review) >= 2
            && self
                .generate_until
                .is_none_or(|end| end.saturating_duration_since(now) >= Duration::from_secs(60))
    }

    pub(super) fn next(
        &self,
        stage: Stage,
        episode: &Episode,
        turns: usize,
        progress: &ProgressMark,
    ) -> Result<Option<Instant>, &'static str> {
        let extend = stage.primary() && self.wall.is_some() && progress.improving();
        if !extend && turns >= episode.max_turns {
            return Err("turn_limit");
        }
        let deadline = match stage {
            Stage::Primary | Stage::Automatic if extend => self.generate_until,
            Stage::Primary | Stage::Automatic => self.primary,
            Stage::Branch => episode.deadline,
            Stage::Review | Stage::Confirm => self.freeze,
        };
        if deadline.is_some_and(|end| end <= Instant::now()) {
            return Err("deadline");
        }
        let reserve = if matches!(stage, Stage::Review | Stage::Confirm) {
            0
        } else {
            self.review
        };
        self.remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                (left > reserve).then(|| left - 1)
            })
            .map_err(|_| "turn_limit")?;
        Ok(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_an_hour_includes_launch_review_and_commit() {
        let now = Instant::now();
        let wall = now + Duration::from_secs(1800 - 20);
        for single in [true, false] {
            let budget = Budget::new(now, Some(wall), Duration::from_secs(180), 6, single);
            let start = now + Duration::from_secs(if single { 1180 } else { 800 });
            assert_eq!(budget.primary, Some(start));
            assert_eq!(budget.freeze, Some(now + Duration::from_secs(1600)));
            let end = now + Duration::from_secs(1280);
            assert_eq!(budget.generate_until, Some(end));
            let episode = Episode::default();
            let mut mark = ProgressMark::default();
            mark.measure([1; 32], 0.4);
            assert_eq!(
                budget.next(Stage::Primary, &episode, 1, &mark),
                Ok(Some(start))
            );
            mark.measure([1; 32], 0.6);
            assert_eq!(
                budget.next(Stage::Primary, &episode, 2, &mark),
                Ok(Some(end))
            );
            for _ in 0..8 {
                mark.turn();
            }
            assert_eq!(
                budget.next(Stage::Primary, &episode, 10, &mark),
                Ok(Some(start))
            );
            assert_eq!(budget.can_branch(start), !single);
            assert!(!budget.can_branch(end - Duration::from_secs(59)));
        }
    }

    #[test]
    fn reviews_and_all_candidates_share_one_limit() {
        let budget = Budget::new(Instant::now(), None, Duration::ZERO, 6, false);
        let episode = Episode::default();
        let mark = ProgressMark::default();
        let next = |stage| budget.next(stage, &episode, 1, &mark);
        for _ in 0..77 {
            next(Stage::Primary).unwrap();
            next(Stage::Branch).unwrap();
        }
        assert_eq!(next(Stage::Primary), Err("turn_limit"));
        assert_eq!(next(Stage::Branch), Err("turn_limit"));
        assert!(!budget.can_branch(Instant::now()));
        for _ in 0..6 {
            next(Stage::Review).unwrap();
        }
        for stage in [Stage::Primary, Stage::Branch, Stage::Review] {
            assert_eq!(next(stage), Err("turn_limit"));
        }
    }
}

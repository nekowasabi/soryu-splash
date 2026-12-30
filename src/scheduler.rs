use crate::types::Priority;
use anyhow::{Context, Result};
use std::{cmp::Reverse, collections::BTreeSet, sync::Mutex, time::Instant};
use tokio::sync::Notify;

pub const HOT_TOKENS: u32 = 1_474_560;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Turn {
    score: i64,
    id: Reverse<u64>,
    priority: Priority,
    tokens: u32,
}

#[derive(Default)]
struct Queue {
    next: u64,
    running: Option<Turn>,
    suspended: Option<Turn>,
    waiting: BTreeSet<Turn>,
}
impl Queue {
    fn can_start(&self, turn: &Turn) -> bool {
        let Some(running) = self.running else {
            return self.waiting.last() == Some(turn);
        };
        if running.priority != Priority::Background || turn.priority != Priority::Foreground {
            return false;
        }
        // Why: An aged waiter can lead the queue even when only a foreground turn can interrupt.
        self.waiting.iter().rfind(|t| {
            t.priority == Priority::Foreground && t.tokens <= HOT_TOKENS - running.tokens
        }) == Some(turn)
    }
}
pub struct TurnScheduler {
    queue: Mutex<Queue>,
    changed: Notify,
    epoch: Instant,
}
impl Default for TurnScheduler {
    fn default() -> Self {
        Self {
            queue: Mutex::default(),
            changed: Notify::new(),
            epoch: Instant::now(),
        }
    }
}

pub struct Lane<'a> {
    owner: &'a TurnScheduler,
    turn: Turn,
}

impl TurnScheduler {
    pub async fn admit(
        &self,
        priority: Priority,
        private_tokens: u32,
        output: u32,
    ) -> Result<Lane<'_>> {
        let n = private_tokens
            .checked_add(output)
            .filter(|n| *n <= HOT_TOKENS && output > 0)
            .context("invalid hot KV reservation")?;
        Ok(self.wait_for_lane(priority, n).await)
    }

    /// Acquires only the lane. Inference must use `admit` to reserve KV as well.
    pub async fn acquire(&self, priority: Priority) -> Lane<'_> {
        self.wait_for_lane(priority, 0).await
    }

    async fn wait_for_lane(&self, priority: Priority, tokens: u32) -> Lane<'_> {
        let turn = {
            let mut q = self.queue.lock().unwrap();
            q.next += 1;
            // Why: Instead of strict priority forever, age queued turns by one level per ten seconds to bound starvation.
            let score = priority.rank() * 10_000 - self.epoch.elapsed().as_millis() as i64;
            let turn = Turn {
                score,
                id: Reverse(q.next),
                priority,
                tokens,
            };
            q.waiting.insert(turn);
            turn
        };
        let lane = Lane { owner: self, turn };
        loop {
            let notified = self.changed.notified();
            {
                let mut q = self.queue.lock().unwrap();
                if q.can_start(&turn) {
                    q.waiting.remove(&turn);
                    q.suspended = q.running.replace(turn);
                    if priority == Priority::Background && !q.waiting.is_empty() {
                        // Why: A foreground waiter may have yielded to this older turn while the lane was idle.
                        drop(q);
                        self.changed.notify_waiters();
                    }
                    return lane;
                }
            }
            notified.await;
        }
    }
}
impl Drop for Lane<'_> {
    fn drop(&mut self) {
        let mut q = self.owner.queue.lock().unwrap();
        if q.running.is_some_and(|t| t.id == self.turn.id) {
            // Why: Instead of repeatedly suspending one turn, protect the resumed background request until it finishes.
            q.running = q.suspended.take().map(|t| Turn {
                priority: Priority::Normal,
                ..t
            });
        } else if q.suspended == Some(self.turn) {
            q.suspended = None;
        } else {
            q.waiting.remove(&self.turn);
        }
        drop(q);
        self.owner.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Waker};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn foreground_bypasses_queued_reservations() -> Result<()> {
        let s = TurnScheduler::default();
        let running = s.admit(Priority::Background, HOT_TOKENS - 11, 1).await?;
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = [
            (Priority::Background, 4),
            (Priority::Background, 3),
            (Priority::Normal, 5),
            (Priority::Background, 11),
        ]
        .map(|(priority, tokens)| Box::pin(s.admit(priority, tokens - 1, 1)));
        for waiter in &mut waiting {
            assert!(waiter.as_mut().poll(&mut cx).is_pending());
        }

        let fg = timeout(Duration::from_secs(1), s.admit(Priority::Foreground, 1, 1)).await??;
        drop(waiting);
        assert!(s.queue.lock().unwrap().waiting.is_empty());
        drop(running);
        let mut next = Box::pin(s.admit(Priority::Normal, HOT_TOKENS - 1, 1));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(fg);
        timeout(Duration::from_secs(1), next).await??;
        Ok(())
    }

    #[tokio::test]
    async fn validates_each_reservation() {
        let s = TurnScheduler::default();
        for (input, output) in [(1, 0), (HOT_TOKENS, 1), (u32::MAX, 1)] {
            assert!(s.admit(Priority::Foreground, input, output).await.is_err());
        }
    }

    #[tokio::test]
    async fn only_a_foreground_turn_that_fits_can_interrupt() -> Result<()> {
        let s = TurnScheduler::default();
        let _bg = s.admit(Priority::Background, HOT_TOKENS - 3, 1).await?;
        let mut too_large = Box::pin(s.admit(Priority::Foreground, 1, 2));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(too_large.as_mut().poll(&mut cx).is_pending());
        let _fg = timeout(Duration::from_secs(1), s.admit(Priority::Foreground, 1, 1)).await??;
        drop(too_large);
        assert!(s.queue.lock().unwrap().waiting.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn one_foreground_request_can_interrupt_a_background_turn() -> Result<()> {
        let s = TurnScheduler::default();
        let bg = s.admit(Priority::Background, 100, 1).await?;
        let fg = timeout(Duration::from_secs(1), s.admit(Priority::Foreground, 1, 1)).await??;
        let mut next = Box::pin(s.admit(Priority::Foreground, 1, 1));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(fg);
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(bg);
        timeout(Duration::from_secs(1), next).await??;
        Ok(())
    }

    #[tokio::test]
    async fn queues_and_drops_cancelled_waiters() -> Result<()> {
        let s = TurnScheduler::default();
        let first = s.acquire(Priority::Normal).await;
        let mut slow = Box::pin(s.admit(Priority::Background, 200_000, 16384));
        let mut cancelled = Box::pin(s.admit(Priority::Foreground, 1, 1));
        let mut fast = Box::pin(s.admit(Priority::Foreground, 1, 1));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(slow.as_mut().poll(&mut cx).is_pending());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        assert!(fast.as_mut().poll(&mut cx).is_pending());
        drop(first);
        assert!(fast.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        let lane = timeout(Duration::from_secs(1), fast).await??;
        assert!(slow.as_mut().poll(&mut cx).is_pending());
        drop(lane);
        timeout(Duration::from_secs(1), slow).await??;
        Ok(())
    }
}

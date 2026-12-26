use crate::types::Priority;
use anyhow::{Context, Result};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

pub const HOT_TOKENS: u32 = 1_474_560;

#[derive(Default)]
struct Queue {
    next: u64,
    running: Option<(u64, Priority)>,
    suspended: Option<u64>,
    waiting: BinaryHeap<(i64, Reverse<u64>)>,
}
pub struct TurnScheduler {
    budget: Arc<Semaphore>,
    queue: Mutex<Queue>,
    changed: Notify,
    epoch: Instant,
}
impl Default for TurnScheduler {
    fn default() -> Self {
        Self {
            budget: Arc::new(Semaphore::new(HOT_TOKENS as usize)),
            queue: Mutex::default(),
            changed: Notify::new(),
            epoch: Instant::now(),
        }
    }
}

pub struct Lane<'a> {
    owner: &'a TurnScheduler,
    id: u64,
}

impl TurnScheduler {
    pub async fn admit(&self, private_tokens: u32, output: u32) -> Result<OwnedSemaphorePermit> {
        let n = private_tokens
            .checked_add(output)
            .filter(|n| *n <= HOT_TOKENS && output > 0)
            .context("invalid hot KV reservation")?;
        Ok(self.budget.clone().acquire_many_owned(n).await?)
    }

    pub async fn acquire(&self, priority: Priority) -> Lane<'_> {
        let id = {
            let mut q = self.queue.lock().unwrap();
            q.next += 1;
            let id = q.next;
            // Why: Instead of strict priority forever, age queued turns by one level per ten seconds to bound starvation.
            let score = priority.rank() * 10_000 - self.epoch.elapsed().as_millis() as i64;
            q.waiting.push((score, Reverse(id)));
            id
        };
        let lane = Lane { owner: self, id };
        loop {
            let notified = self.changed.notified();
            {
                let mut q = self.queue.lock().unwrap();
                let interrupt = matches!(q.running, Some((_, Priority::Background)))
                    && priority == Priority::Foreground;
                if (q.running.is_none() || interrupt)
                    && q.waiting.peek().is_some_and(|(_, next)| next.0 == id)
                {
                    q.waiting.pop();
                    q.suspended = q.running.map(|(id, _)| id);
                    q.running = Some((id, priority));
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
        if q.running.is_some_and(|(id, _)| id == self.id) {
            // Why: Instead of repeatedly suspending one turn, protect the resumed background request until it finishes.
            q.running = q.suspended.take().map(|id| (id, Priority::Normal));
        } else if q.suspended == Some(self.id) {
            q.suspended = None;
        } else {
            q.waiting.retain(|(_, id)| id.0 != self.id)
        }
        drop(q);
        self.owner.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, timeout};
    #[tokio::test]
    async fn one_foreground_request_can_interrupt_a_background_turn() {
        let s = TurnScheduler::default();
        let bg = s.acquire(Priority::Background).await;
        let fg = timeout(Duration::from_millis(50), s.acquire(Priority::Foreground))
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(5), s.acquire(Priority::Foreground))
                .await
                .is_err()
        );
        drop(fg);
        assert!(
            timeout(Duration::from_millis(5), s.acquire(Priority::Foreground))
                .await
                .is_err()
        );
        drop(bg);
        let bg = s.acquire(Priority::Background).await;
        let fg = s.acquire(Priority::Foreground).await;
        drop(bg);
        assert!(
            timeout(Duration::from_millis(5), s.acquire(Priority::Normal))
                .await
                .is_err()
        );
        drop(fg);
        timeout(Duration::from_millis(50), s.acquire(Priority::Normal))
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn queues_and_drops_cancelled_waiters() {
        let s = TurnScheduler::default();
        let budget = s.admit(HOT_TOKENS - 1, 1).await.unwrap();
        assert!(
            timeout(Duration::from_millis(5), s.admit(1, 1))
                .await
                .is_err()
        );
        assert!(s.admit(u32::MAX, 1).await.is_err());
        drop(budget);
        let _budget = s.admit(200_000, 16384).await.unwrap();
        let first = s.acquire(Priority::Normal).await;
        assert!(
            timeout(Duration::from_millis(5), s.acquire(Priority::Foreground))
                .await
                .is_err()
        );
        let slow = s.acquire(Priority::Background);
        let fast = s.acquire(Priority::Foreground);
        tokio::pin!(slow, fast);
        assert!(timeout(Duration::from_millis(5), &mut slow).await.is_err());
        assert!(timeout(Duration::from_millis(5), &mut fast).await.is_err());
        drop(first);
        let lane = timeout(Duration::from_secs(1), fast).await.unwrap();
        drop(lane);
        timeout(Duration::from_secs(1), slow).await.unwrap();
    }
}

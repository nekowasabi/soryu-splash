use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
enum Activity {
    IdleSince(Instant),
    Working(usize),
    Stopping,
}

pub(super) struct Idle(watch::Sender<Activity>);

pub(super) struct Turn(watch::Sender<Activity>);

impl Idle {
    pub(super) fn new() -> Self {
        Self(watch::channel(Activity::IdleSince(Instant::now())).0)
    }

    pub(super) fn begin(&self) -> Option<Turn> {
        self.0
            .send_if_modified(|state| {
                *state = match *state {
                    Activity::Stopping => return false,
                    Activity::IdleSince(_) => Activity::Working(1),
                    Activity::Working(n) => Activity::Working(n + 1),
                };
                true
            })
            .then(|| Turn(self.0.clone()))
    }

    pub(super) async fn wait(&self, timeout: Duration) {
        let mut changes = self.0.subscribe();
        loop {
            let current = *changes.borrow_and_update();
            if let Activity::IdleSince(since) = current {
                tokio::select! {
                    _ = changes.changed() => continue,
                    _ = sleep_until(since + timeout) => {}
                }
                // Why: Recheck under the admission lock so a turn arriving at the deadline wins or gets an explicit retry.
                if self.0.send_if_modified(|state| {
                    if matches!(*state, Activity::IdleSince(start) if start == since) {
                        *state = Activity::Stopping;
                        return true;
                    }
                    false
                }) {
                    return;
                }
            } else {
                changes.changed().await.expect("idle sender is live");
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.send_modify(|state| {
            *state = match *state {
                Activity::Working(1) => Activity::IdleSince(Instant::now()),
                Activity::Working(n) => Activity::Working(n - 1),
                _ => unreachable!("an admitted turn holds the server open"),
            };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::time::timeout;

    #[tokio::test]
    async fn idle_deadline_runs_from_the_last_turns_completion() {
        let idle = Arc::new(Idle::new());
        let timer = tokio::spawn({
            let idle = Arc::clone(&idle);
            async move { idle.wait(Duration::from_millis(20)).await }
        });
        tokio::task::yield_now().await;
        let first = idle.begin().unwrap();
        let queued = idle.begin().unwrap();
        drop(first);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!timer.is_finished());
        let since = Instant::now();
        drop(queued);
        timeout(Duration::from_secs(5), timer)
            .await
            .unwrap()
            .unwrap();
        assert!(since.elapsed() >= Duration::from_millis(20));
        assert!(idle.begin().is_none());
    }
}

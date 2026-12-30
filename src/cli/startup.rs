use anyhow::{Result, ensure};
use std::{
    fs,
    io::{self, BufRead, BufReader, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const STARTUP_LIMIT: Duration = Duration::from_secs(270);
const GPU_WAIT_LIMIT: Duration = Duration::from_secs(2400);

// Why: A follower may spend most of its budget behind the first launcher before it gets a turn.
pub(super) fn total_deadline(start: Instant) -> Instant {
    start + GPU_WAIT_LIMIT + STARTUP_LIMIT
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Timeout {
    Queue,
    Gpu,
    Startup,
}

impl std::fmt::Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Queue => "先行起動の待機が時間切れです",
            Self::Gpu => "GPU の待機が時間切れです",
            Self::Startup => "サーバーの起動が時間切れです",
        })
    }
}

impl std::error::Error for Timeout {}

impl Timeout {
    pub(super) fn record(self, path: &Path, attempt: uuid::Uuid, elapsed: Duration) -> Result<()> {
        let reason = match self {
            Self::Queue => "launcher_queue_timeout",
            Self::Gpu => "contention_timeout",
            Self::Startup => "startup_timeout",
        };
        let event = serde_json::json!({
            "gpu": "startup_failed", "owner": "soryu", "reason": reason,
            "attempt": attempt.to_string(), "pid": std::process::id(), "wait_sec": elapsed.as_secs_f64(),
            "timestamp_unix_ms": SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        });
        let mut bytes = serde_json::to_vec(&event)?;
        bytes.push(b'\n');
        fs::File::options()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?
            .write_all(&bytes)?;
        Ok(())
    }
}

pub(super) async fn before_deadline<T>(
    end: Instant,
    reason: Timeout,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    ensure!(Instant::now() < end, reason);
    tokio::time::timeout_at(end.into(), future)
        .await
        .map_err(|_| reason)?
}

pub(super) struct StartupLog {
    reader: BufReader<fs::File>,
    partial: Vec<u8>,
    deadline: Instant,
    waiting: Option<Instant>,
    wait_limit: Duration,
    python_timeout: Option<uuid::Uuid>,
}

impl StartupLog {
    pub(super) fn follow(path: &Path, start: Instant, launch: Instant) -> Result<Self> {
        let mut file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.seek(SeekFrom::End(0))?;
        Ok(Self {
            reader: BufReader::new(file),
            partial: Vec::new(),
            deadline: (launch + STARTUP_LIMIT).min(total_deadline(start)),
            wait_limit: GPU_WAIT_LIMIT.saturating_sub(launch.duration_since(start)),
            waiting: None,
            python_timeout: None,
        })
    }

    pub(super) fn phase(&self) -> Timeout {
        if self.waiting.is_some() {
            Timeout::Gpu
        } else {
            Timeout::Startup
        }
    }

    pub(super) fn already_reported(&mut self, attempt: uuid::Uuid) -> Result<bool> {
        self.read_updates(Instant::now())?;
        Ok(self.python_timeout == Some(attempt))
    }

    fn read_updates(&mut self, now: Instant) -> Result<()> {
        while !self.reader.fill_buf()?.is_empty() {
            let mut bytes = std::mem::take(&mut self.partial);
            let n = io::Read::take(&mut self.reader, 8192).read_until(b'\n', &mut bytes)?;
            if bytes.last() != Some(&b'\n') {
                bytes.truncate(512);
                self.partial = bytes;
                if n < 8192 {
                    break;
                }
                continue;
            }
            match bytes.trim_ascii() {
                b"soryu: gpu-wait" if self.waiting.is_none() => self.waiting = Some(now),
                b"soryu: gpu-acquired" => {
                    if let Some(start) = self.waiting.take() {
                        let elapsed = now.duration_since(start).min(self.wait_limit);
                        self.deadline += elapsed;
                        self.wait_limit -= elapsed;
                    }
                }
                line if self.waiting.is_some() && line.starts_with(b"Waiting for GPU (") => {
                    eprintln!("{}", super::one_line(&String::from_utf8_lossy(line)));
                }
                line if line.starts_with(b"{") => {
                    if let Ok(event) = serde_json::from_slice::<serde_json::Value>(line)
                        && event["gpu"] == "acquire_failed"
                        && event["reason"] == "contention_timeout"
                    {
                        self.python_timeout =
                            event["attempt"].as_str().and_then(|id| id.parse().ok());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn poll(&mut self, now: Instant) -> Result<Instant> {
        self.read_updates(now)?;
        if let Some(start) = self.waiting {
            ensure!(now.duration_since(start) <= self.wait_limit, Timeout::Gpu);
            Ok(start + self.wait_limit)
        } else {
            ensure!(now < self.deadline, Timeout::Startup);
            Ok(self.deadline)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn only_the_current_gpu_wait_is_excluded() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        writeln!(file, "soryu: gpu-wait")?;
        let start = Instant::now();
        let mut log = StartupLog::follow(file.path(), start, start)?;
        write!(file, "soryu: gpu-")?;
        log.poll(start)?;
        writeln!(file, "wait")?;
        log.poll(start + Duration::from_secs(10))?;
        log.poll(start + GPU_WAIT_LIMIT)?;
        assert!(
            log.poll(start + GPU_WAIT_LIMIT + Duration::from_secs(11))
                .is_err()
        );
        writeln!(file, "soryu: gpu-acquired")?;
        log.poll(start + GPU_WAIT_LIMIT)?;
        assert!(
            log.poll(start + GPU_WAIT_LIMIT + STARTUP_LIMIT - Duration::from_secs(10))
                .is_err()
        );
        Ok(())
    }
    #[tokio::test]
    async fn queues_share_one_deadline_with_the_next_launcher() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        let held = fs::File::open(file.path())?;
        held.lock()?;
        let end = Instant::now() + Duration::from_millis(20);
        assert!(
            before_deadline(
                end,
                Timeout::Queue,
                super::super::lock_or_signal(file.as_file())
            )
            .await
            .is_err()
        );

        let start = Instant::now();
        let launch = start + Duration::from_secs(2399);
        let mut log = StartupLog::follow(file.path(), start, launch)?;
        writeln!(file, "soryu: gpu-wait")?;
        assert_eq!(log.poll(launch)?, launch + Duration::from_secs(1));
        assert!(log.poll(launch + Duration::from_secs(2)).is_err());
        Ok(())
    }
    #[test]
    fn deadlines_remain_distinguishable_when_a_child_reports_its_own_failure() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        let start = Instant::now();
        let attempt = uuid::Uuid::new_v4();
        let mut log = StartupLog::follow(file.path(), start, start)?;
        for (kind, reason) in [
            (Timeout::Queue, "launcher_queue_timeout"),
            (Timeout::Gpu, "contention_timeout"),
            (Timeout::Startup, "startup_timeout"),
        ] {
            kind.record(file.path(), attempt, Duration::from_secs(1))?;
            let contents = fs::read_to_string(file.path())?;
            let event: serde_json::Value = serde_json::from_str(contents.lines().last().unwrap())?;
            assert_eq!(event["reason"], reason);
            assert_eq!(event["attempt"], attempt.to_string());
            assert!(event["timestamp_unix_ms"].as_u64().unwrap() > 0);
            assert!(!log.already_reported(attempt)?);
        }
        file.as_file_mut().seek(SeekFrom::End(0))?;
        writeln!(
            file,
            r#"{{"gpu":"acquire_failed","reason":"contention_timeout","attempt":"{attempt}"}}"#
        )?;
        assert!(log.already_reported(attempt)?);
        assert!(!log.already_reported(uuid::Uuid::new_v4())?);
        Ok(())
    }
}

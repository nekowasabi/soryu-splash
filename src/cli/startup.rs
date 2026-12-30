use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{self, BufRead, BufReader, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant},
};

const STARTUP_LIMIT: Duration = Duration::from_secs(270);
const GPU_WAIT_LIMIT: Duration = Duration::from_secs(2400);

// Why: A follower may spend most of its budget behind the first launcher before it gets a turn.
pub(super) fn total_deadline(start: Instant) -> Instant {
    start + GPU_WAIT_LIMIT + STARTUP_LIMIT
}

pub(super) async fn before_deadline<T>(
    end: Instant,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    ensure!(Instant::now() < end, "サーバーの起動が時間切れです");
    tokio::time::timeout_at(end.into(), future)
        .await
        .context("サーバーの起動が時間切れです")?
}

pub(super) struct StartupLog {
    reader: BufReader<fs::File>,
    partial: Vec<u8>,
    deadline: Instant,
    waiting: Option<Instant>,
    wait_limit: Duration,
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
        })
    }

    pub(super) fn poll(&mut self, now: Instant) -> Result<Instant> {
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
                _ => {}
            }
        }
        if let Some(start) = self.waiting {
            ensure!(
                now.duration_since(start) <= self.wait_limit,
                "GPU の待機が時間切れです"
            );
            Ok(start + self.wait_limit)
        } else {
            ensure!(now < self.deadline, "サーバーの起動が時間切れです");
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
            before_deadline(end, super::super::lock_or_signal(file.as_file()))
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
}

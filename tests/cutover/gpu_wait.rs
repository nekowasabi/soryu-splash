use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_terminal_resumes_same_session_after_daemon_exit() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("one\r", |screen| {
        screen.matches("soryu>").count() >= 2 && screen.ends_with("soryu>")
    })?;
    f.stop();
    terminal.send("two\r", |screen| {
        screen.matches("soryu>").count() >= 3 && screen.ends_with("soryu>")
    })?;
    terminal.send("/exit", |s| s.ends_with("/exit"))?;
    let output = terminal.finish().await?;
    let stopped = f.client(&["stop"]).await?;
    assert!(output.status.success() && stopped.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)?
            .lines()
            .collect::<Vec<_>>(),
        ["history 2", "history 4"]
    );
    Ok(())
}

#[tokio::test]
async fn waiting_cli_reports_holder_and_cancels_before_start() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let f = Fixture::new()?;
    let bin = f._tmp.path().join("bin");
    fs::create_dir(&bin)?;
    let launcher = bin.join("uv");
    fs::write(
        &launcher,
        r#"#!/bin/sh
case " $* " in *" --resident "*) ;; *) exit 81 ;; esac
printf '%s\n' 'soryu: gpu-wait' 'Waiting for GPU (other Splash PIDs active: [12345])...'
exec sleep 60
"#,
    )?;
    fs::set_permissions(launcher, fs::Permissions::from_mode(0o700))?;
    let mut cmd = tokio::process::Command::from(f.command());
    let mut child = cmd
        .env_remove("SORYU_SPLASH_SOCKET")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .args(["-p", "hello"])
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    timeout(Duration::from_secs(5), async {
        while let Some(line) = lines.next_line().await? {
            if line.contains("12345") {
                return Ok(());
            }
        }
        anyhow::bail!("GPU holder not shown")
    })
    .await??;
    unsafe {
        libc::kill(child.id().unwrap() as i32, libc::SIGINT);
    }
    let status = timeout(Duration::from_secs(5), child.wait()).await??;
    assert_eq!(status.code(), Some(130));
    assert!(!f.socket.exists());
    assert!(
        fs::File::open(f.state.join("server.log"))?
            .try_lock()
            .is_ok()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unaccepted_message_retries_but_a_lost_reply_does_not() -> Result<()> {
    use std::io::Write;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for idle in [true, false] {
        let mut f = Fixture::new()?;
        f.upstream()?;
        f.start().await?;
        let mut terminal = Terminal::start(&f, true, &[])?;
        f.stop();
        let listener = UnixListener::bind(&f.socket)?;
        let path = f.socket.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.ends_with(b"}") {
                let n = stream.read(&mut buffer).await?;
                anyhow::ensure!(n > 0, "request ended before its body");
                request.extend_from_slice(&buffer[..n]);
            }
            assert!(String::from_utf8_lossy(&request).contains("one attempt"));
            drop(listener);
            fs::remove_file(path)?;
            if idle {
                stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nx-soryu-idle-shutdown: 1\r\nContent-Length: 0\r\n\r\n").await?;
            }
            Ok::<(), anyhow::Error>(())
        });
        terminal.port.write_all(b"one attempt\r")?;
        if idle {
            terminal.send("", |screen| {
                screen.matches("soryu>").count() >= 2 && screen.ends_with("soryu>")
            })?;
            terminal.send("/exit", |s| s.ends_with("/exit"))?;
            let output = terminal.finish().await?;
            assert!(f.client(&["stop"]).await?.status.success());
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout)?.trim(), "history 2");
        } else {
            let (output, _) = terminal.drain_screen().await?;
            assert!(!output.status.success());
            assert!(
                !f.socket.exists(),
                "a possibly delivered message was replayed"
            );
        }
        timeout(Duration::from_secs(5), server)
            .await
            .context("did not read request")???;
    }
    Ok(())
}

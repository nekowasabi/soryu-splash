use anyhow::{Context, Result};
use axum::{Json, Router, routing::post};
use base64::Engine;
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::{Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};
use tokio_stream::{StreamExt, wrappers::UnboundedReceiverStream};
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_soryu");

struct Fixture {
    _tmp: tempfile::TempDir,
    work: PathBuf,
    state: PathBuf,
    socket: PathBuf,
    splash: PathBuf,
    server: Option<Child>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
    }
}
impl Fixture {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let work = root.join("repo");
        fs::create_dir(&work)?;
        Ok(Self {
            _tmp: tmp,
            work,
            state: root.join("state"),
            socket: root.join("api"),
            splash: root.join("splash"),
            server: None,
        })
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.work)
            .env("HOME", self._tmp.path())
            .env("SORYU_HOME", &self.state)
            .env("SORYU_SOCKET", &self.socket)
            .env("SORYU_SPLASH_SOCKET", &self.splash)
            .env("SORYU_TOKEN", "s".repeat(40))
            .env_remove("SORYU_PRE_TOOL_USE")
            .env_remove("SORYU_SEARCH_ON_STALL")
            .stdin(Stdio::null());
        cmd
    }
    fn stop(&mut self) {
        if let Some(mut server) = self.server.take() {
            unsafe {
                libc::kill(server.id() as i32, libc::SIGTERM);
            }
            let _ = server.wait();
        }
    }
    async fn start(&mut self) -> Result<()> {
        self.start_with_search(false).await
    }
    async fn start_with_search(&mut self, search: bool) -> Result<()> {
        let mut cmd = self.command();
        if search {
            cmd.env("SORYU_SEARCH_ON_STALL", "1");
        }
        let hook = self._tmp.path().join("hook.sh");
        if hook.is_file() {
            cmd.env("SORYU_PRE_TOOL_USE", hook);
        }
        self.server = Some(cmd.arg("serve").spawn()?);
        timeout(Duration::from_secs(10), async {
            while !self.socket.exists() {
                sleep(Duration::from_millis(10)).await
            }
        })
        .await?;
        Ok(())
    }
    async fn client(&self, args: &[&str]) -> Result<Output> {
        let mut cmd = tokio::process::Command::from(self.command());
        Ok(timeout(
            Duration::from_secs(20),
            cmd.args(args).kill_on_drop(true).output(),
        )
        .await??)
    }
    async fn bash(&self, command: &str) -> Result<i64> {
        let output = self
            .client(&["--mode", "json", "-p", &format!("run bash: {command}")])
            .await?;
        let events = String::from_utf8(output.stdout)?;
        for line in events.lines() {
            let event: Value = serde_json::from_str(line)?;
            if event["type"] == "tool_end" {
                return event["data"]["code"].as_i64().context("missing exit code");
            }
        }
        anyhow::bail!(
            "no tool result: {events} {}",
            String::from_utf8_lossy(&output.stderr)
        )
    }
    fn upstream(&self) -> Result<()> {
        let listener = UnixListener::bind(&self.splash)?;
        let gate = self._tmp.path().to_path_buf();
        let app=Router::new()
        // Why: Replying before reading the body closes the socket mid-write and fails the client with EPIPE.
        .route("/v1/chat/completions/count_tokens",post(move |_: axum::body::Bytes| {
            let gate = gate.clone();
            async move {
                if fs::rename(gate.join("hold-count"), gate.join("count-started")).is_ok() {
                    while !gate.join("release-count").exists() { sleep(Duration::from_millis(10)).await; }
                }
                Json(json!({"input_tokens":100}))
            }
        }))
        .route("/v1/chat/completions",post(|Json(body):Json<Value>| async move{
            let last=body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
            if last.contains("fail deliberately"){return "data: {\"error\":{\"message\":\"failed\"}}\n\ndata: [DONE]\n\n".to_owned()}
            if last.contains("cancellable"){sleep(Duration::from_secs(10)).await;}
            if last.trim()=="length"{
                let chunk=json!({"choices":[{"delta":{"content":"partial"}}]});
                let finish=json!({"choices":[{"delta":{},"finish_reason":"length"}],"timings":{"prompt_ms":1,"predicted_ms":5}});
                let usage=json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":5}});
                return format!("data: {chunk}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
            }
            let attempts=body["messages"].as_array().unwrap();
            let repeat=attempts.iter().any(|m|m["content"].as_str().unwrap().contains("force replay"));
            let reset=attempts.iter().any(|m|m["content"].as_str().unwrap().contains("force reset"))
                && !attempts.iter().any(|m|m["content"].as_str().unwrap().contains("Recent tool results"));
            if reset || (repeat && attempts.len()<=3) || attempts.iter().any(|m|m["content"].as_str().unwrap().contains("repeat forever")){
                let chunk=json!({"choices":[{"delta":{"content":"line\n".repeat(120)}}]});
                return format!("data: {chunk}\n\ndata: [DONE]\n\n");
            }
            if repeat && attempts.len()==4{
                assert_ne!(attempts[2]["content"],attempts[3]["content"]);
                assert_eq!(body["repetition_penalty"],1.08);
            }
            let always_empty=attempts.iter().any(|m|m["content"].as_str().unwrap().contains("always empty"));
            let text=if always_empty || last.contains("empty once"){String::new()}else if last.contains("answer.py"){
                json!({"answer.py":"def score(x): return x*x+2*x-3","README.md":"score(0) = -3"}).to_string()
            }else if last.trim()=="show previous message"{
                attempts[attempts.len()-2]["content"].as_str().unwrap().to_owned()
            }else if last.trim()=="show print settings"{
                json!([body["priority"],body["reasoning_effort"]]).to_string()
            }else if last.trim_end().ends_with("show sampling"){
                let mut map=serde_json::Map::new();
                if let Some(v)=body.get("temperature"){map.insert("temperature".into(),v.clone());}
                if let Some(v)=body.get("top_p"){map.insert("top_p".into(),v.clone());}
                if let Some(v)=body.get("top_k"){map.insert("top_k".into(),v.clone());}
                serde_json::Value::Object(map).to_string()
            }else if last.ends_with("show input"){last.to_owned()}
            else{format!("history {}",body["messages"].as_array().unwrap().len())};
            let one_shot=last.split_once("once bash: ").map(|(_,cmd)|cmd);
            let command=one_shot.or_else(||last.split_once("run bash: ").map(|(_,cmd)|cmd))
                .or_else(||last.contains("require approval").then_some("touch unexpected && test -f unexpected"));
            let tool=command.is_some();
            let delta=if let Some(command)=command{
                json!({"tool_calls":[{"index":0,"id":"t","type":"function","function":{"name":"bash","arguments":json!({"command":command,"verify":true,"one_shot":one_shot.is_some() || last.contains("require approval")}).to_string()}}]})
            }else{json!({"content":text})};
            let chunk=json!({"choices":[{"delta":delta}]});
            let finish=json!({"choices":[{"delta":{},"finish_reason":if tool{"tool_calls"}else{"stop"}}],"timings":{"prompt_ms":1,"predicted_ms":5}});
            let usage=json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":5}});
            format!("data: {chunk}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
        }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(())
    }
    fn upstream_reasoning(&self) -> Result<()> {
        let listener = UnixListener::bind(&self.splash)?;
        let gate = self._tmp.path().to_path_buf();
        let app = Router::new()
            // Why: Replying before reading the body closes the socket mid-write and fails the client with EPIPE.
            .route(
                "/v1/chat/completions/count_tokens",
                post(|_: axum::body::Bytes| async { Json(json!({"input_tokens":100})) }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(_body): Json<Value>| async move {
                    let gate = gate.clone();
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                    tokio::spawn(async move {
                        let _ = tx.send(
                            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"first\"}}]}\n\n".to_owned(),
                        );
                        while !gate.join("release-reasoning").exists() {
                            sleep(Duration::from_millis(10)).await;
                        }
                        let _ = tx.send(
                            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"second\"}}]}\n\n".to_owned(),
                        );
                        let _ = tx.send(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n".to_owned(),
                        );
                        let _ = tx.send(
                            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"timings\":{\"prompt_ms\":1,\"predicted_ms\":5}}\n\n".to_owned(),
                        );
                        let _ = tx.send(
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5}}\n\n".to_owned(),
                        );
                        let _ = tx.send("data: [DONE]\n\n".to_owned());
                    });
                    axum::body::Body::from_stream(
                        UnboundedReceiverStream::new(rx)
                            .map(|line| Ok::<_, std::io::Error>(Bytes::from(line))),
                    )
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(())
    }
}

struct Terminal {
    port: fs::File,
    screen: vt100::Parser,
    child: tokio::process::Child,
}

impl Terminal {
    fn start(f: &Fixture, utf8: bool, args: &[&str]) -> Result<Self> {
        Self::start_at(f, utf8, &f.work, args)
    }

    fn start_at(f: &Fixture, utf8: bool, work: &Path, args: &[&str]) -> Result<Self> {
        let mut terminal = Self::start_raw(f, utf8, work, args)?;
        terminal.send("", |text| text.ends_with("soryu>"))?;
        Ok(terminal)
    }

    fn start_raw(f: &Fixture, utf8: bool, work: &Path, args: &[&str]) -> Result<Self> {
        use nix::{
            pty::{Winsize, openpty},
            sys::termios::{InputFlags, SetArg, tcgetattr, tcsetattr},
        };
        use std::os::unix::io::AsRawFd;
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let tty = openpty(&size, None)?;
        let mut mode = tcgetattr(&tty.slave)?;
        mode.input_flags.set(InputFlags::IUTF8, utf8);
        tcsetattr(&tty.slave, SetArg::TCSANOW, &mode)?;
        let slave_fd = tty.slave.as_raw_fd();
        let mut child_cmd = tokio::process::Command::from(f.command());
        child_cmd.current_dir(work);
        child_cmd
            .args(args)
            .env("TERM", "xterm-256color")
            .stdin(tty.slave.try_clone()?)
            .stderr(tty.slave)
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        // Why: rustyline 19 draws on /dev/tty, so the child needs this pty as its controlling terminal.
        unsafe {
            child_cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = child_cmd.spawn()?;
        Ok(Self {
            port: tty.master.into(),
            screen: vt100::Parser::default(),
            child,
        })
    }

    fn screen_text(&self) -> String {
        self.screen.screen().contents()
    }

    async fn drain_screen(self) -> Result<(Output, String)> {
        use std::io::Read;
        let Terminal {
            mut port,
            mut screen,
            child,
            ..
        } = self;
        let drain = tokio::task::spawn_blocking(move || {
            let mut collected = Vec::new();
            let mut buf = [0; 1024];
            loop {
                match port.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => collected.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            collected
        });
        let output = timeout(Duration::from_secs(5), child.wait_with_output()).await??;
        let collected = drain.await?;
        screen.process(&collected);
        Ok((output, screen.screen().contents()))
    }

    fn send(&mut self, keys: &str, ready: impl Fn(&str) -> bool) -> Result<String> {
        use nix::poll::{PollFd, PollFlags, poll};
        use std::{
            io::{Read, Write},
            os::fd::AsFd,
            time::Instant,
        };
        self.port.write_all(keys.as_bytes())?;
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let mut fds = [PollFd::new(self.port.as_fd(), PollFlags::POLLIN)];
            let left = end.saturating_duration_since(Instant::now()).as_millis() as u16;
            let screen = self.screen.screen().contents();
            anyhow::ensure!(left > 0, "terminal timed out: {screen}");
            match poll(&mut fds, left) {
                Err(nix::errno::Errno::EINTR) => continue,
                result => anyhow::ensure!(result? > 0, "terminal timed out: {screen}"),
            }
            let mut buf = [0; 1024];
            let n = match self.port.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            anyhow::ensure!(n > 0, "terminal closed: {screen}");
            self.screen.process(&buf[..n]);
            let text = self.screen.screen().contents();
            if ready(text.trim_end()) {
                return Ok(text);
            }
        }
    }

    async fn finish(mut self) -> Result<Output> {
        use std::io::{Read, Write};
        self.port.write_all(b"\r")?;
        let Terminal {
            mut port, child, ..
        } = self;
        // Why: A session leader on macOS waits for unread output to be read before exiting,
        // so drain the master while waiting, and join the drain before returning.
        let drain = tokio::task::spawn_blocking(move || {
            let mut buf = [0; 1024];
            loop {
                match port.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        let output = timeout(Duration::from_secs(5), child.wait_with_output()).await??;
        let _ = drain.await;
        Ok(output)
    }
}

#[tokio::test]
async fn interactive_backspace_erases_japanese_on_screen_and_in_input() -> Result<()> {
    let mut f = Fixture::new()?;
    f.start().await?;
    for utf8 in [true, false] {
        let mut terminal = Terminal::start(&f, utf8, &[])?;
        let screen = terminal.send("/exiあ\x7fか\u{3099}\x7ft", |text| text.ends_with('t'))?;
        assert_eq!(screen.lines().last(), Some("soryu> /exit"));
        let out = terminal.finish().await?;
        assert!(out.status.success() && out.stdout.is_empty());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_summary_separates_failed_checks_from_verified_results() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    let bad = terminal.send("run bash: false | tail -1\r", |screen| {
        screen.contains("未完了") && screen.ends_with("soryu>")
    })?;
    assert!(bad.contains("失敗1回"));
    assert!(!bad.contains("検証成功"));
    terminal.send("run bash: test 7 -eq 7\r", |screen| {
        screen.contains("検証成功") && screen.ends_with("soryu>")
    })?;
    let repeated = terminal.send("\x1b[A\r", |screen| {
        screen.matches("test 7 -eq 7").count() == 2 && screen.ends_with("soryu>")
    })?;
    assert_eq!(repeated.matches("検証成功").count(), 2, "{repeated}");
    terminal.send("/exit", |s| s.ends_with("/exit"))?;
    let out = terminal.finish().await?;
    let stdout = String::from_utf8(out.stdout)?;
    assert!(out.status.success());
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("【未検証】history "), "{stdout}");
    assert!(lines[1].starts_with("history "), "{stdout}");
    assert!(lines[2].starts_with("history "), "{stdout}");
    assert!(!stdout.contains('\x1b'));
    Ok(())
}

#[tokio::test]
async fn json_unverified_answer_keeps_partial_status_and_prefix() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let result = f
        .client(&["--mode", "json", "-p", "run bash: false | tail -1"])
        .await?;
    assert_eq!(
        result.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout)?;
    let last: Value = serde_json::from_str(stdout.lines().last().context("no result")?)?;
    assert_eq!(last["type"], "result");
    assert_eq!(last["data"]["status"], "partial");
    let text = last["data"]["text"].as_str().context("missing text")?;
    assert!(text.starts_with("【未検証】"), "{stdout}");
    assert!(text.contains("history "), "{stdout}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_inference_failure_does_not_close_the_session() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("fail deliberately\r", |s| {
        s.contains("failed") && s.ends_with("soryu>")
    })?;
    terminal.send("続けて\r", |s| {
        s.contains("続けて") && s.ends_with("soryu>")
    })?;
    terminal.send("/exit", |s| s.ends_with("/exit"))?;
    let out = terminal.finish().await?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout)?.trim(), "history 3");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_history_and_cancel_keep_the_prompt_usable() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("最初の依頼\r", |s| {
        s.matches("soryu>").count() >= 2 && s.ends_with("soryu>")
    })?;
    terminal.send("\x1b[A", |s| s.ends_with("soryu> 最初の依頼"))?;
    terminal.send("\x15cancellable\r", |s| s.contains("処理中"))?;
    assert_eq!(
        unsafe { libc::kill(terminal.child.id().unwrap() as i32, libc::SIGINT) },
        0
    );
    terminal.send("", |s| s.contains("中断しました") && s.ends_with("soryu>"))?;
    terminal.send("show previous message\r", |s| {
        s.contains("show previous message") && s.ends_with("soryu>")
    })?;
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    let out = terminal.finish().await?;
    let stdout = String::from_utf8(out.stdout)?;
    assert!(out.status.success());
    assert_eq!(stdout.lines().next(), Some("history 2"));
    assert!(
        stdout.lines().nth(1).unwrap().contains("was interrupted"),
        "{stdout}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_priority_honors_explicit_choice_and_survives_resume() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let priority = |out: Output| -> Result<Value> {
        let events = String::from_utf8(out.stdout)?;
        let event: Value = serde_json::from_str(events.lines().next().context("missing session")?)?;
        Ok(event["data"]["priority"].clone())
    };
    let batch = f.client(&["--mode", "json", "-p", "hello"]).await?;
    assert_eq!(priority(batch)?, "normal");
    for (args, want) in [
        (&[][..], "foreground"),
        (&["--priority", "normal"][..], "normal"),
    ] {
        let mut terminal = Terminal::start(&f, true, args)?;
        let screen = terminal.send("/exit", |s| s.ends_with("/exit"))?;
        let id = screen
            .lines()
            .find_map(|line| line.strip_prefix("soryu --resume "))
            .context("missing ID")?
            .trim();
        Uuid::parse_str(id).context("invalid session ID")?;
        assert!(terminal.finish().await?.status.success());
        let out = f
            .client(&["--resume", id, "--mode", "json", "-p", "hello"])
            .await?;
        assert_eq!(priority(out)?, want);
    }
    Ok(())
}

fn find_history_file(state: &Path) -> Result<PathBuf> {
    let mut stack = vec![state.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.file_name() == Some(std::ffi::OsStr::new("input_history")) {
                return Ok(path);
            }
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    anyhow::bail!("input_history not found under {}", state.display())
}

async fn input_api(f: &Fixture, id: &str) -> Result<Value> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let workdir = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(f.work.as_os_str().as_encoded_bytes());
    let mut stream = tokio::net::UnixStream::connect(&f.socket).await?;
    stream
        .write_all(
            format!(
                "GET /v1/sessions/{id}/input HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nx-soryu-workdir: {workdir}\r\nConnection: close\r\n\r\n",
                "s".repeat(40)
            )
            .as_bytes(),
        )
        .await?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    let text = String::from_utf8(buf)?;
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .context("missing response body")?;
    Ok(serde_json::from_str(body)?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_history_survives_daemon_restart() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("最初の依頼\r", |s| {
        s.matches("soryu>").count() >= 2 && s.ends_with("soryu>")
    })?;
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    assert!(terminal.finish().await?.status.success());
    f.stop();
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("\x1b[A", |s| s.ends_with("soryu> 最初の依頼"))?;
    terminal.send("\x15", |s| s.ends_with("soryu>"))?;
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    assert!(terminal.finish().await?.status.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_history_is_scoped_to_the_project() -> Result<()> {
    let mut f = Fixture::new()?;
    let second = f.work.with_file_name("second");
    fs::create_dir(&second)?;
    fs::create_dir_all(&f.state)?;
    fs::set_permissions(&f.state, fs::Permissions::from_mode(0o700))?;
    fs::write(
        f.state.join("projects.json"),
        serde_json::to_vec(&[&f.work, &second])?,
    )?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("最初の依頼\r", |s| {
        s.matches("soryu>").count() >= 2 && s.ends_with("soryu>")
    })?;
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    assert!(terminal.finish().await?.status.success());
    let mut terminal = Terminal::start_at(&f, true, &second, &[])?;
    let screen = terminal.send("\x1b[Ax", |s| s.ends_with("soryu> x"))?;
    assert!(!screen.contains("最初の依頼"), "{screen}");
    terminal.send("\x15", |s| s.ends_with("soryu>"))?;
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    assert!(terminal.finish().await?.status.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_history_keeps_only_sent_lines_with_private_permissions() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    terminal.send("  空白の行\r", |s| {
        s.matches("soryu>").count() >= 2 && s.ends_with("soryu>")
    })?;
    terminal.send("通常の行\r", |s| {
        s.matches("soryu>").count() >= 3 && s.ends_with("soryu>")
    })?;
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    assert!(terminal.finish().await?.status.success());
    let path = find_history_file(&f.state)?;
    let text = fs::read_to_string(&path)?;
    assert!(text.contains("通常の行"), "{text}");
    assert!(!text.contains("空白の行"), "{text}");
    assert!(!text.contains("/exit"), "{text}");
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_skills_prefer_project_over_global_and_include_manual() -> Result<()> {
    let mut f = Fixture::new()?;
    let global = f._tmp.path().join(".agents/skills/shared");
    let project = f.work.join(".agents/skills/shared");
    let manual = f.work.join(".agents/skills/hidden");
    for (path, desc, manual_flag) in [
        (global, "global version", false),
        (project, "project version", false),
        (manual, "manual version", true),
    ] {
        fs::create_dir_all(&path)?;
        fs::write(
            path.join("SKILL.md"),
            format!(
                "---\nname: {}\ndescription: {desc}\ndisable-model-invocation: {manual_flag}\n---\nbody",
                path.file_name().unwrap().to_string_lossy()
            ),
        )?;
    }
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    let screen = terminal.screen_text();
    let id = screen
        .lines()
        .find_map(|line| line.strip_prefix("soryu --resume "))
        .context("missing ID")?
        .trim();
    let input = input_api(&f, id).await?;
    let skills = input["skills"].as_array().context("missing skills")?;
    let shared = skills
        .iter()
        .find(|skill| skill["name"] == "shared")
        .context("missing shared skill")?;
    assert_eq!(shared["description"], "project version");
    assert!(skills.iter().any(|skill| skill["name"] == "hidden"));
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    assert!(terminal.finish().await?.status.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_skill_is_skipped_and_the_dialogue_continues() -> Result<()> {
    let mut f = Fixture::new()?;
    let bad = f.work.join(".agents/skills/bad");
    fs::create_dir_all(&bad)?;
    fs::write(bad.join("SKILL.md"), "no frontmatter")?;
    f.upstream()?;
    f.start().await?;
    let mut terminal = Terminal::start(&f, true, &[])?;
    let screen = terminal.screen_text();
    assert_eq!(
        screen.matches("入力履歴の取得に失敗しました").count(),
        0,
        "{screen}"
    );
    let first = terminal.send("通常の行\r", |s| {
        s.matches("soryu>").count() >= 2 && s.ends_with("soryu>")
    })?;
    assert_eq!(
        first.matches("入力履歴の取得に失敗しました").count(),
        0,
        "{first}"
    );
    let second = terminal.send("通常の行2\r", |s| {
        s.matches("soryu>").count() >= 3 && s.ends_with("soryu>")
    })?;
    assert_eq!(
        second.matches("入力履歴の取得に失敗しました").count(),
        0,
        "{second}"
    );
    terminal.send("/exit", |s| s.ends_with("soryu> /exit"))?;
    let out = terminal.finish().await?;
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("history"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_mode_does_not_show_progress_on_terminal() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let terminal = Terminal::start_raw(&f, true, &f.work, &["-p", "hello"])?;
    let (output, screen) = terminal.drain_screen().await?;
    assert!(output.status.success());
    assert!(!screen.contains("送信中"), "{screen}");
    Ok(())
}

#[test]
fn internal_failures_never_succeed() -> Result<()> {
    let f = Fixture::new()?;
    for args in [
        &["-p", "task"][..],
        &["code-0"],
        &["--resume", "../invalid"],
        &["exec-tool"],
    ] {
        let out = f.command().env_remove("SORYU_BOXED").args(args).output()?;
        assert_eq!(out.status.code(), Some(1));
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_clients_start_and_reuse_one_daemon() -> Result<()> {
    let f = Fixture::new()?;
    f.upstream()?;
    for args in [&["--help"][..], &["--version"], &["stop"]] {
        assert!(f.client(args).await?.status.success());
        assert!(!f.socket.exists());
    }
    let id = Uuid::new_v4().to_string();
    let first = ["--session-id", &id, "-p", "hello"];
    let (one, two) = tokio::join!(f.client(&first), f.client(&["-p", "other"]));
    let one = one?;
    let two = two?;
    let mut denied = tokio::process::Command::from(f.command());
    let rejected = denied
        .env("SORYU_TOKEN", "x".repeat(40))
        .arg("stop")
        .output()
        .await?;
    let resumed = f.client(&["--resume", &id, "-p", "more"]).await?;
    let stopped = f.client(&["stop"]).await?;
    for output in [one, two, stopped] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(rejected.status.code(), Some(1));
    assert_eq!(String::from_utf8(resumed.stdout)?.trim(), "history 4");
    assert!(!f.socket.exists());
    assert!(f.splash.exists());
    Ok(())
}

#[tokio::test]
async fn code_one_resume_and_failure_exits() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let result = f
        .client(&["code-1", "--engine", "pi", "--port", "54001"])
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let data: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(data["status"], "verified");
    assert!(f.work.join(".audit/code-1/state.json").is_file());
    let id = Uuid::new_v4().to_string();
    let first = f
        .client(&["--session-id", &id, "--mode", "json", "-p", "hello"])
        .await?;
    assert!(first.status.success());
    let inputs = String::from_utf8(first.stdout)?;
    let last: Value = serde_json::from_str(inputs.lines().last().context("no result")?)?;
    assert_eq!(last["data"]["text"], "history 2");
    f.stop();
    f.start().await?;
    let next = f.client(&["--resume", &id, "-p", "more"]).await?;
    assert_eq!(String::from_utf8(next.stdout)?.trim(), "history 4");
    let bad = f
        .client(&["--resume", &id, "-p", "fail deliberately"])
        .await?;
    assert_eq!(bad.status.code(), Some(1));
    let mut wrong = tokio::process::Command::from(f.command());
    assert!(
        !wrong
            .env("SORYU_TOKEN", "x".repeat(40))
            .args(["--resume", &id, "-p", "never"])
            .output()
            .await?
            .status
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn followup_reads_project_skills_only_for_invocations() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let dir = f.work.join(".agents/skills/demo");
    fs::create_dir_all(&dir)?;
    let file = dir.join("SKILL.md");
    let header = "---\nname: demo\ndescription: advertised on first turn\n---\n";
    fs::write(&file, format!("{header}original body"))?;
    let first = f.client(&["--session-id", &id, "-p", "show input"]).await?;
    assert!(String::from_utf8(first.stdout)?.contains("advertised on first turn"));
    fs::write(&file, "incomplete front matter")?;
    let plain = f.client(&["--resume", &id, "-p", "show input"]).await?;
    assert_eq!(String::from_utf8(plain.stdout)?.trim(), "show input");
    fs::write(&file, format!("{header}new skill body"))?;
    let invoked = f
        .client(&["--resume", &id, "-p", "  /skill:demo show input"])
        .await?;
    assert!(String::from_utf8(invoked.stdout)?.contains("new skill body"));
    Ok(())
}

#[tokio::test]
async fn second_guard_changes_strategy_and_preserves_prompt_for_resume() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let first = f
        .client(&["--session-id", &id, "-p", "force replay"])
        .await?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(String::from_utf8(first.stdout)?.trim(), "history 4");
    let second = f.client(&["--resume", &id, "-p", "continue"]).await?;
    assert_eq!(String::from_utf8(second.stdout)?.trim(), "history 6");
    Ok(())
}
#[tokio::test]
async fn empty_finished_reply_keeps_usage_and_requires_a_real_answer() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let output = f.client(&["--mode", "json", "-p", "empty once"]).await?;
    assert!(output.status.success());
    let events = String::from_utf8(output.stdout)?;
    assert!(events.contains("empty") && !events.contains("usage_incomplete"));
    assert_eq!(events.matches("completion_tokens").count(), 2);
    assert!(events.contains("history 3"));
    let error = f.client(&["-p", "always empty"]).await?;
    assert_eq!(error.status.code(), Some(1));
    Ok(())
}
#[tokio::test]
async fn failed_retries_rebuild_once_with_a_hard_stop() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    assert!(
        f.client(&["--session-id", &id, "-p", "start"])
            .await?
            .status
            .success()
    );
    let reset = f
        .client(&["--resume", &id, "--mode", "json", "-p", "force reset"])
        .await?;
    assert!(
        reset.status.success(),
        "{}",
        String::from_utf8_lossy(&reset.stderr)
    );
    let log = String::from_utf8(reset.stdout)?;
    assert_eq!(log.matches("memory_rebuild").count(), 1);
    assert_eq!(
        f.client(&["--resume", &id, "-p", "repeat forever"])
            .await?
            .status
            .code(),
        Some(1)
    );
    Ok(())
}
#[tokio::test]
async fn command_policy_is_reloaded_and_blocks_child_processes() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let config = f._tmp.path().join(".soryu/config.yml");
    assert_ne!(
        f.bash("touch unexpected && /bin/rm -f nonexistent").await?,
        0
    );
    fs::write(&config, "deny: [rm, touch]\n")?;
    for command in [
        "touch direct",
        "true && /usr/bin/touch compound",
        "sh -c 'touch nested'",
        "tool=touch; \"$tool\" expanded",
    ] {
        assert_ne!(f.bash(command).await?, 0, "{command}");
    }
    assert_eq!(f.bash("printf '%s' 'rm touch'").await?, 0);
    assert!(fs::read_dir(&f.work)?.next().is_none());
    fs::write(&config, "denny: [touch]\n")?;
    assert_ne!(f.bash("touch invalid").await?, 0);
    assert!(!f.work.join("invalid").exists());
    fs::write(&config, "deny: [rm]\n")?;
    assert_eq!(f.bash("touch allowed").await?, 0);
    assert!(f.work.join("allowed").is_file());
    Ok(())
}

#[tokio::test]
async fn git_writes_require_explicit_config_and_single_commands() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new()?;
    assert!(
        Command::new("git")
            .current_dir(&f.work)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    fs::write(f.work.join("a file"), "contents")?;
    fs::write(
        f._tmp.path().join(".gitconfig"),
        "[user]\nname = Test User\nemail = test@example.invalid\n",
    )?;
    f.upstream()?;
    f.start().await?;
    let config = f._tmp.path().join(".soryu/config.yml");
    assert_ne!(f.bash("git add 'a file'").await?, 0);
    fs::write(&config, "allow_git_commit: true\ndeny: [git, rm]\n")?;
    assert_ne!(f.bash("git add 'a file'").await?, 0);
    fs::write(&config, "allow_git_commit: true\n")?;
    for command in [
        "git add 'a file' && touch unexpected",
        "echo bad > .git/config",
        "echo bad > .git/hooks/pre-commit",
        "echo bad > .git/index",
    ] {
        assert_ne!(f.bash(command).await?, 0, "{command}");
    }
    assert!(!f.work.join("unexpected").exists());
    assert!(!f.work.join(".git/index").exists());
    assert_eq!(f.bash("git add -- 'a file'").await?, 0);
    let hook = f.work.join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    assert_ne!(f.bash("git commit -m '拒否されるテスト'").await?, 0);
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o600))?;
    assert_eq!(f.bash("git commit -m '安全なテスト'").await?, 0);
    let log = Command::new("git")
        .current_dir(&f.work)
        .args(["log", "-1", "--format=%an <%ae> %s"])
        .output()?;
    assert_eq!(
        String::from_utf8(log.stdout)?.trim(),
        "Test User <test@example.invalid> 安全なテスト"
    );
    Ok(())
}

#[tokio::test]
async fn approval_blocks_execution_and_leaves_handoff() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new()?;
    let hook = f._tmp.path().join("hook.sh");
    fs::write(&hook, "#!/bin/sh\nset -eu\ncat >/dev/null\nexit 2\n")?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let config = f._tmp.path().join(".soryu/config.yml");
    fs::write(&config, "deny: [touch]\n")?;
    assert_ne!(f.bash("touch denied").await?, 0);
    assert!(!f.work.join(".audit/handoff.json").exists());
    fs::write(&config, "deny: [rm]\n")?;
    let result = f
        .client(&[
            "--session-id",
            &id,
            "--mode",
            "json",
            "-p",
            "require approval",
        ])
        .await?;
    assert_eq!(
        result.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!f.work.join("unexpected").exists());
    let handoff: Value = serde_json::from_slice(&fs::read(f.work.join(".audit/handoff.json"))?)?;
    assert_eq!(handoff["items"][0]["kind"], "approval");
    fs::write(
        &hook,
        r#"#!/bin/sh
cat >/dev/null
echo '{"hookSpecificOutput":{"permissionDecision":"allow"}}'
"#,
    )?;
    let retry = f
        .client(&["--resume", &id, "-p", "require approval"])
        .await?;
    assert!(retry.status.success());
    assert!(f.work.join("unexpected").exists());
    let duplicate = f
        .client(&["--resume", &id, "-p", "require approval"])
        .await?;
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(String::from_utf8(duplicate.stdout)?.contains("One-shot"));
    Ok(())
}

#[tokio::test]
async fn concurrent_posts_are_serialized_and_interrupt_is_nonzero() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let start = f.client(&["--session-id", &id, "-p", "start"]).await?;
    assert!(start.status.success());
    let a = ["--resume", &id, "-p", "one"];
    let b = ["--resume", &id, "-p", "two"];
    let (one, two) = tokio::join!(f.client(&a), f.client(&b));
    let mut responses = [
        String::from_utf8(one?.stdout)?,
        String::from_utf8(two?.stdout)?,
    ];
    responses.sort();
    assert_eq!(responses, ["history 4\n", "history 6\n"]);
    let mut child = tokio::process::Command::from(f.command())
        .args(["--mode", "json", "--resume", &id, "-p", "cancellable"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(
        timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .is_some()
    );
    unsafe {
        libc::kill(child.id().unwrap() as i32, libc::SIGINT);
    }
    assert_eq!(
        timeout(Duration::from_secs(4), child.wait()).await??.code(),
        Some(130)
    );
    Ok(())
}

#[tokio::test]
async fn resume_after_unregistered_segment_keeps_original_and_completes() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let first = f.client(&["--session-id", &id, "-p", "hello"]).await?;
    assert!(first.status.success());
    assert_eq!(String::from_utf8(first.stdout)?.trim(), "history 2");
    f.stop();
    let data_dir = fs::read_dir(&f.state)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.join(&id).is_dir())
        .context("session data directory not found")?;
    let segment = data_dir.join(&id).join("1");
    assert!(!segment.exists());
    fs::write(&segment, "unregistered original segment")?;
    f.start().await?;
    let resumed = f
        .client(&["--resume", &id, "-p", "run bash: test 7 -eq 7"])
        .await?;
    assert!(resumed.status.success());
    let content = fs::read_to_string(&segment)?;
    assert_eq!(content, "unregistered original segment");
    f.stop();
    f.start().await?;
    let again = f.client(&["--resume", &id, "-p", "hello again"]).await?;
    assert!(again.status.success());
    assert!(String::from_utf8(again.stdout)?.contains("history"));
    Ok(())
}

#[tokio::test]
async fn invalid_input_fails_before_startup_and_does_not_register_session() -> Result<()> {
    for args in [
        &["-p", ""][..],
        &["-p", "   "][..],
        &["--effort", "bogus", "-p", "hello"][..],
        &["--priority", "bogus", "-p", "hello"][..],
        &["--reasoning", "bogus", "-p", "hello"][..],
        &["--temperature", "-0.1", "-p", "hello"][..],
        &["--top-p", "1.5", "-p", "hello"][..],
        &["--top-k", "-1", "-p", "hello"][..],
        &["--temperature", "1.0", "code-1"][..],
    ] {
        let f = Fixture::new()?;
        let out = f.client(args).await?;
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(!f.state.exists(), "state created for {args:?}");
        assert!(!f.socket.exists(), "socket created for {args:?}");
    }
    let resume_id = Uuid::new_v4().to_string();
    let f = Fixture::new()?;
    let out = f
        .client(&[
            "--resume",
            &resume_id,
            "--temperature",
            "1.0",
            "-p",
            "hello",
        ])
        .await?;
    assert_eq!(out.status.code(), Some(1));
    assert!(!f.state.exists());
    assert!(!f.socket.exists());
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let bad = f
        .client(&["--mode", "json", "--session-id", &id, "-p", "   "])
        .await?;
    assert_eq!(bad.status.code(), Some(1));
    let event: Value = serde_json::from_slice(&bad.stdout)?;
    assert_eq!(event["type"], "error");
    let good = f
        .client(&[
            "--mode",
            "json",
            "--session-id",
            &id,
            "--effort",
            "xhigh",
            "--reasoning",
            "lean",
            "-p",
            "hello",
        ])
        .await?;
    assert!(
        good.status.success(),
        "{} {}",
        String::from_utf8_lossy(&good.stdout),
        String::from_utf8_lossy(&good.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn print_forwards_default_and_explicit_effort_and_priority() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let input = f._tmp.path().join("print-input.txt");
    fs::write(&input, "show print settings\n")?;
    for (args, want) in [
        (&["--print"][..], json!(["normal", "xhigh"])),
        (
            &["--print", "--priority", "background", "--effort", "high"][..],
            json!(["background", "high"]),
        ),
        (
            &["--print", "--effort", "medium"][..],
            json!(["normal", "medium"]),
        ),
        (
            &["--print", "--effort", "low"][..],
            json!(["normal", "low"]),
        ),
    ] {
        let mut cmd = tokio::process::Command::from(f.command());
        let out = timeout(
            Duration::from_secs(20),
            cmd.args(args)
                .stdin(fs::File::open(&input)?)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, want);
    }
    Ok(())
}

#[tokio::test]
async fn print_length_keeps_partial_output_and_reports_reason() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let input = f._tmp.path().join("print-length.txt");
    fs::write(&input, "length\n")?;
    let mut cmd = tokio::process::Command::from(f.command());
    let out = timeout(
        Duration::from_secs(20),
        cmd.args(["--print"])
            .stdin(fs::File::open(&input)?)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8(out.stdout)?.contains("partial"));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("応答が途中で終わりました（finish_reason: length）")
    );
    Ok(())
}

#[tokio::test]
async fn print_length_json_keeps_response_and_reports_reason() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let input = f._tmp.path().join("print-length-json.txt");
    fs::write(&input, "length\n")?;
    let mut cmd = tokio::process::Command::from(f.command());
    let out = timeout(
        Duration::from_secs(20),
        cmd.args(["--mode", "json", "--print"])
            .stdin(fs::File::open(&input)?)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert_eq!(out.status.code(), Some(1));
    let response: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(response["choices"][0]["finish_reason"], "length");
    assert_eq!(response["choices"][0]["message"]["content"], "partial");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("応答が途中で終わりました（finish_reason: length）")
    );
    Ok(())
}

#[tokio::test]
async fn chat_stream_delivers_reasoning_sequentially() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream_reasoning()?;
    f.start().await?;
    let stream = UnixStream::connect(&f.socket).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let body = json!({"messages":[{"role":"user","content":"reasoning gate"}],"stream":true,"stream_options":{"include_usage":false}});
    let payload = serde_json::to_vec(&body)?;
    let request = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("Host", "localhost")
        .header("Authorization", format!("Bearer {}", "s".repeat(40)))
        .header("Content-Type", "application/json")
        .header("Connection", "close")
        .body(Full::new(Bytes::from(payload)))?;
    let response = sender.send_request(request).await?;
    assert_eq!(response.status().as_u16(), 200);
    let mut body_stream = response.into_body();
    let mut buf = BytesMut::new();
    let mut chunks: Vec<Value> = Vec::new();
    let mut released = false;
    while let Some(frame) = timeout(Duration::from_secs(10), body_stream.frame()).await? {
        let frame = frame?;
        let Some(data) = frame.data_ref() else {
            continue;
        };
        buf.extend_from_slice(data);
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            let line = buf.split_to(i + 1);
            let Some(data) = line.strip_prefix(b"data:") else {
                continue;
            };
            if data.trim_ascii() == b"[DONE]" {
                chunks.push(json!({"done":true}));
                break;
            }
            let chunk: Value = serde_json::from_slice(data)?;
            chunks.push(chunk);
            if !released
                && chunks
                    .last()
                    .is_some_and(|c| c["choices"][0]["delta"]["reasoning_content"] == "first")
            {
                // Why: The first reasoning chunk must arrive while the upstream is still gated, so release only after it is observed.
                fs::File::create(f._tmp.path().join("release-reasoning"))?;
                released = true;
            }
        }
        if chunks.iter().any(|c| c["done"] == true) {
            break;
        }
    }
    assert!(
        released,
        "first reasoning chunk did not arrive before release"
    );
    let relevant: Vec<Value> = chunks
        .iter()
        .filter_map(|c| {
            let delta = &c["choices"][0]["delta"];
            if delta["reasoning_content"].is_string() {
                Some(json!(delta["reasoning_content"]))
            } else if delta["content"].is_string() {
                Some(json!(delta["content"]))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(relevant, [json!("first"), json!("second"), json!("answer")]);
    Ok(())
}

#[path = "cutover/projects.rs"]
mod projects;
#[path = "cutover/sampling.rs"]
mod sampling;
#[path = "cutover/search.rs"]
mod search;

#[path = "cutover/gpu_wait.rs"]
mod gpu_wait;

fn saved_session(f: &Fixture, id: &str) -> Result<PathBuf> {
    fs::read_dir(&f.state)?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(format!("{id}.json")))
        .find(|p| p.is_file())
        .context("missing saved session")
}

#[tokio::test]
async fn interrupted_one_shot_is_not_dispatched_again_on_resume() -> Result<()> {
    let mut f = Fixture::new()?;
    f.socket = f.state.join("api.sock");
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    let cmd = "echo run >> receipts; sleep 3";
    let mut cli = tokio::process::Command::from(f.command())
        .args(["--session-id", &id, "-p", &format!("once bash: {cmd}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let receipts = f.work.join("receipts");
    timeout(Duration::from_secs(8), async {
        while fs::read_to_string(&receipts).as_deref().ok() != Some("run\n") {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    f.server.as_mut().unwrap().kill()?;
    f.server.take().unwrap().wait()?;
    timeout(Duration::from_secs(8), cli.wait()).await??;
    let data: Value = serde_json::from_slice(&fs::read(saved_session(&f, &id)?)?)?;
    assert!(
        data["evidence"]["pending"]
            .as_array()
            .is_some_and(|p| !p.is_empty())
    );
    f.start().await?;
    timeout(Duration::from_secs(8), async {
        while tokio::net::UnixStream::connect(&f.socket).await.is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let retry = f
        .client(&["--resume", &id, "-p", &format!("run bash: {cmd}")])
        .await?;
    assert_eq!(retry.status.code(), Some(2));
    assert_eq!(fs::read_to_string(receipts)?, "run\n");
    assert!(String::from_utf8(retry.stdout)?.contains("One-shot"));
    Ok(())
}

#[tokio::test]
async fn legacy_sessions_resume_but_missing_new_evidence_is_not_treated_as_legacy() -> Result<()> {
    let mut f = Fixture::new()?;
    f.upstream()?;
    f.start().await?;
    let id = Uuid::new_v4().to_string();
    assert!(
        f.client(&["--session-id", &id, "-p", "run bash: test 7 -eq 7"])
            .await?
            .status
            .success()
    );
    f.stop();
    let path = saved_session(&f, &id)?;
    let mut data: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let obj = data.as_object_mut().unwrap();
    obj.remove("evidence");
    fs::write(&path, serde_json::to_vec(obj)?)?;
    f.start().await?;
    assert!(
        !f.client(&["--resume", &id, "-p", "hello"])
            .await?
            .status
            .success()
    );
    f.stop();
    obj.remove("schema");
    fs::write(&path, serde_json::to_vec(obj)?)?;
    f.start().await?;
    assert!(
        f.client(&["--resume", &id, "-p", "hello"])
            .await?
            .status
            .success()
    );
    let data: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert!(data["evidence"]["checks"].as_object().unwrap().is_empty());
    Ok(())
}

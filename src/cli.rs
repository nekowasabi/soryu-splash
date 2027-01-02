use crate::{
    agent::{Outcome, ReasoningPolicy, Status},
    contracts,
    daemon::{self, Endpoint},
    types::{Effort, Priority, Sampling},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use rustyline::error::ReadlineError;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, IsTerminal, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{
    net::UnixStream,
    signal::unix::{SignalKind, signal},
};
use uuid::Uuid;

mod input;
mod progress;
mod startup;
use input::{Input, Source};
use progress::Progress;

pub async fn signal_exit() -> u8 {
    let mut term = signal(SignalKind::terminate()).expect("signal handler");
    tokio::select! {_ =tokio::signal::ctrl_c()=>130,_=term.recv()=>143}
}

async fn listening(socket: &Path) -> Result<bool> {
    match UnixStream::connect(socket).await {
        Ok(_) => Ok(true),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

fn open_startup_lock(home: &Path) -> Result<fs::File> {
    let file = fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(home.join("startup.lock"))?;
    Ok(file)
}

async fn lock_or_signal(file: &fs::File) -> Result<Option<u8>> {
    let wait = async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(None),
                Err(fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    };
    tokio::select! { result = wait => result, code = signal_exit() => Ok(Some(code)) }
}

async fn stop_server() -> Result<u8> {
    let (home, socket) = Endpoint::paths(true)?;
    let lock = open_startup_lock(&home)?;
    if let Some(code) = lock_or_signal(&lock).await? {
        return Ok(code);
    }
    if !listening(&socket).await? {
        return Ok(0);
    }
    Endpoint::load(false)?
        .api("/v1/shutdown", Some(json!({})))
        .await?;
    let log = fs::File::open(home.join("server.log")).ok();
    let started = Instant::now();
    let mut warned = false;
    match tokio::time::timeout(Duration::from_secs(30), async {
        while socket.try_exists()?
            || log
                .as_ref()
                .is_some_and(|f| matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)))
        {
            if !warned && started.elapsed() >= Duration::from_secs(1) {
                eprintln!("処理中の依頼が終わるのを待っています");
                warned = true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, io::Error>(())
    })
    .await
    {
        Ok(Ok(())) => Ok(0),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => bail!(
            "停止を要求しましたが、終了処理が続いています。処理中の依頼が終わりしだい停止します。その依頼のクライアントを Ctrl+C で中断すれば早く止まります。"
        ),
    }
}

fn project_roots(home: &Path, explicit: &[PathBuf], cwd: &Path) -> Result<Vec<PathBuf>> {
    if !explicit.is_empty() {
        return daemon::allowed_roots(home, explicit);
    }
    let path = home.join("projects.json");
    let file = match fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return daemon::allowed_roots(home, &[cwd.to_owned()]);
        }
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o022 == 0,
        "projects.json must be a trusted regular file"
    );
    let roots: Vec<PathBuf> = serde_json::from_reader(io::BufReader::new(file))
        .with_context(|| path.display().to_string())?;
    ensure!(
        roots.iter().all(|root| root.is_absolute()),
        "projects.json requires absolute paths"
    );
    daemon::allowed_roots(home, &roots)
}

fn root_args(roots: &[PathBuf]) -> impl Iterator<Item = &std::ffi::OsStr> {
    roots
        .iter()
        .flat_map(|root| [std::ffi::OsStr::new("--root"), root.as_os_str()])
}

async fn start_if_needed(root: &Path, splash: Option<&Path>) -> Result<Option<u8>> {
    let start = Instant::now();
    let (home, socket) = Endpoint::paths(true)?;
    let log_path = home.join("server.log");
    let attempt = Uuid::new_v4();
    let result = start_until(root, splash, &home, &socket, &log_path, start, attempt).await;
    if let Err(e) = &result
        && let Some(reason) = e.downcast_ref::<startup::Timeout>()
    {
        reason
            .record(&log_path, attempt, start.elapsed())
            .with_context(|| format!("{e}。起動失敗の記録先 {}", log_path.display()))?;
    }
    result
}

async fn start_until(
    root: &Path,
    splash: Option<&Path>,
    home: &Path,
    socket: &Path,
    path: &Path,
    start: Instant,
    attempt: Uuid,
) -> Result<Option<u8>> {
    use startup::Timeout;
    use tokio::time::{sleep, timeout};
    let end = startup::total_deadline(start);
    if startup::before_deadline(end, Timeout::Startup, listening(socket)).await? {
        eprintln!("soryu サーバーを再利用します {}", socket.display());
        return Ok(None);
    }
    // Why: Instead of racing two GPU launches, serialize cold starts until the API accepts connections.
    let lock = open_startup_lock(home)?;
    if let Some(code) = startup::before_deadline(end, Timeout::Queue, lock_or_signal(&lock)).await?
    {
        return Ok(Some(code));
    }
    if startup::before_deadline(end, Timeout::Startup, listening(socket)).await? {
        eprintln!("soryu サーバーを再利用します {}", socket.display());
        return Ok(None);
    }
    if let Ok(meta) = socket.symlink_metadata() {
        ensure!(
            meta.file_type().is_socket() && socket.parent() == Some(home),
            "使用できないソケットです {}",
            socket.display()
        );
    }
    let roots = project_roots(home, &[], root)?;
    if let Some(path) = splash {
        ensure!(
            startup::before_deadline(end, Timeout::Startup, listening(path)).await?,
            "指定された Splash に接続できません {}",
            path.display()
        );
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // Why: Instead of treating socket removal as GPU release, track the launcher until its last log descriptor closes.
    if let Some(code) = startup::before_deadline(end, Timeout::Queue, lock_or_signal(&log)).await? {
        return Ok(Some(code));
    }
    let mut startup = startup::StartupLog::follow(path, start, Instant::now())?;
    eprintln!("soryu サーバーを起動しています。ログ {}", path.display());
    let mut child = tokio::process::Command::new(env::current_exe()?)
        .env("SORYU_STARTUP_ATTEMPT", attempt.to_string())
        .arg("serve")
        .args(root_args(&roots))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    let ready = async {
        loop {
            if let Some(status) = child.try_wait()? {
                bail!(
                    "サーバーが起動できませんでした（{status}）。ログ {}",
                    path.display()
                );
            }
            let deadline = startup
                .poll(Instant::now())
                .with_context(|| format!("ログ {}", path.display()))?;
            if startup::before_deadline(deadline, startup.phase(), listening(socket)).await? {
                return Ok(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    let outcome = tokio::select! {
        result = startup::before_deadline(end, Timeout::Startup, ready) => match result {
            Ok(()) => return Ok(None),
            Err(e) if e.is::<Timeout>() => Err(anyhow!(startup.phase()).context(format!("ログ {}", path.display()))),
            Err(e) => Err(e),
        },
        code = signal_exit() => Ok(Some(code))
    };
    if let Some(pid) = child.id() {
        unsafe {
            libc::killpg(pid as i32, libc::SIGTERM);
        }
        let _ = timeout(Duration::from_secs(25), child.wait()).await;
    }
    if let Err(e) = &outcome
        && e.is::<Timeout>()
        && startup.already_reported(attempt)?
    {
        // Why: Python can log the same deadline while this client is signalling its launcher.
        bail!("GPU の待機が時間切れです。ログ {}", path.display());
    }
    outcome
}

#[derive(Debug)]
struct NotAccepted;

impl std::fmt::Display for NotAccepted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("サーバーが依頼を受け付ける前に停止しました")
    }
}

impl std::error::Error for NotAccepted {}

impl Endpoint {
    async fn request(&self, path: &str, payload: Option<Value>) -> Result<Incoming> {
        let stream = UnixStream::connect(&self.socket).await.map_err(|e| {
            let absent = matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            );
            let error = anyhow!(e).context(format!("{} に接続できません", self.socket.display()));
            if absent {
                error.context(NotAccepted)
            } else {
                error
            }
        })?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let body = payload
            .as_ref()
            .map(serde_json::to_vec)
            .transpose()?
            .unwrap_or_default();
        let mut request = Request::builder()
            .method(if payload.is_some() { "POST" } else { "GET" })
            .uri(path)
            .header("Host", "localhost")
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .header("Connection", "close");
        if path.starts_with("/v1/sessions") {
            request = request.header(
                daemon::WORKDIR_HEADER,
                URL_SAFE_NO_PAD.encode(env::current_dir()?.as_os_str().as_bytes()),
            );
        }
        let request = request.body(Full::new(Bytes::from(body)))?;
        let reply = sender.try_send_request(request).await.map_err(|e| {
            let unsent = e.message().is_some();
            let error = anyhow!(e.into_error());
            if unsent {
                error.context(NotAccepted)
            } else {
                error
            }
        })?;
        let code = reply.status();
        if code == hyper::StatusCode::SERVICE_UNAVAILABLE
            && reply
                .headers()
                .get(daemon::IDLE_SHUTDOWN_HEADER)
                .is_some_and(|v| v == "1")
        {
            return Err(NotAccepted.into());
        }
        if !code.is_success() {
            let data = Limited::new(reply.into_body(), 4096)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!("{code} {e}"))?
                .to_bytes();
            bail!("{code} {}", String::from_utf8_lossy(&data))
        }
        Ok(reply.into_body())
    }
    async fn api(&self, path: &str, payload: Option<Value>) -> Result<Value> {
        let b = self.request(path, payload).await?;
        let bytes = Limited::new(b, 8 * 1024 * 1024)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
            .to_bytes();
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn message(
        &self,
        id: &str,
        text: &str,
        mode: OutputMode,
        contract: bool,
        live: bool,
    ) -> Result<u8> {
        let mut progress = live.then(Progress::new);
        let json_mode = mode == OutputMode::Json;
        let action = if mode == OutputMode::Ooda {
            "ooda"
        } else {
            "messages"
        };
        let path = format!("/v1/sessions/{id}/{action}");
        let mut trace_exit = None;
        let mut monitor_open = true;
        let mut body = self
            .request(&path, Some(json!({"content":text,"contract":contract})))
            .await?;
        let mut buf = BytesMut::new();
        let mut outcome = None;
        let mut tick = tokio::time::interval(Duration::from_millis(125));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let frame = tokio::select! {
                frame = body.frame() => frame,
                _ = tick.tick(), if progress.is_some() => {
                    if let Some(line) = &mut progress { line.draw(); }
                    continue;
                }
            };
            let Some(frame) = frame else { break };
            let frame = frame?;
            let Some(data) = frame.data_ref() else {
                continue;
            };
            buf.extend_from_slice(data);
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line = buf.split_to(pos + 1);
                let Some(data) = line.strip_prefix(b"data:") else {
                    continue;
                };
                if data.trim_ascii() == b"[DONE]" {
                    if mode == OutputMode::Ooda {
                        return trace_exit.context("OODA の終了記録がありません");
                    }
                    let result: Outcome = outcome.context("終了結果がありません")?;
                    let summary = progress.take().map(|line| line.summary(result.status));
                    if summary.is_some() && io::stdout().is_terminal() {
                        println!("{}", progress::answer(result.status, &result.text));
                    } else if !json_mode {
                        println!("{}", result.text);
                    }
                    if let Some(note) = summary {
                        eprintln!("{note}");
                    }
                    return Ok(match result.status {
                        Status::Complete => 0,
                        Status::Partial | Status::Blocked => 2,
                    });
                }
                let event: Value = serde_json::from_slice(data)?;
                if mode == OutputMode::Ooda {
                    ensure!(event["type"] == "ooda", "OODA の記録ではありません");
                    if monitor_open && let Err(err) = writeln!(io::stdout().lock(), "{event}") {
                        monitor_open = false;
                        if err.kind() != io::ErrorKind::BrokenPipe {
                            eprintln!("監視出力を停止しました。依頼の処理は継続します。");
                        }
                    }
                    if event["phase"] == "result" {
                        trace_exit = match event["status"].as_str() {
                            Some("complete") => Some(0),
                            Some("partial" | "blocked") => Some(2),
                            Some("error") => Some(1),
                            _ => None,
                        };
                    }
                    continue;
                }
                if json_mode {
                    println!("{event}");
                } else if let Some(line) = &mut progress {
                    line.event(id, &event);
                }
                match event["type"].as_str() {
                    Some("error") => {
                        let message = event["message"].as_str().unwrap_or("内部エラー");
                        if progress.take().is_some() {
                            eprintln!("エラー  {}", message.replace(char::is_control, " "));
                            return Ok(1);
                        }
                        bail!("{message}");
                    }
                    Some("result") => {
                        outcome = Some(serde_json::from_value(event["data"].clone())?)
                    }
                    Some("tool_start")
                        if !json_mode && progress.is_none() && io::stderr().is_terminal() =>
                    {
                        eprintln!("[{}]", event["data"]["name"].as_str().unwrap_or("tool"))
                    }
                    _ => {}
                }
            }
            ensure!(buf.len() <= 8 * 1024 * 1024, "oversized event");
        }
        bail!("SSE が終了通知の前に切断されました")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Text,
    Json,
    Ooda,
}

pub const HELP: &str =
    "soryu [-p 指示] [--mode json|ooda] [--resume ID | --session-id ID] [--effort low|medium|high|xhigh]
      [--priority foreground|normal|background] [--reasoning keep_recent_reasoning|lean]
      [--temperature VALUE] [--top-p VALUE] [--top-k VALUE]
soryu --print [--priority foreground|normal|background] [--temperature VALUE] [--top-p VALUE] [--top-k VALUE] < 指示.txt
soryu code-N  (1〜15)
soryu serve [--root DIR]... [--splash-socket PATH]
soryu stop

対話中は ↑↓ で入力履歴を呼び出せます。実行中の Ctrl+C で中断し、/exit で対話を終了します。
自動起動時は状態ディレクトリの projects.json の登録先を使います。未設定時の作業範囲は現在のディレクトリです。";

fn input() -> Result<String> {
    let mut prompt = String::new();
    io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_string(&mut prompt)?;
    ensure!(
        prompt.len() <= 1024 * 1024 && !prompt.trim().is_empty(),
        "入力が空または長すぎます"
    );
    Ok(prompt)
}

fn parse_enum<T: serde::de::DeserializeOwned>(raw: String, flag: &str) -> Result<T> {
    serde_json::from_value::<T>(Value::String(raw))
        .with_context(|| format!("{flag} の値が不正です"))
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

pub async fn run(args: Vec<String>) -> Result<u8> {
    if args == ["stop"] {
        return stop_server().await;
    }
    let server = args.first().is_some_and(|a| a == "serve");
    let mut args = args.into_iter().skip(usize::from(server));
    let root = env::current_dir()?;
    let mut explicit_roots = Vec::new();
    let mut splash = env::var_os("SORYU_SPLASH_SOCKET").map(PathBuf::from);
    let (mut mode, mut contract, mut print) = (OutputMode::Text, false, false);
    let (mut resume, mut session, mut prompt) = (None, None, None);
    let mut effort = Effort::default();
    let mut priority: Option<Priority> = None;
    let mut reasoning = ReasoningPolicy::default();
    let mut sampling = Sampling::default();
    let mut legacy = false;
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} の値が必要です"));
        match arg.as_str() {
            "--root" if server => explicit_roots.push(PathBuf::from(value()?)),
            "--splash-socket" if server => splash = Some(value()?.into()),
            "--mode" if !server => {
                mode = match value()?.as_str() {
                    "json" => OutputMode::Json,
                    "ooda" => OutputMode::Ooda,
                    _ => bail!("--mode は json または ooda を指定してください"),
                };
            }
            "--effort" if !server => effort = parse_enum(value()?, &arg)?,
            "--priority" if !server => priority = Some(parse_enum(value()?, &arg)?),
            "--reasoning" if !server => reasoning = parse_enum(value()?, &arg)?,
            "--resume" if !server => resume = Some(Uuid::parse_str(&value()?)?.to_string()),
            "--session-id" if !server => session = Some(Uuid::parse_str(&value()?)?.to_string()),
            "-p" if !server && prompt.is_none() => prompt = Some(value()?),
            "--temperature" if !server => {
                sampling.temperature = Some(value()?.parse().context("invalid temperature")?)
            }
            "--top-p" if !server => {
                sampling.top_p = Some(value()?.parse().context("invalid top_p")?)
            }
            "--top-k" if !server => {
                sampling.top_k = Some(value()?.parse().context("invalid top_k")?)
            }
            "--print" if !server => print = true,
            "--engine" if !server => {
                ensure!(value()? == "pi", "unsupported legacy engine");
                legacy = true;
            }
            "--port" if !server => {
                value()?.parse::<u16>()?;
                legacy = true;
            }
            task if !server && prompt.is_none() && task.starts_with("code-") => {
                contracts::number(task)?;
                contract = true;
                prompt = Some(task.into())
            }
            _ => bail!("不明な引数 {arg}"),
        }
    }
    ensure!(
        !legacy || contract,
        "--engine と --port は code-N 互換用です"
    );
    ensure!(
        resume.is_none() || session.is_none(),
        "--resume と --session-id は同時指定できません"
    );
    sampling.validate()?;
    ensure!(
        sampling.is_empty() || (resume.is_none() && !contract),
        "--temperature・--top-p・--top-k は --resume や code-N と同時指定できません"
    );
    if server {
        let endpoint = Endpoint::load(true)?;
        let roots = project_roots(&endpoint.home, &explicit_roots, &root)?;
        let Some(socket) = splash else {
            eprintln!("soryu 専用 Splash を起動します");
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/start-splash-soryu.sh");
            return Err(Command::new(script)
                .arg("--resident")
                .arg("--cache-dir")
                .arg(endpoint.home.join("splash-cache"))
                .arg("--")
                .arg(env::current_exe()?)
                .arg("serve")
                .args(root_args(&roots))
                .exec()
                .into());
        };
        eprintln!(
            "soryu は指定された Splash ソケットを使用します {}",
            socket.display()
        );
        daemon::serve_projects(endpoint, &roots, &socket).await?;
        return Ok(0);
    }
    let json_mode = mode != OutputMode::Text;
    ensure!(
        mode != OutputMode::Ooda || !(contract || print),
        "--mode ooda はセッションの実行専用です"
    );
    if print {
        ensure!(
            prompt.is_none() && resume.is_none() && session.is_none(),
            "--print は標準入力用です"
        );
    }
    if prompt.is_none() && (print || !io::stdin().is_terminal()) {
        prompt = Some(input()?)
    }
    if let Some(prompt) = &prompt
        && prompt.trim().is_empty()
    {
        if mode == OutputMode::Json {
            println!("{}", json!({"type": "error", "message": "empty message"}));
        }
        bail!("empty message");
    }
    if let Some(exit) = start_if_needed(&root, splash.as_deref()).await? {
        return Ok(exit);
    }
    let mut endpoint = Endpoint::load(false)?;
    if print {
        let mut body = json!({"messages":[{"role":"user","content":prompt}],"reasoning_effort":effort,"priority":priority.unwrap_or_default()});
        sampling.apply(&mut body);
        let v = endpoint.api("/v1/chat/completions", Some(body)).await?;
        let c = &v["choices"][0];
        let done = c["finish_reason"] == "stop";
        if json_mode {
            println!("{v}")
        } else if let Some(content) = c["message"]["content"].as_str() {
            println!("{content}")
        } else {
            ensure!(!done, "empty response");
        }
        if !done {
            // Why: A truncated reply is still usable, so report the reason without discarding the text.
            eprintln!(
                "応答が途中で終わりました（finish_reason: {}）",
                c["finish_reason"].as_str().unwrap_or("unknown")
            );
        }
        return Ok(u8::from(!done));
    }
    let interactive = prompt.is_none();
    let info = if let Some(id) = resume {
        endpoint.api(&format!("/v1/sessions/{id}"), None).await?
    } else {
        let priority = priority.unwrap_or(if interactive && !json_mode {
            Priority::Foreground
        } else {
            Priority::Normal
        });
        let mut options = json!({"workdir":root,"session_id":session,"priority":priority,"effort":effort,"reasoning":reasoning});
        sampling.apply(&mut options);
        endpoint.api("/v1/sessions", Some(options)).await?
    };
    let id = info["id"].as_str().context("missing session")?;
    if !json_mode && !contract {
        eprintln!("soryu --resume {id}")
    }
    let source = if interactive {
        match endpoint
            .api(&format!("/v1/sessions/{id}/input"), None)
            .await
            .and_then(|value| serde_json::from_value::<Source>(value).map_err(|e| anyhow!(e)))
        {
            Ok(source) => source,
            Err(e) => {
                eprintln!("入力履歴の取得に失敗しました: {}", one_line(&e.to_string()));
                Source::default()
            }
        }
    } else {
        Source::default()
    };
    let mut input = if interactive {
        Input::open(&root, source)?
    } else {
        None
    };
    let live = input.is_some() && !json_mode;
    if live {
        eprintln!("{}", progress::hints());
    }
    let mut last = 0;
    loop {
        let line = if let Some(text) = prompt.take() {
            text
        } else {
            const PROMPT: &str = "soryu> ";
            let text = if let Some(input) = &mut input {
                match input.read() {
                    Ok(text) => text,
                    Err(ReadlineError::Eof) => return Ok(last),
                    Err(ReadlineError::Interrupted) => return Ok(130),
                    Err(err) => return Err(err.into()),
                }
            } else {
                eprint!("{PROMPT}");
                io::stderr().flush()?;
                let mut text = String::new();
                if io::stdin().read_line(&mut text)? == 0 {
                    return Ok(last);
                }
                text
            };
            match text.trim() {
                "/exit" => return Ok(last),
                "" => continue,
                _ => text,
            }
        };
        let retry_deadline = Instant::now() + Duration::from_secs(30);
        last = loop {
            let result = tokio::select! {
                r=endpoint.message(id,&line,mode,contract,live)=>r,
                exit=signal_exit()=>{
                    let cancelled=tokio::time::timeout(Duration::from_secs(2),endpoint.api(&format!("/v1/sessions/{id}/cancel"),Some(json!({})))).await;
                    if !live || exit != 130 || !matches!(cancelled, Ok(Ok(ref response)) if response["cancelled"] == true) {
                        return Ok(exit)
                    }
                    eprintln!("中断しました。");
                    break exit
                }
            };
            match result {
                Err(e)
                    if interactive && e.is::<NotAccepted>() && Instant::now() < retry_deadline =>
                {
                    // Why: A lost response can follow a committed turn. Only replay an explicitly unaccepted input.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if let Some(code) = start_if_needed(&root, splash.as_deref()).await? {
                        return Ok(code);
                    }
                    endpoint = Endpoint::load(false)?;
                }
                other => break other?,
            }
        };
        if !interactive {
            return Ok(last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_before_server_start() {
        let id = Uuid::new_v4().to_string();
        for (args, want) in [
            (
                vec!["--temperature".into(), "-1".into()],
                "invalid temperature",
            ),
            (vec!["--top-p".into(), "1.5".into()], "invalid top_p"),
            (vec!["--top-k".into(), "-1".into()], "invalid top_k"),
            (
                vec!["--temperature".into(), "abc".into()],
                "invalid temperature",
            ),
            (
                vec![
                    "--resume".into(),
                    id.clone(),
                    "--temperature".into(),
                    "1.0".into(),
                ],
                "--resume や code-N",
            ),
            (
                vec!["code-1".into(), "--temperature".into(), "1.0".into()],
                "--resume や code-N",
            ),
        ] {
            let err = run(args).await.unwrap_err();
            assert!(err.to_string().contains(want), "{want} not in {err}");
        }
    }
    #[test]
    fn explicit_roots_override_registration_and_invalid_registration_fails_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let state = base.join("state");
        let a = base.join("A");
        let b = base.join("B");
        for path in [&state, &a, &b] {
            fs::create_dir(path)?;
        }
        let path = state.join("projects.json");
        assert_eq!(project_roots(&state, &[], &a)?, std::slice::from_ref(&a));
        let registered = vec![a.clone(), b.clone()];
        fs::write(&path, serde_json::to_vec(&registered)?)?;
        assert_eq!(project_roots(&state, &[], &b)?, registered);
        fs::write(&path, r#"["relative/path"]"#)?;
        assert!(project_roots(&state, &[], &a).is_err());
        assert_eq!(project_roots(&state, std::slice::from_ref(&b), &a)?, [b]);
        fs::rename(&path, a.join("untrusted"))?;
        std::os::unix::fs::symlink(a.join("untrusted"), path)?;
        assert!(project_roots(&state, &[], &a).is_err());
        Ok(())
    }
}

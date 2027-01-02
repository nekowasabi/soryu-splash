use crate::{
    commands::{Config, read_only_inspection},
    skills::{Catalog, expand},
    tools::{
        CAP, ToolExecutor, ToolOutput, TransactionalWorkspace, WsCheckpointId, arg, captured,
        seconds, workspace,
    },
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fs,
    io::Seek,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
use tokio::{
    process::Command,
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, RwLock},
    time::timeout,
};

#[cfg(target_os = "macos")]
const PATH: &str = "/Applications/Xcode.app/Contents/Developer/usr/bin:/Library/Developer/CommandLineTools/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin";
#[cfg(target_os = "linux")]
const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

// Why: Resolve the installed toolchain outside the checkout. Rustup proxies need /proc/self/exe on Linux.
static TOOLCHAIN: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let home = env::home_dir()?;
    let rustup = env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rustup"));
    let out = std::process::Command::new(cargo_home()?.join("bin/rustup"))
        .current_dir("/")
        .env_clear()
        .env("HOME", home)
        .env("PATH", PATH)
        .env("RUSTUP_HOME", &rustup)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["which", "cargo"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let cargo = Path::new(std::str::from_utf8(&out.stdout).ok()?.trim());
    let root = cargo.parent()?.parent()?;
    (root.is_absolute() && root.parent()? == rustup.join("toolchains")).then(|| root.to_owned())
});

fn cargo_home() -> Option<PathBuf> {
    env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".cargo")))
        .filter(|p| p.is_absolute())
        .and_then(|p| p.canonicalize().ok())
}

// Why: Reuse one normalized CARGO_HOME so Cargo source paths stay stable across runs without exposing host credentials.
static CARGO_HOME_DIR: Mutex<Weak<tempfile::TempDir>> = Mutex::new(Weak::new());

fn shared_cargo_home(registry: &Path) -> Result<Arc<tempfile::TempDir>> {
    let mut cache = CARGO_HOME_DIR.lock().unwrap();
    if let Some(dir) = cache.upgrade() {
        return Ok(dir);
    }
    let dir = Arc::new(tempfile::tempdir_in(env::temp_dir().canonicalize()?)?);
    std::os::unix::fs::symlink(registry, dir.path().join("registry"))?;
    *cache = Arc::downgrade(&dir);
    Ok(dir)
}

fn rust_tools(work: &Path, mounts: &mut Vec<PathBuf>, shared: Option<&Path>) -> Result<OsString> {
    let Some(cargo) = cargo_home().filter(|p| !p.starts_with(work)) else {
        return Ok(PATH.into());
    };
    let mut dirs = vec![];
    if let Some(root) = TOOLCHAIN.as_ref() {
        mounts.push(root.clone());
        dirs.push(root.join("bin"));
    } else if cargo.join("bin").is_dir() {
        mounts.push(cargo.join("bin"));
        dirs.push(cargo.join("bin"));
    }
    if let Some(path) = shared {
        mounts.push(cargo.join("registry"));
        mounts.push(path.to_owned());
    }
    Ok(env::join_paths(
        dirs.into_iter().chain(env::split_paths(PATH)),
    )?)
}

fn git_identity(home: &Path) -> Result<()> {
    // Why: Supply just the default identity, leaving local overrides in effect and credentials outside.
    let out = std::process::Command::new("git")
        .current_dir("/")
        .env_clear()
        .env("HOME", env::home_dir().context("no home")?)
        .env("PATH", PATH)
        .args(["var", "GIT_AUTHOR_IDENT"])
        .output()?;
    if out.status.success() {
        let ident = std::str::from_utf8(&out.stdout)?;
        let (name, email) = ident.split_once(" <").context("invalid Git identity")?;
        let (email, _) = email.split_once('>').context("invalid Git email")?;
        fs::write(
            home.join(".gitconfig"),
            format!(
                "[user]\nname = {}\nemail = {}\n",
                serde_json::to_string(name)?,
                serde_json::to_string(email)?
            ),
        )?;
    }
    Ok(())
}

struct Access<'a> {
    path: OsString,
    read_only: bool,
    skills: &'a [PathBuf],
    frozen: Vec<PathBuf>,
    deny: Vec<String>,
    git: Option<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct WorkspaceGate {
    mutations: Arc<AsyncMutex<()>>,
    readers: Arc<RwLock<()>>,
}

impl WorkspaceGate {
    pub(crate) async fn lock(&self) -> OwnedMutexGuard<()> {
        self.mutations.clone().lock_owned().await
    }
}

type Locks = HashMap<PathBuf, Weak<WorkspaceGate>>;
static MUTATIONS: LazyLock<Mutex<Locks>> = LazyLock::new(Mutex::default);

pub(crate) fn queue(root: &Path) -> Arc<WorkspaceGate> {
    let mut queues = MUTATIONS.lock().unwrap();
    queues.retain(|_, v| v.strong_count() > 0);
    if let Some(lock) = queues.get(root).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(WorkspaceGate::default());
    queues.insert(root.to_owned(), Arc::downgrade(&lock));
    lock
}

pub fn allowed(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize()?;
    let home = std::env::home_dir().context("no home")?.canonicalize()?;
    let key = std::env::var_os("LLM_HUB_KEY_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/local-llm-hub/key"));
    ensure!(
        path.is_dir()
            && !home.starts_with(&path)
            && !key.canonicalize().unwrap_or(key).starts_with(&path),
        "private root"
    );
    if let Ok(relative) = path.strip_prefix(home) {
        let top = relative
            .iter()
            .next()
            .context("missing workspace")?
            .to_string_lossy();
        ensure!(
            !top.starts_with('.') && top != "Library",
            "private workspace"
        );
    }
    ensure!(
        !path.components().any(|c| c.as_os_str() == ".git"),
        "git metadata is not a workspace"
    );
    Ok(path)
}

fn metadata(work: &Path) -> Result<Vec<PathBuf>> {
    let mut frozen = vec![];
    for dir in work.ancestors() {
        let dot = dir.join(".git");
        if !dot.try_exists()? {
            continue;
        }
        ensure!(!dot.is_symlink(), "invalid git link");
        frozen.push(dot.clone());
        if dot.is_file() {
            let git = dir
                .join(
                    fs::read_to_string(&dot)?
                        .trim()
                        .strip_prefix("gitdir: ")
                        .context("invalid gitdir")?,
                )
                .canonicalize()?;
            let common = git
                .join(fs::read_to_string(git.join("commondir"))?.trim())
                .canonicalize()?;
            ensure!(
                common.file_name().is_some_and(|s| s == ".git")
                    && git.parent() == Some(common.join("worktrees").as_path()),
                "untrusted gitdir"
            );
            allowed(common.parent().context("invalid commondir")?)?;
            ensure!(
                Path::new(fs::read_to_string(git.join("gitdir"))?.trim()).canonicalize()? == dot,
                "invalid git backlink"
            );
            frozen.extend([git, common]);
        }
        break;
    }
    Ok(frozen)
}

#[derive(Clone)]
pub struct LocalSandboxExecutor {
    work: PathBuf,
    snapshots: Arc<tokio::sync::OnceCell<tempfile::TempDir>>,
    isolated: Option<Arc<tempfile::TempDir>>,
    pub(crate) exe: PathBuf,
    pub(crate) frozen: Vec<PathBuf>,
    skills: Vec<PathBuf>,
    pub(crate) gate: Arc<WorkspaceGate>,
    read_only: bool,
    cargo_home: Option<Arc<tempfile::TempDir>>,
}

pub(crate) fn validate_probe(args: &Value) -> Result<()> {
    ensure!(
        args["one_shot"] != true && args.get("operation_id").is_none(),
        "one-shot operations are not allowed in a probe"
    );
    let command = arg(args, "command")?;
    let mut config = Config::current()?;
    if !read_only_inspection(command.trim()) {
        config.deny.push("git".into());
    }
    ensure!(
        config.authorize(command)?.is_none(),
        "Git writes are not allowed in a probe"
    );
    Ok(())
}

impl LocalSandboxExecutor {
    pub fn new(work: &Path, exe: &Path, global: &Catalog, read_only: bool) -> Result<Self> {
        let work = allowed(work)?;
        let frozen = metadata(&work)?;
        let root = frozen.first().and_then(|p| p.parent()).unwrap_or(&work);
        let gate = queue(root);
        let cargo_home = cargo_home()
            .filter(|p| !p.starts_with(&work))
            .and_then(|p| {
                let registry = p.join("registry");
                registry.is_dir().then(|| shared_cargo_home(&registry))
            })
            .transpose()?;
        Ok(Self {
            work,
            snapshots: Default::default(),
            isolated: None,
            exe: exe.canonicalize()?,
            frozen,
            skills: global.roots(),
            gate,
            read_only,
            cargo_home,
        })
    }
    pub fn trust_root(&self) -> &Path {
        self.frozen
            .last()
            .and_then(|path| path.parent())
            .unwrap_or(&self.work)
    }
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
    pub fn work(&self) -> &Path {
        &self.work
    }
    #[cfg(test)]
    pub(crate) fn dummy() -> Self {
        Self {
            work: PathBuf::from("/"),
            snapshots: Default::default(),
            isolated: None,
            exe: PathBuf::from("/"),
            frozen: Vec::new(),
            skills: Vec::new(),
            gate: Default::default(),
            read_only: false,
            cargo_home: None,
        }
    }
    pub async fn catalog(&self) -> Result<Catalog> {
        let output = self.execute("_project_skills", &Value::Null).await?;
        ensure!(output.code == 0, "{}", output.stderr);
        Ok(serde_json::from_str(&output.stdout)?)
    }
    async fn read(&self, path: &Path) -> Result<String> {
        let out = self.execute("read", &json!({"path":path})).await?;
        ensure!(out.code == 0, "{}", out.stderr);
        Ok(out.stdout)
    }
    pub async fn prompt(&self, global: &Catalog, project: &Catalog, input: &str) -> Result<String> {
        let Some(skill) = project.command(input).or_else(|| global.command(input)) else {
            return Ok(input.into());
        };
        let worker = if skill.name == "poteto-mode" {
            Some(self.read(&skill.path.with_file_name("worker.md")).await?)
        } else {
            None
        };
        let text = self.read(&skill.path).await?;
        Ok(expand(skill, &text, worker.as_deref(), input))
    }

    fn prepare(&self, home: &Path, name: &str, args: &Value) -> Result<Access<'_>> {
        let digest = matches!(name, "_digest" | "_nonempty");
        let mut access = Access {
            path: PATH.into(),
            read_only: self.read_only || digest || self.shared_read(name, args),
            skills: if digest { &[] } else { &self.skills },
            frozen: self.frozen.iter().rev().cloned().collect(),
            deny: vec![],
            git: None,
        };
        if name != "bash" {
            return Ok(access);
        }
        let config = Config::current()?;
        let command = arg(args, "command")?;
        access.git = config.authorize(command)?;
        access.deny = config.deny;
        let Some(argv) = &access.git else {
            access.read_only |= read_only_inspection(command.trim());
            access.path = rust_tools(
                &self.work,
                &mut access.frozen,
                self.cargo_home.as_ref().map(|dir| dir.path()),
            )?;
            return Ok(access);
        };
        let dot = self.work.join(".git");
        ensure!(
            !access.read_only
                && self.frozen.as_slice() == std::slice::from_ref(&dot)
                && dot.is_dir()
                && !dot.is_symlink(),
            "Git への書き込みは通常のリポジトリのルートでのみ許可されます"
        );
        access.frozen.clear();
        #[cfg(target_os = "linux")]
        for file in ["config", "hooks"] {
            let p = dot.join(file);
            ensure!(!p.is_symlink(), "invalid Git metadata link");
            if p.try_exists()? {
                access.frozen.push(p);
            }
        }
        if argv[0] == "commit" {
            git_identity(home)?;
        }
        Ok(access)
    }

    #[cfg(target_os = "macos")]
    fn launch(&self, home: &Path, access: &Access) -> Result<Command> {
        let quote = |p: &Path| serde_json::to_string(p).map_err(anyhow::Error::from);
        let mut rules = String::from(
            r#"(version 1)
        (deny default)
        (allow process-exec process-fork sysctl-read file-read-metadata)
        (allow signal (target same-sandbox))
        (allow file-read* (subpath "/usr") (subpath "/bin") (subpath "/System/Library")
          (subpath "/Applications/Xcode.app/Contents/Developer")
          (subpath "/Library/Developer/CommandLineTools") (literal "/private/var/db/xcode_select_link")
          (subpath "/Library/Apple") (subpath "/private/var/db/dyld") (subpath "/private/var/db/icu")
          (subpath "/private/var/db/timezone") (subpath "/opt/homebrew/Cellar")
          (subpath "/opt/homebrew/bin") (literal "/opt/homebrew/etc/gitconfig")
          (literal "/private/etc/ssl/openssl.cnf")
          (literal "/dev/urandom") (literal "/dev/random") (literal "/") (literal "/private/tmp"))
        (allow file-read* file-write* (literal "/dev/null"))
        (allow file-write* (literal "/dev/stdout") (literal "/dev/stderr") (subpath "/dev/fd"))"#,
        );
        rules += &format!(
            "(allow file-read* (literal {}) (subpath {}))",
            quote(&self.exe)?,
            quote(&self.work)?
        );
        // Why: git needs getcwd to work below the repository root. Literals expose directory names, not sibling contents.
        if let Some(root) = self.frozen.first().and_then(|git| git.parent()) {
            for dir in self.work.ancestors().skip(1) {
                if !dir.starts_with(root) {
                    break;
                }
                rules += &format!("(allow file-read* (literal {}))", quote(dir)?);
            }
        }
        rules += &format!("(allow file-read* file-write* (subpath {}))", quote(home)?);
        if access.git.is_some() {
            for path in [
                "index",
                "index.lock",
                "COMMIT_EDITMSG",
                "HEAD",
                "HEAD.lock",
                "objects",
                "logs",
                "refs/heads",
            ] {
                rules += &format!(
                    "(allow file-write* (subpath {}))",
                    quote(&self.frozen[0].join(path))?
                );
            }
        } else if !access.read_only {
            rules += &format!("(allow file-write* (subpath {}))", quote(&self.work)?);
        }
        for p in access.skills.iter().chain(&access.frozen) {
            let p = quote(p)?;
            rules += &format!("(allow file-read* (subpath {p}))(deny file-write* (subpath {p}))");
        }
        rules += &format!("(deny file-write* (literal {}))", quote(&self.exe)?);
        rules += &format!(
            "(deny file-read* file-write* (subpath {}))",
            quote(&self.work.join(".worktree"))?
        );
        for name in &access.deny {
            let name = name.replace('.', "[.]").replace('+', "[+]");
            rules += &format!(r#"(deny process-exec (regex #"/{name}$"))"#);
        }
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.env_clear().env("PATH", &access.path);
        if let Some(sdk) = [
            "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
            "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
        ].into_iter().find(|path| Path::new(path).is_dir()) {
            cmd.env("SDKROOT", sdk);
        }
        // Why: On a real machine, DYLD_* is removed when /bin/bash starts, so pass SORYU_RUST_LIB and let bash export it after startup.
        if access.git.is_none()
            && let Some(root) = TOOLCHAIN.as_ref()
            && access.frozen.contains(root)
            && root.join("lib").join("libLLVM.dylib").is_file()
        {
            cmd.env("SORYU_RUST_LIB", root.join("lib"));
        }
        cmd.arg("-p").arg(rules).arg(&self.exe);
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    fn launch(&self, home: &Path, access: &Access) -> Result<Command> {
        let mut cmd = Command::new("bwrap");
        // Why: Only programs inside the sandbox should search the extra toolchain paths.
        cmd.env_clear().env("PATH", PATH);
        cmd.args(["--unshare-all", "--die-with-parent", "--new-session"]);
        cmd.args(["--setenv", "PATH"]).arg(&access.path);
        for d in [
            "/usr",
            "/bin",
            "/lib",
            "/lib64",
            "/sbin",
            "/etc/ld.so.cache",
            "/etc/alternatives",
        ] {
            cmd.args(["--ro-bind-try", d, d]);
        }
        // Why: Instead of mounting procfs, keep it absent so nested Linux sandboxes work without host process access.
        cmd.args(["--dev", "/dev", "--tmpfs", "/tmp"]);
        cmd.arg("--bind").arg(home).arg(home);
        cmd.arg(if access.read_only || access.git.is_some() {
            "--ro-bind"
        } else {
            "--bind"
        })
        .arg(&self.work)
        .arg(&self.work);
        if access.git.is_some() {
            cmd.arg("--bind").arg(&self.frozen[0]).arg(&self.frozen[0]);
        }
        let other = self.work.join(".worktree");
        if other.is_dir() {
            cmd.arg("--tmpfs").arg(other);
        }
        for path in access.skills.iter().chain(&access.frozen) {
            cmd.arg("--ro-bind").arg(path).arg(path);
        }
        if access.path != PATH
            && let Some(root) = TOOLCHAIN.as_ref()
        {
            cmd.args(["--setenv", "LD_LIBRARY_PATH"])
                .arg(root.join("lib"));
            let host = format!("{}-unknown-linux-gnu", env::consts::ARCH);
            let bin = root.join("lib/rustlib").join(host).join("bin");
            let lld = bin.join("rust-lld");
            let wrapper = bin.join("gcc-ld/ld.lld");
            if lld.is_file() && wrapper.is_file() {
                // Why: Bypass lld-wrapper's /proc/self/exe lookup without exposing /proc
                // or overriding project rustflags through the environment.
                cmd.arg("--ro-bind").arg(lld).arg(wrapper);
            }
        }
        for dir in env::split_paths(&access.path) {
            for name in &access.deny {
                let exe = dir.join(name);
                if exe.is_file() {
                    cmd.args(["--ro-bind", "/dev/null"]).arg(exe);
                }
            }
        }
        cmd.arg("--ro-bind")
            .arg(&self.exe)
            .arg("/soryu")
            .arg("--chdir")
            .arg(&self.work)
            .args(["--", "/soryu"]);
        Ok(cmd)
    }

    pub(crate) async fn run(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        self.run_guarded(name, args, None)
            .await?
            .context("unexpected reservation")
    }

    async fn run_guarded(
        &self,
        name: &str,
        args: &Value,
        once: Option<&crate::epistemic::OneShotLedger>,
    ) -> Result<Option<ToolOutput>> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().canonicalize()?;
        // Why: Keep dot-prefixed temporary files out of the home root, where allowed() treats them as private workspaces.
        let tmpdir = home.join("tmp");
        fs::create_dir(&tmpdir)?;
        let access = match self.prepare(&home, name, args) {
            Ok(access) => access,
            Err(error) => return Ok(Some(ToolOutput::failure(format!("{error:#}")))),
        };
        let mut input = tempfile::tempfile()?;
        let request = match &access.git {
            Some(argv) => json!({"git":argv}),
            None => json!({"name":name, "arguments":args}),
        };
        serde_json::to_writer(&mut input, &request)?;
        input.rewind()?;
        let out = tempfile::tempfile()?;
        let err = tempfile::tempfile()?;
        let mut child = self.launch(&home, &access)?;
        child
            .arg("exec-tool")
            .env("HOME", &home)
            .env("TMPDIR", &tmpdir)
            .env("SORYU_BOXED", "1")
            .env("CARGO_NET_OFFLINE", "true")
            .env("LANG", "en_US.UTF-8")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(input)
            .stdout(out.try_clone()?)
            .stderr(err.try_clone()?)
            .current_dir(&self.work)
            .process_group(0)
            .kill_on_drop(true);
        if name == "bash"
            && access.git.is_none()
            && let Some(dir) = &self.cargo_home
        {
            child.env("CARGO_HOME", dir.path());
        }
        if let Some(once) = once
            && !once.admit()?
        {
            return Ok(None);
        }
        let mut child = child.spawn().context("cannot start sandbox")?;
        let group = Group {
            pid: child.id().context("missing sandbox pid")? as i32,
            #[cfg(target_os = "macos")]
            scan_descendants: !matches!(
                name,
                "read"
                    | "edit"
                    | "write"
                    | "ls"
                    | "todolist"
                    | "_digest"
                    | "_nonempty"
                    | "_project_skills"
            ),
        };
        // Why: The boxed tool stops at the limit itself; the extra seconds let it write its partial output.
        let result = timeout(Duration::from_secs(seconds(args) + 2), child.wait()).await;
        drop(group);
        let Ok(status) = result else {
            let _ = child.kill().await;
            let partial = captured(out, CAP * 6)
                .ok()
                .and_then(|out| serde_json::from_slice(&out).ok());
            let mut output: ToolOutput = partial.unwrap_or_else(|| ToolOutput {
                code: 124,
                stdout: String::new(),
                stderr: "command timed out".into(),
                read_only: false,
                revision: None,
            });
            output.read_only = access.read_only;
            return Ok(Some(output));
        };
        let status = status?;
        // Why: The worker itself exits with 0 or 1. A signal, which bwrap reports as 128+n, means the command killed it.
        let killed = std::os::unix::process::ExitStatusExt::signal(&status)
            .map(|signal| 128 + signal)
            .or(status.code().filter(|code| *code > 128));
        if let Some(code) = killed {
            return Ok(Some(ToolOutput {
                code,
                stdout: String::new(),
                stderr:
                    "the command terminated its own execution environment before producing output"
                        .into(),
                read_only: access.read_only,
                revision: None,
            }));
        }
        ensure!(
            status.success(),
            "sandbox failed: {}",
            String::from_utf8_lossy(&captured(err, 65536)?)
        );
        if name == "_project_skills" {
            // Why: Skipped project skills are reported on the boxed stderr, which is otherwise dropped.
            eprint!("{}", String::from_utf8_lossy(&captured(err, 65536)?));
        }
        let mut output: ToolOutput = serde_json::from_slice(&captured(out, CAP * 6)?)?;
        output.read_only = access.read_only;
        Ok(Some(output))
    }
}

struct Group {
    pid: i32,
    #[cfg(target_os = "macos")]
    scan_descendants: bool,
}
impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if self.scan_descendants {
            // Why: Instead of killpg alone, include descendants which started their own session.
            if let Ok(ps) = std::process::Command::new("/bin/ps")
                .args(["-axo", "pid=,ppid="])
                .output()
            {
                let mut children = std::collections::HashSet::from([self.pid]);
                let text = String::from_utf8_lossy(&ps.stdout);
                loop {
                    let old = children.len();
                    for line in text.lines() {
                        let mut ids = line
                            .split_whitespace()
                            .filter_map(|s| s.parse::<i32>().ok());
                        if let (Some(pid), Some(parent)) = (ids.next(), ids.next())
                            && children.contains(&parent)
                        {
                            children.insert(pid);
                        }
                    }
                    if children.len() == old {
                        break;
                    }
                }
                for pid in children {
                    if pid != self.pid {
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
        unsafe {
            libc::killpg(self.pid, libc::SIGKILL);
        }
    }
}

impl ToolExecutor for LocalSandboxExecutor {
    fn shared_read(&self, name: &str, args: &Value) -> bool {
        match name {
            "read" | "ls" | "grep" | "glob" | "todolist" => true,
            "bash" => {
                args["probe"] != true
                    && args["one_shot"] != true
                    && args.get("operation_id").is_none()
                    && args["command"]
                        .as_str()
                        .is_some_and(|cmd| read_only_inspection(cmd.trim()))
            }
            _ => false,
        }
    }

    async fn execute_bash(
        &self,
        args: &Value,
        once: &crate::epistemic::OneShotLedger,
    ) -> Result<Option<ToolOutput>> {
        self.bash(args, Some(once)).await
    }

    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        if name == "bash" {
            self.bash(args, None)
                .await?
                .context("unexpected reservation")
        } else if matches!(name, "write" | "edit") {
            let _guard = self.gate.lock().await;
            self.run(name, args).await
        } else {
            let _guard = self.gate.readers.read().await;
            self.run(name, args).await
        }
    }
}

impl LocalSandboxExecutor {
    async fn bash(
        &self,
        args: &Value,
        once: Option<&crate::epistemic::OneShotLedger>,
    ) -> Result<Option<ToolOutput>> {
        if args["probe"] != true {
            let _guard = self.gate.lock().await;
            return self.run_guarded("bash", args, once).await;
        }
        if once.is_some_and(|ledger| ledger.required()) {
            return Ok(None);
        }
        if let Err(error) = validate_probe(args) {
            return Ok(Some(ToolOutput::failure(error)));
        }
        let copy = self.isolate("probe", &WsCheckpointId::new()).await?;
        let mut result = copy.run_guarded("bash", args, once).await?;
        if let Some(output) = &mut result {
            output.read_only = true;
        }
        Ok(result)
    }

    async fn isolate(&self, operation: &'static str, id: &WsCheckpointId) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        self.transaction(operation, id, None, Some(dir.path()), &[])
            .await?;
        let work = allowed(&dir.path().join("work"))?;
        Ok(Self {
            gate: queue(&work),
            work,
            isolated: Some(Arc::new(dir)),
            skills: vec![],
            frozen: vec![],
            ..self.clone()
        })
    }

    pub fn persist_isolated(&mut self) -> Result<PathBuf> {
        let dir = self.isolated.take().context("not an isolated workspace")?;
        match Arc::try_unwrap(dir) {
            Ok(dir) => {
                let _ = dir.keep();
                Ok(self.work.clone())
            }
            Err(dir) => {
                self.isolated = Some(dir);
                anyhow::bail!("workspace is still shared")
            }
        }
    }

    async fn transaction(
        &self,
        operation: &'static str,
        id: &WsCheckpointId,
        other: Option<&WsCheckpointId>,
        dest: Option<&Path>,
        paths: &[String],
    ) -> Result<String> {
        let store = self
            .snapshots
            .get_or_try_init(|| async { tempfile::tempdir() })
            .await?
            .path()
            .canonicalize()?;
        let key = id.key()?.to_string();
        let dest = dest.map(Path::to_owned);
        let cwd = match operation {
            "preserve" => dest.as_deref().context("missing preservation directory")?,
            _ => &self.work,
        };
        let mut command = std::process::Command::new("/bin/bash");
        command
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("operation", operation)
            .env("store", &store)
            .env("key", &key)
            .env("public_paths", paths.join("\n"))
            .env("results", "")
            .args(["-c", workspace::transaction(operation)]);
        if let Some(other) = other {
            command.env("other", other.key()?.to_string());
        }
        if let Some(dest) = &dest {
            command.env("dest", dest);
        }
        let guard = if matches!(operation, "checkpoint" | "commit" | "probe") {
            // Why: Waiting for a long mutation must not block other sessions' catalog reads.
            let mutation = self.gate.lock().await;
            let readers = self.gate.readers.clone().write_owned().await;
            Some((mutation, readers))
        } else {
            None
        };
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            if operation != "preserve" {
                ensure!(owner.work.canonicalize()? == owner.work, "workspace moved");
            }
            #[cfg(target_os = "macos")]
            if matches!(operation, "checkpoint" | "spawn")
                && workspace::try_clone_checkpoint(&owner.work, &store, &key, dest.as_deref())?
            {
                return Ok(String::new());
            }
            let mut result = command.output()?;
            if operation == "commit" && result.status.code().is_none() {
                result = command.env("operation", "recover").output()?;
            }
            ensure!(
                result.status.success(),
                "workspace {operation} failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            Ok(String::from_utf8_lossy(&result.stdout).into_owned())
        })
        .await?
    }
}

impl TransactionalWorkspace for LocalSandboxExecutor {
    type Isolated = Self;
    async fn checkpoint(&self) -> Result<WsCheckpointId> {
        let id = WsCheckpointId::new();
        self.transaction("checkpoint", &id, None, None, &[]).await?;
        Ok(id)
    }
    async fn public_checkpoint(
        &self,
        base: &WsCheckpointId,
        paths: &[String],
    ) -> Result<WsCheckpointId> {
        let id = WsCheckpointId::new();
        self.transaction("public", &id, Some(base), None, paths)
            .await?;
        Ok(id)
    }
    async fn commit_cas(&self, base: &WsCheckpointId, winner: &WsCheckpointId) -> Result<()> {
        ensure!(!self.read_only, "read-only workspace");
        self.transaction("commit", base, Some(winner), None, &[])
            .await?;
        Ok(())
    }
    fn recovery_store(&self) -> Option<&Path> {
        self.snapshots.get().map(|dir| dir.path())
    }
    async fn preserve(&self, base: &WsCheckpointId, winner: &WsCheckpointId) -> Result<String> {
        let dir = tempfile::Builder::new()
            .prefix("soryu-blocked-")
            .tempdir()?;
        let path = self
            .transaction("preserve", base, Some(winner), Some(dir.path()), &[])
            .await?;
        let _ = dir.keep();
        Ok(path)
    }
    async fn spawn_isolated(&self, id: &WsCheckpointId) -> Result<Self> {
        self.isolate("spawn", id).await
    }
    async fn diff_stats(
        &self,
        base: &WsCheckpointId,
        target: &WsCheckpointId,
    ) -> Result<workspace::DiffStats> {
        let patch = tempfile::NamedTempFile::new()?;
        self.transaction("stats", base, Some(target), Some(patch.path()), &[])
            .await?;
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut input = patch.reopen()?;
            let mut stats = workspace::PatchStats::new()?;
            let mut buf = vec![0; 1024 * 1024];
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    return stats.finish();
                }
                stats.push(&buf[..n])?;
            }
        })
        .await?
    }
    async fn diff_text(&self, base: &WsCheckpointId, target: &WsCheckpointId) -> Result<String> {
        workspace::normalize(
            self.transaction("diff", base, Some(target), None, &[])
                .await?,
            base,
            target,
        )
    }
}

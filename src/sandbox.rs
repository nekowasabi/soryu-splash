use crate::{
    skills::{Catalog, expand},
    tools::{CAP, ToolExecutor, ToolOutput, captured, seconds},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::Seek,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
use tokio::{process::Command, sync::Mutex as AsyncMutex, time::timeout};

type Locks = HashMap<PathBuf, Weak<AsyncMutex<()>>>;
static MUTATIONS: LazyLock<Mutex<Locks>> = LazyLock::new(Mutex::default);

pub(crate) fn queue(root: &Path) -> Arc<AsyncMutex<()>> {
    let mut queues = MUTATIONS.lock().unwrap();
    queues.retain(|_, v| v.strong_count() > 0);
    if let Some(lock) = queues.get(root).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(AsyncMutex::new(()));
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
    pub(crate) exe: PathBuf,
    pub(crate) frozen: Vec<PathBuf>,
    skills: Vec<PathBuf>,
    pub(crate) gate: Arc<AsyncMutex<()>>,
    read_only: bool,
}

impl LocalSandboxExecutor {
    pub fn new(work: &Path, exe: &Path, global: &Catalog, read_only: bool) -> Result<Self> {
        let work = allowed(work)?;
        let frozen = metadata(&work)?;
        let root = frozen.first().and_then(|p| p.parent()).unwrap_or(&work);
        let gate = queue(root);
        Ok(Self {
            work,
            exe: exe.canonicalize()?,
            frozen,
            skills: global.roots(),
            gate,
            read_only,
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

    #[cfg(target_os = "macos")]
    fn launch(&self, home: &Path) -> Result<Command> {
        let quote = |p: &Path| serde_json::to_string(p).map_err(anyhow::Error::from);
        let mut rules = String::from(
            r#"(version 1)
        (deny default)
        (allow process-exec process-fork sysctl-read file-read-metadata)
        (allow file-read* (subpath "/usr") (subpath "/bin") (subpath "/System/Library")
          (subpath "/Applications/Xcode.app/Contents/Developer")
          (subpath "/Library/Developer/CommandLineTools") (literal "/private/var/db/xcode_select_link")
          (subpath "/Library/Apple") (subpath "/private/var/db/dyld") (subpath "/private/var/db/icu")
          (subpath "/private/var/db/timezone") (subpath "/opt/homebrew/Cellar")
          (subpath "/opt/homebrew/bin") (literal "/opt/homebrew/etc/gitconfig")
          (literal "/dev/urandom") (literal "/dev/random") (literal "/") (literal "/private/tmp"))
        (allow file-read* file-write* (literal "/dev/null"))"#,
        );
        rules += &format!(
            "(allow file-read* (literal {}) (subpath {}))",
            quote(&self.exe)?,
            quote(&self.work)?
        );
        rules += &format!("(allow file-read* file-write* (subpath {}))", quote(home)?);
        if !self.read_only {
            rules += &format!("(allow file-write* (subpath {}))", quote(&self.work)?);
        }
        for p in self.skills.iter().chain(&self.frozen) {
            let p = quote(p)?;
            rules += &format!("(allow file-read* (subpath {p}))(deny file-write* (subpath {p}))");
        }
        rules += &format!("(deny file-write* (literal {}))", quote(&self.exe)?);
        rules += &format!(
            "(deny file-read* file-write* (subpath {}))",
            quote(&self.work.join(".worktree"))?
        );
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p").arg(rules).arg(&self.exe);
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    fn launch(&self, home: &Path) -> Result<Command> {
        let mut cmd = Command::new("bwrap");
        cmd.args(["--unshare-all", "--die-with-parent", "--new-session"]);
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
        cmd.arg(if self.read_only {
            "--ro-bind"
        } else {
            "--bind"
        })
        .arg(&self.work)
        .arg(&self.work);
        let other = self.work.join(".worktree");
        if other.is_dir() {
            cmd.arg("--tmpfs").arg(other);
        }
        for path in self.skills.iter().chain(self.frozen.iter().rev()) {
            cmd.arg("--ro-bind").arg(path).arg(path);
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
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().canonicalize()?;
        let mut input = tempfile::tempfile()?;
        serde_json::to_writer(&mut input, &json!({"name":name,"arguments":args}))?;
        input.rewind()?;
        let out = tempfile::tempfile()?;
        let err = tempfile::tempfile()?;
        let mut child = self
            .launch(&home)?
            .arg("exec-tool")
            .env_clear()
            .env("HOME", &home)
            .env("TMPDIR", &home)
            .env("SORYU_BOXED", "1")
            .env(
                "PATH",
                if cfg!(target_os="macos"){"/Applications/Xcode.app/Contents/Developer/usr/bin:/Library/Developer/CommandLineTools/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin"}else{"/usr/bin:/bin:/usr/sbin:/sbin"},
            )
            .env("LANG", "en_US.UTF-8")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(input)
            .stdout(out.try_clone()?)
            .stderr(err.try_clone()?)
            .current_dir(&self.work)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .context("cannot start sandbox")?;
        let group = Group(child.id().context("missing sandbox pid")? as i32);
        let result = timeout(Duration::from_secs(seconds(args)), child.wait()).await;
        drop(group);
        let Ok(status) = result else {
            let _ = child.kill().await;
            return Ok(ToolOutput {
                code: 124,
                stdout: String::new(),
                stderr: "command timed out".into(),
            });
        };
        ensure!(
            status?.success(),
            "sandbox failed: {}",
            String::from_utf8_lossy(&captured(err, 65536)?)
        );
        Ok(serde_json::from_slice(&captured(out, CAP * 6)?)?)
    }
}

struct Group(i32);
impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            // Why: Instead of killpg alone, include descendants which started their own session.
            if let Ok(ps) = std::process::Command::new("/bin/ps")
                .args(["-axo", "pid=,ppid="])
                .output()
            {
                let mut children = std::collections::HashSet::from([self.0]);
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
                    if pid != self.0 {
                        unsafe {
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
        unsafe {
            libc::killpg(self.0, libc::SIGKILL);
        }
    }
}

impl ToolExecutor for LocalSandboxExecutor {
    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        let _guard = if matches!(name, "write" | "edit" | "bash") {
            Some(self.gate.lock().await)
        } else {
            None
        };
        self.run(name, args).await
    }
}

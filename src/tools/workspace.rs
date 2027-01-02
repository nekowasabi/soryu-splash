use super::ToolExecutor;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io::{self, Write},
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WsCheckpointId(pub String);

impl WsCheckpointId {
    pub(crate) fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    pub(crate) fn key(&self) -> Result<Uuid> {
        Ok(Uuid::parse_str(&self.0)?)
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct DiffStats {
    pub files_changed: u32,
    pub changed_bytes: u64,
    pub zstd_diff_bytes: u64,
}

pub trait TransactionalWorkspace: ToolExecutor + Sized {
    type Isolated: ToolExecutor + Send + Sync + 'static;
    fn set_deadline(&mut self, _deadline: Option<tokio::time::Instant>) {}
    fn checkpoint(&self) -> impl Future<Output = Result<WsCheckpointId>> + Send;
    fn public_checkpoint(
        &self,
        _base: &WsCheckpointId,
        _paths: &[String],
    ) -> impl Future<Output = Result<WsCheckpointId>> + Send {
        async { anyhow::bail!("public input isolation unavailable") }
    }
    fn commit_cas(
        &self,
        base: &WsCheckpointId,
        winner: &WsCheckpointId,
    ) -> impl Future<Output = Result<()>> + Send;
    fn recovery_store(&self) -> Option<&std::path::Path> {
        None
    }
    fn preserve(
        &self,
        base: &WsCheckpointId,
        winner: &WsCheckpointId,
    ) -> impl Future<Output = Result<String>> + Send {
        self.diff_text(base, winner)
    }
    fn spawn_isolated(
        &self,
        id: &WsCheckpointId,
    ) -> impl Future<Output = Result<Self::Isolated>> + Send;
    fn diff_text(
        &self,
        base: &WsCheckpointId,
        target: &WsCheckpointId,
    ) -> impl Future<Output = Result<String>> + Send;
    fn diff_stats(
        &self,
        base: &WsCheckpointId,
        target: &WsCheckpointId,
    ) -> impl Future<Output = Result<DiffStats>> + Send {
        async move {
            let mut stats = PatchStats::new()?;
            stats.push(self.diff_text(base, target).await?.as_bytes())?;
            stats.finish()
        }
    }
}

#[derive(Default)]
struct ByteCount(u64);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct PatchStats {
    encoder: zstd::stream::write::Encoder<'static, ByteCount>,
    paths: HashSet<Vec<u8>>,
    header: Vec<u8>,
    changed: u64,
    hunk: bool,
    seen: bool,
}

impl PatchStats {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            encoder: zstd::stream::write::Encoder::new(ByteCount::default(), 1)?,
            paths: HashSet::new(),
            header: Vec::new(),
            changed: 0,
            hunk: false,
            seen: false,
        })
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.seen |= !bytes.is_empty();
        self.encoder.write_all(bytes)?;
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let at_start = self.header.is_empty();
            // Why: A single binary line can span many chunks. Only headers need buffering.
            let room = 16384 - self.header.len();
            self.header.extend_from_slice(&part[..room.min(part.len())]);
            if self.hunk && matches!(self.header[0], b'+' | b'-') {
                self.changed += (part.len() - usize::from(at_start)) as u64;
            }
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = self.header.strip_suffix(b"\n").unwrap_or(&self.header);
            if let Some(path) = line.strip_prefix(b"file ") {
                self.paths.insert(path.to_vec());
                self.hunk = false;
            } else if let Some(mode) = line.strip_prefix(b"mode ") {
                if let Some(path) = mode.splitn(2, |b| *b == b' ').nth(1) {
                    self.paths.insert(path.to_vec());
                }
                self.hunk = false;
            } else if line.starts_with(b"@@ ") {
                self.hunk = true;
            } else if line.starts_with(b"\\ No newline") {
                self.changed = self.changed.saturating_sub(1);
            }
            self.header.clear();
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<DiffStats> {
        Ok(DiffStats {
            files_changed: self.paths.len() as u32,
            changed_bytes: self.changed,
            zstd_diff_bytes: if self.seen {
                self.encoder.finish()?.0
            } else {
                0
            },
        })
    }
}

// Why: APFS can clone a directory in one call. cp -c visits each file in a Cargo build.
#[cfg(target_os = "macos")]
pub(crate) fn try_clone_checkpoint(
    work: &std::path::Path,
    store: &std::path::Path,
    key: &str,
    dest: Option<&std::path::Path>,
) -> Result<bool> {
    use std::{ffi::CString, fs, os::unix::fs::MetadataExt, path::Path};

    fn clone_entry(src: &Path, dst: &Path) -> Result<bool> {
        const CLONE_NOFOLLOW: u32 = 1;
        const CLONE_ACL: u32 = 4;
        const CLONE_NOFOLLOW_ANY: u32 = 8;
        let flags = CLONE_NOFOLLOW | CLONE_ACL | CLONE_NOFOLLOW_ANY;
        let src = CString::new(src.as_os_str().as_encoded_bytes())?;
        let dst = CString::new(dst.as_os_str().as_encoded_bytes())?;
        Ok(unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), flags) } == 0)
    }

    if store.starts_with(work) || store.is_symlink() {
        return Ok(false);
    }
    let saved = store.join(key);
    if let Some(dest) = dest {
        return Ok(saved.join("ready").is_file()
            && clone_entry(&saved.join("work"), &dest.canonicalize()?.join("work"))?);
    }
    let origin = work.metadata()?;
    let stage = tempfile::tempdir_in(store)?;
    let output = stage.path().join("work");
    fs::create_dir(&output)?;
    for entry in fs::read_dir(work)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_str(), Some(".git" | ".audit" | ".worktree")) {
            continue;
        }
        if !clone_entry(&entry.path(), &output.join(name))? {
            return Ok(false);
        }
    }
    fs::write(
        store.join(format!(".origin-{key}")),
        format!("{}:{}\n", origin.dev(), origin.ino()),
    )?;
    fs::write(stage.path().join("ready"), [])?;
    fs::rename(stage.path(), saved)?;
    Ok(true)
}

pub(crate) fn transaction(operation: &str) -> &'static str {
    if !matches!(operation, "commit" | "recover") {
        return TRANSACTION;
    }
    concat!(
        r#"
set -eo pipefail
[[ "$PWD" != / && "$store" != "$PWD"/* && -d "$store" && ! -L "$store" ]]
publish() {
    python3 -I -B - "$store/$key" "$store/$other" "$results" "$@" <<'SORYU_COMMIT'
"#,
        include_str!("commit.py"),
        r#"
SORYU_COMMIT
}
if [[ "$operation" == recover ]]; then
    publish recover
elif ! publish; then
    journal="$store/.cas-$key-$other"
    [[ -f "$journal/scratch" || -f "$journal/committed" ]] || exit 1
    publish recover
fi
"#
    )
}

// Why: Harbor and the local fallback must copy files on the filesystem that owns the workspace.
const TRANSACTION: &str = r#"
set -eo pipefail
shopt -s nullglob dotglob
export LC_ALL=C
[[ "$PWD" != / && "$store" != "$PWD"/* && -d "$store" && ! -L "$store" ]]
if [[ "$OSTYPE" == darwin* ]]; then
    copy=(/bin/cp -cRpP)
else
    copy=(cp --reflink=auto -a)
fi
entries() {
    files=()
    for path in "$1"/*; do
        case "${path##*/}" in .git|.audit|.worktree) continue ;; esac
        files+=("$path")
    done
}
snapshot() {
    mkdir "$2"
    entries "$1"
    if ((${#files[@]})); then "${copy[@]}" "${files[@]}" "$2/"; fi
}
src="$store/$key"
case "$operation" in
    public)
        [[ -f "$store/$other/ready" ]]
        mkdir -p "$src/work"
        cd "$store/$other/work"
        while IFS= read -r path; do
            [[ -n "$path" && "$path" != /* && "/$path" != */.* ]] || continue
            parent="$path"
            while [[ "$parent" == */* ]]; do
                parent=${parent%/*}
                [[ ! -L "$parent" ]] || continue 2
            done
            [[ -f "$path" && ! -L "$path" ]] || continue
            mkdir -p "$(dirname "$src/work/$path")"
            cp -pP "./$path" "$src/work/$path"
        done <<< "$public_paths"
        touch "$src/ready"
        ;;
    probe)
        snapshot "$PWD" "$dest/work"
        if [[ -n "$results" && -d "$results" ]]; then
            [[ ! -L "$results" ]]
            snapshot "$results" "$dest/root/results"
        fi
        ;;
    checkpoint)
        mkdir "$src"
        roots=(.)
        if [[ -n "$results" && -d "$results" ]]; then roots+=("$results"); fi
        if [[ "$OSTYPE" == darwin* ]]; then
            stat -f '%d:%i' "${roots[@]}" > "$store/.origin-$key"
        else
            stat -c '%d:%i' "${roots[@]}" > "$store/.origin-$key"
        fi
        snapshot "$PWD" "$src/work"
        if [[ -n "$results" && -d "$results" ]]; then
            [[ ! -L "$results" ]]
            snapshot "$results" "$src/results"
        fi
        touch "$src/ready"
        ;;
    spawn)
        [[ -f "$src/ready" ]]
        "${copy[@]}" "$src/work" "$dest/work"
        if [[ -d "$src/results" ]]; then
            "${copy[@]}" "$src/results" "$dest/root/results"
        fi
        ;;
    preserve)
        [[ -f "$src/ready" && -f "$store/$other/ready" ]]
        if [[ -n "$dest" ]]; then
            "${copy[@]}" "$src" "$dest/base"
            "${copy[@]}" "$store/$other" "$dest/winner"
            printf '%s' "$dest"
        else
            tar -C "$store" -cf "$store/blocked.tar" "$key" "$other"
            printf '%s' "$store/blocked.tar"
        fi
        ;;
    diff|stats)
        cd "$store"
        [[ -f "$key/ready" && -f "$other/ready" ]]
        manifest() (
            cd "$1"
            if [[ "$OSTYPE" == darwin* ]]; then
                find . ! -type d -exec stat -f '%p %N' {} +
            else
                find . ! -type d -exec stat -c '%f %n' {} +
            fi
        )
        stage=$(mktemp -d "$store/diff.XXXXXXXX")
        trap 'rm -rf "$stage"' EXIT
        manifest "$key" | sort > "$stage/a"
        manifest "$other" | sort > "$stage/b"
        modes() {
            { diff -U0 "$stage/a" "$stage/b" || [[ $? == 1 ]]; } | sed -n 's/^\([-+][0-9a-f]*\) \.\//mode \1 /p'
        }
        if [[ "$operation" == stats ]]; then
            modes > "$dest"
            # Why: Normalize headers before compression so timestamps and UUIDs cannot break a tie.
            { diff -rauN --no-dereference "$key" "$other" || [[ $? == 1 ]]; } |
                sed -e '/^diff /{' -e "s|^diff .* $key/\(.*\) $other/.*|file \1|" \
                    -e n -e N -e d -e '}' -e "s|^Symbolic links $key/\(.*\) and $other/.*|file \1|" >> "$dest"
            wc -c < "$dest"
        else
            { modes; diff -ruN --no-dereference "$key" "$other" || [[ $? == 1 ]]; } |
                { head -c 4194304; cat >/dev/null; }
        fi
        ;;
esac
"#;

pub(crate) fn normalize(
    diff: String,
    base: &WsCheckpointId,
    target: &WsCheckpointId,
) -> Result<String> {
    let mut text = String::new();
    let prefix = format!("{}/", base.0);
    let separator = format!(" {}/", target.0);
    let mut headers = 0;
    for line in diff.lines() {
        if line.starts_with("diff ")
            || line.starts_with("Binary files ")
            || line.starts_with("Symbolic links ")
            || line.starts_with("Files ")
        {
            if let Some((_, suffix)) = line.split_once(&prefix) {
                let path = suffix.split_once(&separator).map_or(suffix, |(p, _)| p);
                text.push_str("file ");
                text.push_str(if line.starts_with("diff ") {
                    path
                } else {
                    path.strip_suffix(" and").unwrap_or(path)
                });
                text.push('\n');
            }
            headers = if line.starts_with("diff ") { 2 } else { 0 };
            if headers == 0 {
                text.push_str(line.split_whitespace().next().unwrap_or("Files"));
                text.push_str(" differ\n");
            }
        } else if headers > 0 && (line.starts_with("+++ ") || line.starts_with("--- ")) {
            headers -= 1;
        } else {
            text.push_str(line);
            text.push('\n');
        }
    }
    Ok(text)
}

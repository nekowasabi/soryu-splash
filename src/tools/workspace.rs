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
    fn checkpoint(&self) -> impl Future<Output = Result<WsCheckpointId>> + Send;
    fn restore(&self, id: &WsCheckpointId) -> impl Future<Output = Result<()>> + Send;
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

// Why: Both executors run the same transaction in the filesystem that owns the workspace.
pub(crate) const TRANSACTION: &str = r#"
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
    checkpoint)
        mkdir "$src"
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
    restore)
        [[ -f "$src/ready" && -d "$src/work" ]]
        stage=$(mktemp -d "$store/stage.XXXXXXXX")
        "${copy[@]}" "$src/work" "$stage/work"
        roots=("$PWD")
        names=(work)
        if [[ -n "$results" && ( -d "$src/results" || -d "$results" ) ]]; then
            [[ ! -L "$results" ]]
            if [[ -d "$src/results" ]]; then
                "${copy[@]}" "$src/results" "$stage/results"
            else
                mkdir "$stage/results"
            fi
            mkdir -p "$results"
            roots+=("$results")
            names+=(results)
        fi
        mkdir "$stage/old"
        old=()
        new=()
        rollback() {
            trap - EXIT
            for ((j=${#new[@]}-1; j>=0; j--)); do mv "${new[j]}" "$stage/new$j"; done
            for ((j=${#old[@]}-1; j>=0; j--)); do mv "$stage/old/$j" "${old[j]}"; done
        }
        trap rollback EXIT
        for i in "${!roots[@]}"; do
            root=${roots[i]}
            entries "$root"
            for path in "${files[@]}"; do
                mv "$path" "$stage/old/${#old[@]}"
                old+=("$path")
            done
            for path in "$stage/${names[i]}"/*; do
                mv "$path" "$root/"
                new+=("$root/${path##*/}")
            done
        done
        if [[ -n "$results" && ! -d "$src/results" && -d "$results" ]]; then
            rmdir "$results"
        fi
        trap - EXIT
        rm -rf "$stage"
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

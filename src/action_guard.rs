use crate::types::SegmentId;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Key {
    tool: String,
    args: String,
    tree: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Seen {
    key: Key,
    turn: u64,
    source: SegmentId,
    refused: bool,
    #[serde(skip)]
    shared_scan: bool,
}

const MAX_DISTINCT_TREES: usize = 8;

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct ActionLoopGuard {
    history: VecDeque<Seen>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Run,
    Block { source: SegmentId, escalate: bool },
}

impl ActionLoopGuard {
    fn args_key(args: &Value) -> String {
        let mut canonical = args.clone();
        canonical.sort_all_objects();
        blake3::hash(canonical.to_string().as_bytes())
            .to_hex()
            .to_string()
    }

    pub(crate) fn share_read(
        &mut self,
        turn: u64,
        tool: &str,
        args: &Value,
        tree: &str,
        source: SegmentId,
    ) -> bool {
        let args = Self::args_key(args);
        if self
            .history
            .iter()
            .any(|hit| hit.key.tool == tool && hit.key.args == args && hit.key.tree == tree)
        {
            return false;
        }
        // Why: A batch scan predates this read. Remember the call, but never block a retry on that evidence.
        self.history.push_back(Seen {
            key: Key {
                tool: tool.into(),
                args,
                tree: tree.into(),
            },
            turn,
            source,
            refused: false,
            shared_scan: true,
        });
        true
    }

    pub(crate) fn begin_request(&mut self) {
        // Why: A user can explicitly request the same check again in an unchanged workspace.
        self.history.clear();
    }
    pub(crate) fn unexecuted(&mut self, id: SegmentId) {
        if self
            .history
            .back()
            .is_some_and(|last| last.source == id && !last.refused)
        {
            self.history.pop_back();
        }
    }
    pub fn check(
        &mut self,
        turn: u64,
        name: &str,
        args: &Value,
        tree: String,
        next: SegmentId,
    ) -> Action {
        let key = Key {
            tool: name.to_owned(),
            args: Self::args_key(args),
            tree,
        };
        let recent = |item: &Seen| turn.saturating_sub(item.turn) < 12;
        // Why: Keep executed calls for sparse cycles across tree changes, retaining only the most recently used trees including the current one.
        self.history.retain(|item| recent(item) || !item.refused);
        let mut kept: Vec<String> = vec![key.tree.clone()];
        for item in self.history.iter().rev() {
            if kept.len() >= MAX_DISTINCT_TREES {
                break;
            }
            if !kept.contains(&item.key.tree) {
                kept.push(item.key.tree.clone());
            }
        }
        self.history.retain(|item| kept.contains(&item.key.tree));
        let mut prior = self
            .history
            .iter()
            .rev()
            .filter(|hit| !hit.shared_scan && hit.key == key);
        let mut action = Action::Run;
        let mut source = next;
        let consecutive = self
            .history
            .back()
            .is_some_and(|v| v.key == key && recent(v));
        let frequent = prior.clone().filter(|v| recent(v)).nth(1).is_some();
        let sparse = prior.clone().filter(|v| !v.refused).nth(2).is_some();
        if (consecutive || frequent || sparse)
            && let Some(last) = prior.next()
        {
            source = last.source;
            action = Action::Block {
                source,
                escalate: last.refused,
            };
        }
        self.history.push_back(Seen {
            key,
            turn,
            source,
            refused: action != Action::Run,
            shared_scan: false,
        });
        action
    }
}

fn file_digest(path: &Path) -> std::io::Result<(u32, blake3::Hash)> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            // Why: stat needs only parent execute, so an unreadable file still reports its mode.
            let mode = match fs::metadata(path) {
                Ok(metadata) => metadata.mode(),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => 0,
                Err(error) => return Err(error),
            };
            return Ok((mode, blake3::hash(b"unreadable-file")));
        }
        Err(error) => return Err(error),
    };
    let mode = match file.metadata() {
        Ok(metadata) => metadata.mode(),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => 0,
        Err(error) => return Err(error),
    };
    let mut hash = blake3::Hasher::new();
    match std::io::copy(&mut file, &mut hash) {
        Ok(_) => Ok((mode, hash.finalize())),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Ok((mode, blake3::hash(b"unreadable-file")))
        }
        Err(error) => Err(error),
    }
}

enum EntryData {
    File,
    Dir {
        mode: u32,
        children: Vec<CollectedEntry>,
        unreadable: bool,
    },
    Symlink {
        mode: u32,
        target: Option<std::ffi::OsString>,
    },
    Other {
        mode: u32,
    },
    UnreadableEntry,
}

struct CollectedEntry {
    path: PathBuf,
    data: EntryData,
}

enum DirCollect {
    Entries(Vec<CollectedEntry>),
    NotFound,
    PermissionDenied,
}

fn is_linked_worktree(dir: &Path) -> bool {
    let dot = dir.join(".git");
    let Ok(metadata) = fs::symlink_metadata(&dot) else {
        return false;
    };
    if !metadata.file_type().is_file() {
        return false;
    }
    let Ok(content) = fs::read_to_string(&dot) else {
        return false;
    };
    let Some(target) = content.trim().strip_prefix("gitdir: ") else {
        return false;
    };
    let mut previous: Option<std::ffi::OsString> = None;
    for component in Path::new(target).components() {
        let std::path::Component::Normal(name) = component else {
            previous = None;
            continue;
        };
        if previous.as_ref().is_some_and(|prev| prev == ".git") && name == "worktrees" {
            return true;
        }
        previous = Some(name.to_os_string());
    }
    false
}

fn collect_dir(dir: &Path) -> Result<DirCollect> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DirCollect::NotFound);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(DirCollect::PermissionDenied);
        }
        Err(error) => return Err(error.into()),
    };
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for result in read {
        match result {
            Ok(entry) => entries.push(entry),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                // Why: entries that vanish or cannot be listed are absent from the digest.
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }
    entries.retain(|e| {
        !matches!(
            e.file_name().to_str(),
            Some(".git" | ".worktree" | ".audit")
        )
    });
    entries.sort_by_cached_key(|e| e.file_name());
    let mut collected: Vec<CollectedEntry> = Vec::new();
    for entry in entries {
        let path = entry.path();
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                collected.push(CollectedEntry {
                    path,
                    data: EntryData::UnreadableEntry,
                });
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if matches!(
            entry.file_name().to_str(),
            Some("target" | "__pycache__" | ".pytest_cache" | "node_modules")
        ) && kind.is_dir()
        {
            continue;
        }
        if kind.is_dir() && is_linked_worktree(&path) {
            continue;
        }
        if kind.is_file() {
            collected.push(CollectedEntry {
                path,
                data: EntryData::File,
            });
            continue;
        }
        let mode = match entry.metadata() {
            Ok(metadata) => metadata.mode(),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if kind.is_dir() {
            match collect_dir(&path)? {
                DirCollect::Entries(children) => collected.push(CollectedEntry {
                    path,
                    data: EntryData::Dir {
                        mode,
                        children,
                        unreadable: false,
                    },
                }),
                DirCollect::NotFound => continue,
                DirCollect::PermissionDenied => collected.push(CollectedEntry {
                    path,
                    data: EntryData::Dir {
                        mode,
                        children: Vec::new(),
                        unreadable: true,
                    },
                }),
            }
        } else if kind.is_symlink() {
            match fs::read_link(&path) {
                Ok(target) => collected.push(CollectedEntry {
                    path,
                    data: EntryData::Symlink {
                        mode,
                        target: Some(target.into()),
                    },
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    collected.push(CollectedEntry {
                        path,
                        data: EntryData::Symlink { mode, target: None },
                    });
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            collected.push(CollectedEntry {
                path,
                data: EntryData::Other { mode },
            });
        }
    }
    Ok(DirCollect::Entries(collected))
}

fn collect_file_paths(entries: &[CollectedEntry], paths: &mut Vec<PathBuf>) {
    for entry in entries {
        match &entry.data {
            EntryData::File => paths.push(entry.path.clone()),
            EntryData::Dir {
                children,
                unreadable,
                ..
            } if !*unreadable => collect_file_paths(children, paths),
            _ => {}
        }
    }
}

fn parallel_file_digests(paths: Vec<PathBuf>) -> Result<Vec<Option<(u32, blake3::Hash)>>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let threads = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, 8);
    let paths = Arc::new(paths);
    let results = Arc::new(Mutex::new(vec![None; paths.len()]));
    let next = Arc::new(AtomicUsize::new(0));
    let error = Arc::new(Mutex::new(None::<std::io::Error>));
    std::thread::scope(|s| -> Result<()> {
        for _ in 0..threads {
            let paths = Arc::clone(&paths);
            let results = Arc::clone(&results);
            let next = Arc::clone(&next);
            let error = Arc::clone(&error);
            std::thread::Builder::new().spawn_scoped(s, move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= paths.len() {
                        break;
                    }
                    match file_digest(&paths[index]) {
                        Ok(value) => {
                            let mut guard = results.lock().unwrap();
                            guard[index] = Some(value);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            let mut guard = error.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(err);
                            }
                        }
                    }
                }
            })?;
        }
        Ok(())
    })?;
    if let Some(err) = error.lock().unwrap().take() {
        return Err(err.into());
    }
    Ok(results.lock().unwrap().clone())
}

fn hash_entries(
    entries: &[CollectedEntry],
    digests: &[Option<(u32, blake3::Hash)>],
    parallel: bool,
    next: &mut usize,
    h: &mut blake3::Hasher,
) -> Result<()> {
    for entry in entries {
        match &entry.data {
            EntryData::UnreadableEntry => {
                h.update(entry.path.as_os_str().as_encoded_bytes());
                h.update(&[0]);
                h.update(&0u32.to_be_bytes());
                h.update(b"unreadable-entry");
            }
            EntryData::File => {
                let index = *next;
                *next += 1;
                let (mode, hash) = if parallel {
                    match digests.get(index) {
                        Some(Some(value)) => *value,
                        _ => match file_digest(&entry.path) {
                            Ok(value) => value,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                continue;
                            }
                            Err(error) => return Err(error.into()),
                        },
                    }
                } else {
                    match file_digest(&entry.path) {
                        Ok(value) => value,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.into()),
                    }
                };
                h.update(entry.path.as_os_str().as_encoded_bytes());
                h.update(&[0]);
                h.update(&mode.to_be_bytes());
                h.update(hash.as_bytes());
            }
            EntryData::Dir {
                mode,
                children,
                unreadable,
            } => {
                if *unreadable {
                    h.update(entry.path.as_os_str().as_encoded_bytes());
                    h.update(&[0]);
                    h.update(&mode.to_be_bytes());
                    h.update(b"unreadable-dir");
                } else {
                    let mut child = blake3::Hasher::new();
                    hash_entries(children, digests, parallel, next, &mut child)?;
                    h.update(entry.path.as_os_str().as_encoded_bytes());
                    h.update(&[0]);
                    h.update(&mode.to_be_bytes());
                    h.update(child.finalize().as_bytes());
                }
            }
            EntryData::Symlink { mode, target } => {
                h.update(entry.path.as_os_str().as_encoded_bytes());
                h.update(&[0]);
                h.update(&mode.to_be_bytes());
                match target {
                    Some(target) => h.update(target.as_os_str().as_encoded_bytes()),
                    None => h.update(b"unreadable-link"),
                };
            }
            EntryData::Other { mode } => {
                h.update(entry.path.as_os_str().as_encoded_bytes());
                h.update(&[0]);
                h.update(&mode.to_be_bytes());
            }
        }
    }
    Ok(())
}

pub(crate) fn digest() -> Result<String> {
    digest_at(Path::new("."))
}

fn digest_at(root: &Path) -> Result<String> {
    digest_at_impl(root, 1024)
}

fn digest_at_impl(root: &Path, threshold: usize) -> Result<String> {
    match collect_dir(root)? {
        DirCollect::NotFound | DirCollect::PermissionDenied => {
            let h = blake3::Hasher::new();
            Ok(h.finalize().to_hex().to_string())
        }
        DirCollect::Entries(entries) => {
            let mut paths = Vec::new();
            collect_file_paths(&entries, &mut paths);
            let parallel = paths.len() >= threshold;
            let digests = if parallel {
                parallel_file_digests(paths)?
            } else {
                Vec::new()
            };
            let mut h = blake3::Hasher::new();
            let mut next = 0;
            hash_entries(&entries, &digests, parallel, &mut next, &mut h)?;
            Ok(h.finalize().to_hex().to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn stops_stage1_and_allows_after_change() {
        for count in [285, 708] {
            let mut guard = ActionLoopGuard::default();
            for n in 0..count {
                let args = if n % 2 == 0 {
                    json!({"command":"cat a","timeout":2})
                } else {
                    json!({"timeout":2,"command":"cat a"})
                };
                let got = guard.check(n, "bash", &args, "same".into(), SegmentId(n as u32 + 1));
                assert_eq!(
                    got,
                    if n == 0 {
                        Action::Run
                    } else {
                        Action::Block {
                            source: SegmentId(1),
                            escalate: n > 1,
                        }
                    }
                );
            }
            assert_eq!(
                guard.check(
                    count,
                    "bash",
                    &json!({"command":"cat a","timeout":2}),
                    "edited".into(),
                    SegmentId(2)
                ),
                Action::Run
            );
        }
    }
    #[test]
    fn sparse_unchanged_loops_are_bounded() {
        let mut guard = ActionLoopGuard::default();
        let mut executed = 0;
        for i in [93, 101, 109, 114, 136, 141, 155, 160, 180, 185] {
            guard.check(
                i - 1,
                "read",
                &json!({"path":format!("file{i}")}),
                "same".into(),
                SegmentId(i as u32 - 1),
            );
            let action = guard.check(
                i,
                "bash",
                &json!({"command":"inspect"}),
                "same".into(),
                SegmentId(i as u32),
            );
            if action == Action::Run {
                executed += 1
            }
        }
        assert_eq!(executed, 3);
        let mut next = guard.clone();
        next.begin_request();
        assert_eq!(
            next.check(
                186,
                "bash",
                &json!({"command":"inspect"}),
                "same".into(),
                SegmentId(186)
            ),
            Action::Run
        );
        assert_eq!(
            guard.check(
                186,
                "bash",
                &json!({"command":"inspect"}),
                "changed".into(),
                SegmentId(186)
            ),
            Action::Run
        );
    }
    #[test]
    fn window_and_non_adjacent_reads() {
        let mut guard = ActionLoopGuard::default();
        for (i, path) in [(1, "a"), (2, "b"), (3, "a"), (4, "c"), (5, "a"), (17, "a")] {
            let got = guard.check(
                i,
                "read",
                &json!({"path":path}),
                "same".into(),
                SegmentId(i as u32),
            );
            assert_eq!(got == Action::Run, i != 5);
        }
    }
    #[test]
    fn alternating_trees_block_both_operations_by_third_round() {
        let mut guard = ActionLoopGuard::default();
        let mut executed = 0;
        let mut actions = Vec::new();
        for turn in 1..=7 {
            let (tree, args) = if turn % 2 == 1 {
                ("treeA", json!({"command":"inspect-a"}))
            } else {
                ("treeB", json!({"command":"inspect-b"}))
            };
            let action = guard.check(turn, "bash", &args, tree.into(), SegmentId(turn as u32));
            if action == Action::Run {
                executed += 1;
            }
            actions.push(action);
        }
        assert_eq!(executed, 4);
        assert!(matches!(actions[4], Action::Block { .. }));
        assert!(matches!(actions[5], Action::Block { .. }));
        assert!(matches!(actions[6], Action::Block { escalate: true, .. }));
    }
    #[test]
    fn lru_evicts_only_least_recently_used_tree_on_ninth_generation() {
        let mut guard = ActionLoopGuard::default();
        for i in 1..=8 {
            guard.check(
                i,
                "bash",
                &json!({"command": format!("inspect-{i}")}),
                format!("tree{i}"),
                SegmentId(i as u32),
            );
        }
        for i in 1..=8 {
            assert!(
                guard
                    .history
                    .iter()
                    .any(|item| item.key.tree == format!("tree{i}"))
            );
        }
        guard.check(
            9,
            "bash",
            &json!({"command": "inspect-9"}),
            "tree9".into(),
            SegmentId(9),
        );
        assert!(!guard.history.iter().any(|item| item.key.tree == "tree1"));
        for i in 2..=9 {
            assert!(
                guard
                    .history
                    .iter()
                    .any(|item| item.key.tree == format!("tree{i}"))
            );
        }
    }
    #[test]
    fn revisiting_a_tree_makes_it_recently_used() {
        let mut guard = ActionLoopGuard::default();
        for i in 1..=8 {
            guard.check(
                i,
                "bash",
                &json!({"command": format!("inspect-{i}")}),
                format!("tree{i}"),
                SegmentId(i as u32),
            );
        }
        guard.check(
            9,
            "bash",
            &json!({"command": "inspect-1-again"}),
            "tree1".into(),
            SegmentId(9),
        );
        guard.check(
            10,
            "bash",
            &json!({"command": "inspect-9"}),
            "tree9".into(),
            SegmentId(10),
        );
        assert!(guard.history.iter().any(|item| item.key.tree == "tree1"));
        assert!(!guard.history.iter().any(|item| item.key.tree == "tree2"));
        for i in 3..=9 {
            assert!(
                guard
                    .history
                    .iter()
                    .any(|item| item.key.tree == format!("tree{i}"))
            );
        }
    }
    fn make_files(root: &Path, dirs: usize, per_dir: usize) -> Result<()> {
        for d in 0..dirs {
            let dir = root.join(format!("dir-{d:02}"));
            std::fs::create_dir_all(&dir)?;
            for i in 0..per_dir {
                std::fs::write(dir.join(format!("file-{i:03}")), format!("content-{d}-{i}"))?;
            }
        }
        Ok(())
    }
    #[test]
    fn parallel_and_serial_agree_across_threshold() -> Result<()> {
        for (dirs, per_dir) in [(17, 60), (18, 60), (20, 60)] {
            let dir = tempfile::tempdir()?;
            make_files(dir.path(), dirs, per_dir)?;
            assert_eq!(
                digest_at_impl(dir.path(), usize::MAX)?,
                digest_at_impl(dir.path(), 0)?
            );
            assert_eq!(
                digest_at(dir.path())?,
                digest_at_impl(dir.path(), usize::MAX)?
            );
        }
        for count in [1023, 1024] {
            let dir = tempfile::tempdir()?;
            for i in 0..count {
                std::fs::write(
                    dir.path().join(format!("file-{i:04}")),
                    format!("content-{i}"),
                )?;
            }
            assert_eq!(
                digest_at_impl(dir.path(), usize::MAX)?,
                digest_at_impl(dir.path(), 0)?
            );
            assert_eq!(
                digest_at(dir.path())?,
                digest_at_impl(dir.path(), usize::MAX)?
            );
        }
        Ok(())
    }
    #[test]
    fn content_mode_and_filename_changes_change_digest() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let content_dir = tempfile::tempdir()?;
        std::fs::write(content_dir.path().join("data"), "abc")?;
        let before = digest_at(content_dir.path())?;
        std::fs::write(content_dir.path().join("data"), "abd")?;
        assert_ne!(before, digest_at(content_dir.path())?);
        let mode_dir = tempfile::tempdir()?;
        std::fs::write(mode_dir.path().join("data"), "abc")?;
        let before = digest_at(mode_dir.path())?;
        let mut permissions = std::fs::metadata(mode_dir.path().join("data"))?.permissions();
        permissions.set_mode(permissions.mode() ^ 0o100);
        std::fs::set_permissions(mode_dir.path().join("data"), permissions)?;
        assert_ne!(before, digest_at(mode_dir.path())?);
        let name_dir = tempfile::tempdir()?;
        std::fs::write(name_dir.path().join("data"), "abc")?;
        let before = digest_at(name_dir.path())?;
        std::fs::rename(
            name_dir.path().join("data"),
            name_dir.path().join("renamed"),
        )?;
        assert_ne!(before, digest_at(name_dir.path())?);
        Ok(())
    }
    #[test]
    fn linked_worktree_changes_do_not_change_digest() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("main"), "main-content")?;
        let wt = dir.path().join("wt1");
        std::fs::create_dir_all(&wt)?;
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}/.git/worktrees/wt1", dir.path().display()),
        )?;
        std::fs::write(wt.join("inner"), "inner-content")?;
        let first = digest_at(dir.path())?;
        std::fs::write(wt.join("inner"), "inner-changed")?;
        assert_eq!(first, digest_at(dir.path())?);
        let mut permissions = std::fs::metadata(wt.join("inner"))?.permissions();
        permissions.set_mode(permissions.mode() ^ 0o100);
        std::fs::set_permissions(wt.join("inner"), permissions)?;
        assert_eq!(first, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn submodule_changes_change_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("main"), "main-content")?;
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(
            sub.join(".git"),
            format!("gitdir: {}/.git/modules/sub", dir.path().display()),
        )?;
        std::fs::write(sub.join("inner"), "inner-content")?;
        let first = digest_at(dir.path())?;
        std::fs::write(sub.join("inner"), "inner-changed")?;
        assert_ne!(first, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn unreadable_file_digest_is_stable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("secret"), "secret-content")?;
        std::fs::write(dir.path().join("other"), "other-content")?;
        let readable = digest_at(dir.path())?;
        let original = std::fs::metadata(dir.path().join("secret"))?.permissions();
        std::fs::set_permissions(
            dir.path().join("secret"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let unreadable = digest_at(dir.path())?;
        assert_ne!(readable, unreadable);
        assert_eq!(unreadable, digest_at(dir.path())?);
        std::fs::set_permissions(dir.path().join("secret"), original)?;
        assert_eq!(readable, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn unreadable_directory_digest_is_stable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("locked"))?;
        std::fs::write(dir.path().join("locked/inner"), "inner-content")?;
        let readable = digest_at(dir.path())?;
        let original = std::fs::metadata(dir.path().join("locked"))?.permissions();
        std::fs::set_permissions(
            dir.path().join("locked"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let unreadable = digest_at(dir.path())?;
        assert_ne!(readable, unreadable);
        assert_eq!(unreadable, digest_at(dir.path())?);
        std::fs::set_permissions(dir.path().join("locked"), original)?;
        assert_eq!(readable, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn parallel_unreadable_file_digest_is_stable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        make_files(dir.path(), 18, 60)?;
        let readable = digest_at(dir.path())?;
        let original = std::fs::metadata(dir.path().join("dir-00/file-000"))?.permissions();
        std::fs::set_permissions(
            dir.path().join("dir-00/file-000"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let unreadable = digest_at(dir.path())?;
        assert_ne!(readable, unreadable);
        assert_eq!(unreadable, digest_at(dir.path())?);
        std::fs::set_permissions(dir.path().join("dir-00/file-000"), original)?;
        assert_eq!(readable, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn empty_directory_changes_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("main"), "main-content")?;
        let before = digest_at(dir.path())?;
        std::fs::create_dir_all(dir.path().join("empty"))?;
        assert_ne!(before, digest_at(dir.path())?);
        let with_empty = digest_at(dir.path())?;
        std::fs::remove_dir(dir.path().join("empty"))?;
        assert_eq!(before, digest_at(dir.path())?);
        assert_ne!(with_empty, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn symlink_target_changes_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("first"), "first-content")?;
        std::fs::write(dir.path().join("second"), "second-content")?;
        std::os::unix::fs::symlink("first", dir.path().join("link"))?;
        let before = digest_at(dir.path())?;
        std::fs::remove_file(dir.path().join("link"))?;
        std::os::unix::fs::symlink("second", dir.path().join("link"))?;
        assert_ne!(before, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn relative_linked_worktree_changes_do_not_change_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("main"), "main-content")?;
        let wt = dir.path().join("wt1");
        std::fs::create_dir_all(&wt)?;
        std::fs::write(wt.join(".git"), "gitdir: ../.git/worktrees/wt1")?;
        std::fs::write(wt.join("inner"), "inner-content")?;
        let first = digest_at(dir.path())?;
        std::fs::write(wt.join("inner"), "inner-changed")?;
        assert_eq!(first, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn relative_submodule_changes_change_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("main"), "main-content")?;
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub")?;
        std::fs::write(sub.join("inner"), "inner-content")?;
        let first = digest_at(dir.path())?;
        std::fs::write(sub.join("inner"), "inner-changed")?;
        assert_ne!(first, digest_at(dir.path())?);
        Ok(())
    }
    #[test]
    fn root_linked_worktree_is_not_excluded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join(".git"),
            format!("gitdir: {}/.git/worktrees/root", dir.path().display()),
        )?;
        std::fs::write(dir.path().join("data"), "first")?;
        let first = digest_at(dir.path())?;
        std::fs::write(dir.path().join("data"), "second")?;
        assert_ne!(first, digest_at(dir.path())?);
        Ok(())
    }
}

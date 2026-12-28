use crate::types::SegmentId;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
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

// Why: Other processes may remove or lock entries while the tree is scanned. Vanished ones are skipped.
fn scan<T>(result: io::Result<T>, denied: T) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(Some(denied)),
        Err(e) => Err(e),
    }
}

struct Node {
    path: PathBuf,
    mode: u32,
    /// `None` for a regular file, whose bytes are hashed later.
    content: Option<Vec<u8>>,
}

fn file_digest(path: &Path) -> io::Result<Option<(u32, blake3::Hash)>> {
    let read = || {
        let mut file = fs::File::open(path)?;
        let mode = file.metadata()?.mode();
        let mut hash = blake3::Hasher::new();
        io::copy(&mut file, &mut hash)?;
        Ok(Some((mode, hash.finalize())))
    };
    match scan(read(), None)? {
        None => Ok(None),
        Some(Some(digest)) => Ok(Some(digest)),
        Some(None) => Ok(scan(fs::metadata(path).map(|m| m.mode()), 0)?
            .map(|mode| (mode, blake3::hash(b"unreadable")))),
    }
}

fn is_linked_worktree(dir: &Path) -> bool {
    fs::read_to_string(dir.join(".git")).is_ok_and(|text| {
        text.strip_prefix("gitdir: ")
            .and_then(|target| Path::new(target.trim_end()).parent())
            .is_some_and(|parent| parent.ends_with(".git/worktrees"))
    })
}

fn collect(dir: &Path, nodes: &mut Vec<Node>) -> io::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        entries.extend(scan(entry.map(Some), None)?.flatten());
    }
    entries.sort_by_cached_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        if matches!(name, ".git" | ".worktree" | ".audit") {
            continue;
        }
        let path = entry.path();
        let Some(kind) = scan(entry.file_type().map(Some), None)? else {
            continue;
        };
        let Some(kind) = kind else {
            nodes.push(Node {
                path,
                mode: 0,
                content: Some(b"unreadable".to_vec()),
            });
            continue;
        };
        if kind.is_file() {
            nodes.push(Node {
                path,
                mode: 0,
                content: None,
            });
            continue;
        }
        if kind.is_dir()
            && (matches!(
                name,
                "target" | "__pycache__" | ".pytest_cache" | "node_modules"
            ) || is_linked_worktree(&path))
        {
            continue;
        }
        let Some(mode) = scan(entry.metadata().map(|m| m.mode()), 0)? else {
            continue;
        };
        let at = nodes.len();
        nodes.push(Node {
            path: path.clone(),
            mode,
            content: None,
        });
        let content = if kind.is_dir() {
            collect(&path, nodes).map(|()| Vec::new())
        } else if kind.is_symlink() {
            fs::read_link(&path).map(|target| target.into_os_string().into_encoded_bytes())
        } else {
            Ok(Vec::new())
        };
        match scan(content, b"unreadable".to_vec())? {
            Some(content) => nodes[at].content = Some(content),
            None => nodes.truncate(at),
        }
    }
    Ok(())
}

pub(crate) fn digest() -> Result<String> {
    digest_at(Path::new("."), 1024)
}

fn digest_at(root: &Path, parallel_from: usize) -> Result<String> {
    let mut nodes = Vec::new();
    scan(collect(root, &mut nodes), ())?;
    let threads = if nodes.iter().filter(|n| n.content.is_none()).count() < parallel_from {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
    };
    let next = AtomicUsize::new(0);
    let work = || -> io::Result<Vec<_>> {
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(node) = nodes.get(index) else {
                return Ok(done);
            };
            if node.content.is_none() {
                done.push((index, file_digest(&node.path)?));
            }
        }
    };
    let mut files = vec![None; nodes.len()];
    std::thread::scope(|s| -> io::Result<()> {
        let helpers = (1..threads)
            .map(|_| std::thread::Builder::new().spawn_scoped(s, work))
            .collect::<io::Result<Vec<_>>>()?;
        let mut done = work()?;
        for helper in helpers {
            done.extend(helper.join().expect("digest worker panicked")?);
        }
        for (index, digest) in done {
            files[index] = digest;
        }
        Ok(())
    })?;
    let mut h = blake3::Hasher::new();
    for (node, file) in nodes.iter().zip(files) {
        let (mode, hash) = match (&node.content, file) {
            (Some(content), _) => (node.mode, blake3::hash(content)),
            (None, Some(file)) => file,
            (None, None) => continue,
        };
        h.update(node.path.as_os_str().as_encoded_bytes());
        h.update(&[0]);
        h.update(&mode.to_be_bytes());
        h.update(hash.as_bytes());
    }
    Ok(h.finalize().to_hex().to_string())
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
                digest_at(dir.path(), usize::MAX)?,
                digest_at(dir.path(), 0)?
            );
            assert_eq!(
                digest_at(dir.path(), 1024)?,
                digest_at(dir.path(), usize::MAX)?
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
                digest_at(dir.path(), usize::MAX)?,
                digest_at(dir.path(), 0)?
            );
            assert_eq!(
                digest_at(dir.path(), 1024)?,
                digest_at(dir.path(), usize::MAX)?
            );
        }
        Ok(())
    }
    #[test]
    fn content_mode_and_filename_changes_change_digest() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let content_dir = tempfile::tempdir()?;
        std::fs::write(content_dir.path().join("data"), "abc")?;
        let before = digest_at(content_dir.path(), 1024)?;
        std::fs::write(content_dir.path().join("data"), "abd")?;
        assert_ne!(before, digest_at(content_dir.path(), 1024)?);
        let mode_dir = tempfile::tempdir()?;
        std::fs::write(mode_dir.path().join("data"), "abc")?;
        let before = digest_at(mode_dir.path(), 1024)?;
        let mut permissions = std::fs::metadata(mode_dir.path().join("data"))?.permissions();
        permissions.set_mode(permissions.mode() ^ 0o100);
        std::fs::set_permissions(mode_dir.path().join("data"), permissions)?;
        assert_ne!(before, digest_at(mode_dir.path(), 1024)?);
        let name_dir = tempfile::tempdir()?;
        std::fs::write(name_dir.path().join("data"), "abc")?;
        let before = digest_at(name_dir.path(), 1024)?;
        std::fs::rename(
            name_dir.path().join("data"),
            name_dir.path().join("renamed"),
        )?;
        assert_ne!(before, digest_at(name_dir.path(), 1024)?);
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
        let first = digest_at(dir.path(), 1024)?;
        std::fs::write(wt.join("inner"), "inner-changed")?;
        assert_eq!(first, digest_at(dir.path(), 1024)?);
        let mut permissions = std::fs::metadata(wt.join("inner"))?.permissions();
        permissions.set_mode(permissions.mode() ^ 0o100);
        std::fs::set_permissions(wt.join("inner"), permissions)?;
        assert_eq!(first, digest_at(dir.path(), 1024)?);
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
        let first = digest_at(dir.path(), 1024)?;
        std::fs::write(sub.join("inner"), "inner-changed")?;
        assert_ne!(first, digest_at(dir.path(), 1024)?);
        Ok(())
    }
    #[test]
    fn unreadable_file_digest_is_stable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("secret"), "secret-content")?;
        std::fs::write(dir.path().join("other"), "other-content")?;
        let readable = digest_at(dir.path(), 1024)?;
        let original = std::fs::metadata(dir.path().join("secret"))?.permissions();
        std::fs::set_permissions(
            dir.path().join("secret"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let unreadable = digest_at(dir.path(), 1024)?;
        assert_ne!(readable, unreadable);
        assert_eq!(unreadable, digest_at(dir.path(), 1024)?);
        std::fs::set_permissions(dir.path().join("secret"), original)?;
        assert_eq!(readable, digest_at(dir.path(), 1024)?);
        Ok(())
    }
    #[test]
    fn unreadable_directory_digest_is_stable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("locked"))?;
        std::fs::write(dir.path().join("locked/inner"), "inner-content")?;
        let readable = digest_at(dir.path(), 1024)?;
        let original = std::fs::metadata(dir.path().join("locked"))?.permissions();
        std::fs::set_permissions(
            dir.path().join("locked"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let unreadable = digest_at(dir.path(), 1024)?;
        assert_ne!(readable, unreadable);
        assert_eq!(unreadable, digest_at(dir.path(), 1024)?);
        std::fs::set_permissions(dir.path().join("locked"), original)?;
        assert_eq!(readable, digest_at(dir.path(), 1024)?);
        Ok(())
    }
    #[test]
    fn parallel_unreadable_file_digest_is_stable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        make_files(dir.path(), 18, 60)?;
        let readable = digest_at(dir.path(), 1024)?;
        let original = std::fs::metadata(dir.path().join("dir-00/file-000"))?.permissions();
        std::fs::set_permissions(
            dir.path().join("dir-00/file-000"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let unreadable = digest_at(dir.path(), 1024)?;
        assert_ne!(readable, unreadable);
        assert_eq!(unreadable, digest_at(dir.path(), 1024)?);
        std::fs::set_permissions(dir.path().join("dir-00/file-000"), original)?;
        assert_eq!(readable, digest_at(dir.path(), 1024)?);
        Ok(())
    }
    #[test]
    fn empty_directory_changes_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("main"), "main-content")?;
        let before = digest_at(dir.path(), 1024)?;
        std::fs::create_dir_all(dir.path().join("empty"))?;
        assert_ne!(before, digest_at(dir.path(), 1024)?);
        let with_empty = digest_at(dir.path(), 1024)?;
        std::fs::remove_dir(dir.path().join("empty"))?;
        assert_eq!(before, digest_at(dir.path(), 1024)?);
        assert_ne!(with_empty, digest_at(dir.path(), 1024)?);
        Ok(())
    }
    #[test]
    fn symlink_target_changes_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("first"), "first-content")?;
        std::fs::write(dir.path().join("second"), "second-content")?;
        std::os::unix::fs::symlink("first", dir.path().join("link"))?;
        let before = digest_at(dir.path(), 1024)?;
        std::fs::remove_file(dir.path().join("link"))?;
        std::os::unix::fs::symlink("second", dir.path().join("link"))?;
        assert_ne!(before, digest_at(dir.path(), 1024)?);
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
        let first = digest_at(dir.path(), 1024)?;
        std::fs::write(wt.join("inner"), "inner-changed")?;
        assert_eq!(first, digest_at(dir.path(), 1024)?);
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
        let first = digest_at(dir.path(), 1024)?;
        std::fs::write(sub.join("inner"), "inner-changed")?;
        assert_ne!(first, digest_at(dir.path(), 1024)?);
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
        let first = digest_at(dir.path(), 1024)?;
        std::fs::write(dir.path().join("data"), "second")?;
        assert_ne!(first, digest_at(dir.path(), 1024)?);
        Ok(())
    }
}

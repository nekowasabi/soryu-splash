use crate::types::SegmentId;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::VecDeque, fs, os::unix::fs::MetadataExt, path::Path};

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

pub(crate) fn digest() -> Result<String> {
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
    enum VisitOutcome {
        Done,
        NotFound,
        PermissionDenied,
    }
    fn visit(dir: &Path, h: &mut blake3::Hasher) -> Result<VisitOutcome> {
        let mut entries: Vec<fs::DirEntry> = Vec::new();
        let read = match fs::read_dir(dir) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(VisitOutcome::NotFound);
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Ok(VisitOutcome::PermissionDenied);
            }
            Err(error) => return Err(error.into()),
        };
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
        // Why: Large directories only; parallel file reads preserve the serial digest order.
        let mut file_digests: Vec<Option<(u32, blake3::Hash)>> = Vec::new();
        if entries.len() >= 1024 {
            file_digests.resize(entries.len(), None);
            let chunk_size = entries.len().div_ceil(4);
            std::thread::scope(|s| -> Result<()> {
                let mut handles = Vec::new();
                for (entries_chunk, results_chunk) in entries
                    .chunks(chunk_size)
                    .zip(file_digests.chunks_mut(chunk_size))
                {
                    handles.push(std::thread::Builder::new().spawn_scoped(
                        s,
                        move || -> std::io::Result<()> {
                            for (entry, slot) in entries_chunk.iter().zip(results_chunk.iter_mut())
                            {
                                match entry.file_type() {
                                    Ok(kind) if kind.is_file() => {
                                        match file_digest(&entry.path()) {
                                            Ok(value) => *slot = Some(value),
                                            Err(error)
                                                if error.kind() == std::io::ErrorKind::NotFound =>
                                            {
                                                continue;
                                            }
                                            Err(error) => return Err(error),
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(error)
                                        if matches!(
                                            error.kind(),
                                            std::io::ErrorKind::NotFound
                                                | std::io::ErrorKind::PermissionDenied
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            Ok(())
                        },
                    )?);
                }
                for handle in handles {
                    handle
                        .join()
                        .map_err(|_| std::io::Error::other("worker thread panicked"))??;
                }
                Ok(())
            })?;
        }
        for (index, entry) in entries.into_iter().enumerate() {
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    // Why: stat needs parent execute, so an inaccessible entry still reports its path.
                    h.update(path.as_os_str().as_encoded_bytes());
                    h.update(&[0]);
                    h.update(&0u32.to_be_bytes());
                    h.update(b"unreadable-entry");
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
            if kind.is_file() {
                let (mode, hash) = if file_digests.is_empty() {
                    match file_digest(&path) {
                        Ok(value) => value,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    match file_digests[index] {
                        Some(value) => value,
                        // Why: a file that reappears after a parallel pre-read is read again here.
                        None => match file_digest(&path) {
                            Ok(value) => value,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(error) => return Err(error.into()),
                        },
                    }
                };
                h.update(path.as_os_str().as_encoded_bytes());
                h.update(&[0]);
                h.update(&mode.to_be_bytes());
                h.update(hash.as_bytes());
            } else {
                let mode = match entry.metadata() {
                    Ok(metadata) => metadata.mode(),
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => 0,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                if kind.is_dir() {
                    let mut child = blake3::Hasher::new();
                    match visit(&path, &mut child)? {
                        VisitOutcome::NotFound => continue,
                        VisitOutcome::PermissionDenied => {
                            h.update(path.as_os_str().as_encoded_bytes());
                            h.update(&[0]);
                            h.update(&mode.to_be_bytes());
                            h.update(b"unreadable-dir");
                        }
                        VisitOutcome::Done => {
                            h.update(path.as_os_str().as_encoded_bytes());
                            h.update(&[0]);
                            h.update(&mode.to_be_bytes());
                            h.update(child.finalize().as_bytes());
                        }
                    }
                } else if kind.is_symlink() {
                    let target = match fs::read_link(&path) {
                        Ok(target) => Some(target),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => None,
                        Err(error) => return Err(error.into()),
                    };
                    h.update(path.as_os_str().as_encoded_bytes());
                    h.update(&[0]);
                    h.update(&mode.to_be_bytes());
                    match target {
                        Some(target) => h.update(target.as_os_str().as_encoded_bytes()),
                        None => h.update(b"unreadable-link"),
                    };
                } else {
                    h.update(path.as_os_str().as_encoded_bytes());
                    h.update(&[0]);
                    h.update(&mode.to_be_bytes());
                }
            }
        }
        Ok(VisitOutcome::Done)
    }
    let mut h = blake3::Hasher::new();
    let _ = visit(Path::new("."), &mut h)?;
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
}

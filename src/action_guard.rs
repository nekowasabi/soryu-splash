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
        let mut file = fs::File::open(path)?;
        let mode = file.metadata()?.mode();
        let mut hash = blake3::Hasher::new();
        std::io::copy(&mut file, &mut hash)?;
        Ok((mode, hash.finalize()))
    }
    fn visit(dir: &Path, h: &mut blake3::Hasher) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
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
                                if entry.file_type()?.is_file() {
                                    *slot = Some(file_digest(&entry.path())?);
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
            let kind = entry.file_type()?;
            if matches!(
                entry.file_name().to_str(),
                Some("target" | "__pycache__" | ".pytest_cache" | "node_modules")
            ) && kind.is_dir()
            {
                continue;
            }
            let path = entry.path();
            h.update(path.as_os_str().as_encoded_bytes());
            h.update(&[0]);
            if kind.is_file() {
                let (mode, hash) = if file_digests.is_empty() {
                    file_digest(&path)?
                } else {
                    match file_digests[index] {
                        Some(v) => v,
                        None => return Err(anyhow::anyhow!("missing file digest")),
                    }
                };
                h.update(&mode.to_be_bytes());
                h.update(hash.as_bytes());
            } else {
                h.update(&entry.metadata()?.mode().to_be_bytes());
                if kind.is_dir() {
                    visit(&path, h)?;
                } else if kind.is_symlink() {
                    h.update(fs::read_link(&path)?.as_os_str().as_encoded_bytes());
                }
            }
        }
        Ok(())
    }
    let mut h = blake3::Hasher::new();
    visit(Path::new("."), &mut h)?;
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

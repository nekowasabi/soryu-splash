use crate::types::SegmentId;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::VecDeque, fs, path::Path};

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
}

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
        let mut canonical = args.clone();
        canonical.sort_all_objects();
        let key = Key {
            tool: name.to_owned(),
            args: blake3::hash(canonical.to_string().as_bytes())
                .to_hex()
                .to_string(),
            tree,
        };
        self.history
            .retain(|item| turn.saturating_sub(item.turn) < 12);
        let mut prior = self.history.iter().rev().filter(|hit| hit.key == key);
        let mut action = Action::Run;
        let mut source = next;
        if let Some(last) = prior.next()
            && (self.history.back().is_some_and(|v| v.key == key) || prior.next().is_some())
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
        });
        action
    }
}

pub(crate) fn digest() -> Result<String> {
    fn visit(dir: &Path, h: &mut blake3::Hasher) -> Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some(
                    ".git"
                        | ".worktree"
                        | ".audit"
                        | "target"
                        | "__pycache__"
                        | ".pytest_cache"
                        | "node_modules"
                )
            ) {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type()?;
            h.update(path.as_os_str().as_encoded_bytes());
            h.update(&[0]);
            if kind.is_dir() {
                visit(&path, h)?;
            } else if kind.is_file() {
                let mut file = fs::File::open(path)?;
                let mut hash = blake3::Hasher::new();
                std::io::copy(&mut file, &mut hash)?;
                h.update(hash.finalize().as_bytes());
            } else if kind.is_symlink() {
                h.update(fs::read_link(path)?.as_os_str().as_encoded_bytes());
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
}

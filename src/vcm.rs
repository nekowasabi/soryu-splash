use crate::{
    tools::{arg, definition},
    types::{HistoryVersion, SegmentId, SessionId},
};
use anyhow::{Context, Result, bail, ensure};
use memchr::memmem::Finder;
use memmap2::Mmap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const WINDOW: u32 = 262144;
pub const OUTPUT: u32 = 16384;
pub const HIGH_WATER: u32 = 190000;
const CHARS: usize = 6000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SegmentRef {
    pub owner: SessionId,
    pub id: SegmentId,
    pub version: HistoryVersion,
}

fn directory(root: &Path, id: &SessionId) -> Result<PathBuf> {
    ensure!(
        !id.0.is_empty() && id.0.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid memory owner"
    );
    Ok(root.join(&id.0))
}

#[derive(Clone)]
pub struct VcmStore {
    root: PathBuf,
    owner: SessionId,
    segments: Vec<(SegmentRef, Arc<Mmap>)>,
}

impl VcmStore {
    pub fn open(root: &Path, owner: SessionId, refs: Vec<SegmentRef>) -> Result<Self> {
        fs::create_dir_all(directory(root, &owner)?)?;
        let mut store = Self {
            root: root.to_owned(),
            owner,
            segments: vec![],
        };
        for r in refs {
            let file = File::open(directory(root, &r.owner)?.join(r.id.0.to_string()))?;
            store.attach(r, file)?;
        }
        Ok(store)
    }
    fn attach(&mut self, r: SegmentRef, file: File) -> Result<()> {
        ensure!(
            r.id.0 as usize == self.segments.len() + 1,
            "invalid segment order"
        );
        // Why: Instead of loading the entire archive into RAM, map private immutable files published once without replacement.
        let map = unsafe { Mmap::map(&file)? };
        self.segments.push((r, Arc::new(map)));
        Ok(())
    }
    pub fn next_id(&self) -> Result<SegmentId> {
        Ok(SegmentId(u32::try_from(self.segments.len() + 1)?))
    }
    pub fn refs(&self) -> Vec<SegmentRef> {
        self.segments.iter().map(|(r, _)| r.clone()).collect()
    }
    pub fn fork(&self, owner: SessionId, version: HistoryVersion) -> Result<Self> {
        let mut child = Self::open(&self.root, owner, vec![])?;
        child.segments = self
            .segments
            .iter()
            .take_while(|(r, _)| r.version <= version)
            .cloned()
            .collect();
        Ok(child)
    }
    pub fn save(&mut self, version: HistoryVersion, data: &[u8]) -> Result<(SegmentId, String)> {
        let id = self.next_id()?;
        let dir = directory(&self.root, &self.owner)?;
        let mut f = tempfile::NamedTempFile::new_in(&dir)?;
        f.write_all(if data.is_empty() {
            b"(no output)"
        } else {
            data
        })?;
        let file = f.persist_noclobber(dir.join(id.0.to_string()))?;
        self.attach(
            SegmentRef {
                owner: self.owner.clone(),
                id,
                version,
            },
            file,
        )?;
        Ok((id, preview(id, self.get(id)?)))
    }
    fn get(&self, id: SegmentId) -> Result<&[u8]> {
        let i = id.0.checked_sub(1).context("invalid segment id")? as usize;
        Ok(self.segments.get(i).context("unknown segment")?.1.as_ref())
    }
    pub fn read(&self, id: SegmentId, offset: usize) -> Result<String> {
        let data = self.get(id)?;
        ensure!(offset <= data.len(), "offset out of range");
        let mut start = offset;
        while start < data.len() && data[start] & 0xc0 == 0x80 {
            start += 1
        }
        let text = String::from_utf8_lossy(&data[start..data.len().min(start + 4 * CHARS)]);
        Ok(text
            .chars()
            .take(CHARS)
            .collect::<String>()
            .replace('\0', "�"))
    }
    pub fn grep(&self, needle: &str, id: Option<SegmentId>) -> Result<String> {
        ensure!(!needle.is_empty() && needle.len() <= 1024, "invalid query");
        if let Some(id) = id {
            self.get(id)?;
        }
        let find = Finder::new(needle);
        let mut out = String::new();
        let mut left = 20;
        for (seg, data) in self
            .segments
            .iter()
            .rev()
            .filter(|(r, _)| id.is_none_or(|n| n == r.id))
        {
            for pos in find.find_iter(data).take(left) {
                let end = data.len().min(pos + needle.len() + 96);
                let text = String::from_utf8_lossy(&data[pos.saturating_sub(64)..end]);
                out += &format!("#{} @{} {}\n", seg.id.0, pos, text);
                left -= 1;
            }
            if left == 0 {
                break;
            }
        }
        Ok(out
            .chars()
            .take(CHARS)
            .collect::<String>()
            .replace('\0', "�"))
    }
    pub fn recall(&self, name: &str, args: &Value) -> Result<String> {
        let id = args["id"]
            .as_u64()
            .map(u32::try_from)
            .transpose()?
            .map(SegmentId);
        match name {
            "mem_read" => self.read(
                id.context("id required")?,
                args["offset"].as_u64().unwrap_or(0) as usize,
            ),
            "mem_grep" => self.grep(arg(args, "query")?, id),
            _ => bail!("not a memory operation"),
        }
    }
}

pub fn definitions() -> [Value; 2] {
    let id = json!({"type":"integer","minimum":1});
    [
        definition(
            "mem_read",
            "Read a previous tool result by numeric id, starting at a byte offset.",
            json!({"id":id,"offset":{"type":"integer","minimum":0}}),
            &["id"],
        ),
        definition(
            "mem_grep",
            "Search previous tool results for a literal string. Returns segment ids and byte offsets.",
            json!({"id":id,"query":{"type":"string","minLength":1}}),
            &["query"],
        ),
    ]
}

fn preview(id: SegmentId, data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let label = format!("#{} ({} bytes)\n", id.0, data.len());
    let result = if text.chars().take(CHARS).count() + label.len() <= CHARS {
        label + &text
    } else {
        let head = text.chars().take(3200).collect::<String>();
        let start = text.char_indices().rev().nth(1499).map_or(0, |(i, _)| i);
        let tail = &text[start..];
        let errors = text[head.len()..start]
            .lines()
            .filter(|s| {
                [
                    "error",
                    "Error",
                    "ERROR",
                    "failed",
                    "FAILED",
                    "Traceback",
                    "panic",
                ]
                .iter()
                .any(|key| s.contains(key))
            })
            .flat_map(|line| line.chars().chain(['\n']))
            .take(800)
            .collect::<String>();
        format!(
            "{label}{head}\n… errors …\n{errors}\n… tail …\n{tail}\nUse mem_read or mem_grep with id {} for the full result.",
            id.0
        )
    };
    result.replace('\0', "�")
}

pub struct WorkingMemory;
impl WorkingMemory {
    pub fn rebuild(messages: &mut Vec<Value>, todos: &Value) {
        if messages.len() <= 2 {
            return;
        }
        let mut notes = Vec::new();
        for m in messages[2..]
            .iter()
            .rev()
            .filter(|m| m["role"] == "tool")
            .take(12)
        {
            let part = m["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(300)
                .collect::<String>();
            notes.push(format!("{}: {part}", m["name"].as_str().unwrap_or("tool")));
        }
        notes.reverse();
        let mut requests = Vec::new();
        let mut remaining = CHARS;
        for message in messages[2..]
            .iter()
            .rev()
            .filter(|m| m["role"] == "user" && m["internal"] != true)
        {
            // Why: Always keep the latest request; never cut an earlier correction mid-instruction.
            if !requests.is_empty() {
                let len = message["content"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(remaining + 1)
                    .count();
                if len > remaining {
                    break;
                }
                remaining -= len;
            }
            requests.push(message.clone());
        }
        messages.truncate(2);
        messages.extend(requests.into_iter().rev());
        let tasks = todos.to_string().chars().take(2000).collect::<String>();
        messages.push(json!({"role":"user","content":format!("Continue the task. Checklist: {}\nRecent tool results (use mem_read for details):\n{}",tasks,notes.join("\n")),"internal":true}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compaction_keeps_recent_corrections_in_order_without_reviving_internal_instructions() {
        let mut messages = vec![
            json!({"role":"system","content":"system"}),
            json!({"role":"user","content":"original goal"}),
            json!({"role":"user","content":"古".repeat(CHARS + 1)}),
            json!({"role":"assistant","content":"superseded plan"}),
            json!({"role":"user","content":"keep input order for ties"}),
            json!({"role":"user","content":"retry a tool","internal":true}),
            json!({"role":"user","content":"do not change tests"}),
            json!({"role":"user","content":"continue"}),
        ];
        for _ in 0..2 {
            WorkingMemory::rebuild(&mut messages, &Value::Null);
            let kept: Vec<_> = messages
                .iter()
                .filter(|m| m["internal"] != true)
                .map(|m| m["content"].as_str().unwrap())
                .collect();
            assert_eq!(
                kept,
                [
                    "system",
                    "original goal",
                    "keep input order for ties",
                    "do not change tests",
                    "continue"
                ]
            );
            assert_eq!(messages.len(), 6);
        }
    }

    #[test]
    fn bounded_preview_binary_and_branch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut v = VcmStore::open(tmp.path(), SessionId("root".into()), vec![])?;
        let data = format!("{}\nERROR hello\n{}", "日".repeat(9000), "文".repeat(9000));
        let (a, s) = v.save(HistoryVersion(1), data.as_bytes())?;
        assert!(
            s.contains("ERROR hello")
                && s.chars().count() <= 6000
                && s.contains(&"日".repeat(3200))
                && s.contains(&"文".repeat(1500))
        );
        let (_, s) = v.save(HistoryVersion(2), &[255, 0, 1, 2].repeat(25000))?;
        assert!(s.chars().count() <= 6000 && !s.contains('\0'));
        let (_, s) = v.save(HistoryVersion(3), "長".repeat(600000).as_bytes())?;
        assert!(s.chars().count() <= 6000);
        assert!(
            v.recall("mem_read", &json!({"id":1,"offset":1}))?
                .starts_with('日')
        );
        assert!(v.grep("hello", Some(a))?.contains("#1 @"));
        assert_eq!(v.refs().len(), 3);
        let mut fork = v.fork(SessionId("child".into()), HistoryVersion(1))?;
        assert!(fork.read(SegmentId(2), 0).is_err());
        let (b, _) = fork.save(HistoryVersion(2), b"child")?;
        assert_ne!(v.read(b, 0)?, fork.read(b, 0)?);
        assert!(v.read(SegmentId(0), 0).is_err());
        Ok(())
    }
}

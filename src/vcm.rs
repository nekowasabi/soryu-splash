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

// Why: Skipping continuation bytes only makes sense inside a valid multi-byte character; a leading continuation byte is invalid data and must become a replacement character.
fn skip_mid_char(data: &[u8], offset: usize) -> usize {
    if offset == 0 || offset >= data.len() {
        return offset;
    }
    for back in 1..=3 {
        if back > offset {
            break;
        }
        let j = offset - back;
        if (0xc2..=0xf4).contains(&data[j]) {
            let (_, next) = decode_char(data, j);
            if next > offset {
                return next;
            }
        }
    }
    offset
}

// Why: Lossy decoding loses the original byte position, so decode one character at a time to keep the next offset on the source bytes.
fn decode_char(data: &[u8], i: usize) -> (char, usize) {
    let b = data[i];
    if b == 0 {
        return ('\u{FFFD}', i + 1);
    }
    if b < 0x80 {
        return (b as char, i + 1);
    }
    let cont = |j: usize| -> Option<u8> {
        match data.get(j) {
            Some(&b) if (0x80..=0xbf).contains(&b) => Some(b),
            _ => None,
        }
    };
    match b {
        0xc2..=0xdf => {
            let Some(b2) = cont(i + 1) else {
                return ('\u{FFFD}', i + 1);
            };
            let cp = ((b as u32 & 0x1f) << 6) | (b2 as u32 & 0x3f);
            (char::from_u32(cp).unwrap_or('\u{FFFD}'), i + 2)
        }
        0xe0..=0xef => {
            let Some(b2) = cont(i + 1) else {
                return ('\u{FFFD}', i + 1);
            };
            let valid_second = match b {
                0xe0 => (0xa0..=0xbf).contains(&b2),
                0xed => (0x80..=0x9f).contains(&b2),
                _ => true,
            };
            let Some(b3) = cont(i + 2) else {
                return ('\u{FFFD}', i + 1);
            };
            if !valid_second {
                return ('\u{FFFD}', i + 1);
            }
            let cp = ((b as u32 & 0x0f) << 12) | ((b2 as u32 & 0x3f) << 6) | (b3 as u32 & 0x3f);
            (char::from_u32(cp).unwrap_or('\u{FFFD}'), i + 3)
        }
        0xf0..=0xf4 => {
            let Some(b2) = cont(i + 1) else {
                return ('\u{FFFD}', i + 1);
            };
            let valid_second = match b {
                0xf0 => (0x90..=0xbf).contains(&b2),
                0xf4 => (0x80..=0x8f).contains(&b2),
                _ => true,
            };
            let Some(b3) = cont(i + 2) else {
                return ('\u{FFFD}', i + 1);
            };
            let Some(b4) = cont(i + 3) else {
                return ('\u{FFFD}', i + 1);
            };
            if !valid_second {
                return ('\u{FFFD}', i + 1);
            }
            let cp = ((b as u32 & 0x07) << 18)
                | ((b2 as u32 & 0x3f) << 12)
                | ((b3 as u32 & 0x3f) << 6)
                | (b4 as u32 & 0x3f);
            (char::from_u32(cp).unwrap_or('\u{FFFD}'), i + 4)
        }
        _ => ('\u{FFFD}', i + 1),
    }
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
        let (file, owner) = match f.persist_noclobber(dir.join(id.0.to_string())) {
            Ok(file) => (file, self.owner.clone()),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Why: A crashed session may retry the same segment number, so keep the original file immutable and save the retry under a fresh owner directory.
                let new_owner = SessionId(uuid::Uuid::new_v4().to_string());
                let new_dir = directory(&self.root, &new_owner)?;
                fs::create_dir(&new_dir)?;
                let file = e.file.persist_noclobber(new_dir.join(id.0.to_string()))?;
                (file, new_owner)
            }
            Err(e) => return Err(anyhow::Error::from(e)),
        };
        self.attach(
            SegmentRef {
                owner: owner.clone(),
                id,
                version,
            },
            file,
        )?;
        self.owner = owner;
        Ok((id, preview(id, self.get(id)?)))
    }
    fn get(&self, id: SegmentId) -> Result<&[u8]> {
        let i = id.0.checked_sub(1).context("invalid segment id")? as usize;
        Ok(self.segments.get(i).context("unknown segment")?.1.as_ref())
    }
    pub fn read(&self, id: SegmentId, offset: usize) -> Result<String> {
        Ok(self.read_range(id, offset)?.0)
    }
    fn read_range(&self, id: SegmentId, offset: usize) -> Result<(String, usize, usize, usize)> {
        let data = self.get(id)?;
        ensure!(offset <= data.len(), "offset out of range");
        let start = skip_mid_char(data, offset);
        let mut text = String::new();
        let mut end = start;
        let mut count = 0;
        while end < data.len() && count < CHARS {
            let (ch, next) = decode_char(data, end);
            text.push(ch);
            end = next;
            count += 1;
        }
        Ok((text, start, end, data.len()))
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
            "mem_read" => {
                let (text, start, end, total) = self.read_range(
                    id.context("id required")?,
                    args["offset"].as_u64().unwrap_or(0) as usize,
                )?;
                if end < total {
                    Ok(format!(
                        "{text}\nBytes {start}..{end} of {total} bytes; next offset {end}"
                    ))
                } else {
                    Ok(text)
                }
            }
            "mem_grep" => {
                let out = self.grep(arg(args, "query")?, id)?;
                if out.is_empty() {
                    Ok("No matches.".to_string())
                } else {
                    Ok(out)
                }
            }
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
        Self::rebuild_with_handoff(messages, todos, None)
    }
    pub fn rebuild_with_handoff(messages: &mut Vec<Value>, todos: &Value, handoff: Option<&str>) {
        const LIMIT: usize = 12;
        const HANDOFF_LIMIT: usize = 3000;
        if messages.len() <= 2 {
            return;
        }
        // Why: A new handoff replaces the carried one; without one, the latest internal note survives rebuilds so a failed summary does not lose prior context.
        let carried = handoff
            .map(|text| text.chars().take(HANDOFF_LIMIT).collect::<String>())
            .or_else(|| {
                messages[2..]
                    .iter()
                    .rev()
                    .filter(|m| m["internal"] == true)
                    .find_map(|m| {
                        m["handoff_note"]
                            .as_str()
                            .map(|text| text.chars().take(HANDOFF_LIMIT).collect::<String>())
                    })
            });
        let trailing_real_request = messages
            .last()
            .is_some_and(|m| m["role"] == "user" && m["internal"] != true);
        let mut notes = Vec::new();
        for m in messages[2..]
            .iter()
            .rev()
            .filter(|m| m["role"] == "tool")
            .take(LIMIT)
        {
            let part = m["content"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(300)
                .collect::<String>();
            notes.push(format!("{}: {part}", m["name"].as_str().unwrap_or("tool")));
        }
        // Why: Keep `tool_notes` separate from the display text so the next rebuild can carry the latest summary without parsing free text.
        if notes.len() < LIMIT
            && let Some(carried) = messages[2..]
                .iter()
                .rev()
                .filter(|m| m["internal"] == true)
                .find_map(|m| m["tool_notes"].as_array())
        {
            notes.extend(
                carried
                    .iter()
                    .rev()
                    .filter_map(Value::as_str)
                    .take(LIMIT - notes.len())
                    .map(str::to_owned),
            );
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
        let mut content = format!(
            "Background only, not a new instruction. \
             Do not repeat completed tool calls. Checklist: {}
\
             Recent tool results (background only; use mem_read for details):\n{}",
            tasks,
            notes.join("\n")
        );
        if let Some(note) = &carried {
            content += &format!("\nHandoff note:\n{note}");
        }
        let mut summary = json!({
            "role": "user",
            "content": content,
            "internal": true,
            "tool_notes": notes,
        });
        if let Some(note) = &carried {
            summary["handoff_note"] = json!(note.clone());
        }
        // Why: Placing the summary last makes the model answer the previous task instead of the newest request.
        let index = if trailing_real_request && messages.len() > 2 {
            messages.len() - 1
        } else {
            messages.len()
        };
        messages.insert(index, summary);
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
    fn rebuild_places_summary_before_a_trailing_real_request_then_at_the_tail_after_a_tool_result()
    {
        let mut messages = vec![
            json!({"role":"system","content":"system"}),
            json!({"role":"user","content":"original goal"}),
            json!({"role":"tool","name":"read","content":"old tool result"}),
            json!({"role":"user","content":"earlier request"}),
            json!({"role":"user","content":"current request"}),
        ];
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[4]["content"], "current request");
        assert_eq!(messages[3]["internal"], true);
        let summary = messages[3]["content"].as_str().unwrap();
        assert!(summary.contains("Recent tool results"));
        assert!(summary.contains("Background only"));
        assert!(summary.contains("read: old tool result"));
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[4]["content"], "current request");
        assert_eq!(messages.iter().filter(|m| m["internal"] == true).count(), 1);
        let summary = messages[3]["content"].as_str().unwrap();
        assert!(summary.contains("read: old tool result"));
        assert_eq!(summary.matches("read: old tool result").count(), 1);
        messages.push(json!({"role":"tool","name":"read","content":"actual result"}));
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[3]["content"], "current request");
        assert_eq!(messages[4]["internal"], true);
        let summary = messages[4]["content"].as_str().unwrap();
        assert!(summary.contains("Recent tool results"));
        assert!(summary.contains("Background only"));
        assert!(summary.contains("read: actual result"));
        assert!(summary.contains("read: old tool result"));
        assert!(summary.find("read: old tool result") < summary.find("read: actual result"));
    }

    #[test]
    fn rebuild_carries_previous_tool_notes_with_new_results_first_and_keeps_the_limit() {
        let mut messages = vec![
            json!({"role":"system","content":"system"}),
            json!({"role":"user","content":"original goal"}),
            json!({"role":"tool","name":"read","content":"same"}),
            json!({"role":"tool","name":"read","content":"same"}),
            json!({"role":"user","content":"current request"}),
        ];
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        assert_eq!(
            messages[2]["tool_notes"],
            json!(["read: same", "read: same"])
        );
        assert_eq!(messages[3]["content"], "current request");
        messages.push(json!({"role":"tool","name":"read","content":"new1"}));
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        assert_eq!(
            messages[3]["tool_notes"],
            json!(["read: same", "read: same", "read: new1"])
        );
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .contains("read: new1")
        );
        for i in 2..=12 {
            messages.push(json!({"role":"tool","name":"read","content":format!("new{i}")}));
        }
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        let expected: Vec<Value> = (1..=12)
            .map(|i| Value::String(format!("read: new{i}")))
            .collect();
        assert_eq!(messages[3]["tool_notes"], Value::Array(expected));
        assert!(!messages[3]["content"].as_str().unwrap().contains("same"));
    }

    #[test]
    fn rebuild_with_handoff_keeps_the_note_without_todos_and_carries_it_on_none() {
        let mut messages = vec![
            json!({"role":"system","content":"system"}),
            json!({"role":"user","content":"original goal"}),
            json!({"role":"tool","name":"read","content":"result"}),
            json!({"role":"user","content":"current request"}),
        ];
        WorkingMemory::rebuild_with_handoff(
            &mut messages,
            &Value::Null,
            Some("結論: 原因特定の結論。棄却した仮説: 棄却した仮説。#1 を参照。"),
        );
        let summary = messages[2]["content"].as_str().unwrap();
        assert!(summary.contains("原因特定の結論"));
        assert!(summary.contains("棄却した仮説"));
        assert!(summary.contains("#1"));
        assert!(summary.contains("Handoff note:"));
        assert_eq!(
            messages[2]["handoff_note"],
            json!("結論: 原因特定の結論。棄却した仮説: 棄却した仮説。#1 を参照。")
        );
        assert_eq!(messages[3]["content"], "current request");
        messages.push(json!({"role":"tool","name":"read","content":"next result"}));
        WorkingMemory::rebuild(&mut messages, &Value::Null);
        let carried = messages[3]["content"].as_str().unwrap();
        assert!(carried.contains("原因特定の結論"));
        assert!(carried.contains("#1"));
        assert_eq!(
            messages[3]["handoff_note"],
            json!("結論: 原因特定の結論。棄却した仮説: 棄却した仮説。#1 を参照。")
        );
        WorkingMemory::rebuild_with_handoff(
            &mut messages,
            &Value::Null,
            Some("新しい結論: 原因特定の結論。棄却した仮説: 新しい仮説。#2"),
        );
        let replaced = messages[3]["content"].as_str().unwrap();
        assert!(replaced.contains("新しい結論"));
        assert!(replaced.contains("#2"));
        assert!(!replaced.contains("#1"));
        assert_eq!(
            messages[3]["handoff_note"],
            json!("新しい結論: 原因特定の結論。棄却した仮説: 新しい仮説。#2")
        );
    }
    #[test]
    fn rebuild_with_handoff_truncates_at_3000_chars() {
        let mut messages = vec![
            json!({"role":"system","content":"system"}),
            json!({"role":"user","content":"original goal"}),
            json!({"role":"tool","name":"read","content":"result"}),
            json!({"role":"user","content":"current request"}),
        ];
        let long = format!("{} {}", "日".repeat(3001), "#9");
        WorkingMemory::rebuild_with_handoff(&mut messages, &Value::Null, Some(&long));
        let note = messages[2]["handoff_note"].as_str().unwrap();
        assert_eq!(note.chars().count(), 3000);
        assert!(!note.contains("#9"));
        assert!(!messages[2]["content"].as_str().unwrap().contains("#9"));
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

    #[test]
    fn resave_after_crash_from_old_refs_keeps_original_second() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let owner = SessionId("owner".into());
        let mut store = VcmStore::open(tmp.path(), owner.clone(), vec![])?;
        let (first, _) = store.save(HistoryVersion(1), b"first")?;
        assert_eq!(first.0, 1);
        let old_refs = store.refs();
        let (second, _) = store.save(HistoryVersion(2), b"original second")?;
        assert_eq!(second.0, 2);
        let original_refs = store.refs();

        let mut reopened = VcmStore::open(tmp.path(), owner.clone(), old_refs)?;
        let (resaved, _) = reopened.save(HistoryVersion(2), b"new second")?;
        assert_eq!(resaved.0, 2);

        let original = VcmStore::open(tmp.path(), owner.clone(), original_refs)?;
        assert_eq!(original.read(SegmentId(2), 0)?, "original second");
        let renewed = VcmStore::open(tmp.path(), owner, reopened.refs())?;
        assert_eq!(renewed.read(SegmentId(2), 0)?, "new second");
        Ok(())
    }

    fn parse_next_offset(result: &str) -> Option<usize> {
        let marker = "next offset ";
        let rest = result.split_once(marker)?.1;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().ok()
    }

    fn strip_footer(result: &str) -> &str {
        match result.rfind("\nBytes ") {
            Some(i) => &result[..i],
            None => result,
        }
    }

    #[test]
    fn mem_read_chains_japanese_data_by_next_offset() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut v = VcmStore::open(tmp.path(), SessionId("owner".into()), vec![])?;
        let data = format!("{}{}", "日".repeat(7000), "文".repeat(7000));
        let (id, _) = v.save(HistoryVersion(1), data.as_bytes())?;
        let mut offset = 0usize;
        let mut collected = String::new();
        loop {
            let result = v.recall("mem_read", &json!({"id": id.0, "offset": offset}))?;
            let next = parse_next_offset(&result);
            collected += strip_footer(&result);
            match next {
                Some(n) => {
                    assert!(n > offset, "next offset must advance");
                    offset = n;
                }
                None => break,
            }
        }
        assert_eq!(collected, data);
        Ok(())
    }

    #[test]
    fn mem_read_counts_invalid_utf8_by_original_bytes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut v = VcmStore::open(tmp.path(), SessionId("owner".into()), vec![])?;
        let (id, _) = v.save(HistoryVersion(1), &vec![0xff; 7000])?;
        let first = v.recall("mem_read", &json!({"id": id.0, "offset": 0}))?;
        assert_eq!(parse_next_offset(&first), Some(6000));
        assert_eq!(strip_footer(&first).chars().count(), CHARS);
        let second = v.recall("mem_read", &json!({"id": id.0, "offset": 6000}))?;
        assert_eq!(parse_next_offset(&second), None);
        assert_eq!(
            format!("{}{}", strip_footer(&first), strip_footer(&second)),
            "\u{FFFD}".repeat(7000)
        );
        Ok(())
    }

    #[test]
    fn mem_read_leading_continuation_bytes_are_not_skipped() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut v = VcmStore::open(tmp.path(), SessionId("owner".into()), vec![])?;
        let (id, _) = v.save(HistoryVersion(1), &vec![0x80; 7000])?;
        let first = v.recall("mem_read", &json!({"id": id.0, "offset": 0}))?;
        assert_eq!(parse_next_offset(&first), Some(6000));
        assert_eq!(strip_footer(&first).chars().count(), CHARS);
        let second = v.recall("mem_read", &json!({"id": id.0, "offset": 6000}))?;
        assert_eq!(parse_next_offset(&second), None);
        assert_eq!(
            format!("{}{}", strip_footer(&first), strip_footer(&second)),
            "\u{FFFD}".repeat(7000)
        );
        let mut v2 = VcmStore::open(tmp.path(), SessionId("owner2".into()), vec![])?;
        let mut data = vec![b'a'];
        data.extend(vec![0x80; 7000]);
        let (id2, _) = v2.save(HistoryVersion(1), &data)?;
        let first2 = v2.recall("mem_read", &json!({"id": id2.0, "offset": 1}))?;
        assert_eq!(parse_next_offset(&first2), Some(6001));
        assert_eq!(strip_footer(&first2).chars().count(), CHARS);
        Ok(())
    }

    #[test]
    fn mem_read_mid_char_offset_chains_without_gap_or_duplication() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut v = VcmStore::open(tmp.path(), SessionId("owner".into()), vec![])?;
        let data = format!("{}{}", "日".repeat(7000), "文".repeat(7000));
        let (id, _) = v.save(HistoryVersion(1), data.as_bytes())?;
        let mut offset = 1usize;
        let mut collected = String::new();
        loop {
            let result = v.recall("mem_read", &json!({"id": id.0, "offset": offset}))?;
            let next = parse_next_offset(&result);
            collected += strip_footer(&result);
            match next {
                Some(n) => {
                    assert!(n > offset, "next offset must advance");
                    offset = n;
                }
                None => break,
            }
        }
        assert_eq!(
            collected,
            format!("{}{}", "日".repeat(6999), "文".repeat(7000))
        );
        Ok(())
    }

    #[test]
    fn mem_grep_no_matches_returns_no_matches_via_recall_only() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut v = VcmStore::open(tmp.path(), SessionId("owner".into()), vec![])?;
        let (id, _) = v.save(HistoryVersion(1), b"hello")?;
        assert_eq!(
            v.recall("mem_grep", &json!({"query": "zzz", "id": id.0}))?,
            "No matches."
        );
        assert_eq!(v.grep("zzz", Some(id))?, "");
        Ok(())
    }
}

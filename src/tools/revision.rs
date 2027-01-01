use super::{CAP, ToolOutput, arg, edited, read_lines, stage};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileRevision {
    Current(String),
    Unread,
    Conflict,
}

fn stamp(mode: u32, hash: blake3::Hash) -> String {
    format!("{mode:o}:{hash}")
}

// Why: Hash the bytes underlying the selected lines, including buffered read-ahead, in one pass.
struct Observed {
    file: fs::File,
    meta: fs::Metadata,
    hash: blake3::Hasher,
}

impl Read for Observed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

impl Observed {
    fn open(path: &Path, flags: i32) -> Result<Self> {
        let file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | flags)
            .open(path)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "expected a regular file");
        Ok(Self {
            file,
            meta,
            hash: blake3::Hasher::new(),
        })
    }

    fn finish(&mut self, target: Option<&Path>) -> Result<String> {
        let before = &self.meta;
        let remaining = before.len().saturating_sub(self.hash.count());
        self.hash
            .update_reader(self.file.by_ref().take(remaining))?;
        let now = match target {
            Some(path) => path.symlink_metadata()?,
            None => self.file.metadata()?,
        };
        ensure!(
            before.dev() == now.dev()
                && before.ino() == now.ino()
                && before.len() == now.len()
                && before.len() == self.hash.count()
                && before.mode() == now.mode()
                && before.ctime() == now.ctime()
                && before.ctime_nsec() == now.ctime_nsec(),
            "file changed during read"
        );
        Ok(stamp(before.mode(), self.hash.finalize()))
    }
}

pub(super) fn read(path: &Path, args: &Value) -> Result<ToolOutput> {
    if args.get("_expected").is_none() {
        return read_lines(fs::File::open(path)?, args).map(ToolOutput::text);
    }
    let mut source = Observed::open(path, 0)?;
    let text = read_lines(&mut source, args)?;
    Ok(ToolOutput {
        revision: Some(FileRevision::Current(source.finish(None)?)),
        ..ToolOutput::text(text)
    })
}

fn checked(path: &Path, expected: &str, original: Option<&mut Vec<u8>>) -> Result<fs::Permissions> {
    let mut source = Observed::open(path, libc::O_NOFOLLOW)?;
    if let Some(data) = original {
        source.by_ref().take(CAP + 1).read_to_end(data)?;
        ensure!(data.len() as u64 <= CAP, "file too large");
    }
    ensure!(
        source.finish(Some(path))? == expected,
        "contents or permissions changed"
    );
    Ok(source.meta.permissions())
}

fn conflict(path: &Path, error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput {
        revision: Some(FileRevision::Conflict),
        ..ToolOutput::failure(format!("Update blocked for {}: {error}", path.display()))
    }
}

pub(super) fn update(
    path: &Path,
    args: &Value,
    edit: bool,
    expected: &Value,
) -> Result<ToolOutput> {
    let mut original = Vec::new();
    let existing = if expected.is_null() {
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !edit => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
            Ok(_) => {
                return Ok(ToolOutput {
                    revision: Some(FileRevision::Unread),
                    ..ToolOutput::failure(format!("Read {} before modifying it", path.display()))
                });
            }
        }
    } else {
        let stamp = expected.as_str().context("invalid _expected")?;
        match checked(path, stamp, edit.then_some(&mut original)) {
            Ok(permissions) => Some((stamp, permissions)),
            Err(e) => return Ok(conflict(path, e)),
        }
    };
    let text = if edit {
        edited(String::from_utf8(original)?, args)?
    } else {
        arg(args, "content")?.to_owned()
    };
    publish(path, &text, existing)
}

fn publish(
    path: &Path,
    text: &str,
    existing: Option<(&str, fs::Permissions)>,
) -> Result<ToolOutput> {
    let file = stage(path, text, existing.is_some())?;
    if let Some((_, permissions)) = &existing {
        file.as_file()
            .set_permissions(permissions.clone())
            .with_context(|| format!("set permissions {}", path.display()))?;
    }
    let saved = stamp(
        file.as_file().metadata()?.mode(),
        blake3::hash(text.as_bytes()),
    );
    if let Some((expected, _)) = existing {
        if let Err(error) = checked(path, expected, None) {
            return Ok(conflict(path, error));
        }
        // Why: Rename has no compare-and-swap. Keep it adjacent to the last path check.
        file.persist(path)
            .with_context(|| format!("write {}", path.display()))?;
    } else if let Err(error) = file.persist_noclobber(path) {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            return Ok(conflict(path, error));
        }
        return Err(error).with_context(|| format!("write {}", path.display()));
    }
    Ok(ToolOutput {
        revision: Some(FileRevision::Current(saved)),
        ..ToolOutput::text(format!("Wrote {} bytes to {}", text.len(), path.display()))
    })
}

#[cfg(test)]
#[test]
fn a_read_cannot_attest_to_bytes_appended_after_the_returned_text() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("target");
    fs::write(&path, "original")?;
    let mut source = Observed::open(&path, 0)?;
    assert_eq!(read_lines(&mut source, &Value::Null)?, "original");
    fs::write(&path, "original plus a concurrent edit")?;
    assert!(source.finish(None).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn publish_does_not_clobber_a_concurrent_creation_or_update() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("target");
    fs::write(&path, "original")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    let stamp = Observed::open(&path, 0)?.finish(None)?;
    let perms = checked(&path, &stamp, None)?;
    for (text, mode) in [("other", 0o644), ("original", 0o640)] {
        fs::write(&path, text)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        for existing in [None, Some((stamp.as_str(), perms.clone()))] {
            let result = publish(&path, "mine", existing)?;
            assert_eq!(result.revision, Some(FileRevision::Conflict));
            assert_eq!(fs::read_to_string(&path)?, text);
            assert_eq!(path.metadata()?.mode() & 0o777, mode);
            assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        }
    }
    Ok(())
}

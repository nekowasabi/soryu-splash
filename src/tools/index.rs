use serde_json::Value;
use std::{
    cmp::Reverse,
    collections::{HashSet, VecDeque},
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 64 * 1024;

fn allowed(name: &str) -> bool {
    const SKIP: &[&str] = &[
        "target",
        "node_modules",
        "__pycache__",
        "dist",
        "build",
        "cache",
        "coverage",
        "vendor",
        "venv",
        "worktree",
        "worktrees",
    ];
    const SENSITIVE: &[&str] = &[
        "secret",
        "credential",
        "password",
        "passwd",
        "token",
        "private",
        "apikey",
        "id_rsa",
        "id_ed25519",
    ];
    let lower = name.to_ascii_lowercase();
    !name.starts_with('.')
        && !name.chars().any(char::is_control)
        && !SKIP.contains(&lower.as_str())
        && !SENSITIVE.iter().any(|part| lower.contains(part))
        && !lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|part| matches!(part, "env" | "key" | "keys"))
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut dirs = VecDeque::from([PathBuf::new()]);
    let mut files = Vec::new();
    let mut left = 4096;
    while let Some(dir) = dirs.pop_front() {
        let Ok(children) = fs::read_dir(root.join(&dir)) else {
            continue;
        };
        // Why: A truncated directory would depend on the filesystem's enumeration order.
        let mut entries = Vec::new();
        for entry in children {
            if left == 0 {
                return files;
            }
            left -= 1;
            entries.extend(entry);
        }
        entries.sort_by_cached_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|s| allowed(s)) else {
                continue;
            };
            let path = dir.join(name);
            if path.as_os_str().len() > 256 {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir()
                && entry
                    .path()
                    .join(".git")
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                dirs.push_back(path);
            } else if kind.is_file() {
                files.push(path);
            }
        }
    }
    files
}

fn read(path: &Path) -> Option<String> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= MAX_BYTES && !text.contains('\0')).then_some(text)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
}

fn declarations(text: &str) -> impl Iterator<Item = &str> {
    let mut tokens = words(&text[..text.floor_char_boundary(MAX_BYTES)]);
    std::iter::from_fn(move || {
        tokens.find(|w| {
            matches!(
                *w,
                "fn" | "def" | "func" | "function" | "class" | "struct" | "trait" | "enum"
            )
        })?;
        tokens.next()
    })
    .filter(|name| name.len() > 2 && !matches!(*name, "main" | "new" | "default"))
}

type Matches = Vec<(Reverse<u8>, usize, PathBuf)>;

pub(crate) fn is_source(path: &Path) -> bool {
    const CODE: &[&str] = &[
        "rs", "py", "js", "ts", "jsx", "tsx", "mjs", "cjs", "go", "sh", "rb", "c", "h", "cpp",
        "hpp", "java", "kt", "swift", "cs", "php", "sql", "lua", "bash", "scala",
    ];
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| CODE.iter().any(|s| s.eq_ignore_ascii_case(ext)))
}

#[derive(Default)]
struct WorkspaceIndex {
    specs: Matches,
    tests: Matches,
    callers: Matches,
}

impl WorkspaceIndex {
    fn add(&mut self, file: PathBuf, target: &Path, stem: &str) {
        const DOCS: &[&str] = &[
            "api",
            "compatibility",
            "spec",
            "specs",
            "specification",
            "requirements",
            "contract",
            "rules",
        ];
        let Some(name) = file.file_stem().and_then(|s| s.to_str()) else {
            return;
        };
        let name = name.to_ascii_lowercase();
        let ext = file.extension().and_then(|s| s.to_str()).unwrap_or("");
        let marker = name.split(['_', '.', '-']).any(|s| DOCS.contains(&s));
        let named = 3 * u8::from(name.contains(stem));
        let (group, score) = if matches!(ext, "md" | "rst" | "txt" | "adoc")
            || marker && matches!(ext, "" | "json" | "yaml" | "yml")
        {
            let readme = name == "readme" && file.iter().count() == 1;
            (
                &mut self.specs,
                named + 2 * u8::from(marker) + u8::from(readme),
            )
        } else if !is_source(&file) {
            return;
        } else if file
            .iter()
            .any(|s| s == "tests" || s == "test" || s == "__tests__")
            || name
                .split(['_', '.', '-'])
                .any(|s| matches!(s, "test" | "tests" | "spec"))
        {
            (
                &mut self.tests,
                named + u8::from(matches!(name.as_str(), "test" | "tests")),
            )
        } else {
            (&mut self.callers, 0)
        };
        let shared = file.iter().zip(target).take_while(|(a, b)| a == b).count();
        let distance = file.iter().count() + target.iter().count() - 2 * shared;
        group.push((Reverse(score), distance, file));
    }

    fn ranked(self, root: &Path, names: &HashSet<&str>) -> Vec<String> {
        let groups = [self.specs, self.tests, self.callers].map(|mut group| {
            group.sort_unstable();
            let mut hits: Vec<_> = group
                .into_iter()
                .take(96)
                .filter_map(|(Reverse(score), distance, file)| {
                    let text = read(&root.join(&file))?;
                    let referenced = words(&text).any(|w| names.contains(w));
                    let score = score + 8 * u8::from(referenced);
                    (score > 0).then_some((Reverse(score), distance, file))
                })
                .collect();
            hits.sort_unstable();
            hits
        });
        (0..12)
            .flat_map(|n| groups.iter().filter_map(move |group| group.get(n)))
            .take(12)
            .map(|(_, _, path)| path.to_str().unwrap().to_owned())
            .collect()
    }
}

pub(crate) fn related(path: &Path, args: &Value) -> Vec<String> {
    std::env::current_dir()
        .map(|root| related_at(&root, path, args))
        .unwrap_or_default()
}

fn related_at(root: &Path, path: &Path, args: &Value) -> Vec<String> {
    let path = path.strip_prefix(root).unwrap_or(path);
    let path = path.strip_prefix(".").unwrap_or(path);
    if path.is_absolute() || !path.iter().all(|name| name.to_str().is_some_and(allowed)) {
        return Vec::new();
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let files = files(root);
    let changes = args["edits"]
        .as_array()
        .into_iter()
        .flatten()
        .take(8)
        .flat_map(|e| [&e["oldText"], &e["newText"]])
        .chain([&args["content"]])
        .filter_map(Value::as_str);
    let mut names: HashSet<_> = changes.flat_map(declarations).collect();
    let include_original_declarations = names.is_empty() || args["content"].is_string();
    let original = files
        .iter()
        .find(|p| *p == path)
        .filter(|_| include_original_declarations)
        .and_then(|p| read(&root.join(p)));
    names.extend(original.as_deref().into_iter().flat_map(declarations));
    names.insert(stem);
    let mut index = WorkspaceIndex::default();
    let stem = stem.to_ascii_lowercase();
    for file in files {
        if file != path {
            index.add(file, path, &stem);
        }
    }
    index.ranked(root, &names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    fn put(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn body_edit_finds_spec_named_test_and_caller_of_declared_function() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(
            root,
            "lib/normalize.py",
            "def clean_record(row):\n    return row",
        );
        put(root, "docs/import-spec.md", "Blank rows are invalid.");
        put(root, "tests/test_normalize.py", "assert True");
        put(root, "app.py", "clean_record(row)");
        put(root, "tests/test_other.py", "clean_recording(row)");
        put(root, "docs/other.md", "Unrelated");
        let args = json!({"edits":[{"oldText":"return row", "newText":"return row.strip()"}]});
        assert_eq!(
            related_at(root, Path::new("./lib/normalize.py"), &args),
            ["docs/import-spec.md", "tests/test_normalize.py", "app.py"]
        );
    }

    #[test]
    fn new_file_uses_proposed_symbols_and_keeps_each_kind_near_the_top() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for n in (0..20).rev() {
            put(root, &format!("tests/case{n:02}.rs"), "parse_event();");
        }
        put(root, "docs/usage.md", "Call parse_event first");
        put(root, "src/main.rs", "parse_event();");
        let path = root.join("src/lib.rs");
        let args = json!({"content":"pub fn parse_event() {}"});
        let found = related_at(root, &path, &args);
        assert_eq!(found.len(), 12);
        assert_eq!(
            &found[..3],
            ["docs/usage.md", "tests/case00.rs", "src/main.rs"]
        );
        assert_eq!(found, related_at(root, &path, &args));
    }

    #[test]
    fn replacement_finds_callers_of_the_removed_api() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, "src/lib.rs", "pub fn parse_config() {}");
        put(root, "src/cli.rs", "parse_config();");
        put(root, "tests/config.rs", "read_config();");
        let args = json!({"content":"pub fn read_config() {}"});
        assert_eq!(
            related_at(root, Path::new("src/lib.rs"), &args),
            ["tests/config.rs", "src/cli.rs"]
        );
    }

    #[test]
    fn changed_declarations_focus_the_search_in_a_large_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(
            root,
            "src/lib.rs",
            "pub fn helper() {}\npub fn parse_config() {}",
        );
        put(root, "src/other.rs", "helper();");
        put(root, "src/cli.rs", "read_config();");
        put(root, "docs/config-spec.md", "Configuration rules");
        put(root, "tests/legacy.rs", "parse_config();");
        for n in 0..260 {
            put(root, &format!("notice{n}.md"), "Unrelated");
        }
        let args =
            json!({"edits":[{"oldText":"pub fn parse_config", "newText":"pub fn read_config"}]});
        assert_eq!(
            related_at(root, Path::new("src/lib.rs"), &args),
            ["docs/config-spec.md", "tests/legacy.rs", "src/cli.rs"]
        );
    }

    #[test]
    fn skips_sensitive_hidden_generated_linked_and_binary_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in [
            ".env",
            ".git/readme.md",
            ".worktree/app.py",
            "sub/.git",
            "sub/main.py",
            "target/sample.py",
            "node_modules/test.py",
            "build/script.py",
            "secrets/test.py",
            "credentials.md",
            "API_KEY.txt",
            "private-key.pem",
            "access_token.py",
            "weird\nname.py",
            "safe.py",
        ] {
            put(root, path, "normalize()");
        }
        put(root, "bad.py", "normalize()\0");
        put(root, "large.py", &"normalize()".repeat(100_000));
        symlink(root.join("safe.py"), root.join("alias.py")).unwrap();
        symlink(root.join("secrets"), root.join("linked")).unwrap();
        let args = json!({"content":"def normalize(): pass"});
        assert_eq!(
            related_at(root, Path::new("normalize.py"), &args),
            ["safe.py"]
        );
        for path in ["../normalize.py", ".env", "secrets/normalize.py"] {
            assert!(related(Path::new(path), &args).is_empty());
        }
    }
}

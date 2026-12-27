use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{env, fs, io::ErrorKind, path::Path};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub deny: Vec<String>,
    allow_git_commit: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            deny: vec!["rm".into()],
            allow_git_commit: false,
        }
    }
}

impl Config {
    pub fn current() -> Result<Self> {
        Self::load(
            &env::home_dir()
                .context("no home")?
                .join(".soryu/config.yml"),
        )
    }

    fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        let config: Self =
            serde_yaml_ng::from_str(&text).with_context(|| path.display().to_string())?;
        for name in &config.deny {
            ensure!(
                !matches!(name.as_str(), "" | "." | "..")
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_.+-".contains(&c)),
                "{} の deny には引数やパスを含まないコマンド名を指定してください",
                path.display()
            );
        }
        Ok(config)
    }

    fn check(&self, name: &str) -> Result<()> {
        ensure!(
            !self.deny.iter().any(|denied| denied == name),
            "~/.soryu/config.yml の deny で {name} を拒否しました。別の方法で同じ操作を試さないでください。"
        );
        Ok(())
    }

    pub fn authorize(&self, command: &str) -> Result<Option<Vec<String>>> {
        self.check("bash")?;
        let line = command.trim();
        let (parts, literal) = commands(line, ";&|()<>\n");
        for part in parts {
            let mut words = shlex::Shlex::new(part);
            while let Some(word) = words.next() {
                if word.contains('=') {
                    continue;
                }
                let name = word.rsplit('/').next().unwrap_or(&word);
                self.check(name)?;
                if matches!(
                    name,
                    "!" | "env" | "command" | "exec" | "sudo" | "time" | "--"
                ) {
                    continue;
                }
                if self.allow_git_commit && name == "git" {
                    let args: Vec<_> = words.by_ref().collect();
                    if git_write(&args) {
                        ensure!(
                            part == line && line.starts_with("git ") && !words.had_error && literal,
                            "git add と git commit -m は変数展開を使わず、それぞれ単独で実行してください"
                        );
                        return Ok(Some(args));
                    }
                }
                break;
            }
        }
        Ok(None)
    }
}

fn git_write(args: &[String]) -> bool {
    match args {
        [cmd, flag, _] if cmd == "commit" && flag == "-m" => true,
        [cmd, paths @ ..] if cmd == "add" && !paths.is_empty() => {
            paths.iter().take_while(|s| *s != "--").all(|s| {
                !s.starts_with('-') || matches!(s.as_str(), "-A" | "--all" | "-u" | "--update")
            })
        }
        _ => false,
    }
}

pub(crate) fn git_inspection(line: &str) -> bool {
    let (parts, literal) = commands(line, ";&|\n");
    literal
        && line.starts_with("git ")
        && !line.contains(['<', '>', '(', ')'])
        && parts
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .all(|part| match shlex::split(part).as_deref() {
                Some([cmd, ..]) if matches!(cmd.as_str(), "echo" | "printf") => true,
                Some([cmd, op, args @ ..]) => {
                    cmd == "git"
                        && matches!(op.as_str(), "diff" | "status")
                        && !args.iter().any(|a| a.starts_with("--output"))
                }
                _ => false,
            })
}

// Why: Plain status and diff succeed even if the files are wrong.
fn git_displays_only(mut words: shlex::Shlex<'_>) -> bool {
    match words.next().as_deref() {
        Some("status") => true,
        Some("diff") => !words
            .take_while(|arg| arg != "--")
            .any(|arg| matches!(arg.as_str(), "--check" | "--exit-code" | "--quiet")),
        _ => false,
    }
}

pub(crate) fn has_check(line: &str) -> bool {
    for step in commands(line, ";").0 {
        // Why: An unquoted || can hide a failed check or skip it entirely despite set -e.
        let conditional = step.contains("||") && commands(step, "|").0.contains(&"");
        for part in commands(step, "&|\n").0 {
            let mut words = shlex::Shlex::new(part);
            let Some(word) = words.find(|w| !w.contains('=')) else {
                continue;
            };
            match word.rsplit('/').next().unwrap_or_default() {
                "exit" | "return" => return false,
                _ if conditional => continue,
                ":" | "true" | "false" | "echo" | "printf" | "set" => continue,
                fd if fd.bytes().all(|c| c.is_ascii_digit()) => continue,
                "git" if git_displays_only(words) => continue,
                _ => return true,
            }
        }
    }
    false
}

// Why: Check literal commands before side effects. The OS also blocks denied executables in descendants.
fn commands<'a>(line: &'a str, separators: &str) -> (Vec<&'a str>, bool) {
    let mut quote = None;
    let mut escape = false;
    let mut literal = true;
    let parts = line
        .split(|c| {
            if escape {
                escape = false;
            } else if c == '\\' && quote != Some('\'') {
                escape = true;
            } else if quote == Some(c) {
                quote = None;
            } else if quote != Some('\'') && matches!(c, '$' | '`') {
                literal = false;
                return c == '`';
            } else if quote.is_none() {
                match c {
                    '\'' | '"' => quote = Some(c),
                    _ if separators.contains(c) => return true,
                    _ => {}
                }
            }
            false
        })
        .collect();
    (parts, literal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_commands_and_leaves_arguments_alone() {
        let config = Config::default();
        for cmd in [
            "rm file",
            "echo ok;/bin/rm file",
            "printf hello | rm file",
            "false || command 'rm' file",
            "true\n/usr/bin/env X=1 r\\m file",
            "echo $(rm file)",
        ] {
            let error = config.authorize(cmd).unwrap_err();
            assert!(error.to_string().contains("rm"), "{cmd}: {error}");
        }
        for cmd in [
            "rmdir empty",
            "printf '%s' 'a; rm file'",
            "echo /bin/rm",
            "echo $rm",
            "test -e rm",
        ] {
            assert!(config.authorize(cmd).is_ok(), "{cmd}");
        }
    }

    #[test]
    fn printing_a_label_or_redirecting_it_is_not_a_check() {
        for cmd in [
            "echo 'cargo test; PASS'",
            "printf result >&2",
            "set -e; printf done; true",
            "exit 0; cargo test",
            "false || true",
            "echo checking; test -s missing || echo FAILED",
            "echo checking || cargo test",
            "test -s missing || true",
            "true || cargo test",
            "false || exit 0; cargo test",
            "git diff --stat; git status --short",
            "git diff -- --check",
        ] {
            assert!(!has_check(cmd), "{cmd}");
        }
        assert!(has_check("echo progress; cargo test"));
        assert!(has_check("printf 'data' | grep data"));
        assert!(has_check("test 'a||b' = 'a||b'"));
        assert!(has_check("grep optional log || true; cargo test"));
        assert!(has_check("git diff --check"));
        assert!(has_check("git diff --quiet -- src"));
        assert!(has_check("git status --short | grep modified"));
    }

    #[test]
    fn restrict_only_standalone_git_inspections_to_read_only() {
        assert!(git_inspection("git status --short && git diff -- test.py"));
        assert!(git_inspection("git status --short; echo ---; git diff"));
        assert!(git_inspection("git status; printf '%s\\n' '--'; git diff"));
        for cmd in [
            "git diff --output=patch",
            "git diff > patch",
            "git status; touch file",
            "git status; echo --- > file; git diff",
            "git status; echo $(touch file); git diff",
            "git status; printf 'x'; git diff --output=patch",
            "git diff $(echo path)",
            "git add -- file",
        ] {
            assert!(!git_inspection(cmd), "{cmd}");
        }
    }

    #[test]
    fn only_literal_git_commands_get_write_access() {
        let config = Config {
            allow_git_commit: true,
            ..Config::default()
        };
        assert_eq!(
            config
                .authorize("git commit -m 'fix: a & b'")
                .unwrap()
                .unwrap(),
            ["commit", "-m", "fix: a & b"]
        );
        for cmd in [
            "git add --all && echo bad",
            "git add a > .git/hooks/pre-commit",
            "git commit -m \"$(touch bad)\"",
            "git commit --amend -m bad",
            "git -c core.hooksPath=bad commit -m bad",
            "git config user.name bad",
        ] {
            assert!(!matches!(config.authorize(cmd), Ok(Some(_))), "{cmd}");
        }
    }
}

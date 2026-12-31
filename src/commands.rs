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

// Why: Only a bare line-count filter or a numeric `sed -n` print is a display-only pipe.
fn display_only_filter(part: &str) -> bool {
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit());
    match shlex::split(part).as_deref() {
        Some([cmd]) if matches!(cmd.as_str(), "head" | "tail") => true,
        Some([cmd, arg]) if matches!(cmd.as_str(), "head" | "tail") => {
            arg.starts_with('-') && digits(&arg[1..]) || arg.starts_with("-n") && digits(&arg[2..])
        }
        Some([cmd, flag, count]) if matches!(cmd.as_str(), "head" | "tail") && flag == "-n" => {
            digits(count)
        }
        Some([cmd, flag, expr]) if cmd == "sed" && flag == "-n" => {
            let Some(stripped) = expr.strip_suffix('p') else {
                return false;
            };
            let mut count = 0;
            for part in stripped.split(',') {
                if !digits(part) {
                    return false;
                }
                count += 1;
            }
            (1..=2).contains(&count)
        }
        _ => false,
    }
}

// Why: A single grep/rg search is read-only only when no other command, redirect, expansion, or external-command option is present.
pub(crate) fn read_only_inspection(line: &str) -> bool {
    let (parts, literal) = commands(line, ";&|\n");
    if !literal || line.contains(['<', '>', '(', ')']) {
        return false;
    }
    if parts.len() == 1 {
        let Some(words) = shlex::split(parts[0]) else {
            return false;
        };
        if words.len() >= 2
            && words
                .first()
                .is_some_and(|w| matches!(w.as_str(), "grep" | "rg"))
        {
            return !words.iter().skip(1).any(|a| {
                a == "--pre"
                    || a.starts_with("--pre=")
                    || a.starts_with("--pre-glob")
                    || a == "--hostname-bin"
                    || a.starts_with("--hostname-bin=")
                    || a.starts_with("--output")
            });
        }
    }
    line.starts_with("git ")
        && parts
            .into_iter()
            .filter(|part| !part.trim().is_empty())
            .all(|part| match shlex::split(part).as_deref() {
                Some([cmd, ..]) if matches!(cmd.as_str(), "echo" | "printf") => true,
                Some([cmd, args @ ..]) if cmd == "git" => {
                    git_inspection(args).is_some()
                        && !args.iter().any(|a| a.starts_with("--output"))
                }
                _ => display_only_filter(part),
            })
}

enum GitInspection {
    Display,
    Check,
}

fn git_inspection(mut args: &[String]) -> Option<GitInspection> {
    while let Some((arg, rest)) = args.split_first() {
        match arg.as_str() {
            "--no-pager" | "-P" | "--no-optional-locks" => args = rest,
            "-C" | "-c" => args = rest.get(1..)?,
            "status" => return Some(GitInspection::Display),
            "diff" => {
                let check = rest
                    .iter()
                    .take_while(|a| *a != "--")
                    .any(|a| matches!(a.as_str(), "--check" | "--exit-code" | "--quiet"));
                return Some(if check {
                    GitInspection::Check
                } else {
                    GitInspection::Display
                });
            }
            _ => return None,
        }
    }
    None
}

pub(crate) fn has_check(line: &str) -> bool {
    let is_nonzero_exit = |part: &str| -> bool {
        match shlex::split(part).as_deref() {
            Some([cmd, arg]) if matches!(cmd.as_str(), "exit" | "return") => {
                arg.parse::<u8>().is_ok_and(|code| code != 0)
            }
            _ => false,
        }
    };
    let mut depth: usize = 0;
    let mut steps = commands(line, ";\n")
        .0
        .into_iter()
        .filter(|segment| !segment.trim().is_empty())
        .peekable();
    while let Some(first) = steps.next() {
        let mut step: std::borrow::Cow<'_, str> = std::borrow::Cow::Borrowed(first);
        // Why: A line ending in ||, &&, or a pipe continues the same statement.
        while step.trim_end().ends_with('|') || step.trim_end().ends_with("&&") {
            let Some(next) = steps.next() else { break };
            let owned = step.to_mut();
            owned.push('\n');
            owned.push_str(next);
        }
        let or_parts = commands(&step, "|").0;
        let blocked = (or_parts.contains(&"")
            && !matches!(or_parts.as_slice(), [_, "", right] if is_nonzero_exit(right)))
            || (steps.peek().is_some() && commands(&step, "&").0.contains(&""));
        // Why: A check inside a control structure may not run, so it does not prove verification.
        for part in commands(&step, "&|")
            .0
            .into_iter()
            .filter(|part| !part.trim().is_empty())
        {
            let mut words = shlex::Shlex::new(part);
            while let Some(word) = words.next() {
                if word.contains('=') {
                    continue;
                }
                let name = word.rsplit('/').next().unwrap_or_default();
                match name {
                    "if" | "while" | "until" | "for" | "select" | "case" => {
                        depth += 1;
                        continue;
                    }
                    "fi" | "done" | "esac" => {
                        depth = depth.saturating_sub(1);
                        break;
                    }
                    "then" | "else" | "do" | "elif" => continue,
                    "exit" | "return" => match words.next() {
                        Some(arg) if arg.parse::<u8>().is_ok_and(|code| code != 0) => break,
                        _ => return false,
                    },
                    ":" | "true" | "false" | "echo" | "printf" | "set" | "pwd" | "cd" => break,
                    _ if !name.is_empty() && name.bytes().all(|c| c.is_ascii_digit()) => break,
                    _ if blocked || depth > 0 => break,
                    "git" => {
                        let inspection = git_inspection(&words.collect::<Vec<_>>());
                        if matches!(inspection, Some(GitInspection::Display)) {
                            break;
                        }
                        return true;
                    }
                    "head" | "tail" | "sed" if display_only_filter(part) => break,
                    _ => return true,
                }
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
            "git -C . --no-pager diff -- --check",
            "git -P -c color.ui=false status --short",
            "git diff -- --check",
            "pwd",
            "pwd; echo ok",
            "git status --short | head -20",
            "git status --short | tail -20",
            "pwd | head -20",
            "echo data | head -20",
            "pwd; test -d target && echo exists || echo missing; git status --short | head -20; echo ok",
            "head -20",
            "pwd; tail -n 3",
            "cd . && git status --short && echo --- && git diff --stat",
            "cd . && false && if test -s ok; then echo ok; else echo failed; fi && echo done || true",
            "cd . || exit 1\necho done",
            "true ||\ncargo test",
            "test -e missing && cargo test; echo done",
            "grep missing file && cargo test; echo done",
            "git diff --stat; git diff -- tests/cutover.rs | head -n 120",
            "git diff -- tests/cutover.rs | sed -n '1,200p'",
            "git diff -- tests/cutover.rs | head -20",
            "git diff -- tests/cutover.rs | tail -20",
            "git diff -- tests/cutover.rs | sed -n '1p'",
            "if false; then\n  test -s surely_missing\nfi",
            "while false; do\n  test -s surely_missing\ndone",
            "for x in; do\n  test -s surely_missing\ndone",
            "if false; then\n  if true; then\n    test -s surely_missing\n  fi\nfi",
            "if false; then if true; then test -s surely_missing; fi; fi",
            "if true; then\n  exit 0\nfi\ntest -s file",
            "echo value=x cargo test",
            "if true; then exit 0; fi; test -s file",
        ] {
            assert!(!has_check(cmd), "{cmd}");
        }
        assert!(has_check("echo progress; cargo test"));
        assert!(has_check("printf 'data' | grep data"));
        assert!(has_check("test 'a||b' = 'a||b'"));
        assert!(has_check("grep optional log || true; cargo test"));
        assert!(has_check("git diff --check"));
        assert!(has_check("git --no-pager status; test -s file"));
        assert!(has_check("git diff --quiet -- src"));
        assert!(has_check("git status --short | grep modified"));
        assert!(has_check("pwd | grep target"));
        assert!(has_check("cargo test 2>&1 | tail -20"));
        assert!(has_check("head -20 file"));
        assert!(has_check("tail -20 file"));
        assert!(has_check("pwd\nhead -n 3 file"));
        assert!(has_check("true && tail -1 file"));
        assert!(has_check("git diff --check | head -20"));
        assert!(has_check("cd . || exit 1\ncargo test"));
        assert!(has_check("cargo test || exit 1"));
        assert!(has_check("cargo test && echo done"));
        assert!(has_check("test -s file && echo checked >> check.log"));
        assert!(has_check(
            "if false; then\n  test -s surely_missing\nfi\ntest -s file"
        ));
        assert!(has_check(
            "while false; do\n  test -s surely_missing\ndone\ntest -s file"
        ));
        assert!(has_check("test -s if"));
        assert!(has_check("test -s while"));
        assert!(has_check("echo if; test -s file"));
    }

    #[test]
    fn git_global_flags_preserve_display_and_check_semantics() {
        for options in [
            "--no-optional-locks",
            "-P",
            "-C . -c color.ui=false --no-pager",
        ] {
            let display = format!("git {options} diff -- --check");
            assert!(read_only_inspection(&display), "{display}");
            assert!(!has_check(&display), "{display}");
            assert!(has_check(&format!("git {options} diff --check")));
        }
    }

    #[test]
    fn restrict_only_standalone_git_inspections_to_read_only() {
        assert!(read_only_inspection(
            "git status --short && git diff -- test.py"
        ));
        assert!(read_only_inspection(
            "git status --short; echo ---; git diff"
        ));
        assert!(read_only_inspection(
            "git status; printf '%s\\n' '--'; git diff"
        ));
        assert!(read_only_inspection(
            "git diff --stat; git diff -- tests/cutover.rs | head -n 120"
        ));
        assert!(read_only_inspection(
            "git diff -- tests/cutover.rs | sed -n '1,200p'"
        ));
        assert!(read_only_inspection(
            "git diff -- tests/cutover.rs | head -20"
        ));
        assert!(read_only_inspection(
            "git diff -- tests/cutover.rs | tail -20"
        ));
        assert!(read_only_inspection(
            "git diff -- tests/cutover.rs | sed -n '1p'"
        ));
        for cmd in [
            "git diff --output=patch",
            "git -C . --no-pager diff --output=patch",
            "git -C . add -- file",
            "git diff > patch",
            "git status; touch file",
            "git status; echo --- > file; git diff",
            "git status; echo $(touch file); git diff",
            "git status; printf 'x'; git diff --output=patch",
            "git diff $(echo path)",
            "git add -- file",
            "git diff -- tests/cutover.rs | head -20 file",
            "git diff -- tests/cutover.rs | sed -i '1p' file",
            "git diff -- tests/cutover.rs | sed -n 's/a/b/'",
            "git diff -- tests/cutover.rs | grep modified",
            "git diff -- tests/cutover.rs | head -20 > patch",
            "git diff -- tests/cutover.rs | head -20 $(echo x)",
        ] {
            assert!(!read_only_inspection(cmd), "{cmd}");
        }
    }

    #[test]
    fn single_grep_and_rg_searches_are_read_only() {
        for cmd in [
            "grep -n 'pattern' file",
            "grep -n pattern file",
            "rg -n pattern file",
            "rg pattern file",
            "rg -n 'pattern' file",
        ] {
            assert!(read_only_inspection(cmd), "{cmd}");
        }
        for cmd in [
            "grep -n pattern file > out",
            "grep -n pattern file; touch file",
            "grep -n pattern file && echo done",
            "grep -n pattern file | head -20",
            "grep -n $(touch file) file",
            "grep -n pattern file; echo done",
            "rg --pre 'touch file' pattern file",
            "rg -n pattern file --pre=touch",
            "rg --pre-glob 'x' pattern file",
            "rg --hostname-bin 'touch file' pattern file",
            "rg -n pattern file --hostname-bin=touch",
            "rg -n pattern file > out",
            "./grep -n pattern file",
            "tools/rg -n pattern file",
            "grep -n pattern file &",
            "rg -n pattern file &",
        ] {
            assert!(!read_only_inspection(cmd), "{cmd}");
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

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
        let (parts, literal) = commands(line);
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

// Why: Check literal commands before side effects. The OS also blocks denied executables in descendants.
fn commands(line: &str) -> (Vec<&str>, bool) {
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
                    ';' | '&' | '|' | '(' | ')' | '<' | '>' | '\n' => return true,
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

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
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

pub(crate) fn git_commit(line: &str) -> bool {
    shlex::split(line).is_some_and(|argv| matches!(argv.as_slice(), [git, sub, ..] if git == "git" && sub == "commit" && git_write(&argv[1..])))
}

pub(crate) fn nonempty_target(command: &str) -> Option<String> {
    let (steps, literal) = commands(command, ";&|\n");
    if !literal
        || steps
            .iter()
            .any(|s| matches!(s.split_whitespace().next(), Some("cd" | "pushd" | "popd")))
    {
        return None;
    }
    let mut target = None;
    for step in steps {
        let words = shlex::split(step)?;
        if let [test, flag, path] = words.as_slice()
            && test == "test"
        {
            if flag != "-s" || target.is_some() {
                return None;
            }
            target = Some(path.clone());
        }
    }
    target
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
        if matches!(
            words.first().map(String::as_str),
            Some("cat" | "head" | "tail" | "ls" | "wc" | "pwd" | "test" | "[")
        ) {
            return true;
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CheckStrength {
    DisplayOnly,
    Existence,
    Syntax,
    Assertion,
    Behavioral,
    Unknown,
}

fn python_assertion(source: &str, subjects: &mut Vec<String>) -> CheckStrength {
    let mut strength = CheckStrength::Unknown;
    // Why: An indented assert or a one-line suite may never execute.
    for line in commands(source, "\n").0 {
        let code = commands(line, "#").0[0];
        if code.contains("exit(") || code.contains("quit(") {
            return CheckStrength::Unknown;
        }
        let first = code.split([' ', '\t', '(', ':']).next().unwrap_or_default();
        if first.is_empty()
            || [
                "if", "elif", "else", "while", "for", "try", "except", "finally", "with", "def",
                "class", "async",
            ]
            .contains(&first)
        {
            continue;
        }
        for stmt in commands(code, ";").0 {
            let stmt = stmt.trim_start();
            if let Some(expr) = stmt
                .strip_prefix("assert ")
                .or_else(|| stmt.strip_prefix("assert("))
            {
                let expr = expr.trim_start_matches(['(', ' ']);
                let name = expr
                    .strip_prefix("not ")
                    .unwrap_or(expr)
                    .trim_start_matches(['(', ' '])
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or_default();
                if name.starts_with(char::is_alphabetic)
                    && !matches!(name, "True" | "False" | "None")
                {
                    let target = expr.split_once("==").map_or(expr, |(left, _)| left).trim();
                    if [
                        ".exists(",
                        ".is_file(",
                        ".is_dir(",
                        ".isfile(",
                        ".isdir(",
                        ".st_size",
                        ".getsize(",
                    ]
                    .iter()
                    .any(|op| target.contains(op))
                    {
                        if strength != CheckStrength::Behavioral {
                            strength = CheckStrength::Existence;
                        }
                    } else {
                        strength = CheckStrength::Behavioral;
                        subjects.push(format!("assert {}", expr.trim()));
                    }
                }
            }
        }
    }
    strength
}

fn classify_command(name: &str, args: &[String], subjects: &mut Vec<String>) -> CheckStrength {
    use CheckStrength::*;
    let first = args.first().map_or("", String::as_str);
    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_str()));
    match (name, first) {
        (
            ":" | "true" | "false" | "echo" | "printf" | "pwd" | "cd" | "set" | "ls" | "cat"
            | "head" | "tail" | "wc" | "sed",
            _,
        ) => DisplayOnly,
        ("git", _) => match git_inspection(args) {
            Some(GitInspection::Display) => DisplayOnly,
            Some(GitInspection::Check) => Assertion,
            None => Unknown,
        },
        ("test", _) if args.len() < 2 => Unknown,
        ("[" | "[[", _) if args.len() < 3 => Unknown,
        ("test" | "[" | "[[", "-s" | "-e" | "-d" | "-f" | "-L") => Existence,
        ("test" | "[" | "[[", _) => Assertion,
        ("rg", _) if has(&["--files", "--type-list"]) => DisplayOnly,
        _ if has(&["--help", "--version"]) => DisplayOnly,
        ("grep" | "rg" | "diff" | "cmp", _) if !args.is_empty() => Assertion,
        _ if has(&["-h", "--list", "--collect-only", "--co", "--dry-run"]) => DisplayOnly,
        ("cargo", "test") if has(&["--no-run"]) => Syntax,
        ("go", "test") if has(&["-c"]) => Syntax,
        ("go", "test") if has(&["-list", "-n"]) => DisplayOnly,
        ("cargo", "check" | "build") | ("sh" | "bash", "-n") => Syntax,
        ("cargo" | "go" | "npm", "test") | ("pytest", _) => Behavioral,
        ("python" | "python3", "-m") => match args.get(1).map(String::as_str) {
            Some("pytest" | "unittest") => Behavioral,
            Some("py_compile" | "compileall") => Syntax,
            _ => Unknown,
        },
        ("python" | "python3", "-c") if args.len() == 2 => python_assertion(&args[1], subjects),
        _ => Unknown,
    }
}

fn python_setup_flag(word: &str) -> bool {
    matches!(word, "-I" | "-B" | "-IB" | "-BI")
}

fn python_heredoc(line: &str) -> Option<String> {
    let (cmd, body) = line.split_once("<<")?;
    let (tag, body) = body.split_once('\n')?;
    let cmd = cmd.trim_end().strip_suffix(" -").unwrap_or(cmd.trim_end());
    let mut program = cmd.trim_end();
    while let Some((head, flag)) = program.rsplit_once([' ', '\t'])
        && python_setup_flag(flag)
    {
        program = head.trim_end();
    }
    let prefix = program
        .strip_suffix("python3")
        .or_else(|| program.strip_suffix("python"))?;
    if !prefix.is_empty()
        && !prefix
            .trim_end_matches([' ', '\t'])
            .ends_with([';', '&', '|', '\n'])
    {
        return None;
    }
    let (source, end) = body.rsplit_once('\n')?;
    if !(tag.trim().trim_matches(['\'', '"']) == end
        && !end.is_empty()
        && end.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !source.lines().any(|l| l == end))
    {
        return None;
    }
    Some(format!("{cmd} -c {}", shlex::try_quote(source).ok()?))
}

pub(crate) struct BashCheck {
    pub strength: CheckStrength,
    pub subjects: Vec<String>,
}

pub(crate) fn classify_bash(line: &str) -> BashCheck {
    let mut subjects = Vec::new();
    let strength = classify_steps(line, &mut subjects);
    if subjects.is_empty()
        || !matches!(
            strength,
            CheckStrength::Behavioral | CheckStrength::Assertion
        )
    {
        subjects = vec![line.trim().to_owned()];
    }
    BashCheck { strength, subjects }
}

fn recheck_subject(name: &str, words: &[String]) -> Result<String> {
    let runner = matches!(name, "pytest" | "cargo" | "python" | "python3");
    let mut flags = runner;
    let parts = words.iter().map(String::as_str).filter(|word| {
        if *word == "--" {
            flags = false;
        }
        !(flags && matches!(*word, "-v" | "-q" | "--verbose" | "--quiet" | "2>"))
    });
    Ok(shlex::try_join(parts)?)
}

fn classify_steps(line: &str, subjects: &mut Vec<String>) -> CheckStrength {
    use CheckStrength::*;
    let line = line.trim();
    let normalized;
    let line = if line.contains("<<") {
        let Some(script) = python_heredoc(line) else {
            return Unknown;
        };
        normalized = script;
        normalized.as_str()
    } else {
        line
    };
    if commands(line, "#(){}").0.len() != 1 {
        return Unknown;
    }
    let mut strongest = DisplayOnly;
    let mut cwd = String::new();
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
        let and_parts = commands(&step, "&").0;
        let blocked = (or_parts.contains(&"")
            && !matches!(or_parts.as_slice(), [left @ .., "", right] if !left.contains(&"") && is_nonzero_exit(right)))
            || (steps.peek().is_some() && and_parts.contains(&""))
            || step.trim_end().ends_with('&')
            || and_parts.windows(2).any(|pair| {
                !pair[0].is_empty()
                    && !pair[1].is_empty()
                    && !pair[0].ends_with('>')
                    && !pair[1].starts_with('>')
            });
        // Why: A check inside a control structure may not run, so it does not prove verification.
        for part in commands(&step, "&|")
            .0
            .into_iter()
            .filter(|part| !part.trim().is_empty())
        {
            let Some(words) = shlex::split(part) else {
                return Unknown;
            };
            let mut rest = words.as_slice();
            while let Some((word, args)) = rest.split_first() {
                rest = args;
                if word.starts_with("PYTHONOPTIMIZE=") || word.starts_with("PYTEST_ADDOPTS=") {
                    return Unknown;
                }
                if word.contains('=') {
                    continue;
                }
                let name = word.rsplit('/').next().unwrap_or_default();
                let mut args = args;
                if matches!(name, "python" | "python3") {
                    while let Some((flag, tail)) = args.split_first()
                        && python_setup_flag(flag)
                    {
                        args = tail;
                    }
                }
                let check = match name {
                    "if" | "while" | "until" | "for" | "select" | "case" => {
                        depth += 1;
                        continue;
                    }
                    "fi" | "done" | "esac" => {
                        depth = depth.saturating_sub(1);
                        break;
                    }
                    "then" | "else" | "do" | "elif" => continue,
                    "exit" | "return" => match args.first() {
                        Some(arg) if arg.parse::<u8>().is_ok_and(|code| code != 0) => break,
                        _ => return Unknown,
                    },
                    "set"
                        if args.iter().any(|a| {
                            a.starts_with('+')
                                || a == "noexec"
                                || a.starts_with('-') && a.contains('n')
                        }) =>
                    {
                        return Unknown;
                    }
                    "!" | "exec" | "eval" | "trap" | "source" | "." => return Unknown,
                    _ if !name.is_empty() && name.bytes().all(|c| c.is_ascii_digit()) => break,
                    _ if blocked || depth > 0 => Unknown,
                    _ => classify_command(name, args, subjects),
                };
                if name == "cd" {
                    cwd.push_str(part.trim());
                    cwd.push_str(" && ");
                }
                if matches!(check, Behavioral | Assertion)
                    && !matches!(
                        (name, args.first().map(String::as_str)),
                        ("python" | "python3", Some("-c"))
                    )
                {
                    let Ok(label) = recheck_subject(name, &words) else {
                        return Unknown;
                    };
                    subjects.push(format!("{cwd}{label}"));
                }
                strongest = match (strongest, check) {
                    (Behavioral, _) | (_, Behavioral) => Behavioral,
                    (Assertion, _) | (_, Assertion) => Assertion,
                    (Syntax, _) | (_, Syntax) => Syntax,
                    (Existence, _) | (_, Existence) => Existence,
                    (Unknown, _) | (_, Unknown) => Unknown,
                    _ => DisplayOnly,
                };
                break;
            }
        }
    }
    strongest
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
            "echo ok # ; cargo test",
            "cargo test ||\n echo FAILED",
            "false && cargo test; echo done",
            "cargo test & echo done",
            "set +e; cargo test; echo done",
            "set +o pipefail; cargo test | tail",
            "if false; then cargo test; fi",
            "cat <<'TEXT'\ncargo test\nTEXT",
            "python3 <<'PY' || true\nassert result == 2\nPY",
            "python3 -c 'print(\"ok\")' # ; cargo test",
        ] {
            assert!(
                matches!(
                    classify_bash(cmd).strength,
                    CheckStrength::DisplayOnly | CheckStrength::Unknown
                ),
                "{cmd}"
            );
        }
    }

    #[test]
    fn check_strength_tracks_what_a_successful_command_proves() {
        use CheckStrength::*;
        for (cmd, want) in [
            ("head -20 file", DisplayOnly),
            ("tail -20 file", DisplayOnly),
            ("pwd\nhead -n 3 file", DisplayOnly),
            ("true && tail -1 file", DisplayOnly),
            ("cat result.txt", DisplayOnly),
            ("git status --short | head -20", DisplayOnly),
            ("test -s file", Existence),
            ("test -s", Unknown),
            ("[ -s ]", Unknown),
            ("cargo test || true", Unknown),
            ("cargo test &", Unknown),
            ("exec true; cargo test", Unknown),
            ("trap 'exit 0' ERR; cargo test", Unknown),
            ("rg --hidden --files", DisplayOnly),
            ("[ -f file ]", Existence),
            ("[[ -e file ]]", Existence),
            ("test -s file && echo checked >> check.log", Existence),
            ("git --no-pager status; test -s file", Existence),
            (
                "if false; then\n  test -s surely_missing\nfi\ntest -s file",
                Existence,
            ),
            (
                "while false; do\n  test -s surely_missing\ndone\ntest -s file",
                Existence,
            ),
            ("test -s if", Existence),
            ("test -s while", Existence),
            ("echo if; test -s file", Existence),
            ("cargo check --all-targets", Syntax),
            ("cargo test --no-run", Syntax),
            ("cargo test --help", DisplayOnly),
            ("cargo test -- --list", DisplayOnly),
            ("pytest --collect-only", DisplayOnly),
            ("pytest --co", DisplayOnly),
            ("go test -c", Syntax),
            ("python3 -m pytest --collect-only -q", DisplayOnly),
            ("python3 -m unittest --help", DisplayOnly),
            ("bash -n work.sh", Syntax),
            ("python3 -m py_compile source.py", Syntax),
            ("printf 'data' | grep data", Assertion),
            ("test 'a||b' = 'a||b'", Assertion),
            ("test 7 -eq 7", Assertion),
            ("git diff --check", Assertion),
            ("git diff --quiet -- src", Assertion),
            ("git status --short | grep modified", Assertion),
            ("pwd | grep target", Assertion),
            ("rg --quiet abc output", Assertion),
            ("git diff --check | head -20", Assertion),
            ("echo progress; cargo test", Behavioral),
            ("grep optional log || true; cargo test", Behavioral),
            ("cargo test 2>&1 | tail -20", Behavioral),
            ("cd . || exit 1\ncargo test", Behavioral),
            ("cargo test || exit 1", Behavioral),
            ("cargo test | tail || exit 1", Behavioral),
            ("cargo test && echo done", Behavioral),
            ("test -s file && cargo test --locked", Behavioral),
            ("cargo check; cargo test", Behavioral),
            ("python3 -m unittest discover -s tests", Behavioral),
            ("python3 -m pytest -q", Behavioral),
            ("pytest tests/test_api.py", Behavioral),
            (
                "python3 -c 'from lib import run; assert run(3) == 2'",
                Behavioral,
            ),
            (
                "python3 - <<'PY'\nfrom lib import run\nassert run(3) == 2\nPY",
                Behavioral,
            ),
            ("python3 <<'PY'\nassert len(results) == 2\nPY", Behavioral),
            ("./opaque-script", Unknown),
            ("git add -- file", Unknown),
            ("cargo run", Unknown),
            ("python3 test_something.py", Unknown),
            (
                "python3 -c 'rows = [{\"id\": 5}]; assert len(merge(rows)) == 1'",
                Behavioral,
            ),
            ("python3 -c 'if False: pass; assert run()'", Unknown),
            ("python3 -c 'if True: exit(0)\nassert run()'", Unknown),
            ("python3 -c 'assert not False'", Unknown),
            (
                "python3 -c 'import sys; sys.exit(0); assert run()'",
                Unknown,
            ),
            ("PYTHONOPTIMIZE=1 python3 -c 'assert run()'", Unknown),
            ("python3 -c 'print(\"assert run()\")'", Unknown),
            ("python3 -c 'assert True'", Unknown),
            ("python3 -O -c 'assert run()'", Unknown),
            ("python3 -c 'if False: assert run()'", Unknown),
            ("python3 <<'PY'\nif False:\n    assert run()\nPY", Unknown),
            ("python3 <<'PY'\nprint('ok') # assert run()\nPY", Unknown),
        ] {
            assert_eq!(classify_bash(cmd).strength, want, "{cmd}");
        }
    }

    #[test]
    fn isolated_python_keeps_real_assertions_but_never_optimized_or_unexecuted_ones() {
        use CheckStrength::*;
        let inline = classify_bash("python3 -IB -c 'from lib import run; assert run(3) == 2'");
        assert_eq!(inline.strength, Behavioral);
        assert_eq!(inline.subjects, ["assert run(3) == 2"]);
        let script =
            classify_bash("python3 -I -B - << 'PY'\nfrom lib import run\nassert run(3) == 2\nPY");
        assert_eq!(script.strength, Behavioral);
        assert_eq!(inline.subjects, script.subjects);
        assert_eq!(
            classify_bash("python3 -IB -m unittest discover -s /tmp -v").strength,
            Behavioral
        );
        for command in [
            "python3 -IBO -c 'assert run(3) == 2'",
            "python3 -I -OO - << 'PY'\nassert run(3) == 2\nPY",
            "python3 -IB /tmp/test_solution.py",
            "python3 -IB -c 'if False: assert run(3) == 2'",
            "python3 -IB -c 'def f(): assert run(3) == 2'",
            "python3 -IB -c 'print(42)'",
        ] {
            assert_eq!(classify_bash(command).strength, Unknown, "{command}");
        }
    }

    #[test]
    fn a_test_before_a_multiline_script_keeps_its_subject() {
        let check = classify_bash(
            "python3 -m unittest -v test_api 2>&1; echo exit:$?\npython3 - <<'PY'\nprint('assert 1')\nPY",
        );
        assert_eq!(check.strength, CheckStrength::Behavioral);
        assert_eq!(check.subjects, ["python3 -m unittest test_api"]);
        assert_ne!(
            classify_bash("cat <<'PY'\npython3 -m unittest test_api\nPY").strength,
            CheckStrength::Behavioral
        );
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
            assert_eq!(
                classify_bash(&display).strength,
                CheckStrength::DisplayOnly,
                "{display}"
            );
            assert_eq!(
                classify_bash(&format!("git {options} diff --check")).strength,
                CheckStrength::Assertion
            );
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
        assert!(git_commit("git  commit -m 'release notes'"));
        assert!(!git_commit("git status"));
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

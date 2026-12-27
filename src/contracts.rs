use crate::{
    agent::{Agent, Status},
    sandbox::LocalSandboxExecutor,
    splash::{InferenceBackend, Observer, Splash},
    tools::ToolExecutor,
    types::{Priority, TurnEnvelope},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

pub fn number(task: &str) -> Result<i128> {
    let n: i128 = task
        .strip_prefix("code-")
        .context("expected code-N")?
        .parse()?;
    ensure!(
        (1..=15).contains(&n) && task == format!("code-{n}"),
        "expected code-1 through code-15"
    );
    Ok(n)
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
struct Files {
    #[serde(rename = "answer.py")]
    answer: String,
    #[serde(rename = "README.md")]
    readme: String,
}

struct Expression<'a> {
    rest: &'a [u8],
    x: i128,
    remaining: u8,
}
impl Expression<'_> {
    fn peek(&mut self) -> Option<u8> {
        self.rest = self.rest.trim_ascii_start();
        self.rest.first().copied()
    }
    fn atom(&mut self) -> Option<i128> {
        self.remaining = self.remaining.checked_sub(1)?;
        let c = self.peek()?;
        self.rest = &self.rest[1..];
        match c {
            b'x' => Some(self.x),
            b'(' => {
                let value = self.sum()?;
                if self.peek()? != b')' {
                    return None;
                }
                self.rest = &self.rest[1..];
                Some(value)
            }
            b'0'..=b'9' => {
                let mut n = i128::from(c - b'0');
                while let Some(&b) = self.rest.first().filter(|b| b.is_ascii_digit()) {
                    if c == b'0' {
                        return None;
                    }
                    n = n * 10 + i128::from(b - b'0');
                    if n >= 10000 {
                        return None;
                    }
                    self.rest = &self.rest[1..];
                }
                Some(n)
            }
            _ => None,
        }
    }
    fn product(&mut self) -> Option<i128> {
        let mut n = self.atom()?;
        while self.peek() == Some(b'*') {
            self.rest = &self.rest[1..];
            n = n.checked_mul(self.atom()?)?;
        }
        Some(n)
    }
    fn sum(&mut self) -> Option<i128> {
        let mut n = self.product()?;
        while let Some(op @ (b'+' | b'-')) = self.peek() {
            self.rest = &self.rest[1..];
            let rhs = self.product()?;
            n = if op == b'+' {
                n.checked_add(rhs)?
            } else {
                n.checked_sub(rhs)?
            };
        }
        Some(n)
    }
}
fn valid_code(code: &str, n: i128) -> bool {
    let Some(body) = code
        .trim_end_matches([' ', '\t', '\n', '\r'])
        .strip_prefix("def score(x):")
    else {
        return false;
    };
    let (before, after) = match body.rsplit_once('\n') {
        Some((before, after)) => (before, after),
        None => ("", body),
    };
    if !before
        .chars()
        .all(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
        || (body.contains('\n') && !matches!(after.chars().next(), Some(' ') | Some('\t')))
    {
        return false;
    }
    let Some(expr) = after
        .trim_start_matches([' ', '\t'])
        .strip_prefix("return ")
    else {
        return false;
    };
    if expr.contains(['\n', '\r']) || code.len() > 8192 {
        return false;
    }
    // Why: Instead of running model-generated Python, compare two polynomials of degree at most 33 at 34 points.
    (0..34).all(|x| {
        let mut parser = Expression {
            rest: expr.as_bytes(),
            x,
            remaining: 33,
        };
        parser.sum() == Some(n * x * x + (n + 1) * x - n - 2) && parser.peek().is_none()
    })
}

pub async fn run(
    agent: &Agent<Splash>,
    local: &LocalSandboxExecutor,
    task: &str,
    turn: &mut TurnEnvelope,
    cancel: &CancellationToken,
    observer: &mut Observer<'_>,
) -> Result<(Status, String)> {
    let n = number(task)?;
    let example = format!("score(0) = {}", -n - 2);
    let location = format!(".audit/{task}/state.json");
    let mut files = Files::default();
    let mut tries = 0;
    let existed = local.execute("read", &json!({"path":location})).await?;
    if existed.code == 0 {
        let saved: serde_json::Value = serde_json::from_str(&existed.stdout)?;
        ensure!(saved["task"] == task, "wrong saved task");
        files = serde_json::from_value(saved["files"].clone())?;
        tries = saved["tries"].as_u64().context("invalid attempts")?;
    }
    loop {
        let mut next = vec![];
        if !valid_code(&files.answer, n) {
            next.push("answer.py")
        }
        if files.readme.len() > 8192
            || files.readme.contains('\0')
            || !files.readme.lines().any(|line| line == example)
        {
            next.push("README.md")
        }
        let ok = next.is_empty();
        let revision = blake3::hash(&serde_json::to_vec(&(task, &files))?)
            .to_hex()
            .to_string();
        let state = json!({"task":task,"status":if ok{"verified"}else{"partial"},"reason":if ok{"checked"}else{"unmet"},"tries":tries,"next":next,"revision":revision,"files":files});
        if tries > 0 || ok {
            let result = local
                .execute(
                    "write",
                    &json!({"path":location,"content":state.to_string()}),
                )
                .await?;
            ensure!(result.code == 0, "contract save: {}", result.stderr);
        }
        if ok || tries >= 3 {
            return Ok((
                if ok {
                    Status::Complete
                } else {
                    Status::Partial
                },
                state.to_string(),
            ));
        }
        let body = json!({"messages":[{"role":"user","content":format!("Return ONLY a JSON object with string keys answer.py and README.md and complete file contents as string values. answer.py must be exactly def score(x): return <expression> for {n}*x*x + {}*x - {}. Use only x, integers 0..9999, parentheses and + - *. README.md must contain the exact separate line: {example}. No markdown fences. Still missing: {next:?}",n+1,n+2)}],"max_tokens":2048,"reasoning_effort":"low"});
        turn.turn_id += 1;
        let reply = agent
            .infer_turn(cancel, Priority::Normal, 2048, turn, observer, async move {
                let count = agent.backend.count(&body).await?;
                Ok::<_, anyhow::Error>((body, count))
            })
            .await?;
        tries += 1;
        let text = reply.message["content"]
            .as_str()
            .context("missing contract output")?;
        if reply.finish_reason == "stop"
            && text.len() <= 65536
            && let Ok(patch) = serde_json::from_str::<Files>(text)
        {
            if !patch.answer.is_empty() && patch.answer.len() <= 8192 {
                files.answer = patch.answer
            }
            if !patch.readme.is_empty() && patch.readme.len() <= 8192 {
                files.readme = patch.readme
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_compatibility() {
        for n in 1..=15 {
            assert_eq!(number(&format!("code-{n}")).unwrap(), n);
            assert!(valid_code(
                &format!("def score(x):\n    return ({n}*x+{})*x-{}", n + 1, n + 2),
                n
            ))
        }
        for name in ["code-0", "code-16", "code-01", "code-1/../x"] {
            assert!(number(name).is_err())
        }
        for expr in [
            "x*x+2*x-3+x*(x+3)*(x-2)*(x-7)",
            "x*x+2*x-3;print(1)",
            "x**2+2*x-3",
            "__import__('os')",
            "01*x*x+2*x-3",
        ] {
            assert!(!valid_code(&format!("def score(x): return {expr}"), 1))
        }
        assert!(serde_json::from_str::<Files>(r#"{"answer.py":"a","answer.py":"b"}"#).is_err());
        assert!(serde_json::from_str::<Files>(r#"{"../../x":"oops"}"#).is_err());
        for (code, expected) in [
            ("def score(x):\r\nreturn x*x+2*x-3", false),
            ("def score(x):\n  \nreturn x*x+2*x-3", false),
            ("def score(x):\n\u{3000}return x*x+2*x-3", false),
            ("def score(x):\u{3000}return x*x+2*x-3", false),
            ("def score(x): return x*x+2*x-3", true),
            ("def score(x):return x*x+2*x-3", true),
            ("def score(x):\n    return x*x+2*x-3", true),
            ("def score(x):\r\n    return x*x+2*x-3", true),
            ("def score(x):\n\treturn x*x+2*x-3", true),
            ("def score(x):\r\n\treturn x*x+2*x-3", true),
            ("def score(x):\n\n    return x*x+2*x-3", true),
            ("def score(x):\n  \n    return x*x+2*x-3", true),
        ] {
            assert_eq!(valid_code(code, 1), expected);
        }
    }
}

use crate::tools::{CAP, ToolExecutor, ToolOutput, arg, bash_script, edited, lines, seconds};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{net::Ipv4Addr, time::Duration};
use tokio::{net::TcpStream, sync::Mutex, time::timeout};

pub struct HarborBridgeExecutor {
    port: u16,
    token: String,
    gate: Mutex<()>,
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

impl HarborBridgeExecutor {
    pub fn new(port: u16, token: String) -> Result<Self> {
        ensure!(
            !matches!(port, 0 | 8080 | 5800)
                && token.len() >= 32
                && token.bytes().all(|b| b.is_ascii_graphic()),
            "invalid bridge endpoint or token"
        );
        Ok(Self {
            port,
            token,
            gate: Mutex::new(()),
        })
    }
    async fn remote(&self, command: &str, limit: u64) -> Result<ToolOutput> {
        let io = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))
            .await
            .context("Harbor bridge unavailable")?;
        let (mut tx, conn) = http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let body = json!({"command":command,"bash":true,"timeout":limit});
        let request = Request::post("/tool")
            .header("Host", "127.0.0.1")
            .header("Connection", "close")
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&body)?)))?;
        let response = tx
            .send_request(request)
            .await
            .context("Harbor request failed")?;
        ensure!(
            response.status().is_success(),
            "Harbor HTTP {}",
            response.status()
        );
        let data = Limited::new(response.into_body(), (CAP * 6) as usize)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("Harbor response: {e}"))?
            .to_bytes();
        serde_json::from_slice(&data).context("invalid Harbor response")
    }
    async fn write(&self, path: &str, text: &str, limit: u64) -> Result<ToolOutput> {
        let start = self
            .remote(
                &format!("mkdir -p -- \"$(dirname -- {path})\" && mktemp -- {path}.soryu.XXXXXXXX"),
                limit,
            )
            .await?;
        if start.code != 0 {
            return Ok(start);
        }
        let tmp = quote(start.stdout.trim_end_matches('\n'));
        for block in text.as_bytes().chunks(60000) {
            let out = self
                .remote(
                    &format!("printf %s {} | base64 -d >> {tmp}", STANDARD.encode(block)),
                    limit,
                )
                .await?;
            if out.code != 0 {
                return Ok(out);
            }
        }
        self.remote(&format!("if [ -e {path} ]; then chmod --reference={path} {tmp} || exit 1; fi; mv -fT -- {tmp} {path}"),limit).await
    }
    async fn call(&self, name: &str, a: &Value, limit: u64) -> Result<ToolOutput> {
        let path = quote(a["path"].as_str().unwrap_or("."));
        let cmd = match name {
            "bash" => bash_script(a)?,
            "_digest" => "set -o pipefail; find . -type d \\( -name .git -o -name .audit -o -name .worktree -o -name target -o -name __pycache__ -o -name .pytest_cache -o -name node_modules \\) -prune -o -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum | sha256sum".into(),
            "ls" => format!("ls -A -- {path}"),
            "glob" => format!("find {path} -type f -name {}", quote(arg(a, "pattern")?)),
            "grep" => format!("grep -rnE -- {} {path}", quote(arg(a, "pattern")?)),
            "read" | "edit" => {
                let mut current = self.remote(&format!("cat -- {path}"), limit).await?;
                if current.code != 0 {
                    return Ok(current);
                }
                if name == "read" {
                    current.stdout = lines(current.stdout, a);
                    return Ok(current);
                }
                if current.stdout.contains("[Output truncated") || current.stdout.contains(['\0','�']){
                    return Ok(ToolOutput::failure("refusing edit of incomplete or binary file"));
                }
                return match edited(current.stdout,a) {
                    Ok(text)=>self.write(&path,&text,limit).await,
                    Err(error)=>Ok(ToolOutput::failure(format!("{error:#}"))),
                };
            }
            "write" => return self.write(&path, arg(a, "content")?, limit).await,
            "todolist" => format!("printf %s {}", quote(&a["todos"].to_string())),
            _ => bail!("unknown remote tool {name}"),
        };
        let mut output = self.remote(&cmd, limit).await?;
        if name == "grep"
            && output.code == 1
            && output.stdout.is_empty()
            && output.stderr.is_empty()
        {
            output.stdout = "No matches.".into();
        }
        Ok(output)
    }
}

impl ToolExecutor for HarborBridgeExecutor {
    async fn execute(&self, name: &str, args: &Value) -> Result<ToolOutput> {
        let _guard = self.gate.lock().await;
        let limit = seconds(args);
        timeout(Duration::from_secs(limit + 8), self.call(name, args, limit))
            .await
            .context("Harbor deadline")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    #[tokio::test]
    async fn ambiguous_edit_is_a_tool_failure_without_a_write() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let bridge = HarborBridgeExecutor::new(listener.local_addr()?.port(), "t".repeat(40))?;
        let fake = async {
            let (mut c, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            let n = c.read(&mut bytes).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes[..n]).contains("cat --"));
            let body = json!({"code":0,"stdout":"match match","stderr":""}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            c.write_all(reply.as_bytes()).await.unwrap();
        };
        let a = json!({"path":"target","edits":[{"oldText":"match","newText":"value"}]});
        let (r, ()) = tokio::join!(bridge.execute("edit", &a), fake);
        let output = r?;
        assert_eq!(output.code, 1);
        assert!(output.stderr.contains("one literal match"));
        assert!(
            timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err()
        );
        Ok(())
    }
    #[tokio::test]
    async fn auth_and_fail_closed() -> Result<()> {
        let token = "x".repeat(48);
        assert!(HarborBridgeExecutor::new(8080, token.clone()).is_err());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let bridge = HarborBridgeExecutor::new(listener.local_addr()?.port(), token.clone())?;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("must-not-exist");
        let args = json!({"command":format!("touch {}",path.display())});
        let fake = async {
            let (mut c, _) = listener.accept().await.unwrap();
            let mut data = vec![0; 4096];
            let n = c.read(&mut data).await.unwrap();
            assert!(String::from_utf8_lossy(&data[..n]).contains(&format!("Bearer {token}")));
            c.write_all(b"HTTP/1.1 403 Denied\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };
        let (r, ()) = tokio::join!(bridge.execute("bash", &args), fake);
        assert!(r.is_err());
        drop(listener);
        assert!(bridge.execute("bash", &args).await.is_err());
        assert!(!path.exists());
        Ok(())
    }
    #[tokio::test]
    async fn grep_reports_no_matches_without_changing_the_exit_code() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let bridge = HarborBridgeExecutor::new(listener.local_addr()?.port(), "t".repeat(40))?;
        let fake = async {
            let (mut c, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            let n = c.read(&mut bytes).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes[..n]).contains("grep -rnE"));
            let body = json!({"code": 1, "stdout": "", "stderr": ""}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            c.write_all(reply.as_bytes()).await.unwrap();
        };
        let args = json!({"pattern": "zzz", "path": "."});
        let (r, ()) = tokio::join!(bridge.execute("grep", &args), fake);
        let output = r?;
        assert_eq!(output.code, 1);
        assert_eq!(output.stdout, "No matches.");
        assert!(output.stderr.is_empty());
        assert!(output.content().contains("No matches."));
        Ok(())
    }
    #[tokio::test]
    async fn grep_keeps_non_empty_outputs() -> Result<()> {
        for (code, stdout, stderr) in [(1, "", "warning"), (0, "match", ""), (2, "", "error")] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let bridge = HarborBridgeExecutor::new(listener.local_addr()?.port(), "t".repeat(40))?;
            let fake = async {
                let (mut c, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 4096];
                let n = c.read(&mut bytes).await.unwrap();
                assert!(String::from_utf8_lossy(&bytes[..n]).contains("grep -rnE"));
                let body = json!({"code": code, "stdout": stdout, "stderr": stderr}).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                c.write_all(reply.as_bytes()).await.unwrap();
            };
            let args = json!({"pattern": "zzz", "path": "."});
            let (r, ()) = tokio::join!(bridge.execute("grep", &args), fake);
            let output = r?;
            assert_eq!(output.code, code);
            assert_eq!(output.stdout, stdout);
            assert_eq!(output.stderr, stderr);
            assert!(!output.stdout.contains("No matches."));
        }
        Ok(())
    }
    #[tokio::test]
    async fn glob_keeps_empty_success() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let bridge = HarborBridgeExecutor::new(listener.local_addr()?.port(), "t".repeat(40))?;
        let fake = async {
            let (mut c, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            let n = c.read(&mut bytes).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes[..n]).contains("find"));
            let body = json!({"code": 0, "stdout": "", "stderr": ""}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            c.write_all(reply.as_bytes()).await.unwrap();
        };
        let args = json!({"pattern": "zzz*", "path": "."});
        let (r, ()) = tokio::join!(bridge.execute("glob", &args), fake);
        let output = r?;
        assert_eq!(output.code, 0);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
        assert!(!output.stdout.contains("No matches."));
        Ok(())
    }
}

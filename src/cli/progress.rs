use crate::agent::Status;
use serde_json::Value;
use std::{
    io::{self, Write},
    time::Instant,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) struct Progress {
    start: Instant,
    phase: &'static str,
    preview: String,
    tools: usize,
    failures: usize,
    workers: usize,
    verified: bool,
}

pub(super) fn hints() -> String {
    row(columns(), &["↑↓ 履歴", "Ctrl+C 実行中断", "/exit 終了"], "")
}

pub(super) fn answer(status: Status, text: &str) -> &str {
    match (status, text) {
        (Status::Partial, "verification missing") => "検証の成功を確認できませんでした。",
        (Status::Partial, "turn limit reached") => "処理回数の上限に達しました。",
        (Status::Partial, "deadline reached") => "制限時間に達しました。",
        (Status::Partial, "output limit reached") => "回答の出力上限に達しました。",
        _ => text,
    }
}

// Why: Ask the terminal directly so Progress does not borrow the editor.
fn columns() -> usize {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size as *mut _) } == 0
        && size.ws_col > 0
    {
        return size.ws_col as usize;
    }
    80
}

// Why: Leave the last column free so an update cannot wrap into the next prompt.
fn row(columns: usize, labels: &[&str], preview: &str) -> String {
    let mut room = columns.saturating_sub(1);
    let mut out = String::new();
    for text in labels.iter().copied().filter(|s| !s.is_empty()) {
        let gap = if out.is_empty() { "" } else { "  " };
        let width = gap.len() + text.width();
        if width <= room {
            out += gap;
            out += text;
            room -= width;
        }
    }
    if !preview.is_empty() && room >= 6 {
        out += "  ";
        room -= 2;
        if preview.width() <= room {
            out += preview;
            return out;
        }
        room -= 1;
        for c in preview.chars() {
            let width = c.width().unwrap_or_default();
            if width > room {
                break;
            }
            out.push(c);
            room -= width;
        }
        out.push('…');
    }
    out
}

impl Progress {
    pub fn new() -> Self {
        let mut line = Self {
            start: Instant::now(),
            phase: "送信中",
            preview: String::new(),
            tools: 0,
            failures: 0,
            workers: 0,
            verified: false,
        };
        line.draw();
        line
    }

    pub fn event(&mut self, id: &str, event: &Value) {
        let data = &event["data"];
        self.phase = match event["type"].as_str().unwrap_or_default() {
            "session" => "処理中",
            "child_start" => {
                self.workers += 1;
                return;
            }
            "child_end" => {
                self.workers = self.workers.saturating_sub(1);
                return;
            }
            _ if event["id"] != id => return,
            "text" => {
                for c in data.as_str().unwrap_or_default().chars() {
                    if self.preview.len() >= 512 {
                        break;
                    }
                    self.preview.push(if c.is_control() { ' ' } else { c });
                }
                self.phase = "下書き";
                return;
            }
            "tool_start" => {
                self.tools += 1;
                match data["name"].as_str().unwrap_or_default() {
                    "read" => "読み込み中",
                    "glob" | "grep" | "ls" => "検索中",
                    "edit" | "write" => "編集中",
                    "bash" if data["verify"] == true => "検証中",
                    "bash" => "コマンド実行中",
                    "task" => "子タスク実行中",
                    "todolist" => "手順を更新中",
                    _ => "処理中",
                }
            }
            "tool_end" => {
                self.verified = data["verified"] == true;
                match data["code"].as_i64() {
                    Some(0) if self.verified && data["name"] == "bash" => "検証済み",
                    Some(0) => "処理中",
                    Some(1) if matches!(data["name"].as_str(), Some("grep" | "glob")) => "一致なし",
                    _ => {
                        self.failures += 1;
                        "結果を確認中"
                    }
                }
            }
            "guard" | "retry_accepted" | "tool_rejected" => "再試行中",
            "blocked_repeat" => "重複操作を省略",
            "memory_rebuild" => "履歴を整理中",
            "usage" => "処理中",
            _ => return,
        };
        self.preview.clear();
        self.draw();
    }

    fn metrics(&self) -> [String; 3] {
        let mut metrics = [
            format!("{:.1}秒", self.start.elapsed().as_secs_f32()),
            String::new(),
            String::new(),
        ];
        if self.tools > 0 {
            metrics[1] = format!("操作{}回", self.tools);
        }
        if self.failures > 0 {
            metrics[2] = format!("うち失敗{}回", self.failures);
        }
        metrics
    }

    pub fn draw(&mut self) {
        let spinner = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        let mark = spinner[(self.start.elapsed().as_millis() / 125) as usize % spinner.len()];
        let phase = if self.workers > 0 {
            format!("{mark} 子タスク{}件", self.workers)
        } else {
            format!("{mark} {}", self.phase)
        };
        let [time, tools, failures] = self.metrics();
        let cols = columns();
        let line = if self.preview.is_empty() {
            row(cols, &[&phase, &time, &tools, &failures], "")
        } else {
            row(cols, &[&phase, &time], &self.preview)
        };
        // Why: Anchor the cursor at the start so a narrower terminal can clear the entire reflowed draft.
        let _ = write!(io::stderr(), "\r\x1b[J{line}\r");
    }

    pub fn summary(self, status: Status) -> String {
        let label = match status {
            Status::Complete => "完了",
            Status::Partial => "未完了",
            Status::Blocked => "承認待ち",
        };
        let verified = if status == Status::Complete && self.verified {
            "検証成功"
        } else {
            ""
        };
        let [time, tools, failures] = self.metrics();
        row(columns(), &[label, &time, verified, &tools, &failures], "")
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let _ = write!(io::stderr(), "\r\x1b[J");
    }
}

#[cfg(test)]
mod tests {
    use super::{Status, answer, row};

    #[test]
    fn only_localize_the_agents_own_partial_reasons() {
        let reason = "verification missing";
        assert_eq!(
            answer(Status::Partial, reason),
            "検証の成功を確認できませんでした。"
        );
        assert_eq!(answer(Status::Complete, reason), reason);
        assert_eq!(answer(Status::Partial, "partial report"), "partial report");
    }

    #[test]
    fn narrow_terminals_keep_whole_labels_and_fit_full_width_text() {
        let metrics = ["処理中", "2.4秒", "操作1回"];
        assert_eq!(row(16, &metrics, ""), "処理中  2.4秒");
        assert_eq!(row(16, &["下書き"], "行の折り返し"), "下書き  行の折…");
        for w in 0..70 {
            let text = row(w, &metrics, "短い日本語とEnglish");
            assert!(unicode_width::UnicodeWidthStr::width(text.as_str()) <= w.saturating_sub(1));
        }
    }
}

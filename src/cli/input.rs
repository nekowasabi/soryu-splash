use super::one_line;
use anyhow::Result;
use rustyline::{Behavior, Config, DefaultEditor};
use serde::Deserialize;
use std::{
    env,
    fs::{self, Permissions},
    io::IsTerminal,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
pub(super) struct Source {
    history: Option<PathBuf>,
}

pub(super) struct Input {
    editor: DefaultEditor,
    history: Option<PathBuf>,
}

impl Input {
    pub fn open(_work: &Path, source: Source) -> Result<Option<Self>> {
        let unsupported = env::var("TERM").is_ok_and(|term| {
            ["dumb", "cons25", "emacs"]
                .iter()
                .any(|name| term.eq_ignore_ascii_case(name))
        });
        let tty = fs::File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .is_ok();
        if !std::io::stderr().is_terminal() || unsupported || !tty {
            return Ok(None);
        }
        let config = Config::builder()
            .behavior(Behavior::PreferTerm)
            .auto_add_history(false)
            .history_ignore_space(true)
            .max_history_size(1000)?
            .build();
        let mut editor = match DefaultEditor::with_config(config) {
            Ok(editor) => editor,
            Err(_) => return Ok(None),
        };
        let mut history = source.history;
        if let Some(path) = &history
            && path.exists()
        {
            if let Err(e) = fs::set_permissions(path, Permissions::from_mode(0o600)) {
                eprintln!(
                    "履歴の権限の変更に失敗しました: {}",
                    one_line(&e.to_string())
                );
            }
            if let Err(e) = editor.load_history(path) {
                eprintln!("履歴の読み込みに失敗しました: {}", one_line(&e.to_string()));
                history = None;
            }
        }
        Ok(Some(Self { editor, history }))
    }

    pub fn read(&mut self) -> rustyline::Result<String> {
        let text = self.editor.readline("soryu> ")?;
        if text.trim() != "/exit" && !text.chars().next().is_some_and(char::is_whitespace) {
            let added = match self.editor.add_history_entry(text.clone()) {
                Ok(added) => added,
                Err(e) => {
                    eprintln!("履歴の追加に失敗しました: {}", one_line(&e.to_string()));
                    false
                }
            };
            if added
                && let Some(path) = &self.history
                && let Err(e) = self.editor.append_history(path)
            {
                eprintln!("履歴の保存に失敗しました: {}", one_line(&e.to_string()));
            }
        }
        Ok(text + "\n")
    }
}

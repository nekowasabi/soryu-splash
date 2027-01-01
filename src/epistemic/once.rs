use super::EvidenceLedger;
use crate::{tools::arg, types::HistoryVersion, vcm::VcmStore};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

#[derive(Serialize, Deserialize)]
struct Reservation {
    request: HistoryVersion,
    operation: Option<String>,
    command: String,
}

pub struct OneShotLedger {
    file: PathBuf,
    entry: Reservation,
    record_if_new: bool,
}

impl OneShotLedger {
    pub(crate) fn required(&self) -> bool {
        self.record_if_new
    }

    pub(crate) fn new(
        state: &EvidenceLedger,
        memory: &VcmStore,
        args: &Value,
        record_if_new: bool,
    ) -> Result<Self> {
        let command = arg(args, "command")?.trim();
        let normalized = shlex::split(command)
            .map(|words| {
                words
                    .join("\0")
                    .replace(">\0", ">")
                    .replace("\0>", ">")
                    .replace("<\0", "<")
                    .replace("\0<", "<")
            })
            .unwrap_or_else(|| command.into());
        let digest = |s: &str| blake3::hash(s.as_bytes()).to_hex().to_string();
        Ok(Self {
            file: memory.owner_dir(&state.lineage)?.join("once.jsonl"),
            entry: Reservation {
                request: state.request,
                operation: args["operation_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(digest),
                command: digest(&normalized),
            },
            record_if_new,
        })
    }

    pub fn admit(&self) -> Result<bool> {
        if !self.record_if_new && !self.file.try_exists()? {
            return Ok(true);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(self.record_if_new)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&self.file)?;
        file.lock()?;
        for row in BufReader::new(&file).lines() {
            let prior: Reservation =
                serde_json::from_str(&row?).context("invalid one-shot ledger")?;
            if prior.command == self.entry.command
                || (self.record_if_new && prior.operation == self.entry.operation)
            {
                return Ok(false);
            }
        }
        if self.record_if_new {
            let mut row = serde_json::to_vec(&self.entry)?;
            row.push(b'\n');
            file.write_all(&row)?;
            file.sync_all()?;
            File::open(self.file.parent().context("no session directory")?)?.sync_all()?;
        }
        Ok(true)
    }
}

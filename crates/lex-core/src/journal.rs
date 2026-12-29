use crate::commands::Tool;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

const SCHEMA_VERSION: u32 = 1;
const MAX_RECEIPTS: usize = 1000;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    Observed,
    DispatchAccepted,
    CloseRequestSent,
    NotStarted,
    Error,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub id: u64,
    pub tool: Tool,
    pub app_id: Option<String>,
    pub state: State,
    pub evidence: Option<Evidence>,
    pub result: String,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
}

#[derive(Debug, Error)]
pub enum JournalError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("unsupported journal schema {0}")]
    Schema(u32),
    #[error("invalid journal transition")]
    Transition,
    #[error("journal receipt IDs exhausted")]
    IdExhausted,
}

#[derive(Deserialize, Serialize)]
struct Data {
    schema_version: u32,
    next_id: u64,
    receipts: Vec<Receipt>,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            next_id: 1,
            receipts: Vec::new(),
        }
    }
}

pub struct Journal {
    directory: PathBuf,
    data: Data,
    _lock: File,
}

impl Journal {
    pub fn open(directory: &Path) -> Result<Self, JournalError> {
        fs::create_dir_all(directory)?;
        // The handle prevents another writer from opening the lock on Windows.
        // The OS releases it when this session exits, even after a crash.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(directory.join("actions.lock"))?;
        let data = read_data(directory)?;
        let mut journal = Self {
            directory: directory.to_owned(),
            data,
            _lock: lock,
        };
        let mut changed = false;
        for receipt in &mut journal.data.receipts {
            let (state, evidence, result) = match receipt.state {
                State::Pending => (
                    State::Cancelled,
                    Evidence::NotStarted,
                    "interrupted before dispatch",
                ),
                State::Running => (
                    State::Failed,
                    Evidence::Unknown,
                    "interrupted; action outcome unknown",
                ),
                _ => continue,
            };
            receipt.state = state;
            receipt.evidence = Some(evidence);
            receipt.result = result.to_owned();
            receipt.finished_ms = Some(timestamp());
            changed = true;
        }
        if changed {
            journal.save()?;
        }
        Ok(journal)
    }

    pub fn begin(&mut self, tool: Tool, app_id: Option<String>) -> Result<u64, JournalError> {
        let id = self.data.next_id;
        self.data.next_id = id.checked_add(1).ok_or(JournalError::IdExhausted)?;
        if self.data.receipts.len() >= MAX_RECEIPTS {
            self.data.receipts.remove(0);
        }
        self.data.receipts.push(Receipt {
            id,
            tool,
            app_id,
            state: State::Pending,
            evidence: None,
            result: String::new(),
            created_ms: timestamp(),
            started_ms: None,
            finished_ms: None,
        });
        self.save()?;
        Ok(id)
    }

    pub fn start(&mut self, id: u64, app_id: Option<String>) -> Result<(), JournalError> {
        let receipt = self.current(id)?;
        if receipt.state != State::Pending {
            return Err(JournalError::Transition);
        }
        receipt.state = State::Running;
        receipt.app_id = app_id;
        receipt.started_ms = Some(timestamp());
        self.save()
    }

    pub fn finish(
        &mut self,
        id: u64,
        state: State,
        evidence: Evidence,
        result: String,
    ) -> Result<Receipt, JournalError> {
        let receipt = self.current(id)?;
        match (receipt.state, state) {
            (State::Pending, State::Cancelled)
            | (State::Running, State::Completed | State::Failed) => {}
            _ => return Err(JournalError::Transition),
        }
        receipt.state = state;
        receipt.evidence = Some(evidence);
        receipt.result = result;
        receipt.finished_ms = Some(timestamp());
        let receipt = receipt.clone();
        self.save()?;
        Ok(receipt)
    }

    pub fn history(directory: &Path) -> Result<Vec<Receipt>, JournalError> {
        Ok(read_data(directory)?.receipts)
    }

    fn current(&mut self, id: u64) -> Result<&mut Receipt, JournalError> {
        self.data
            .receipts
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or(JournalError::Transition)
    }

    fn save(&self) -> Result<(), JournalError> {
        let temporary = self.directory.join("actions.next");
        let mut file = File::create(&temporary)?;
        serde_json::to_writer(&mut file, &self.data)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, self.directory.join("actions.json"))?;
        Ok(())
    }
}

fn read_data(directory: &Path) -> Result<Data, JournalError> {
    match fs::read(directory.join("actions.json")) {
        Ok(bytes) => {
            let data: Data = serde_json::from_slice(&bytes)?;
            if data.schema_version != SCHEMA_VERSION {
                return Err(JournalError::Schema(data.schema_version));
            }
            Ok(data)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Data::default()),
        Err(error) => Err(error.into()),
    }
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

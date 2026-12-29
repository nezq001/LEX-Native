use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};
use thiserror::Error;

const SCHEMA_VERSION: u32 = 1;
const MAX_BYTES: u64 = 1_048_576;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceMode {
    #[default]
    Auto,
    Eco,
    Balanced,
    Performance,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    #[serde(default)]
    pub performance_mode: PerformanceMode,
    #[serde(default = "default_wake_word")]
    pub wake_word: String,
    #[serde(default)]
    pub local_model: Option<PathBuf>,
}

fn default_wake_word() -> String {
    "лекс".to_owned()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            performance_mode: PerformanceMode::Auto,
            wake_word: default_wake_word(),
            local_model: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read configuration {path:?}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("configuration exceeds 1 MiB")]
    TooLarge,
    #[error("configuration is invalid JSON or has invalid fields at line {line}, column {column}")]
    InvalidJson { line: usize, column: usize },
    #[error("unsupported configuration schema {0}")]
    UnsupportedSchema(u32),
    #[error("wake word must contain 1 to 32 characters and no control characters")]
    InvalidWakeWord,
    #[error("local_model cannot be an empty path")]
    EmptyModelPath,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read_json(path)?)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, ConfigError> {
        #[derive(Deserialize)]
        struct Version {
            schema_version: u32,
        }

        let version: Version = parse_json(bytes)?;
        if version.schema_version != SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedSchema(version.schema_version));
        }
        let mut config: Self = parse_json(bytes)?;
        config.wake_word = config.wake_word.trim().to_owned();
        if !(1..=32).contains(&config.wake_word.chars().count())
            || config.wake_word.chars().any(char::is_control)
        {
            return Err(ConfigError::InvalidWakeWord);
        }
        if config
            .local_model
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(ConfigError::EmptyModelPath);
        }
        Ok(config)
    }
}

/// Reads selected compatibility fields from a Python profile without importing it.
#[derive(Debug, Deserialize)]
pub struct LegacyProfile {
    pub app_version: Option<String>,
    pub wake_word: Option<String>,
    pub ptt_hotkey: Option<String>,
    pub llm_model: Option<PathBuf>,
    pub llm_conversation_model: Option<PathBuf>,
}

impl LegacyProfile {
    pub fn inspect(path: &Path) -> Result<Self, ConfigError> {
        parse_json(&read_json(path)?)
    }
}

fn read_json(path: &Path) -> Result<Vec<u8>, ConfigError> {
    let read_error = |source| ConfigError::Read {
        path: path.to_owned(),
        source,
    };
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(read_error)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    Ok(bytes)
}

fn parse_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ConfigError> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(ConfigError::TooLarge);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    serde_json::from_slice(bytes).map_err(|error| ConfigError::InvalidJson {
        line: error.line(),
        column: error.column(),
    })
}

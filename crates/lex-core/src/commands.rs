use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    WindowsList,
    OpenApp,
    CloseApp,
}

#[derive(Serialize)]
pub struct Descriptor {
    pub tool: Tool,
    pub capability: &'static str,
    pub confirmation_required: bool,
    pub side_effect: bool,
}

pub const REGISTRY: &[Descriptor] = &[
    Descriptor {
        tool: Tool::WindowsList,
        capability: "windows.read",
        confirmation_required: false,
        side_effect: false,
    },
    Descriptor {
        tool: Tool::OpenApp,
        capability: "applications.launch",
        confirmation_required: false,
        side_effect: true,
    },
    Descriptor {
        tool: Tool::CloseApp,
        capability: "applications.close",
        confirmation_required: true,
        side_effect: true,
    },
];

#[derive(Debug, Deserialize)]
#[serde(
    tag = "tool",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Call {
    WindowsList(Empty),
    OpenApp(OpenArgs),
    CloseApp(CloseArgs),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenArgs {
    pub app_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseArgs {
    pub app_id: Option<String>,
}

impl Call {
    pub fn tool(&self) -> Tool {
        match self {
            Self::WindowsList(_) => Tool::WindowsList,
            Self::OpenApp(_) => Tool::OpenApp,
            Self::CloseApp(_) => Tool::CloseApp,
        }
    }

    pub fn descriptor(&self) -> &Descriptor {
        REGISTRY
            .iter()
            .find(|entry| entry.tool == self.tool())
            .expect("registered tool")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Application {
    pub id: String,
    pub executable: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
}

#[derive(Debug, Error)]
pub enum CommandError {
    #[error("application ID is invalid or duplicated")]
    InvalidId,
    #[error("application is not registered: {0}")]
    UnknownApplication(String),
    #[error("application must be an absolute path to an existing allowed .exe")]
    InvalidExecutable,
    #[error("no recent application in this session; specify app_id")]
    MissingContext,
    #[error("application executable changed since launch; specify app_id explicitly")]
    ChangedTarget,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct Catalog(BTreeMap<String, Application>);

impl Catalog {
    pub fn load(path: &Path) -> Result<Self, CommandError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            applications: Vec<Application>,
        }
        let file: File = serde_json::from_slice(&fs::read(path)?)?;
        Self::new(file.applications)
    }

    pub fn new(applications: Vec<Application>) -> Result<Self, CommandError> {
        let mut entries = BTreeMap::new();
        for app in applications {
            if !(1..=64).contains(&app.id.len())
                || !app
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
                || entries.contains_key(&app.id)
            {
                return Err(CommandError::InvalidId);
            }
            entries.insert(app.id.clone(), app);
        }
        Ok(Self(entries))
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn include(&mut self, applications: Vec<Application>) -> Result<(), CommandError> {
        let additions = Self::new(applications)?;
        if additions.0.keys().any(|id| self.contains(id)) {
            return Err(CommandError::InvalidId);
        }
        self.0.extend(additions.0);
        Ok(())
    }

    pub fn resolve(&self, id: &str) -> Result<(&Application, PathBuf), CommandError> {
        let app = self
            .0
            .get(id)
            .ok_or_else(|| CommandError::UnknownApplication(id.to_owned()))?;
        Ok((app, validate_executable(&app.executable)?))
    }
}

pub fn validate_executable(path: &Path) -> Result<PathBuf, CommandError> {
    if !path.is_absolute() || !allowed_executable(path) {
        return Err(CommandError::InvalidExecutable);
    }
    let resolved = path.canonicalize()?;
    if !resolved.is_file() || !allowed_executable(&resolved) {
        return Err(CommandError::InvalidExecutable);
    }
    Ok(resolved)
}

fn allowed_executable(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.ends_with(".exe")
        && !matches!(
            name.as_str(),
            "cmd.exe"
                | "powershell.exe"
                | "pwsh.exe"
                | "wscript.exe"
                | "cscript.exe"
                | "mshta.exe"
                | "rundll32.exe"
                | "regsvr32.exe"
                | "unins000.exe"
                | "python.exe"
                | "pythonw.exe"
                | "py.exe"
                | "explorer.exe"
                | "winlogon.exe"
                | "dwm.exe"
                | "csrss.exe"
                | "services.exe"
                | "lsass.exe"
                | "svchost.exe"
                | "jarvisisland.exe"
                | "lex.exe"
                | "lex-native.exe"
                | "lexrelay.exe"
                | "lexupdate.exe"
        )
}

const CONTEXT_TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct CommandContext {
    last: Option<(String, PathBuf, Instant)>,
}

impl CommandContext {
    pub fn remember(&mut self, id: String, executable: PathBuf, now: Instant) {
        self.last = Some((id, executable, now));
    }

    pub fn clear(&mut self) {
        self.last = None;
    }

    pub fn recent_executable(&self, id: &str, now: Instant) -> Option<&Path> {
        let (last_id, executable, when) = self.last.as_ref()?;
        (last_id == id && now.saturating_duration_since(*when) <= CONTEXT_TTL).then_some(executable)
    }

    pub fn close_target<'a>(
        &self,
        explicit: Option<&str>,
        catalog: &'a Catalog,
        now: Instant,
    ) -> Result<(&'a Application, PathBuf), CommandError> {
        if let Some(id) = explicit {
            return catalog.resolve(id);
        }
        let (id, executable, when) = self.last.as_ref().ok_or(CommandError::MissingContext)?;
        if now.saturating_duration_since(*when) > CONTEXT_TTL {
            return Err(CommandError::MissingContext);
        }
        let target = catalog.resolve(id)?;
        if &target.1 != executable {
            return Err(CommandError::ChangedTarget);
        }
        Ok(target)
    }
}

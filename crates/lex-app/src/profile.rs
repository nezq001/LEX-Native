use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use lex_core::config::PerformanceMode;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub performance_mode: PerformanceMode,
    pub wake_enabled: bool,
    pub tts_enabled: bool,
    #[serde(skip_serializing_if = "visualizer_on")]
    pub audio_visualizer: bool,
}

fn visualizer_on(value: &bool) -> bool {
    *value
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            performance_mode: PerformanceMode::Auto,
            wake_enabled: true,
            tts_enabled: false,
            audio_visualizer: true,
        }
    }
}

impl Settings {
    pub fn load(root: &Path) -> io::Result<Self> {
        read(&root.join("settings.json"))
    }

    pub fn save(self, root: &Path) -> io::Result<()> {
        write(&root.join("settings.json"), &self)
    }
}

pub fn default_root() -> io::Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("LexNative"))
        .ok_or_else(|| io::Error::other("LOCALAPPDATA unavailable"))
}

pub fn import_python(source: &Path, target: &Path) -> io::Result<Settings> {
    #[derive(Deserialize)]
    struct Legacy {
        performance_mode: Option<PerformanceMode>,
        wake_enabled: Option<bool>,
        tts_enabled: Option<bool>,
    }
    let data = fs::read(source)?;
    let legacy: Legacy = serde_json::from_slice(&data).map_err(io::Error::other)?;
    let mut settings = Settings::load(target)?;
    if let Some(value) = legacy.performance_mode {
        settings.performance_mode = value;
    }
    if let Some(value) = legacy.wake_enabled {
        settings.wake_enabled = value;
    }
    if let Some(value) = legacy.tts_enabled {
        settings.tts_enabled = value;
    }
    settings.save(target)?;
    Ok(settings)
}

pub fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn read<T: Default + DeserializeOwned>(path: &Path) -> io::Result<T> {
    match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

pub fn write<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        serde_json::to_writer_pretty(&mut file, value).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

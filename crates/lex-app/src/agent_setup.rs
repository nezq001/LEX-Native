use crate::profile;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Map, Value};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

#[path = "agent_auth.rs"]
pub(crate) mod auth;

#[derive(Clone, Copy)]
pub(crate) enum Agent {
    Codex,
    Claude,
    Gemini,
    Cursor,
    Copilot,
    OpenCode,
    Antigravity,
    ClaudeDesktop,
}

impl Agent {
    pub(crate) const ALL: [Self; 8] = [
        Self::Codex,
        Self::Claude,
        Self::Gemini,
        Self::Cursor,
        Self::Copilot,
        Self::OpenCode,
        Self::Antigravity,
        Self::ClaudeDesktop,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Gemini => "Gemini CLI",
            Self::Cursor => "Cursor",
            Self::Copilot => "Copilot CLI",
            Self::OpenCode => "OpenCode",
            Self::Antigravity => "Antigravity",
            Self::ClaudeDesktop => "Claude Desktop",
        }
    }

    fn settings(self) -> io::Result<PathBuf> {
        let home = || {
            env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("Не найдена папка пользователя"))
        };
        Ok(match self {
            Self::Codex => env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .map_or_else(|| home().map(|path| path.join(".codex")), Ok)?
                .join("hooks.json"),
            Self::Claude => env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .map_or_else(|| home().map(|path| path.join(".claude")), Ok)?
                .join("settings.json"),
            Self::Gemini => env::var_os("GEMINI_CLI_HOME")
                .map(PathBuf::from)
                .map_or_else(home, Ok)?
                .join(".gemini/settings.json"),
            Self::Cursor => home()?.join(".cursor/hooks.json"),
            Self::Antigravity => home()?.join(".gemini/config/hooks.json"),
            Self::ClaudeDesktop => env::var_os("APPDATA")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("Не найдена папка APPDATA"))?
                .join("Claude/claude_desktop_config.json"),
            Self::Copilot => env::var_os("COPILOT_HOME")
                .map(PathBuf::from)
                .map_or_else(|| home().map(|path| path.join(".copilot")), Ok)?
                .join("hooks/lex-native.json"),
            Self::OpenCode => if let Some(config) = env::var_os("OPENCODE_CONFIG_DIR") {
                PathBuf::from(config)
            } else {
                env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .map_or_else(|| home().map(|path| path.join(".config")), Ok)?
                    .join("opencode")
            }
            .join("plugins/lex-native.js"),
        })
    }

    fn events(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["SessionStart", "UserPromptSubmit", "PreToolUse", "Stop"],
            Self::Claude => &[
                "SessionStart",
                "UserPromptSubmit",
                "PreToolUse",
                "Stop",
                "SessionEnd",
            ],
            Self::Gemini => &[
                "SessionStart",
                "BeforeAgent",
                "BeforeTool",
                "AfterAgent",
                "SessionEnd",
            ],
            Self::Cursor => &[
                "workspaceOpen",
                "sessionStart",
                "beforeSubmitPrompt",
                "preToolUse",
                "stop",
                "sessionEnd",
            ],
            Self::Copilot => &[
                "sessionStart",
                "userPromptSubmitted",
                "userPromptTransformed",
                "preToolUse",
                "agentStop",
                "errorOccurred",
                "sessionEnd",
            ],
            Self::OpenCode | Self::Antigravity | Self::ClaudeDesktop => &[],
        }
    }

    fn handler(self, exe: &Path, root: &Path, event: &str) -> io::Result<Value> {
        let exe = exe.to_str().ok_or_else(path_error)?;
        let root = root.to_str().ok_or_else(path_error)?;
        Ok(match self {
            Self::Codex | Self::Cursor | Self::Gemini | Self::Copilot => {
                let exe = exe.replace('\'', "''");
                let root = root.replace('\'', "''");
                match self {
                    Self::Cursor => {
                        json!({"command":format!("& '{exe}' agent-hook '{root}' cursor {event}"),"timeout":3})
                    }
                    Self::Gemini => {
                        json!({"type":"command","name":"lex-native-status",
                            "command":format!("& '{exe}' agent-hook '{root}' gemini {event}"),"timeout":3000})
                    }
                    Self::Copilot => {
                        json!({"type":"command","powershell":format!("& '{exe}' agent-hook '{root}' copilot {event}"),"timeoutSec":3})
                    }
                    _ => {
                        json!({"type":"command","command":format!("& '{exe}' agent-hook '{root}' codex {event}"),"timeout":3})
                    }
                }
            }
            Self::Claude => json!({"type":"command","command":exe,
                "args":["agent-hook",root,"claude",event],"timeout":3}),
            Self::OpenCode | Self::Antigravity | Self::ClaudeDesktop => return Err(shape_error()),
        })
    }

    fn remove_legacy_gemini(self, config: &mut Value, exe: &Path, root: &Path) -> io::Result<()> {
        if !matches!(self, Self::Gemini) {
            return Ok(());
        }
        let exe = exe.to_str().ok_or_else(path_error)?.replace('\\', "/");
        let root = root.to_str().ok_or_else(path_error)?.replace('\\', "/");
        let old: Vec<_> = self.events().iter().map(|&event| {
            (event, json!({"hooks":[{"type":"command","name":"lex-native-status",
                "command":format!("\"{exe}\" agent-hook \"{root}\" gemini {event}"),"timeout":3000}]}))
        }).collect();
        if contains_entry(config, &old) {
            change(config, &old, false)?;
        }
        Ok(())
    }

    fn groups(self, exe: &Path, root: &Path) -> io::Result<Vec<(&'static str, Value)>> {
        self.events()
            .iter()
            .map(|&event| {
                let handler = self.handler(exe, root, event)?;
                let entry = match self {
                    Self::Cursor | Self::Copilot => handler,
                    _ => json!({"hooks":[handler]}),
                };
                Ok((event, entry))
            })
            .collect()
    }

    pub(crate) fn connected(self, exe: &Path, root: &Path) -> io::Result<bool> {
        if matches!(self, Self::OpenCode) {
            return plugin_status(&self.settings()?, &plugin_source(exe, root)?);
        }
        let (_, config) = read(&self.settings()?)?;
        if let Some(OwnedEntry { parent, key, value }) = self.owned_entry(exe, root)? {
            return entry_matches(&config, parent, key, &value);
        }
        let groups = self.groups(exe, root)?;
        if matches!(self, Self::Cursor) {
            return Ok(groups
                .iter()
                .all(|(event, entry)| has_entry(&config, event, entry)));
        }
        Ok(contains_entry(&config, &groups))
    }

    pub(crate) fn toggle(self, exe: &Path, root: &Path) -> io::Result<bool> {
        if !exe.is_file() {
            return Err(io::Error::other("Не найден lex-native.exe"));
        }
        let path = self.settings()?;
        if matches!(self, Self::OpenCode) {
            let source = plugin_source(exe, root)?;
            if plugin_status(&path, &source)? {
                fs::remove_file(path)?;
                return Ok(false);
            }
            fs::create_dir_all(path.parent().ok_or_else(path_error)?)?;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)?;
            if let Err(error) = file
                .write_all(source.as_bytes())
                .and_then(|()| file.sync_all())
            {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            return Ok(true);
        }
        let (original, mut config) = read(&path)?;
        if let Some(OwnedEntry { parent, key, value }) = self.owned_entry(exe, root)? {
            let connected = entry_matches(&config, parent, key, &value)?;
            let object = config.as_object_mut().ok_or_else(shape_error)?;
            let entries = if let Some(parent) = parent {
                object
                    .entry(parent)
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(shape_error)?
            } else {
                object
            };
            if connected {
                entries.remove(key);
            } else {
                entries.insert(key.into(), value);
            }
            save_config(&path, &original, &config)?;
            return Ok(!connected);
        }
        if matches!(self, Self::Cursor | Self::Copilot) {
            let object = config.as_object_mut().ok_or_else(shape_error)?;
            match object.entry("version").or_insert(json!(1)).as_u64() {
                Some(1) => {}
                _ => return Err(io::Error::other("Поддерживается формат hooks версии 1")),
            }
        }
        let groups = self.groups(exe, root)?;
        self.remove_legacy_gemini(&mut config, exe, root)?;
        let connect = change(&mut config, &groups, matches!(self, Self::Cursor))?;
        save_config(&path, &original, &config)?;
        Ok(connect)
    }

    fn owned_entry(self, exe: &Path, root: &Path) -> io::Result<Option<OwnedEntry>> {
        let entry = match self {
            Self::ClaudeDesktop => OwnedEntry {
                parent: Some("mcpServers"),
                key: "lex-native-desktop",
                value: json!({"command":exe.to_str().ok_or_else(path_error)?,
                    "args":["agent-mcp",root.to_str().ok_or_else(path_error)?,"claude-desktop"]}),
            },
            Self::Antigravity => {
                let exe = exe.to_str().ok_or_else(path_error)?.replace('\'', "''");
                let root = root.to_str().ok_or_else(path_error)?.replace('\'', "''");
                let handler = |event: &str| {
                    let script = format!("& '{exe}' agent-hook '{root}' antigravity {event}");
                    let encoded = STANDARD.encode(
                        script
                            .encode_utf16()
                            .flat_map(u16::to_le_bytes)
                            .collect::<Vec<_>>(),
                    );
                    json!({"type":"command","command":format!("powershell.exe -NoProfile -NonInteractive -EncodedCommand {encoded}"),"timeout":4})
                };
                OwnedEntry {
                    parent: None,
                    key: "lex-native",
                    value: json!({
                        "SessionStart":[handler("SessionStart")],
                        "PreInvocation":[handler("PreInvocation")],
                        "PreToolUse":[{"matcher":"*","hooks":[handler("PreToolUse")]}],
                        "Stop":[handler("Stop")],
                    }),
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(entry))
    }
}

struct OwnedEntry {
    parent: Option<&'static str>,
    key: &'static str,
    value: Value,
}

fn entry_matches(
    config: &Value,
    parent: Option<&str>,
    key: &str,
    value: &Value,
) -> io::Result<bool> {
    let object = config.as_object().ok_or_else(shape_error)?;
    let entries = if let Some(parent) = parent {
        match object.get(parent) {
            Some(entries) => entries.as_object().ok_or_else(shape_error)?,
            None => return Ok(false),
        }
    } else {
        object
    };
    match entries.get(key) {
        Some(entry) if entry == value => Ok(true),
        Some(_) => Err(io::Error::other(format!(
            "Запись {key} уже существует и отличается от настроек этого профиля"
        ))),
        None => Ok(false),
    }
}

fn save_config(path: &Path, original: &Option<Vec<u8>>, config: &Value) -> io::Result<()> {
    if let Some(bytes) = original {
        let backup = path.with_extension("json.lex-native.bak.dpapi");
        let protected = crate::hub::crypt(bytes, true)?;
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(backup)
        {
            Ok(mut file) => {
                file.write_all(&protected)?;
                file.sync_all()?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    if &read(path)?.0 != original {
        return Err(io::Error::other(
            "Настройки агента изменились. Повторите подключение.",
        ));
    }
    profile::write(path, config)
}

fn plugin_source(exe: &Path, root: &Path) -> io::Result<String> {
    let encode = |path: &Path| {
        serde_json::to_string(path.to_str().ok_or_else(path_error)?).map_err(io::Error::other)
    };
    Ok(format!(
        "const executable = {};\nconst profile = {};\n{}",
        encode(exe)?,
        encode(root)?,
        include_str!("opencode-status.js")
    ))
}

fn plugin_status(path: &Path, expected: &str) -> io::Result<bool> {
    let mut bytes = Vec::new();
    match fs::File::open(path) {
        Ok(file) => {
            file.take(expected.len() as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes == expected.as_bytes() {
                Ok(true)
            } else {
                Err(io::Error::other(
                    "plugins/lex-native.js уже существует и отличается от плагина этого профиля",
                ))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn path_error() -> io::Error {
    io::Error::other("Путь к LEX или профилю нельзя использовать в настройках агента")
}

fn read(path: &Path) -> io::Result<(Option<Vec<u8>>, Value)> {
    let mut bytes = Vec::new();
    match fs::File::open(path) {
        Ok(file) => file.take(1_048_577).read_to_end(&mut bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((None, json!({}))),
        Err(e) => return Err(e),
    };
    if bytes.len() > 1_048_576 {
        return Err(io::Error::other("Файл настроек агента больше 1 МБ"));
    }
    let config = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
        .map_err(|e| io::Error::other(format!("Проверьте JSON в настройках агента: {e}")))?;
    Ok((Some(bytes), config))
}

fn shape_error() -> io::Error {
    io::Error::other("Формат hooks в настройках агента не поддерживается")
}

fn contains_entry(config: &Value, entries: &[(&str, Value)]) -> bool {
    entries
        .iter()
        .any(|(event, entry)| has_entry(config, event, entry))
}

fn has_entry(config: &Value, event: &str, entry: &Value) -> bool {
    config["hooks"][event]
        .as_array()
        .is_some_and(|items| items.contains(entry))
}

fn change(
    config: &mut Value,
    groups: &[(&str, Value)],
    complete_partial: bool,
) -> io::Result<bool> {
    let present = groups
        .iter()
        .filter(|(event, entry)| has_entry(config, event, entry))
        .count();
    let connected = present > 0 && (!complete_partial || present == groups.len());
    let config = config.as_object_mut().ok_or_else(shape_error)?;
    let hooks = config
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks = hooks.as_object_mut().ok_or_else(shape_error)?;
    for (event, group) in groups {
        if connected && !hooks.contains_key(*event) {
            continue;
        }
        let items = hooks
            .entry(*event)
            .or_insert_with(|| Value::Array(Vec::new()));
        let items = items.as_array_mut().ok_or_else(shape_error)?;
        if connected {
            items.retain(|item| item != group);
            if items.is_empty() {
                hooks.remove(*event);
            }
        } else if !items.contains(group) {
            items.push(group.clone());
        }
    }
    Ok(!connected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_disconnect_preserves_existing_hooks() {
        let before = json!({"other":7,"hooks":{"Stop":[{"hooks":[{"command":"other"}]}]}});
        let mut config = before.clone();
        let groups = Agent::Codex
            .groups(
                Path::new("C:/Lex's app/lex-native.exe"),
                Path::new("C:/Data"),
            )
            .unwrap();
        assert!(change(&mut config, &groups, false).unwrap());
        assert!(config["hooks"]["Stop"][1]
            .to_string()
            .contains("Lex''s app"));
        assert!(!change(&mut config, &groups, false).unwrap());
        assert_eq!(config, before);
    }

    #[test]
    fn cursor_hooks_use_flat_arrays_and_preserve_existing_entries() {
        let before = json!({"version":1,"hooks":{"stop":[{"command":"existing"}]}});
        let mut config = before.clone();
        let groups = Agent::Cursor
            .groups(
                Path::new("C:/LEX Native/lex-native.exe"),
                Path::new("C:/Profile"),
            )
            .unwrap();
        assert!(change(&mut config, &groups, true).unwrap());
        assert_eq!(
            config["hooks"]["beforeSubmitPrompt"][0]["command"],
            "& 'C:/LEX Native/lex-native.exe' agent-hook 'C:/Profile' cursor beforeSubmitPrompt"
        );
        config["hooks"]
            .as_object_mut()
            .unwrap()
            .remove("workspaceOpen");
        assert!(change(&mut config, &groups, true).unwrap());
        assert_eq!(
            config["hooks"]["beforeSubmitPrompt"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            config["hooks"]["workspaceOpen"].as_array().unwrap().len(),
            1
        );
        assert!(!change(&mut config, &groups, true).unwrap());
        assert_eq!(config, before);
    }
}

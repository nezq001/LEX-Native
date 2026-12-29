use lex_core::commands::{Application, Catalog};
use std::{env, fs, io, path::PathBuf};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{
            RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ,
            RRF_RT_REG_SZ,
        },
    },
};

pub(crate) fn canonical_name(name: &str) -> Option<&'static str> {
    match name {
        "steam" | "стим" => Some("steam"),
        "discord" | "дискорд" | "дискордт" | "дс" => Some("discord"),
        "chrome" | "google chrome" | "хром" | "гугл хром" | "гугл chrome" => {
            Some("chrome")
        }
        "telegram" | "телеграм" | "телеграмм" | "телега" | "тг" => {
            Some("telegram")
        }
        _ => None,
    }
}

pub(crate) fn include(catalog: &mut Catalog) -> io::Result<()> {
    let apps = ["steam", "discord", "chrome", "telegram"]
        .into_iter()
        .filter(|id| !catalog.contains(id))
        .filter_map(|id| {
            executable(id).map(|executable| Application {
                id: id.into(),
                executable,
                args: Vec::new(),
                working_directory: None,
            })
        })
        .collect();
    catalog.include(apps).map_err(io::Error::other)
}

pub(crate) fn registry_path(root: HKEY, key: &str, value: Option<&str>) -> Option<PathBuf> {
    let key: Vec<_> = key.encode_utf16().chain([0]).collect();
    let value = value.map(|value| value.encode_utf16().chain([0]).collect::<Vec<_>>());
    let mut path = [0u16; 32768];
    let mut bytes = std::mem::size_of_val(&path) as u32;
    // SAFETY: all UTF-16 inputs are terminated and the output buffer has bytes capacity.
    let result = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            value
                .as_ref()
                .map(|value| PCWSTR(value.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if result != ERROR_SUCCESS {
        return None;
    }
    let length = path.iter().position(|&c| c == 0)?;
    Some(PathBuf::from(
        String::from_utf16_lossy(&path[..length]).trim_matches('"'),
    ))
}

fn executable(id: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if id == "steam" {
        candidates.extend(
            registry_path(
                HKEY_CURRENT_USER,
                "Software\\Valve\\Steam",
                Some("SteamPath"),
            )
            .map(|path| path.join("steam.exe")),
        );
    }
    let name = format!("{id}.exe");
    let key = format!("Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{name}");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        candidates.extend(registry_path(root, &key, None));
    }
    let suffix = match id {
        "steam" => "Steam/steam.exe",
        "chrome" => "Google/Chrome/Application/chrome.exe",
        "telegram" => "Telegram Desktop/Telegram.exe",
        "discord" => "Discord/Discord.exe",
        _ => return None,
    };
    for variable in [
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        candidates.extend(env::var_os(variable).map(|root| PathBuf::from(root).join(suffix)));
    }
    if id == "discord" {
        if let Some(root) =
            env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("Discord"))
        {
            let mut versions: Vec<_> = fs::read_dir(root)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let version = entry
                        .file_name()
                        .to_str()?
                        .strip_prefix("app-")?
                        .split('.')
                        .map(str::parse::<u32>)
                        .collect::<Result<Vec<_>, _>>()
                        .ok()?;
                    Some((version, entry.path().join("Discord.exe")))
                })
                .collect();
            versions.sort_by(|a, b| b.0.cmp(&a.0));
            candidates.extend(versions.into_iter().map(|(_, path)| path));
        }
    }
    candidates
        .into_iter()
        .filter(|path| {
            path.is_absolute()
                && path
                    .file_name()
                    .is_some_and(|file| file.eq_ignore_ascii_case(&name))
        })
        .find_map(|path| lex_core::commands::validate_executable(&path).ok())
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_bilingual_app_names_do_not_absorb_extra_instructions() {
        for (name, id) in [
            ("стим", "steam"),
            ("steam", "steam"),
            ("дискорд", "discord"),
            ("google chrome", "chrome"),
            ("хром", "chrome"),
            ("телеграм", "telegram"),
        ] {
            assert_eq!(super::canonical_name(name), Some(id));
        }
        for name in [
            "не steam",
            "discord и telegram",
            "chrome удали файлы",
            "telegram web",
        ] {
            assert_eq!(super::canonical_name(name), None);
        }
    }
}

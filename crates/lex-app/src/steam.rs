use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::{
    core::w,
    Win32::{
        Foundation::{ERROR_SUCCESS, HWND},
        System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ},
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

const START_TIMEOUT: Duration = Duration::from_secs(45);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(20);
const DEADLOCK_APP_ID: &str = "1422450";
pub(crate) const CONTEXT_ID: &str = "steam:1422450";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeadlockIdentity {
    executable: PathBuf,
    pub(crate) build_id: Option<u64>,
}

#[derive(Clone)]
pub(crate) enum Action {
    Launch,
    Close(Option<PathBuf>),
}

pub(crate) enum Outcome {
    Opened {
        executable: PathBuf,
        pid: u32,
        already_open: bool,
    },
    Closed {
        executable: PathBuf,
        pid: u32,
    },
}

impl Outcome {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Opened {
                pid,
                already_open: true,
                ..
            } => format!("Deadlock уже запущен (PID {pid})."),
            Self::Opened { pid, .. } => format!("Deadlock запущен (PID {pid})."),
            Self::Closed { pid, .. } => format!("Deadlock закрыт (PID {pid})."),
        }
    }
}

const POLL: Duration = Duration::from_millis(300);

pub(crate) fn is_deadlock(name: &str) -> bool {
    matches!(
        name,
        "deadlock" | "dead lock" | "дедлок" | "дэдлок" | "дед лок" | "додлок" | "дедлог"
    )
}

pub(crate) fn perform(action: Action, cancelled: &AtomicBool) -> io::Result<Outcome> {
    match action {
        Action::Launch => launch(installation()?, cancelled),
        Action::Close(expected) => close(expected.map_or_else(installation, Ok)?, cancelled),
    }
}

fn installation() -> io::Result<PathBuf> {
    let steam =
        steam_root().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Steam не найден."))?;
    libraries(&steam)
        .into_iter()
        .find_map(|library| installed_deadlock(&library))
        .map(|identity| identity.executable)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Deadlock не найден в установленных библиотеках Steam.",
            )
        })
}

pub(crate) fn deadlock_identity(image: &Path) -> Option<DeadlockIdentity> {
    if !image
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("deadlock.exe"))
    {
        return None;
    }
    match_deadlock(&steam_root()?, image)
}

fn match_deadlock(steam: &Path, image: &Path) -> Option<DeadlockIdentity> {
    let actual = image.canonicalize().ok()?;
    libraries(steam)
        .into_iter()
        .filter_map(|library| installed_deadlock(&library))
        .find(|identity| identity.executable == actual)
}

fn close(expected: PathBuf, cancelled: &AtomicBool) -> io::Result<Outcome> {
    check_cancelled(cancelled)?;
    let pid = game_window(&expected)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Нет доступного окна Deadlock для закрытия.",
        )
    })?;
    lex_windows::close_and_wait(&expected, pid, Instant::now() + CLOSE_TIMEOUT, cancelled)?;
    Ok(Outcome::Closed {
        executable: expected,
        pid,
    })
}

fn launch(expected: PathBuf, cancelled: &AtomicBool) -> io::Result<Outcome> {
    check_cancelled(cancelled)?;
    if let Some(pid) = game_window(&expected)? {
        return Ok(Outcome::Opened {
            executable: expected,
            pid,
            already_open: true,
        });
    }
    let handoff = unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            w!("steam://run/1422450"),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if handoff.0 <= 32 {
        return Err(io::Error::other(format!(
            "Windows не передала запуск клиенту Steam (код {}).",
            handoff.0
        )));
    }
    let deadline = Instant::now() + START_TIMEOUT;
    let mut previous = None;
    loop {
        check_cancelled(cancelled)?;
        let current = game_window(&expected)?;
        if let Some(pid) = current.filter(|_| current == previous) {
            return Ok(Outcome::Opened {
                executable: expected,
                pid,
                already_open: false,
            });
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut,
                "Steam получил запрос, но за 45 секунд окно Deadlock не появилось. Проверьте окно Steam."));
        }
        previous = current;
        std::thread::sleep(POLL);
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Команда Deadlock отменена.",
        ))
    } else {
        Ok(())
    }
}

fn game_window(expected: &Path) -> io::Result<Option<u32>> {
    let pid = lex_windows::windows()?
        .into_iter()
        .find(|window| {
            window.process.eq_ignore_ascii_case("deadlock")
                && lex_windows::process_image(window.pid)
                    .and_then(|path| path.canonicalize().ok())
                    .is_some_and(|actual| actual == expected)
        })
        .map(|window| window.pid);
    Ok(pid)
}

fn steam_root() -> Option<PathBuf> {
    let mut path = [0u16; 32768];
    let mut bytes = std::mem::size_of_val(&path) as u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Valve\\Steam"),
            w!("SteamPath"),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    let registry = if code == ERROR_SUCCESS {
        let length = path.iter().position(|&n| n == 0).unwrap_or(path.len());
        Some(PathBuf::from(String::from_utf16_lossy(&path[..length])))
    } else {
        None
    };
    registry
        .into_iter()
        .chain(
            ["ProgramFiles(x86)", "ProgramFiles"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|root| PathBuf::from(root).join("Steam")),
        )
        .find(|root| root.is_absolute() && root.join("steam.exe").is_file())
}

fn libraries(steam: &Path) -> Vec<PathBuf> {
    let mut paths = vec![steam.to_owned()];
    if let Ok(config) = fs::read_to_string(steam.join("steamapps/libraryfolders.vdf")) {
        paths.extend(
            config
                .lines()
                .filter_map(|line| value(line, "path"))
                .map(|path| PathBuf::from(path.replace("\\\\", "\\")))
                .filter(|path| path.is_absolute()),
        );
    }
    paths
}

fn value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut fields = line.trim_start().strip_prefix('"')?.split('"');
    let name = fields.next()?;
    if !name.eq_ignore_ascii_case(key) || !fields.next()?.trim().is_empty() {
        return None;
    }
    fields.next().filter(|value| !value.is_empty())
}

fn unique_value<'a>(config: &'a str, key: &str) -> Option<&'a str> {
    let mut values = config.lines().filter_map(|line| value(line, key));
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn installed_deadlock(library: &Path) -> Option<DeadlockIdentity> {
    let apps = library.join("steamapps");
    let manifest = fs::read_to_string(apps.join("appmanifest_1422450.acf")).ok()?;
    if unique_value(&manifest, "appid")? != DEADLOCK_APP_ID {
        return None;
    }
    let directory = unique_value(&manifest, "installdir")?;
    let mut components = Path::new(directory).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return None;
    }
    let common = apps.join("common").canonicalize().ok()?;
    let game = common.join(directory).canonicalize().ok()?;
    if game.parent() != Some(common.as_path()) {
        return None;
    }
    let executable = game
        .join("game/bin/win64/deadlock.exe")
        .canonicalize()
        .ok()?;
    if !executable.starts_with(&game) || !executable.is_file() {
        return None;
    }
    Some(DeadlockIdentity {
        executable,
        build_id: unique_value(&manifest, "buildid")
            .and_then(|build| build.parse::<u64>().ok())
            .filter(|build| *build != 0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_observed_deadlock_transcription() {
        assert!(super::is_deadlock("додлок"));
        assert!(super::is_deadlock("дедлог"));
        assert!(!super::is_deadlock("додлок на ютубе"));
    }

    #[test]
    fn reads_steam_key_values() {
        assert_eq!(
            super::value(" \"installdir\"\t\"Deadlock\"", "installdir"),
            Some("Deadlock")
        );
        assert_eq!(
            super::value(" \"path\"\t\"D:\\\\Steam Library\"", "path"),
            Some("D:\\\\Steam Library")
        );
        assert_eq!(super::value(" \"path\"\t{", "path"), None);
    }

    fn manifest(library: &Path, fields: &str) -> PathBuf {
        let apps = library.join("steamapps");
        let executable = apps.join("common/Deadlock/game/bin/win64/deadlock.exe");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, "isolated executable fixture").unwrap();
        fs::write(
            apps.join("appmanifest_1422450.acf"),
            format!("\"AppState\"\n{{\n{fields}\n}}"),
        )
        .unwrap();
        executable
    }

    #[test]
    fn canonical_executable_must_match_one_steam_library() {
        let root = crate::test_profile::TestProfile::new();
        let steam = root.path().join("Steam");
        let external = root.path().join("Second Library");
        let first = manifest(
            &steam,
            "\"appid\" \"1422450\"\n\"installdir\" \"Deadlock\"\n\"buildid\" \"42\"",
        );
        let second = manifest(
            &external,
            "\"appid\" \"1422450\"\n\"installdir\" \"Deadlock\"\n\"buildid\" \"9876\"",
        );
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"path\" \"{}\"",
                external.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        assert_eq!(match_deadlock(&steam, &first).unwrap().build_id, Some(42));
        assert_eq!(
            match_deadlock(&steam, &second).unwrap().build_id,
            Some(9876)
        );
        let unrelated = root.path().join("deadlock.exe");
        fs::write(&unrelated, "unrelated same-name executable").unwrap();
        assert!(match_deadlock(&steam, &unrelated).is_none());
    }

    #[test]
    fn identity_requires_one_correct_appid_and_install_dir_but_build_is_optional() {
        let root = crate::test_profile::TestProfile::new();
        for fields in [
            "\"installdir\" \"Deadlock\"",
            "\"appid\" \"999\"\n\"installdir\" \"Deadlock\"",
            "\"appid\" \"1422450\"",
            "\"appid\" \"1422450\"\n\"installdir\" \"../Deadlock\"",
            "\"appid\" \"1422450\"\n\"installdir\" \"Deadlock\"\n\"installdir\" \"Other\"",
        ] {
            let exe = manifest(root.path(), fields);
            assert!(match_deadlock(root.path(), &exe).is_none(), "{fields}");
        }
        for fields in [
            "\"appid\" \"1422450\"\n\"installdir\" \"Deadlock\"",
            "\"appid\" \"1422450\"\n\"installdir\" \"Deadlock\"\n\"buildid\" \"invalid\"",
        ] {
            let exe = manifest(root.path(), fields);
            assert_eq!(match_deadlock(root.path(), &exe).unwrap().build_id, None);
        }
    }
}

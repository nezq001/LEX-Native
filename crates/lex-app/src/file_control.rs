use crate::file_intents::{Action, Kind, Location};
use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    fs, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows::{
    core::{w, GUID, PCWSTR},
    Win32::{
        Storage::FileSystem::{GetDriveTypeW, MoveFileExW, MOVE_FILE_FLAGS},
        System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED},
        UI::{
            Shell::{
                AssocIsDangerous, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads,
                SHGetKnownFolderPath, ShellExecuteExW, KF_FLAG_DONT_VERIFY, SEE_MASK_FLAG_NO_UI,
                SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
};

pub(super) fn perform(action: Action, profile: &Path) -> io::Result<String> {
    perform_with_open(action, profile, |_| {}, None)
}

fn perform_with_open(
    action: Action,
    profile: &Path,
    mut opened: impl FnMut(&Path),
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<String> {
    let (kind, target) = match &action {
        Action::Create(kind, target)
        | Action::Rename(kind, target, _)
        | Action::Recycle(kind, target)
        | Action::Find(kind, target)
        | Action::Open(kind, target) => (*kind, target),
    };
    let workspace = profile.join("Lex Files");
    let guard = Guard::new(profile, &workspace)?;
    if matches!(action, Action::Open(Kind::Folder, _)) && target.location == Location::Workspace {
        let folder = match target.name.to_lowercase().as_str() {
            "рабочий стол" => Some(&FOLDERID_Desktop),
            "документы" => Some(&FOLDERID_Documents),
            "загрузки" => Some(&FOLDERID_Downloads),
            _ => None,
        };
        if let Some(folder) = folder {
            let path = known(folder)?;
            guard.path(&path, false)?;
            let result = open(&path, kind, cancelled)?;
            opened(&path);
            return Ok(result);
        }
    }
    let base = match target.location {
        Location::Workspace => profile.join("Lex Files"),
        Location::Desktop => known(&FOLDERID_Desktop)?,
        Location::Documents => known(&FOLDERID_Documents)?,
        Location::Downloads => known(&FOLDERID_Downloads)?,
    };
    let find = matches!(action, Action::Find(..));
    let raw = Path::new(&target.name);
    let explicit = raw.is_absolute();
    if explicit && target.location != Location::Workspace {
        return Err(io::Error::other(
            "Укажите полный путь или именованную папку Windows.",
        ));
    }
    if !explicit {
        valid_name(&target.name)?;
    }
    let path = if explicit {
        raw.to_owned()
    } else {
        base.join(raw)
    };
    if find && !explicit {
        guard.path(&base, false)?;
        return search(&guard, &base, &target.name, kind);
    }
    guard.path(&path, !matches!(action, Action::Open(..)))?;
    match action {
        Action::Open(_, _) => {
            let path = if kind == Kind::File
                && !explicit
                && path.extension().is_none()
                && fs::symlink_metadata(&path)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            {
                match resolve_file_stem(&base, &target.name)? {
                    Some(candidate) => {
                        guard.path(&candidate, false)?;
                        candidate
                    }
                    None => path,
                }
            } else {
                path
            };
            let result = open(&path, kind, cancelled)?;
            if kind == Kind::Folder {
                opened(&path);
            }
            Ok(result)
        }
        Action::Create(_, _) => {
            if path.parent() == Some(workspace.as_path()) {
                match fs::create_dir(&workspace) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                guard.path(&path, true)?;
            }
            if kind == Kind::File {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                Ok(format!("Создан файл\n{}", path.display()))
            } else {
                fs::create_dir(&path)?;
                Ok(format!("Создана папка\n{}", path.display()))
            }
        }
        Action::Find(_, _) => {
            verify_type(&path, kind)?;
            Ok(format!("Найдено\n{}", path.display()))
        }
        Action::Rename(_, _, new_name) => {
            let before = verify_type(&path, kind)?;
            valid_name(&new_name)?;
            let destination = path.with_file_name(new_name);
            guard.path(&destination, true)?;
            let old = wide(&path);
            let new = wide(&destination);
            // MoveFileEx without REPLACE_EXISTING makes collisions fail atomically.
            unsafe {
                MoveFileExW(
                    PCWSTR(old.as_ptr()),
                    PCWSTR(new.as_ptr()),
                    MOVE_FILE_FLAGS(0),
                )
            }
            .map_err(io::Error::other)?;
            let after = verify_type(&destination, kind)?;
            if before.creation_time() != after.creation_time() {
                return Err(io::Error::other(
                    "Windows не подтвердила переименование исходного объекта.",
                ));
            }
            Ok(format!("Переименовано\n{}", destination.display()))
        }
        Action::Recycle(_, _) => {
            verify_type(&path, kind)?;
            super::recycle_bin::send(&path)?;
            Ok(format!("Перемещено в корзину\n{}", path.display()))
        }
    }
}

fn resolve_file_stem(base: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let mut found = None;
    let mut folded_match = None;
    let mut ambiguous_folded_match = false;
    let name = name.to_lowercase();
    let folded_name = name.replace('ё', "е");
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(stem) = path.file_stem() else {
            continue;
        };
        let stem = stem.to_string_lossy().to_lowercase();
        if stem.replace('ё', "е") != folded_name || !entry.file_type()?.is_file() {
            continue;
        }
        if stem == name {
            if found.replace(path).is_some() {
                return Err(io::Error::other(
                    "Найдено несколько файлов с таким именем. Укажите расширение.",
                ));
            }
        } else if folded_match.replace(path).is_some() {
            ambiguous_folded_match = true;
        }
    }
    if found.is_none() && ambiguous_folded_match {
        return Err(io::Error::other(
            "Найдено несколько файлов с таким именем. Укажите расширение.",
        ));
    }
    Ok(found.or(folded_match))
}

pub(crate) fn open_interactive(
    kind: Kind,
    target: crate::file_intents::Target,
    profile: &Path,
    active: Option<crate::system_control::Window>,
    expected_directory: Option<&Path>,
    cancelled: &std::sync::atomic::AtomicBool,
) -> io::Result<crate::explorer_control::Outcome> {
    use crate::explorer_control::{same_path, Outcome};
    let current_only = expected_directory.is_some();
    let fallback = |target| {
        let mut directory = None;
        let text = perform_with_open(
            Action::Open(kind, target),
            profile,
            |path| directory = Some(path.to_owned()),
            Some(cancelled),
        )?;
        Ok(match directory {
            Some(path) => Outcome::Opened(text, path),
            None => Outcome::Done(text),
        })
    };
    let check_cancel = || {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"))
        } else {
            Ok(())
        }
    };
    let explicit = target.location != Location::Workspace || Path::new(&target.name).is_absolute();
    if explicit {
        if current_only {
            return Err(io::Error::other("Укажите имя в текущей папке."));
        }
        check_cancel()?;
        return fallback(target);
    }
    valid_name(&target.name)?;
    let current = crate::explorer_control::foreground_directory(active, cancelled);
    let current = if current_only {
        current?
    } else {
        current.ok().flatten()
    };
    if current_only && current.is_none() {
        return Err(io::Error::other("Вернитесь в текущее окно Проводника."));
    }
    if let Some(expected) = expected_directory {
        if !current
            .as_deref()
            .is_some_and(|path| same_path(path, expected))
        {
            return Err(io::Error::other(
                "Каталог изменился. Повторите команду с «Лекс».",
            ));
        }
    }
    let active_base = current.clone();
    let workspace = profile.join("Lex Files");
    let guard = Guard::new(profile, &workspace)?;
    let desktop = if current_only {
        None
    } else {
        known(&FOLDERID_Desktop).ok()
    };
    for base in current.into_iter().chain(desktop) {
        check_cancel()?;
        let mut path = base.join(&target.name);
        guard.path(&path, false)?;
        if kind == Kind::File
            && path.extension().is_none()
            && fs::symlink_metadata(&path)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            if let Some(candidate) = resolve_file_stem(&base, &target.name)? {
                guard.path(&candidate, false)?;
                path = candidate;
            }
        }
        if fs::symlink_metadata(&path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            let numbered = (kind == Kind::Folder)
                .then(|| crate::file_intents::folder_number_alias(&target.name))
                .flatten()
                .map(|alias| base.join(alias))
                .filter(|candidate| fs::symlink_metadata(candidate).is_ok());
            if let Some(candidate) = numbered {
                guard.path(&candidate, false)?;
                path = candidate;
            } else if let Some(candidate) = spoken_name(&base, &target.name, kind)? {
                guard.path(&candidate, false)?;
                path = candidate;
            }
        }
        check_cancel()?;
        if active_base.as_ref() == Some(&base) {
            let still_current = crate::explorer_control::foreground_directory(active, cancelled)?;
            if still_current.as_ref() != Some(&base) {
                return Err(io::Error::other("Текущий каталог Проводника изменился."));
            }
            if kind == Kind::Folder && fs::symlink_metadata(&path).is_ok() {
                verify_type(&path, kind)?;
                crate::explorer_control::navigate_directory(active, &base, &path, cancelled)?;
                let text = format!(
                    "Открыта папка «{}»",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                return Ok(Outcome::Opened(text, path));
            }
            if kind == Kind::Folder {
                if let Some(clarification) =
                    crate::explorer_control::ambiguous_open(active, &base, &target.name, cancelled)?
                {
                    return Ok(clarification);
                }
            }
        }
        if kind == Kind::File && current_only {
            let return_point =
                crate::explorer_control::ReturnPoint::capture(active, &base, cancelled);
            match crate::document_window::open(&path, cancelled, || {
                open(&path, kind, Some(cancelled))
            }) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => {
                    return result.map(|(text, tab)| Outcome::OpenedFile(text, tab, return_point))
                }
            }
        }
        match open(&path, kind, Some(cancelled)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => {
                return result.map(|text| {
                    if kind == Kind::Folder {
                        Outcome::Opened(text, path)
                    } else {
                        Outcome::Done(text)
                    }
                })
            }
        }
    }
    if current_only {
        return Err(not_found(kind));
    }
    check_cancel()?;
    fallback(target)
}

// Exact filesystem names win. Only try cross-script aliases for a Cyrillic
// transcript and a Latin filename, and never open a tie.
fn spoken_name(base: &Path, name: &str, kind: Kind) -> io::Result<Option<PathBuf>> {
    if !name
        .chars()
        .any(|ch| matches!(ch, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё'))
    {
        return Ok(None);
    }
    let mut spoken = String::new();
    for ch in name.to_lowercase().chars() {
        spoken.push_str(match ch {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'э' => "e",
            'ё' => "yo",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' => "i",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ы' => "y",
            'ю' => "yu",
            'я' => "ya",
            'ь' | 'ъ' => "",
            _ if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '.' | '-' | '_') => {
                spoken.push(ch);
                continue;
            }
            _ => return Ok(None),
        });
    }
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut found = None;
    for (index, entry) in entries.enumerate() {
        if index >= 3000 {
            return Err(io::Error::other("Укажите точное имя файла или папки."));
        }
        let entry = entry?;
        let candidate = entry.path();
        let label = if kind == Kind::File && Path::new(name).extension().is_none() {
            candidate.file_stem()
        } else {
            candidate.file_name()
        };
        let Some(label) = label
            .and_then(|value| value.to_str())
            .filter(|value| value.is_ascii())
        else {
            continue;
        };
        let label = label.to_ascii_lowercase();
        if spoken != label && spoken != latin_spoken_key(&label) {
            continue;
        }
        let file_type = entry.file_type()?;
        if (kind == Kind::Folder && file_type.is_dir() || kind == Kind::File && file_type.is_file())
            && found.replace(candidate).is_some()
        {
            return Err(io::Error::other(
                "Подходят несколько имён. Укажите точное имя.",
            ));
        }
    }
    Ok(found)
}

fn latin_spoken_key(label: &str) -> String {
    let (stem, suffix) = label
        .split_once('.')
        .map_or((label, ""), |(stem, _)| (stem, &label[stem.len()..]));
    let bytes = stem.as_bytes();
    if let [prefix @ .., vowel, consonant, b'e'] = bytes {
        if !prefix.is_empty() && !b"aeiouy".contains(consonant) && consonant.is_ascii_alphabetic() {
            let sound = match vowel {
                b'a' => "ei",
                b'i' => "ai",
                b'o' => "ou",
                b'u' => "iu",
                _ => return label.to_owned(),
            };
            return format!(
                "{}{sound}{}{suffix}",
                &stem[..prefix.len()],
                char::from(*consonant)
            );
        }
    }
    label.to_owned()
}

fn not_found(kind: Kind) -> io::Error {
    let message = match kind {
        Kind::File => "Файл не найден",
        Kind::Folder => "Папка не найдена",
    };
    io::Error::new(io::ErrorKind::NotFound, message)
}

fn open(
    path: &Path,
    kind: Kind,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<String> {
    verify_type(path, kind).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            not_found(kind)
        } else {
            error
        }
    })?;
    if kind == Kind::File {
        let mut extension = OsString::from(".");
        if let Some(ext) = path.extension() {
            extension.push(ext);
        }
        let extension = wide(Path::new(&extension));
        if unsafe { AssocIsDangerous(PCWSTR(extension.as_ptr())).as_bool() } {
            return Err(io::Error::other(
                "Этот тип файла нельзя открывать голосовой командой.",
            ));
        }
    }

    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .map_err(io::Error::other)?;
    let path_wide = wide(path);
    let mut shell = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(path_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    let result = unsafe {
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            CoUninitialize();
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"));
        }
        let result = ShellExecuteExW(&mut shell);
        CoUninitialize();
        result
    };
    result.map_err(|error| {
        if matches!(shell.hInstApp.0, 2 | 3)
            || matches!(error.code().0 as u32, 0x80070002 | 0x80070003)
        {
            not_found(kind)
        } else {
            io::Error::other(format!("Windows не открыла объект. {error}"))
        }
    })?;
    Ok(format!("Передано Windows для открытия\n{}", path.display()))
}

pub(super) fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn known(id: &GUID) -> io::Result<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None).map_err(io::Error::other)?;
        let value = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(value))
    }
}

fn valid_name(value: &str) -> io::Result<()> {
    let reserved = value
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_uppercase();
    let port = reserved
        .strip_prefix("COM")
        .or_else(|| reserved.strip_prefix("LPT"));
    if value.is_empty()
        || value.encode_utf16().count() > 255
        || value.ends_with([' ', '.'])
        || value.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        || value.chars().any(char::is_control)
        || matches!(
            reserved.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || port.is_some_and(|port| {
            matches!(
                port,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    {
        return Err(io::Error::other(
            "Укажите обычное имя файла или папки без масок и служебных символов Windows.",
        ));
    }
    Ok(())
}

struct Guard {
    protected: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    profile: PathBuf,
    workspace: PathBuf,
}

impl Guard {
    fn new(profile: &Path, workspace: &Path) -> io::Result<Self> {
        let mut protected: Vec<PathBuf> =
            ["WINDIR", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"]
                .into_iter()
                .filter_map(env::var_os)
                .map(PathBuf::from)
                .collect();
        protected.push(
            env::current_exe()?
                .parent()
                .ok_or_else(|| io::Error::other("Не определена папка LEX."))?
                .to_owned(),
        );
        let mut roots = [FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads]
            .iter()
            .filter_map(|id| known(id).ok())
            .collect::<Vec<_>>();
        roots.extend([profile.to_owned(), workspace.to_owned()]);
        if let Some(home) = env::var_os("USERPROFILE") {
            roots.push(PathBuf::from(home));
        }
        Ok(Self {
            protected,
            roots,
            profile: profile.into(),
            workspace: workspace.into(),
        })
    }

    fn path(&self, path: &Path, mutate: bool) -> io::Result<()> {
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(local_error());
        };
        let Prefix::Disk(drive) = prefix.kind() else {
            return Err(local_error());
        };
        if parts.next() != Some(Component::RootDir) || path.parent().is_none() {
            return Err(local_error());
        }
        let raw = path.to_str().ok_or_else(local_error)?;
        if raw.get(2..).is_none_or(|rest| {
            rest.split(['\\', '/'])
                .any(|part| matches!(part, "." | ".."))
        }) {
            return Err(local_error());
        }
        let root = wide(Path::new(&format!("{}:\\", char::from(drive))));
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
            return Err(local_error());
        }
        let mut checked = PathBuf::from(format!("{}:\\", char::from(drive)));
        for component in parts {
            let Component::Normal(name) = component else {
                return Err(local_error());
            };
            valid_name(name.to_str().ok_or_else(local_error)?)?;
            checked.push(name);
            if self.protected.iter().any(|root| within(&checked, root))
                || (within(&checked, &self.profile) && !within(path, &self.workspace))
                || (!within(path, &self.workspace)
                    && ["LOCALAPPDATA", "APPDATA"]
                        .iter()
                        .filter_map(env::var_os)
                        .any(|root| within(&checked, Path::new(&root))))
            {
                return Err(io::Error::other(
                    "Эта системная папка или папка данных LEX закрыта для файловых команд.",
                ));
            }
            // Resolve DOS short names before comparing protected paths.
            match fs::symlink_metadata(&checked) {
                Ok(meta) if reparse(&meta) => {
                    return Err(io::Error::other(
                        "Укажите настоящий путь без ссылок, junction и облачных заглушек.",
                    ))
                }
                Ok(_) => {
                    let canonical = checked.canonicalize()?;
                    if let Some(canonical) = canonical
                        .to_str()
                        .and_then(|value| value.strip_prefix(r"\\?\"))
                    {
                        let canonical = Path::new(canonical);
                        if !within(canonical, &checked) || !within(&checked, canonical) {
                            return Err(io::Error::other(
                                "Укажите полный путь без коротких имён Windows.",
                            ));
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if mutate
            && self
                .roots
                .iter()
                .chain(&self.protected)
                .any(|root| within(root, path))
        {
            return Err(io::Error::other("Укажите конкретный файл или подпапку."));
        }
        Ok(())
    }
}

fn within(path: &Path, root: &Path) -> bool {
    let mut parts = path.components();
    root.components().all(|part| {
        parts.next().is_some_and(|item| {
            item.as_os_str().to_string_lossy().to_lowercase()
                == part.as_os_str().to_string_lossy().to_lowercase()
        })
    })
}

fn local_error() -> io::Error {
    io::Error::other("Укажите путь на локальном фиксированном диске.")
}

fn reparse(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & 0x400 != 0
}

fn verify_type(path: &Path, kind: Kind) -> io::Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if reparse(&meta)
        || (kind == Kind::Folder && !meta.is_dir())
        || (kind == Kind::File && !meta.is_file())
    {
        return Err(io::Error::other(
            "Тип объекта отличается от указанного в команде.",
        ));
    }
    Ok(meta)
}

fn search(guard: &Guard, base: &Path, query: &str, kind: Kind) -> io::Result<String> {
    let query = query.to_lowercase();
    let mut queue = VecDeque::from([base.to_owned()]);
    let mut found = Vec::new();
    let mut scanned = 0;
    let mut partial = false;
    'search: while let Some(path) = queue.pop_front() {
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if path == base && error.kind() != io::ErrorKind::NotFound => {
                return Err(error)
            }
            Err(_) => {
                partial |= path != base;
                continue;
            }
        };
        for entry in entries {
            scanned += 1;
            if scanned > 10_000 || found.len() == 20 {
                partial = true;
                break 'search;
            }
            let Ok(entry) = entry else {
                partial = true;
                continue;
            };
            let entry_path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                partial = true;
                continue;
            };
            if reparse(&meta) || entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if meta.is_dir() && guard.path(&entry_path, false).is_err() {
                continue;
            }
            if (kind == Kind::Folder && meta.is_dir() || kind == Kind::File && meta.is_file())
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&query)
            {
                found.push(entry_path.display().to_string());
            }
            if meta.is_dir() {
                queue.push_back(entry_path);
            }
        }
    }
    found.sort_unstable();
    let output = if found.is_empty() {
        format!("Совпадений по имени нет\n{}", base.display())
    } else {
        format!("Найдено по имени\n{}", found.join("\n"))
    };
    Ok(if partial {
        format!("{output}\nПоиск показал часть результатов.")
    } else {
        output
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolves_spoken_latin_names_only_when_unique() {
        let profile = crate::test_profile::TestProfile::new();
        fs::create_dir(profile.path().join("Game")).unwrap();
        assert_eq!(
            spoken_name(profile.path(), "гейм", Kind::Folder).unwrap(),
            Some(profile.path().join("Game"))
        );
        fs::create_dir(profile.path().join("Geim")).unwrap();
        assert!(spoken_name(profile.path(), "гейм", Kind::Folder).is_err());
    }

    #[test]
    fn missing_open_target_reports_the_requested_type() {
        let profile = crate::test_profile::TestProfile::new();
        let canonical = profile.path().canonicalize().unwrap();
        let local = Path::new(canonical.to_str().unwrap().strip_prefix(r"\\?\").unwrap());
        let target = crate::file_intents::Target {
            name: "ещё нет".into(),
            location: Location::Workspace,
        };
        for (kind, expected) in [
            (Kind::File, "Файл не найден"),
            (Kind::Folder, "Папка не найдена"),
        ] {
            let error = perform(Action::Open(kind, target.clone()), local).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn rejects_windows_devices_streams_and_wildcards() {
        for name in [
            "CON.txt",
            "LPT².log",
            "file:stream",
            "ao?.txt",
            "..",
            "file.",
        ] {
            assert!(valid_name(name).is_err(), "{name}");
        }
        assert!(valid_name("Отчёт.2026.txt").is_ok());
    }
}

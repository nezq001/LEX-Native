use lex_core::commands::{Application, Catalog};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, PCWSTR, PWSTR},
    Win32::{
        Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL},
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ,
            },
            Registry::{
                RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
                HKEY_LOCAL_MACHINE, KEY_READ,
            },
        },
        UI::Shell::{
            CommandLineToArgvW, FOLDERID_CommonStartMenu, FOLDERID_Desktop, FOLDERID_PublicDesktop,
            FOLDERID_StartMenu, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT,
            SLGP_RAWPATH,
        },
    },
};

pub(crate) const AMBIGUOUS: &str = "lex-ambiguous-application";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Index {
    pub entries: Vec<Entry>,
    pub partial: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub app: Application,
    pub names: Vec<String>,
    pub source: PathBuf,
}

impl Index {
    pub fn include(&self, catalog: &mut Catalog) -> io::Result<()> {
        let mut ids = HashSet::new();
        let apps = self
            .entries
            .iter()
            .filter(|entry| !catalog.contains(&entry.app.id) && ids.insert(entry.app.id.clone()))
            .map(|entry| entry.app.clone())
            .collect();
        catalog.include(apps).map_err(io::Error::other)
    }

    pub fn names(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|entry| entry.names.first().cloned())
            .collect()
    }

    pub fn resolve(&self, name: &str) -> Result<Option<&str>, ()> {
        let name = crate::custom_commands::key(name);
        let canonical = crate::installed_apps::canonical_name(&name);
        for approximate in [false, true] {
            let mut found = None;
            for entry in &self.entries {
                if entry.names.iter().any(|alias| {
                    let key = crate::custom_commands::key(alias);
                    if approximate {
                        one_letter_error(&name, &key)
                    } else {
                        key == name
                            || canonical.is_some()
                                && crate::installed_apps::canonical_name(&key) == canonical
                    }
                }) {
                    if found.is_some_and(|id| id != entry.app.id) {
                        return Err(());
                    }
                    found = Some(entry.app.id.as_str());
                }
            }
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    fn add(
        &mut self,
        name: String,
        path: PathBuf,
        args: Vec<String>,
        working_directory: Option<PathBuf>,
        source: PathBuf,
    ) {
        let Ok(executable) = lex_core::commands::validate_executable(&path) else {
            return;
        };
        if name.trim().is_empty() || args.iter().map(String::len).sum::<usize>() > 32768 {
            return;
        }
        let file = executable
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        if file.contains("uninstall")
            || file.starts_with("unins")
            || args.is_empty() && matches!(file.as_str(), "setup.exe" | "update.exe")
        {
            return;
        }
        let working_directory =
            working_directory.filter(|directory| directory.is_absolute() && directory.is_dir());
        let mut hash = DefaultHasher::new();
        executable.to_string_lossy().to_lowercase().hash(&mut hash);
        args.hash(&mut hash);
        working_directory
            .as_deref()
            .or_else(|| executable.parent())
            .and_then(|directory| directory.canonicalize().ok())
            .map(|directory| directory.to_string_lossy().to_lowercase())
            .hash(&mut hash);
        let id = format!("discovered-{:016x}", hash.finish());
        let existing = self.entries.iter().position(|entry| entry.app.id == id);
        let mut names = vec![name];
        // An executable stem is useful for plain launchers. Shortcut arguments can
        // select a different app, so their names must remain distinct.
        if args.is_empty() {
            if let Some(stem) = executable.file_stem().and_then(|stem| stem.to_str()) {
                names.push(stem.into());
            }
        }
        if let Some(index) = existing {
            for name in names {
                if !self.entries[index].names.iter().any(|old| {
                    crate::custom_commands::key(old) == crate::custom_commands::key(&name)
                }) {
                    self.entries[index].names.push(name);
                }
            }
            return;
        }
        self.entries.push(Entry {
            app: Application {
                id,
                executable,
                args,
                working_directory,
            },
            names,
            source,
        });
    }
}

// Correct a single spelling error only within an explicit app target. Exact
// names take precedence, short names are excluded, and ambiguity is rejected.
fn one_letter_error(a: &str, b: &str) -> bool {
    let (a, b): (Vec<_>, Vec<_>) = (a.chars().collect(), b.chars().collect());
    if a.len().min(b.len()) < 6 || a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let prefix = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    if prefix == a.len().min(b.len()) {
        return true;
    }
    match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Equal => a[prefix + 1..] == b[prefix + 1..],
        std::cmp::Ordering::Less => a[prefix..] == b[prefix + 1..],
        std::cmp::Ordering::Greater => a[prefix + 1..] == b[prefix..],
    }
}

struct Apartment;
impl Apartment {
    fn start() -> io::Result<Self> {
        // Scan runs on its own worker, so this thread owns the COM apartment.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(io::Error::other)?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}
fn string(buffer: &[u16]) -> String {
    String::from_utf16_lossy(&buffer[..buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len())])
}

fn arguments(text: &str) -> io::Result<Vec<String>> {
    let text: Vec<_> = format!("lex.exe {text}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut count = 0;
    unsafe {
        let values = CommandLineToArgvW(PCWSTR(text.as_ptr()), &mut count);
        if values.is_null() {
            return Err(io::Error::last_os_error());
        }
        let args = std::slice::from_raw_parts(values, count as usize)
            .iter()
            .skip(1)
            .map(|value| value.to_string().map_err(io::Error::other))
            .collect();
        LocalFree(HLOCAL(values.cast()));
        args
    }
}

fn shortcut(path: &Path, index: &mut Index) {
    let result = (|| -> windows::core::Result<()> {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = link.cast()?;
            persist.Load(PCWSTR(wide(path).as_ptr()), STGM_READ)?;
            let mut target = [0; 32768];
            let mut args = [0; 32768];
            let mut directory = [0; 32768];
            // Reading stored paths avoids Resolve and its network/search UI.
            link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
            link.GetArguments(&mut args)?;
            link.GetWorkingDirectory(&mut directory)?;
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let target = PathBuf::from(expand(&string(&target)));
            if let Ok(args) = arguments(&string(&args)) {
                index.add(
                    name,
                    target,
                    args,
                    Some(PathBuf::from(expand(&string(&directory)))),
                    path.to_owned(),
                );
            }
        }
        Ok(())
    })();
    let _ = result;
}

fn expand(text: &str) -> String {
    let mut output = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        output.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        let Some(end) = tail.find('%') else {
            output.push_str(&rest[start..]);
            return output;
        };
        match env::var(&tail[..end]) {
            Ok(value) => output.push_str(&value),
            Err(_) => output.push_str(&rest[start..start + end + 2]),
        }
        rest = &tail[end + 1..];
    }
    output.push_str(rest);
    output
}

fn subkeys(root: HKEY, key: &str) -> Vec<String> {
    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
    let wide: Vec<_> = key.encode_utf16().chain([0]).collect();
    let mut handle = HKEY::default();
    unsafe {
        if RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut handle) != ERROR_SUCCESS {
            return Vec::new();
        }
    }
    let key = Key(handle);
    let mut names = Vec::new();
    for i in 0..10000 {
        let mut buffer = [0u16; 256];
        let mut length = buffer.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                i,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
    }
    names.sort();
    names
}

fn registry(index: &mut Index, deadline: Instant) {
    use crate::installed_apps::registry_path as read;
    let roots = [
        (
            HKEY_CURRENT_USER,
            "Software\\Microsoft\\Windows\\CurrentVersion",
        ),
        (
            HKEY_LOCAL_MACHINE,
            "Software\\Microsoft\\Windows\\CurrentVersion",
        ),
        (
            HKEY_LOCAL_MACHINE,
            "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion",
        ),
    ];
    for (root, prefix) in roots {
        let paths = format!("{prefix}\\App Paths");
        for key in subkeys(root, &paths) {
            if Instant::now() >= deadline {
                index.partial = true;
                return;
            }
            let source = format!("{paths}\\{key}");
            if let Some(path) = read(root, &source, None) {
                let name = Path::new(&key)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                index.add(name, path, Vec::new(), None, source.into());
            }
        }
        let uninstall = format!("{prefix}\\Uninstall");
        for key in subkeys(root, &uninstall) {
            if Instant::now() >= deadline {
                index.partial = true;
                return;
            }
            let source = format!("{uninstall}\\{key}");
            let Some(name) = read(root, &source, Some("DisplayName"))
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            if let Some(icon) = read(root, &source, Some("DisplayIcon")) {
                let icon = icon.to_string_lossy();
                let path = icon
                    .rsplit_once(',')
                    .filter(|(_, suffix)| suffix.trim().parse::<i32>().is_ok())
                    .map_or(icon.as_ref(), |(path, _)| path)
                    .trim_matches('"');
                index.add(
                    name.clone(),
                    PathBuf::from(expand(path)),
                    Vec::new(),
                    None,
                    source.clone().into(),
                );
            }
            if let Some(location) = read(root, &source, Some("InstallLocation")) {
                // Registry installation folders also cover applications on other drives.
                if let Ok(entries) = fs::read_dir(location) {
                    for entry in entries.filter_map(Result::ok) {
                        let path = entry.path();
                        if path.is_file()
                            && path
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                        {
                            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                            let product: String = crate::custom_commands::key(&name)
                                .chars()
                                .filter(|c| c.is_alphanumeric())
                                .collect();
                            let binary: String = crate::custom_commands::key(&stem)
                                .chars()
                                .filter(|c| c.is_alphanumeric())
                                .collect();
                            if binary.len() >= 4
                                && (product == binary
                                    || product.starts_with(&binary)
                                    || binary.starts_with(&product))
                            {
                                index.add(
                                    name.clone(),
                                    path,
                                    Vec::new(),
                                    None,
                                    source.clone().into(),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn scan() -> io::Result<Index> {
    let _apartment = Apartment::start()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut index = Index::default();
    let mut folders = Vec::new();
    for id in [
        FOLDERID_StartMenu,
        FOLDERID_CommonStartMenu,
        FOLDERID_Desktop,
        FOLDERID_PublicDesktop,
    ] {
        unsafe {
            if let Ok(path) = SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, None) {
                if let Ok(text) = path.to_string() {
                    folders.push(PathBuf::from(text));
                }
                CoTaskMemFree(Some(path.0.cast()));
            }
        }
    }
    let mut visited = HashSet::new();
    while let Some(folder) = folders.pop() {
        if Instant::now() >= deadline {
            index.partial = true;
            break;
        }
        let Ok(canonical) = folder.canonicalize() else {
            continue;
        };
        if !visited.insert(canonical) {
            continue;
        }
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if Instant::now() >= deadline {
                index.partial = true;
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                use std::os::windows::fs::MetadataExt;
                if entry
                    .metadata()
                    .is_ok_and(|metadata| metadata.file_attributes() & 0x400 == 0)
                {
                    folders.push(path);
                }
            } else if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
            {
                shortcut(&path, &mut index);
            }
        }
    }
    registry(&mut index, deadline);
    // Collapse equivalent launch records from different sources. A shortcut's
    // explicit working folder is retained; plain records default to the EXE folder.
    let mut entries = BTreeMap::new();
    for entry in index.entries {
        entries.insert(entry.app.id.clone(), entry);
    }
    index.entries = entries.into_values().collect();
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observed_transcription_matches_uniquely_and_exact_names_win() {
        let exe = env::current_exe().unwrap();
        let mut index = Index::default();
        index.add(
            "Яндекс Музыка".into(),
            exe.clone(),
            vec!["music".into()],
            None,
            "music.lnk".into(),
        );
        assert!(index.resolve("андекс музыка").unwrap().is_some());
        assert!(index.resolve("яндекс музыку").unwrap().is_some());
        assert!(index.resolve("не яндекс музыка").unwrap().is_none());
        index.add(
            "Test App One".into(),
            exe.clone(),
            vec!["one".into()],
            None,
            "one.lnk".into(),
        );
        index.add(
            "Test App Ore".into(),
            exe,
            vec!["two".into()],
            None,
            "two.lnk".into(),
        );
        assert!(index.resolve("test app one").unwrap().is_some());
        assert!(index.resolve("test app oxe").is_err());
        assert!(!one_letter_error("стим", "стиль"));
    }

    #[test]
    fn shortcut_arguments_preserve_windows_quoting() {
        assert_eq!(
            arguments(r#"--profile "D:\My App\Profile" --flag="two words""#).unwrap(),
            vec!["--profile", r"D:\My App\Profile", "--flag=two words"]
        );
    }
    #[test]
    fn conflicting_shortcut_names_are_not_selected_arbitrarily() {
        let exe = env::current_exe().unwrap();
        let mut index = Index::default();
        index.add(
            "My App".into(),
            exe.clone(),
            vec!["one".into()],
            None,
            "one.lnk".into(),
        );
        index.add(
            "My App".into(),
            exe,
            vec!["two".into()],
            None,
            "two.lnk".into(),
        );
        assert!(index.resolve("my app").is_err());
    }
}

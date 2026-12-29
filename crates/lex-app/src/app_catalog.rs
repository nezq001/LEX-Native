//! Installed-application catalog and discovery lifecycle. No UI or execution.
use crate::{
    app_discovery::Index,
    custom_commands::{self, Library},
};
use lex_core::commands::{Application, Catalog};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::task::JoinHandle;

const CACHE: &str = "installed-apps.json";

pub(crate) struct Service {
    root: PathBuf,
    base: Catalog,
    catalog: Catalog,
    discovered: Index,
    discovery: Option<JoinHandle<io::Result<Index>>>,
}

pub(crate) struct Discovery {
    pub count: usize,
    pub partial: bool,
    pub catalog: Catalog,
}

impl Service {
    pub fn open(root: &Path) -> io::Result<Self> {
        let catalog_path = root.join("catalog.json");
        let mut catalog = if catalog_path.is_file() {
            Catalog::load(&catalog_path).map_err(io::Error::other)?
        } else {
            let windows =
                PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()));
            Catalog::new(
                [("notepad", "notepad.exe"), ("calculator", "calc.exe")]
                    .map(|(id, name)| Application {
                        id: id.into(),
                        executable: windows.join("System32").join(name),
                        args: vec![],
                        working_directory: None,
                    })
                    .into(),
            )
            .map_err(io::Error::other)?
        };
        crate::installed_apps::include(&mut catalog)?;
        let base = catalog.clone();
        let discovered = load_index(root);
        if discovered.include(&mut catalog).is_err() {
            catalog = base.clone();
        }
        Ok(Self {
            root: root.into(),
            base,
            catalog,
            discovered,
            discovery: None,
        })
    }

    pub fn registered_apps(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .catalog
            .ids()
            .filter(|id| !id.starts_with("discovered-"))
            .map(str::to_owned)
            .collect();
        names.extend(self.discovered.names());
        names.sort();
        names.dedup();
        names
    }

    pub fn whisper_app_prompt(&self, preview: &str, library: &Library) -> String {
        let mut names = Vec::new();
        let preview = custom_commands::key(preview);
        if let Some((_, target)) = preview.split_once(' ') {
            if let Ok(Some(id)) = self.discovered.resolve(target) {
                if let Some(entry) = self
                    .discovered
                    .entries
                    .iter()
                    .find(|entry| entry.app.id == id)
                {
                    if let Some(name) = entry.names.first() {
                        names.push(custom_commands::key(name));
                    }
                }
            }
        }
        names.extend([
            "Deadlock".to_owned(),
            "Steam".to_owned(),
            "Discord".to_owned(),
            "Google Chrome".to_owned(),
            "Firefox".to_owned(),
            "Telegram".to_owned(),
            "Spotify".to_owned(),
        ]);
        let aliases = library
            .entries
            .iter()
            .filter(|entry| entry.kind == custom_commands::Kind::Alias)
            .flat_map(custom_commands::Entry::phrases);
        for name in aliases.chain(
            self.registered_apps()
                .into_iter()
                .map(|name| custom_commands::key(&name)),
        ) {
            if name.len() <= 32
                && name.bytes().any(|c| c.is_ascii_alphabetic())
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b' ')
                && !names
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                names.push(name);
            }
            if names.len() == 16 {
                break;
            }
        }
        format!(
            "Лекс. Открой. Запусти. Закрой. Lex. App names: {}.",
            names.join(", ")
        )
    }

    pub fn app_id(&self, name: &str, library: &Library) -> String {
        if let Some(entry) = library.alias(name) {
            let target = entry.content.trim();
            if Path::new(target).is_absolute() {
                return custom_commands::alias_id(Path::new(target));
            }
            return target.to_owned();
        }
        if self.catalog.contains(name) {
            return name.into();
        }
        if let Some(id) =
            crate::installed_apps::canonical_name(name).filter(|id| self.catalog.contains(id))
        {
            return id.into();
        }
        match self.discovered.resolve(name) {
            Ok(Some(id)) => return id.into(),
            Err(()) => return crate::app_discovery::AMBIGUOUS.into(),
            Ok(None) => {}
        }
        if let Some(id) = crate::installed_apps::canonical_name(name) {
            return id.into();
        }
        match name {
            "блокнот" => "notepad".into(),
            "калькулятор" => "calculator".into(),
            other => {
                let lower = other.to_lowercase();
                let hyphenated = lower.replace(' ', "-");
                if self.catalog.contains(&hyphenated) {
                    return hyphenated;
                }
                let underscore = lower.replace(' ', "_");
                if self.catalog.contains(&underscore) {
                    return underscore;
                }
                lower
            }
        }
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn start_discovery(&mut self) {
        if self.discovery.is_none() {
            self.discovery = Some(tokio::task::spawn_blocking(crate::app_discovery::scan));
        }
    }

    pub async fn poll_discovery(&mut self, library: &Library) -> Option<io::Result<Discovery>> {
        if !self.discovery.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        let result = self
            .discovery
            .take()
            .expect("finished discovery")
            .await
            .map_err(io::Error::other)
            .and_then(|result| result);
        Some(result.and_then(|index| self.apply_discovery(index, library)))
    }

    fn apply_discovery(&mut self, index: Index, library: &Library) -> io::Result<Discovery> {
        let mut catalog = self.base.clone();
        index.include(&mut catalog)?;
        let merged = with_aliases(&catalog, library)?;
        store_index(&self.root, &index)?;
        let result = Discovery {
            count: index.entries.len(),
            partial: index.partial,
            catalog: merged,
        };
        self.catalog = catalog;
        self.discovered = index;
        Ok(result)
    }

    pub fn merged(&self, library: &Library) -> io::Result<Catalog> {
        with_aliases(&self.catalog, library)
    }
}

fn store_index(root: &Path, index: &Index) -> io::Result<()> {
    crate::profile::write(&root.join(CACHE), index)
}

fn load_index(root: &Path) -> Index {
    crate::profile::read::<Index>(&root.join(CACHE))
        .ok()
        .filter(|index| index.entries.len() <= 10000)
        .unwrap_or_default()
}

/// Headless scan uses the same cache owner and unchanged on-disk format.
pub(crate) fn scan_and_cache(root: &Path) -> io::Result<Index> {
    let index = crate::app_discovery::scan()?;
    store_index(root, &index)?;
    Ok(index)
}

fn with_aliases(base: &Catalog, library: &Library) -> io::Result<Catalog> {
    let mut catalog = base.clone();
    let mut apps = std::collections::BTreeMap::new();
    for entry in &library.entries {
        if entry.kind == crate::custom_commands::Kind::Alias
            && Path::new(entry.content.trim()).is_absolute()
        {
            let executable = PathBuf::from(entry.content.trim());
            let id = crate::custom_commands::alias_id(&executable);
            apps.insert(
                id.clone(),
                Application {
                    id,
                    executable,
                    args: Vec::new(),
                    working_directory: None,
                },
            );
        }
    }
    catalog
        .include(apps.into_values().collect())
        .map_err(io::Error::other)?;
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app_discovery::Entry,
        custom_commands::{Entry as Alias, Kind},
        test_profile::TestProfile,
    };

    fn index(id: &str) -> Index {
        Index {
            entries: vec![Entry {
                app: Application {
                    id: id.into(),
                    executable: std::env::current_exe().unwrap(),
                    args: vec!["--catalog-test".into()],
                    working_directory: None,
                },
                names: vec!["Chromium Portable".into()],
                source: "fixture.lnk".into(),
            }],
            partial: false,
        }
    }

    fn aliases() -> Library {
        Library {
            entries: vec![Alias {
                title: "Мой браузер".into(),
                phrases: "Chrome; мой браузер".into(),
                kind: Kind::Alias,
                content: std::env::current_exe().unwrap().to_string_lossy().into(),
            }],
        }
    }

    #[test]
    fn refresh_and_reopen_preserve_alias_precedence_and_profile_files() {
        let root = TestProfile::new();
        let library = aliases();
        crate::profile::write(&root.path().join("custom-commands.json"), &library).unwrap();
        let settings = b"{\"wake_enabled\":false,\"performance_mode\":\"eco\"}";
        std::fs::write(root.path().join("settings.json"), settings).unwrap();
        let alias_bytes = std::fs::read(root.path().join("custom-commands.json")).unwrap();
        let mut service = Service::open(root.path()).unwrap();
        let expected = custom_commands::alias_id(&std::env::current_exe().unwrap());
        let refresh = service
            .apply_discovery(index("discovered-qa"), &library)
            .unwrap();
        assert!(refresh.catalog.contains(&expected));
        assert_eq!(service.app_id("Chrome", &library), expected);
        assert_eq!(
            service.app_id("Chromium Portable", &library),
            "discovered-qa"
        );
        assert!(service
            .whisper_app_prompt("Открой Chromium Portable", &library)
            .contains("chromium portable"));
        drop(service);
        let reopened = Service::open(root.path()).unwrap();
        assert_eq!(reopened.app_id("мой браузер", &library), expected);
        assert_eq!(
            reopened.app_id("Chromium Portable", &library),
            "discovered-qa"
        );
        assert_eq!(
            std::fs::read(root.path().join("settings.json")).unwrap(),
            settings
        );
        assert_eq!(
            std::fs::read(root.path().join("custom-commands.json")).unwrap(),
            alias_bytes
        );
    }

    #[test]
    fn invalid_refresh_keeps_last_catalog_and_cache() {
        let root = TestProfile::new();
        let mut service = Service::open(root.path()).unwrap();
        let library = Library::default();
        service
            .apply_discovery(index("discovered-qa"), &library)
            .unwrap();
        let before = std::fs::read(root.path().join(CACHE)).unwrap();
        assert!(service
            .apply_discovery(index("INVALID ID"), &library)
            .is_err());
        assert_eq!(
            service.app_id("Chromium Portable", &library),
            "discovered-qa"
        );
        assert_eq!(std::fs::read(root.path().join(CACHE)).unwrap(), before);
    }

    #[test]
    fn failed_cache_write_does_not_commit_new_catalog() {
        let root = TestProfile::new();
        let mut service = Service::open(root.path()).unwrap();
        let library = Library::default();
        service
            .apply_discovery(index("discovered-old"), &library)
            .unwrap();
        let blocked = root.path().join("file-not-directory");
        std::fs::write(&blocked, b"blocked").unwrap();
        service.root = blocked;
        assert!(service
            .apply_discovery(index("discovered-new"), &library)
            .is_err());
        assert_eq!(
            service.app_id("Chromium Portable", &library),
            "discovered-old"
        );
    }

    #[test]
    fn ambiguous_discovered_name_requires_resolution_but_explicit_alias_wins() {
        let root = TestProfile::new();
        let mut service = Service::open(root.path()).unwrap();
        let mut ambiguous = index("discovered-one");
        ambiguous.entries.extend(index("discovered-two").entries);
        let library = Library::default();
        service.apply_discovery(ambiguous, &library).unwrap();
        assert_eq!(
            service.app_id("Chromium Portable", &library),
            crate::app_discovery::AMBIGUOUS
        );
        let mut library = aliases();
        library.entries[0].phrases = "Chromium Portable".into();
        assert_eq!(
            service.app_id("Chromium Portable", &library),
            library.entries[0].target().unwrap()
        );
        // Removing the alias restores ambiguity, rather than keeping a stale mapping.
        library.entries.clear();
        assert_eq!(
            service.app_id("Chromium Portable", &library),
            crate::app_discovery::AMBIGUOUS
        );
    }

    #[test]
    fn corrupted_cache_is_ignored_without_overwriting_it_on_open() {
        let root = TestProfile::new();
        let path = root.path().join(CACHE);
        std::fs::write(&path, b"invalid cached json").unwrap();
        let service = Service::open(root.path()).unwrap();
        assert!(service.discovered.entries.is_empty());
        assert!(service.catalog.contains("notepad"));
        assert_eq!(std::fs::read(path).unwrap(), b"invalid cached json");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_is_single_flight_and_uses_latest_aliases() {
        let root = TestProfile::new();
        let mut service = Service::open(root.path()).unwrap();
        service.discovery = Some(tokio::spawn(async { Ok(index("discovered-qa")) }));
        service.start_discovery(); // Must not replace the pending job with a real scan.
        tokio::task::yield_now().await;
        let library = aliases();
        let result = service.poll_discovery(&library).await.unwrap().unwrap();
        assert_eq!(result.count, 1);
        assert!(result
            .catalog
            .contains(&library.entries[0].target().unwrap()));
        assert!(service.poll_discovery(&library).await.is_none());
    }

    #[test]
    fn actions_save_and_reopen_keep_existing_custom_command_format() {
        let root = TestProfile::new();
        let library = aliases();
        let mut actions = crate::actions::Actions::open(root.path()).unwrap();
        actions
            .save_custom(library.clone(), &library.entries)
            .unwrap();
        drop(actions);
        let actions = crate::actions::Actions::open(root.path()).unwrap();
        assert_eq!(
            actions.custom.entries[0].content,
            library.entries[0].content
        );
        assert!(actions
            .whisper_app_prompt("открой Chrome")
            .contains("chrome"));
        assert_eq!(
            actions.system_alias("мой браузер"),
            std::env::current_exe()
                .unwrap()
                .file_stem()
                .map(|s| s.to_string_lossy().into())
        );
    }

    #[test]
    #[ignore = "reads Windows registry and installed application shortcuts"]
    fn responsibility_windows_scan_and_cached_reopen() {
        let root = TestProfile::new();
        let index = scan_and_cache(root.path()).unwrap();
        assert!(!index.entries.is_empty(), "Expected installed Windows apps");
        let service = Service::open(root.path()).unwrap();
        let library = aliases();
        assert_eq!(service.discovered.entries.len(), index.entries.len());
        for entry in &index.entries {
            assert!(service.catalog.contains(&entry.app.id));
        }
        assert_eq!(
            service.app_id("Chrome", &library),
            library.entries[0].target().unwrap()
        );
        println!(
            "Windows scan/cache reopened: {} entries, partial={}",
            index.entries.len(),
            index.partial
        );
    }
}

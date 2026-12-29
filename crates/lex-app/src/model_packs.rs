//! Verified local packages in profile-owned slots. Existing runtime assets take precedence.
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
};
use windows::{
    core::PCWSTR,
    Win32::{
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
    },
};

const GIB: u64 = 1024 * 1024 * 1024;
const OWNER: &str = ".lex-managed";
const REMOVE: &str = ".remove-on-restart";
const ARCHIVE_REVISION: &str = ".lexpack-revision.json";
const LEGACY_REVISION: u32 = 1;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Pack {
    Intelligence,
    Speech,
    Vision,
}

impl Pack {
    pub const ALL: [Self; 3] = [Self::Intelligence, Self::Speech, Self::Vision];

    fn id(self) -> &'static str {
        match self {
            Self::Intelligence => "intelligence",
            Self::Speech => "speech",
            Self::Vision => "vision",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Intelligence => "Локальный ИИ",
            Self::Speech => "Речь",
            Self::Vision => "Зрение",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Intelligence => "Qwen3.5-4B Q4_K_M · локальный диалог · Apache-2.0",
            Self::Speech => {
                "Whisper Small Q5 и Parakeet INT8 · распознавание речи · MIT / CC-BY-4.0"
            }
            Self::Vision => "Qwen3-VL 2B Q4_K_M и Tesseract · анализ окна и OCR · Apache-2.0",
        }
    }

    fn existing(self, root: &Path) -> bool {
        let paths: &[_] = match self {
            Self::Intelligence => &["models/llm/Qwen3.5-4B-Q4_K_M.gguf"],
            Self::Speech => &[
                "models/whisper-native/small-q5.bin",
                "models/parakeet-native/encoder.int8.onnx",
            ],
            Self::Vision => &[
                "models/vision/Qwen3-VL-2B-Instruct-Q4_K_M.gguf",
                "models/ocr/rus.traineddata",
            ],
        };
        paths.iter().any(|path| root.join(path).is_file())
    }

    pub fn catalog_revision(self) -> u32 {
        catalog()[self.id()].latest().0
    }

    pub fn bytes(self) -> u64 {
        catalog()[self.id()]
            .latest()
            .1
            .iter()
            .map(|file| file.bytes)
            .sum()
    }

    pub fn recommended_ram(self) -> u64 {
        match self {
            Self::Speech => 4 * GIB,
            _ => 8 * GIB,
        }
    }
}

#[derive(Deserialize)]
struct Asset {
    path: String,
    bytes: u64,
    sha256: String,
}

type Catalog = HashMap<String, Releases>;

#[derive(Deserialize)]
#[serde(try_from = "CatalogReleases")]
enum Releases {
    Legacy(Vec<Asset>),
    Versioned(BTreeMap<u32, Vec<Asset>>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CatalogReleases {
    Legacy(Vec<Asset>),
    Versioned(BTreeMap<String, Vec<Asset>>),
}

impl TryFrom<CatalogReleases> for Releases {
    type Error = String;

    fn try_from(source: CatalogReleases) -> Result<Self, Self::Error> {
        let source = match source {
            CatalogReleases::Legacy(files) => return Ok(Self::Legacy(files)),
            CatalogReleases::Versioned(source) => source,
        };
        let mut releases = BTreeMap::new();
        for (key, files) in source {
            let revision = key
                .parse::<u32>()
                .map_err(|_| format!("invalid package revision {key}"))?;
            if revision == 0 || revision.to_string() != key {
                return Err(format!("invalid package revision {key}"));
            }
            releases.insert(revision, files);
        }
        if !releases.contains_key(&LEGACY_REVISION) {
            return Err("legacy package revision is missing".into());
        }
        Ok(Self::Versioned(releases))
    }
}

impl Releases {
    fn files(&self, revision: u32) -> Option<&[Asset]> {
        match self {
            Self::Legacy(files) if revision == LEGACY_REVISION => Some(files),
            Self::Legacy(_) => None,
            Self::Versioned(releases) => releases.get(&revision).map(Vec::as_slice),
        }
    }

    fn latest(&self) -> (u32, &[Asset]) {
        match self {
            Self::Legacy(files) => (LEGACY_REVISION, files),
            Self::Versioned(releases) => {
                let (revision, files) = releases
                    .last_key_value()
                    .expect("bundled package revisions");
                (*revision, files)
            }
        }
    }
}

fn catalog() -> &'static Arc<Catalog> {
    static CATALOG: OnceLock<Arc<Catalog>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        Arc::new(
            serde_json::from_str(include_str!("../assets/model-packs.json"))
                .expect("bundled model catalog"),
        )
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    pack: String,
    revision: u32,
}

impl Revision {
    fn new(pack: Pack, revision: u32) -> Self {
        Self {
            pack: pack.id().to_owned(),
            revision,
        }
    }

    fn for_pack(&self, pack: Pack) -> Option<u32> {
        (self.pack == pack.id() && self.revision >= LEGACY_REVISION).then_some(self.revision)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Missing,
    External,
    Installed,
    PendingRemoval,
    Incomplete,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Slot {
    #[default]
    Original,
    First,
    Second,
}

impl Slot {
    const ALL: [Self; 3] = [Self::Original, Self::First, Self::Second];
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    current: Slot,
    previous: Option<Slot>,
}

#[derive(Clone)]
pub(crate) struct Store {
    profile: PathBuf,
    existing: PathBuf,
    active: [Option<Slot>; 3],
    operation: Arc<Mutex<()>>,
    startup_ready: Arc<AtomicBool>,
    catalog: Arc<Catalog>,
}

impl Store {
    pub fn new(profile: &Path, existing: &Path) -> Self {
        Self::with_catalog(profile, existing, Arc::clone(catalog()))
    }

    fn with_catalog(profile: &Path, existing: &Path, catalog: Arc<Catalog>) -> Self {
        let mut store = Self {
            profile: profile.to_owned(),
            existing: existing.to_owned(),
            active: [None; 3],
            operation: Arc::default(),
            startup_ready: Arc::new(AtomicBool::new(true)),
            catalog,
        };
        store.active = Pack::ALL.map(|pack| store.selected_slot(pack));
        store
    }
    fn base(&self) -> PathBuf {
        self.profile.join("model-packs")
    }
    fn directory(&self, pack: Pack, slot: Slot) -> PathBuf {
        self.base().join(match slot {
            Slot::Original => pack.id().to_owned(),
            Slot::First => format!(".{}-first", pack.id()),
            Slot::Second => format!(".{}-second", pack.id()),
        })
    }
    fn selector(&self, pack: Pack) -> PathBuf {
        self.base().join(format!(".{}-selection.json", pack.id()))
    }
    fn begin_operation(&self) -> io::Result<MutexGuard<'_, ()>> {
        self.operation
            .lock()
            .map_err(|_| io::Error::other("Операция с пакетом прервана. Перезапустите Lex."))
    }

    fn begin_change(&self) -> io::Result<MutexGuard<'_, ()>> {
        let operation = self.begin_operation()?;
        if !self.operations_ready() {
            return Err(io::Error::other(
                "Lex проверяет пакеты при запуске. Повторите действие.",
            ));
        }
        Ok(operation)
    }

    pub fn suspend_for_startup(&self) {
        self.startup_ready.store(false, Ordering::Release);
    }

    pub fn resume_after_startup(&self) {
        self.startup_ready.store(true, Ordering::Release);
    }

    pub fn operations_ready(&self) -> bool {
        self.startup_ready.load(Ordering::Acquire)
    }
    fn selection(&self, pack: Pack) -> io::Result<Selection> {
        let selector = self.selector(pack);
        match fs::symlink_metadata(&selector) {
            Ok(info) if info.is_file() && !reparse(&info) => {
                let selection: Selection = crate::profile::read(&selector)?;
                if selection.previous == Some(selection.current) {
                    return Err(io::Error::other("Некорректный указатель пакета."));
                }
                Ok(selection)
            }
            Ok(_) => Err(io::Error::other("Указатель пакета недоступен.")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Selection::default()),
            Err(error) => Err(error),
        }
    }
    fn scratch(&self, pack: Pack) -> PathBuf {
        self.base().join(format!(".{}-staging", pack.id()))
    }
    fn discarded(&self, pack: Pack) -> PathBuf {
        self.base().join(format!(".{}-removed", pack.id()))
    }

    pub fn status(&self, pack: Pack) -> Status {
        if pack.existing(&self.existing) {
            return Status::External;
        }
        let Ok(selection) = self.selection(pack) else {
            return Status::Incomplete;
        };
        self.status_for(pack, &selection)
    }

    #[cfg(test)]
    pub fn root(&self, pack: Pack) -> Option<PathBuf> {
        self.selected_slot(pack)
            .map(|slot| self.directory(pack, slot))
    }

    pub fn active_root(&self, pack: Pack) -> Option<PathBuf> {
        self.active[pack as usize]
            .map(|slot| self.directory(pack, slot))
            .filter(|path| self.installed_contents(path, pack))
    }

    pub fn installed_revision(&self, pack: Pack) -> Option<u32> {
        let selection = self.selection(pack).ok()?;
        (self.status(pack) == Status::Installed)
            .then(|| installed_revision(&self.directory(pack, selection.current), pack))
            .flatten()
    }

    pub fn rollback_revision(&self, pack: Pack) -> Option<u32> {
        let previous = self.selection(pack).ok()?.previous?;
        let path = self.directory(pack, previous);
        self.ready(&path, pack)
            .then(|| installed_revision(&path, pack))
            .flatten()
    }

    pub fn removable(&self, pack: Pack) -> bool {
        !pack.existing(&self.existing)
            && self.startup_ready.load(Ordering::Acquire)
            && ordinary_dir(&self.base())
            && self
                .selection(pack)
                .is_ok_and(|selection| owned(&self.directory(pack, selection.current), pack))
    }

    fn status_for(&self, pack: Pack, selection: &Selection) -> Status {
        let path = self.directory(pack, selection.current);
        if missing(&path) && selection.previous.is_none() {
            return Status::Missing;
        }
        if !ordinary_dir(&self.base()) || !owned(&path, pack) {
            return Status::Incomplete;
        }
        if marked(&path, REMOVE, pack) {
            return Status::PendingRemoval;
        }
        if self.ready(&path, pack) {
            Status::Installed
        } else {
            Status::Incomplete
        }
    }

    fn selected_slot(&self, pack: Pack) -> Option<Slot> {
        if pack.existing(&self.existing) || !ordinary_dir(&self.base()) {
            return None;
        }
        let selection = self.selection(pack).ok()?;
        match self.status_for(pack, &selection) {
            Status::Installed => Some(selection.current),
            Status::Incomplete => selection.previous.filter(|slot| {
                self.verify_contents(&self.directory(pack, *slot), pack)
                    .is_ok()
            }),
            _ => None,
        }
    }

    pub fn disk_free(&self) -> io::Result<u64> {
        self.disk_space().map(|(free, _)| free)
    }

    pub fn disk_space(&self) -> io::Result<(u64, u64)> {
        let root = self
            .profile
            .ancestors()
            .find(|path| path.is_dir())
            .ok_or_else(|| io::Error::other("Профиль недоступен."))?;
        let root: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        let mut bytes = 0;
        let mut total = 0;
        unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(root.as_ptr()),
                Some(&mut bytes),
                Some(&mut total),
                None,
            )
        }
        .map_err(io::Error::other)?;
        Ok((bytes, total))
    }

    pub fn recover(&self) {
        let Ok(_operation) = self.begin_operation() else {
            return;
        };
        if !ordinary_dir(&self.base()) {
            return;
        }
        for pack in Pack::ALL {
            let scratch = self.scratch(pack);
            if owned(&scratch, pack) {
                let _ = fs::remove_dir_all(&scratch);
            } else if ordinary_dir(&scratch) {
                let _ = fs::remove_dir(&scratch);
            }
            let Ok(mut selection) = self.selection(pack) else {
                continue;
            };
            let current = self.directory(pack, selection.current);
            let discarded = self.discarded(pack);
            if owned(&discarded, pack) {
                if missing(&current) && marked(&discarded, REMOVE, pack) {
                    if self.clear_selector(pack).is_ok() {
                        let _ = fs::remove_dir_all(&discarded);
                    }
                    continue;
                }
                let _ = fs::remove_dir_all(&discarded);
            }
            if owned(&current, pack) && marked(&current, REMOVE, pack) {
                let _ = self.remove_owned(pack, &selection);
                continue;
            }
            if self.status_for(pack, &selection) == Status::Incomplete {
                if let Some(previous) = selection
                    .previous
                    .filter(|slot| Some(*slot) == self.active[pack as usize])
                {
                    selection.current = previous;
                    selection.previous = None;
                    if crate::profile::write(&self.selector(pack), &selection).is_err() {
                        continue;
                    }
                }
            }
            self.clean_unselected(pack, &selection);
        }
    }

    pub fn install(
        &self,
        pack: Pack,
        source: &Path,
        cancel: &AtomicBool,
        progress: impl Fn(u64),
    ) -> io::Result<()> {
        let _operation = self.begin_change()?;
        if self.status(pack) != Status::Missing {
            return Err(io::Error::other("Пакет уже установлен или папка занята."));
        }
        let selection = self.selection(pack)?;
        let path = self.directory(pack, selection.current);
        self.stage(pack, source, cancel, progress, None, |scratch| {
            fs::rename(scratch, path)
        })
    }

    pub fn updatable(&self, pack: Pack) -> bool {
        self.startup_ready.load(Ordering::Acquire)
            && self.status(pack) == Status::Installed
            && !self.pending_activation(pack)
    }

    pub fn can_rollback(&self, pack: Pack) -> bool {
        self.startup_ready.load(Ordering::Acquire)
            && self.status(pack) == Status::Installed
            && self.selection(pack).is_ok_and(|selection| {
                selection
                    .previous
                    .is_some_and(|slot| self.ready(&self.directory(pack, slot), pack))
            })
    }

    pub fn update(
        &self,
        pack: Pack,
        source: &Path,
        cancel: &AtomicBool,
        progress: impl Fn(u64),
    ) -> io::Result<()> {
        let _operation = self.begin_change()?;
        if !self.updatable(pack) {
            return Err(io::Error::other(
                "Для обновления нужен активный пакет из профиля Lex.",
            ));
        }
        let selection = self.selection(pack)?;
        self.clean_unselected(pack, &selection);
        let next = Slot::ALL
            .into_iter()
            .find(|slot| {
                *slot != selection.current
                    && Some(*slot) != selection.previous
                    && missing(&self.directory(pack, *slot))
            })
            .ok_or_else(|| io::Error::other("Папка для следующего пакета занята."))?;
        let path = self.directory(pack, next);
        let updated = Selection {
            current: next,
            previous: Some(selection.current),
        };
        let revision = installed_revision(&self.directory(pack, selection.current), pack);
        self.stage(pack, source, cancel, progress, revision, |scratch| {
            fs::rename(scratch, &path)?;
            if let Err(error) = crate::profile::write(&self.selector(pack), &updated) {
                let _ = fs::remove_dir_all(&path);
                return Err(error);
            }
            self.clean_unselected(pack, &updated);
            Ok(())
        })
    }

    pub fn rollback(&self, pack: Pack) -> io::Result<()> {
        let _operation = self.begin_change()?;
        if !self.can_rollback(pack) {
            return Err(io::Error::other(
                "В профиле нет проверенной версии для отката.",
            ));
        }
        let selection = self.selection(pack)?;
        let previous = selection
            .previous
            .ok_or_else(|| io::Error::other("Нет предыдущей версии."))?;
        self.verify_contents(&self.directory(pack, previous), pack)?;
        crate::profile::write(
            &self.selector(pack),
            &Selection {
                current: previous,
                previous: Some(selection.current),
            },
        )
    }

    fn clean_unselected(&self, pack: Pack, selection: &Selection) {
        for slot in Slot::ALL {
            if slot != selection.current
                && Some(slot) != selection.previous
                && Some(slot) != self.active[pack as usize]
            {
                let path = self.directory(pack, slot);
                if self.revision_files(&path, pack).is_some() {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }

    fn stage(
        &self,
        pack: Pack,
        source: &Path,
        cancel: &AtomicBool,
        progress: impl Fn(u64),
        minimum_revision: Option<u32>,
        commit: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        cancelled(cancel)?;
        fs::create_dir_all(self.base())?;
        if !ordinary_dir(&self.base()) {
            return Err(io::Error::other("Папка пакетов недоступна."));
        }
        let mut zip = zip::ZipArchive::new(File::open(source)?).map_err(io::Error::other)?;
        let (revision, files) = self.archive_files(pack, &mut zip)?;
        if minimum_revision.is_some_and(|current| revision < current) {
            return Err(io::Error::other(
                "Для возврата к предыдущей ревизии используйте откат.",
            ));
        }
        let bytes: u64 = files.iter().map(|file| file.bytes).sum();
        if self.disk_free()? < bytes + 64 * 1024 * 1024 {
            return Err(io::Error::other(
                "Недостаточно свободного места для установки.",
            ));
        }
        let scratch = self.scratch(pack);
        fs::create_dir(&scratch)?;
        let result = (|| {
            let marker = scratch.join(OWNER);
            if revision == LEGACY_REVISION {
                fs::write(marker, pack.id())?;
            } else {
                crate::profile::write(&marker, &Revision::new(pack, revision))?;
            }
            let mut verified = 0;
            for asset in files {
                cancelled(cancel)?;
                let file = zip.by_name(&asset.path).map_err(io::Error::other)?;
                if file.is_dir() || file.size() != asset.bytes {
                    return Err(io::Error::other(format!("Неверный размер: {}", asset.path)));
                }
                let target = scratch.join(&asset.path);
                fs::create_dir_all(target.parent().expect("catalog path has a parent"))?;
                let output = File::create_new(target)?;
                let mut transfer = Transfer {
                    file: file.take(asset.bytes.saturating_add(1)),
                    output,
                    cancel,
                    limit: asset.bytes,
                    written: 0,
                    verified,
                    progress: &progress,
                };
                let digest = crate::updates::hash_reader(&mut transfer)?;
                if transfer.written != asset.bytes || digest != asset.sha256 {
                    return Err(io::Error::other(format!("Ошибка SHA-256: {}", asset.path)));
                }
                transfer.output.sync_all()?;
                verified += asset.bytes;
            }
            cancelled(cancel)?;
            commit(&scratch)
        })();
        if result.is_err() && !missing(&scratch) {
            fs::remove_dir_all(&scratch).map_err(|error| {
                io::Error::other(format!("Не удалось очистить временные файлы: {error}"))
            })?;
        }
        result
    }

    pub fn archive_payload_bytes(&self, pack: Pack, source: &Path) -> io::Result<u64> {
        let mut zip = zip::ZipArchive::new(File::open(source)?).map_err(io::Error::other)?;
        let (_, files) = self.archive_files(pack, &mut zip)?;
        Ok(files.iter().map(|file| file.bytes).sum())
    }

    fn archive_files<R: Read + io::Seek>(
        &self,
        pack: Pack,
        zip: &mut zip::ZipArchive<R>,
    ) -> io::Result<(u32, &[Asset])> {
        let (revision, has_header) = archive_revision(zip, pack)?;
        let files = self.catalog[pack.id()].files(revision).ok_or_else(|| {
            io::Error::other("Ревизия архива не входит в доверенный каталог Lex.")
        })?;
        if zip.len() != files.len() + usize::from(has_header) {
            return Err(io::Error::other(
                "Архив не соответствует выбранному пакету.",
            ));
        }
        Ok((revision, files))
    }

    pub fn pending_activation(&self, pack: Pack) -> bool {
        self.status(pack) == Status::Installed
            && self
                .selection(pack)
                .is_ok_and(|selection| Some(selection.current) != self.active[pack as usize])
    }

    pub fn remove(&self, pack: Pack) -> io::Result<bool> {
        let _operation = self.begin_change()?;
        if !self.removable(pack) {
            return Err(io::Error::other("Этот пакет не управляется Lex."));
        }
        let selection = self.selection(pack)?;
        let path = self.directory(pack, selection.current);
        if !marked(&path, REMOVE, pack) {
            crate::profile::write(&path.join(REMOVE), &pack.id())?;
        }
        if self.active[pack as usize].is_some() {
            return Ok(false);
        }
        self.remove_owned(pack, &selection)?;
        Ok(true)
    }

    fn remove_owned(&self, pack: Pack, selection: &Selection) -> io::Result<()> {
        for slot in Slot::ALL
            .into_iter()
            .filter(|slot| *slot != selection.current)
        {
            let path = self.directory(pack, slot);
            if owned(&path, pack) {
                fs::remove_dir_all(path)?;
            }
        }
        let removed = self.discarded(pack);
        fs::rename(self.directory(pack, selection.current), &removed)?;
        self.clear_selector(pack)?;
        fs::remove_dir_all(removed)
    }

    fn clear_selector(&self, pack: Pack) -> io::Result<()> {
        let selector = self.selector(pack);
        if !missing(&selector) {
            fs::remove_file(selector)?;
        }
        Ok(())
    }

    fn revision_files(&self, path: &Path, pack: Pack) -> Option<&[Asset]> {
        self.catalog[pack.id()].files(installed_revision(path, pack)?)
    }

    fn ready(&self, path: &Path, pack: Pack) -> bool {
        !marked(path, REMOVE, pack) && self.installed_contents(path, pack)
    }

    fn installed_contents(&self, path: &Path, pack: Pack) -> bool {
        self.revision_files(path, pack)
            .is_some_and(|files| files_present(path, files))
    }

    fn verify_contents(&self, path: &Path, pack: Pack) -> io::Result<()> {
        let files = self
            .revision_files(path, pack)
            .filter(|files| !marked(path, REMOVE, pack) && files_present(path, files))
            .ok_or_else(|| io::Error::other("Предыдущая версия пакета неполна."))?;
        for file in files {
            if crate::updates::hash_reader(File::open(path.join(&file.path))?)? != file.sha256 {
                return Err(io::Error::other(format!("Ошибка SHA-256: {}", file.path)));
            }
        }
        Ok(())
    }
}

fn ordinary_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|info| info.is_dir() && !reparse(&info))
}

fn reparse(info: &fs::Metadata) -> bool {
    info.file_attributes() & 0x400 != 0
}

fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn marked(path: &Path, name: &str, pack: Pack) -> bool {
    let marker = path.join(name);
    fs::symlink_metadata(&marker).is_ok_and(|info| info.is_file() && !reparse(&info))
        && fs::read_to_string(marker).is_ok_and(|value| {
            value == pack.id()
                || (name == REMOVE
                    && serde_json::from_str::<&str>(&value).is_ok_and(|value| value == pack.id()))
        })
}

fn owned(path: &Path, pack: Pack) -> bool {
    installed_revision(path, pack).is_some()
}

fn installed_revision(path: &Path, pack: Pack) -> Option<u32> {
    if !ordinary_dir(path) {
        return None;
    }
    let marker = path.join(OWNER);
    let info = fs::symlink_metadata(&marker).ok()?;
    if !info.is_file() || reparse(&info) || info.len() > 512 {
        return None;
    }
    let value = fs::read_to_string(marker).ok()?;
    if value == pack.id() {
        Some(LEGACY_REVISION)
    } else {
        serde_json::from_str::<Revision>(&value)
            .ok()?
            .for_pack(pack)
    }
}

fn files_present(path: &Path, files: &[Asset]) -> bool {
    files.iter().all(|file| {
        fs::symlink_metadata(path.join(&file.path))
            .is_ok_and(|info| info.is_file() && !reparse(&info) && info.len() == file.bytes)
    })
}

fn archive_revision<R: Read + io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    pack: Pack,
) -> io::Result<(u32, bool)> {
    let header = match zip.by_name(ARCHIVE_REVISION) {
        Ok(header) => header,
        Err(zip::result::ZipError::FileNotFound) => return Ok((LEGACY_REVISION, false)),
        Err(error) => return Err(io::Error::other(error)),
    };
    if header.is_dir() || header.size() > 512 {
        return Err(io::Error::other("Некорректное описание ревизии архива."));
    }
    let mut contents = Vec::new();
    header.take(513).read_to_end(&mut contents)?;
    if contents.len() > 512 {
        return Err(io::Error::other("Некорректное описание ревизии архива."));
    }
    let info: Revision = serde_json::from_slice(&contents).map_err(io::Error::other)?;
    info.for_pack(pack)
        .map(|revision| (revision, true))
        .ok_or_else(|| io::Error::other("Архив не соответствует выбранному пакету."))
}

fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "Установка отменена.",
        ));
    }
    Ok(())
}

struct Transfer<'a, R, F> {
    file: R,
    output: File,
    cancel: &'a AtomicBool,
    limit: u64,
    written: u64,
    verified: u64,
    progress: &'a F,
}

impl<R: Read, F: Fn(u64)> Read for Transfer<'_, R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        cancelled(self.cancel)?;
        let count = self.file.read(buffer)?;
        if self.written + count as u64 > self.limit {
            return Err(io::Error::other("Архив превышает размер каталога."));
        }
        self.output.write_all(&buffer[..count])?;
        self.written += count as u64;
        (self.progress)(self.verified + self.written);
        Ok(count)
    }
}

pub(crate) fn physical_ram() -> Option<u64> {
    let mut report = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut report) }
        .ok()
        .map(|()| report.ullTotalPhys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_legacy_slot_to_different_trusted_revision_and_rolls_back() -> io::Result<()> {
        const NAME: &str = "models/speech.bin";
        let profile = crate::test_profile::TestProfile::new();
        let external = crate::test_profile::TestProfile::new();
        let pack = Pack::Speech;
        let old = b"legacy bytes";
        let new = b"changed model weights for revision 2";
        let asset = |bytes: &[u8]| -> io::Result<serde_json::Value> {
            Ok(serde_json::json!({
                "path": NAME,
                "bytes": bytes.len(),
                "sha256": crate::updates::hash_reader(bytes)?,
            }))
        };
        let test_catalog = Arc::new(serde_json::from_str::<Catalog>(
            &serde_json::json!({
                "speech": {"1": [asset(old)?], "2": [asset(new)?]},
            })
            .to_string(),
        )?);
        let open = || Store::with_catalog(profile.path(), external.path(), test_catalog.clone());
        let archive = |name: &str, header: Option<Revision>, bytes: &[u8]| -> io::Result<PathBuf> {
            let path = external.path().join(name);
            let mut zip = zip::ZipWriter::new(File::create(&path)?);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            if let Some(header) = header {
                zip.start_file(ARCHIVE_REVISION, options)?;
                serde_json::to_writer(&mut zip, &header)?;
            }
            zip.start_file(NAME, options)?;
            zip.write_all(bytes)?;
            zip.finish()?;
            Ok(path)
        };
        let legacy = archive("legacy.lexpack", None, old)?;
        let latest = archive("latest.lexpack", Some(Revision::new(pack, 2)), new)?;
        let unknown = archive("unknown.lexpack", Some(Revision::new(pack, 3)), new)?;
        let mismatched = archive("mismatch.lexpack", Some(Revision::new(pack, 2)), old)?;
        let cancel = AtomicBool::new(false);
        let store = open();
        assert_eq!(
            store.archive_payload_bytes(pack, &legacy)?,
            old.len() as u64
        );
        assert_eq!(
            store.archive_payload_bytes(pack, &latest)?,
            new.len() as u64
        );
        assert!(store.archive_payload_bytes(pack, &unknown).is_err());
        store.install(pack, &legacy, &cancel, |_| {})?;
        let original = store.root(pack).unwrap();
        assert_eq!(fs::read_to_string(original.join(OWNER))?, pack.id());

        let live = open();
        assert_eq!(live.installed_revision(pack), Some(1));
        assert!(live.update(pack, &unknown, &cancel, |_| {}).is_err());
        assert!(live.update(pack, &mismatched, &cancel, |_| {}).is_err());
        assert!(missing(&live.scratch(pack)));
        live.update(pack, &latest, &cancel, |_| {})?;
        assert_eq!(live.active_root(pack).as_ref(), Some(&original));
        assert_eq!(live.installed_revision(pack), Some(2));
        assert_eq!(live.rollback_revision(pack), Some(1));

        let updated = open();
        let updated_path = updated.active_root(pack).unwrap();
        assert_ne!(updated_path, original);
        assert_eq!(fs::read(updated_path.join(NAME))?, new);
        assert!(updated.update(pack, &legacy, &cancel, |_| {}).is_err());
        updated.rollback(pack)?;
        assert_eq!(updated.rollback_revision(pack), Some(2));
        let restored = open();
        assert_eq!(restored.installed_revision(pack), Some(1));
        assert_eq!(restored.active_root(pack).as_ref(), Some(&original));
        assert_eq!(fs::read(original.join(NAME))?, old);
        Ok(())
    }

    #[test]
    fn catalog_contains_only_unique_safe_paths_and_known_digests() {
        for pack in Pack::ALL {
            let releases = &catalog()[pack.id()];
            let known: Vec<_> = match releases {
                Releases::Legacy(files) => vec![(LEGACY_REVISION, files)],
                Releases::Versioned(releases) => releases
                    .iter()
                    .map(|(revision, files)| (*revision, files))
                    .collect(),
            };
            assert!(releases.files(LEGACY_REVISION).is_some());
            for (revision, files) in known {
                assert!(revision >= LEGACY_REVISION && !files.is_empty());
                let mut paths = std::collections::HashSet::new();
                for file in files {
                    assert!(file.path.split('/').all(|part| !part.is_empty()
                        && part != "."
                        && part != ".."
                        && !part.contains(['\\', ':'])));
                    assert!(matches!(
                        file.path.split('/').next(),
                        Some("models" | "runtime" | "licenses")
                    ));
                    assert!(paths.insert(file.path.to_lowercase()), "{}", file.path);
                    assert_eq!(file.sha256.len(), 64);
                    assert!(file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
                    assert!(file.bytes > 0, "{}", file.path);
                }
            }
        }
    }

    #[test]
    fn manager_cannot_remove_existing_models_or_unowned_slots() -> io::Result<()> {
        let profile = crate::test_profile::TestProfile::new();
        let assets = crate::test_profile::TestProfile::new();
        let store = Store::new(profile.path(), assets.path());
        let models = assets.path().join("models/llm");
        fs::create_dir_all(&models)?;
        let weight = models.join("Qwen3.5-4B-Q4_K_M.gguf");
        fs::write(&weight, b"external")?;
        assert!(store.status(Pack::Intelligence) == Status::External);
        assert!(store.remove(Pack::Intelligence).is_err());
        assert_eq!(fs::read(weight)?, b"external");
        let slot = store.directory(Pack::Speech, Slot::Original);
        fs::create_dir_all(&slot)?;
        fs::write(slot.join("user.txt"), b"preserve")?;
        assert!(store.status(Pack::Speech) == Status::Incomplete);
        assert!(store.remove(Pack::Speech).is_err());
        assert_eq!(fs::read(slot.join("user.txt"))?, b"preserve");
        Ok(())
    }

    #[test]
    fn recovery_cleans_only_owned_orphans_and_completes_a_tombstoned_removal() -> io::Result<()> {
        let profile = crate::test_profile::TestProfile::new();
        let assets = crate::test_profile::TestProfile::new();
        let store = Store::new(profile.path(), assets.path());
        let pack = Pack::Speech;
        let orphan = store.directory(pack, Slot::First);
        fs::create_dir_all(&orphan)?;
        fs::write(orphan.join(OWNER), pack.id())?;
        let unowned = store.directory(pack, Slot::Second);
        fs::create_dir(&unowned)?;
        fs::write(unowned.join("personal"), "keep")?;
        store.recover();
        assert!(missing(&orphan));
        assert_eq!(fs::read_to_string(unowned.join("personal"))?, "keep");

        let discarded = store.discarded(pack);
        fs::create_dir(&discarded)?;
        fs::write(discarded.join(OWNER), pack.id())?;
        fs::write(discarded.join(REMOVE), pack.id())?;
        crate::profile::write(
            &store.selector(pack),
            &Selection {
                current: Slot::First,
                previous: Some(Slot::Original),
            },
        )?;
        store.recover();
        assert!(missing(&discarded) && missing(&store.selector(pack)));
        assert!(store.status(pack) == Status::Missing);
        assert_eq!(fs::read_to_string(unowned.join("personal"))?, "keep");
        Ok(())
    }

    #[test]
    #[ignore = "requires the isolated exported Windows .lexpack archives"]
    fn windows_model_packs_install_cancel_remove() -> io::Result<()> {
        let archives =
            PathBuf::from(std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("isolated archives"));
        let profile = crate::test_profile::TestProfile::new();
        let external = crate::test_profile::TestProfile::new();
        let store = Store::new(profile.path(), external.path());
        for (name, value) in [
            ("settings.json", r#"{"tts_enabled":true}"#),
            ("conversations.json", r#"{"active":null,"chats":[]}"#),
        ] {
            fs::write(profile.path().join(name), value)?;
        }
        let pack = Pack::Speech;
        let archive = archives.join("LEX-speech.lexpack");
        let cancel = AtomicBool::default();
        let failure = store
            .install(pack, &archive, &cancel, |progress| {
                if progress >= 2 * 1024 * 1024 {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::ConnectionAborted);
        assert!(store.status(pack) == Status::Missing && !store.scratch(pack).exists());
        cancel.store(false, Ordering::Relaxed);
        assert!(store
            .install(Pack::Vision, &archive, &cancel, |_| {})
            .is_err());
        store.install(pack, &archive, &cancel, |_| {})?;
        let root = store.root(pack).expect("verified package root");
        assert!(lex_audio::asr::Engine::Whisper.available(&root, &root.join("runtime")));
        assert!(lex_audio::asr::Engine::Parakeet.available(&root, &root.join("runtime")));
        let restarted = Store::new(profile.path(), external.path());
        assert!(!restarted.remove(pack)?);
        assert!(restarted.status(pack) == Status::PendingRemoval);
        assert!(root.exists());
        Store::new(profile.path(), external.path()).recover();
        assert!(!root.exists() && !restarted.discarded(pack).exists());
        assert_eq!(
            fs::read_to_string(profile.path().join("settings.json"))?,
            r#"{"tts_enabled":true}"#
        );
        assert_eq!(
            fs::read_to_string(profile.path().join("conversations.json"))?,
            r#"{"active":null,"chats":[]}"#
        );
        println!("MODEL_PACKS verified install, cancellation, wrong pack, restart removal, profile preservation");
        Ok(())
    }

    #[test]
    #[ignore = "requires the isolated exported Windows Speech .lexpack"]
    fn windows_model_packs_update_rollback_recovery() -> io::Result<()> {
        let archives =
            PathBuf::from(std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("isolated archives"));
        let profile = crate::test_profile::TestProfile::new();
        let external = crate::test_profile::TestProfile::new();
        let store = || Store::new(profile.path(), external.path());
        let pack = Pack::Speech;
        let archive = archives.join("LEX-speech.lexpack");
        let cancel = AtomicBool::default();
        let first = store();
        first.install(pack, &archive, &cancel, |_| {})?;
        let original = first.root(pack).expect("original package");
        assert!(first.pending_activation(pack) && !first.updatable(pack));
        let original_probe = original.join(".test-original");
        fs::write(&original_probe, "legacy slot")?;

        let live = store();
        assert!(live.updatable(pack));
        live.suspend_for_startup();
        assert!(!live.updatable(pack) && !live.removable(pack));
        assert!(live.remove(pack).is_err());
        assert_eq!(live.active_root(pack).as_ref(), Some(&original));
        live.resume_after_startup();
        let cancelled = live
            .update(pack, &archive, &cancel, |progress| {
                if progress >= 2 * 1024 * 1024 {
                    cancel.store(true, Ordering::Relaxed);
                }
            })
            .unwrap_err();
        assert_eq!(cancelled.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(live.root(pack).as_ref(), Some(&original));
        assert!(!live.can_rollback(pack) && missing(&live.scratch(pack)));
        cancel.store(false, Ordering::Relaxed);

        live.update(pack, &archive, &cancel, |_| {})?;
        let next = live.root(pack).expect("verified update selected");
        assert_ne!(original, next);
        assert!(live.pending_activation(pack) && !live.updatable(pack));
        assert_eq!(live.active_root(pack).as_ref(), Some(&original));
        assert!(live.can_rollback(pack));
        assert_eq!(fs::read_to_string(&original_probe)?, "legacy slot");
        let updated = store();
        updated.recover();
        assert_eq!(updated.root(pack).as_ref(), Some(&next));
        assert!(!updated.pending_activation(pack));
        let small_file = catalog()[pack.id()]
            .files(LEGACY_REVISION)
            .unwrap()
            .iter()
            .find(|file| file.bytes < 64 * 1024)
            .unwrap();
        let previous_file = original.join(&small_file.path);
        let original_bytes = fs::read(&previous_file)?;
        let mut tampered_bytes = original_bytes.clone();
        tampered_bytes[0] ^= 1;
        fs::write(&previous_file, tampered_bytes)?;
        assert!(updated.can_rollback(pack));
        assert!(updated.rollback(pack).is_err());
        assert_eq!(updated.root(pack).as_ref(), Some(&next));
        fs::write(previous_file, original_bytes)?;
        updated.rollback(pack)?;
        assert!(updated.pending_activation(pack));
        assert_eq!(updated.root(pack).as_ref(), Some(&original));
        assert_eq!(updated.active_root(pack).as_ref(), Some(&next));

        let rolled_back = store();
        rolled_back.recover();
        assert!(!rolled_back.pending_activation(pack));
        assert_eq!(rolled_back.root(pack).as_ref(), Some(&original));
        rolled_back.update(pack, &archive, &cancel, |_| {})?;
        let newest = rolled_back
            .root(pack)
            .expect("second verified update selected");
        assert_ne!(newest, original);
        assert_ne!(newest, next);
        assert!(missing(&next));
        assert_eq!(fs::read_to_string(&original_probe)?, "legacy slot");

        fs::remove_file(newest.join(&small_file.path))?;
        let recovered = store();
        recovered.recover();
        assert_eq!(recovered.root(pack).as_ref(), Some(&original));
        assert_eq!(recovered.active_root(pack).as_ref(), Some(&original));
        assert!(!recovered.pending_activation(pack) && !recovered.can_rollback(pack));
        assert!(missing(&newest));
        assert!(!recovered.remove(pack)?);
        assert_eq!(recovered.active_root(pack).as_ref(), Some(&original));
        store().recover();
        assert!(missing(&original) && missing(&recovered.selector(pack)));
        println!("MODEL_PACKS cancelled update, two atomic selector commits, rollback, snapshot retention, fallback and removal");
        Ok(())
    }
}

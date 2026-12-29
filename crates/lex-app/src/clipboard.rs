use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use windows::{
    core::w,
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::*,
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        },
    },
};

const TEXT: u32 = 13;
const MAX_READ: usize = 12_000;
const MAX_RECORD: usize = 4_000;
const MAX_ENTRIES: usize = 20;

#[derive(Clone, Debug)]
pub(crate) enum Action {
    Read,
    Paste,
    Clear,
    History,
    ClearHistory,
    Store,
    PasteEntry(usize),
    CopyEntry(String),
    Enable(bool),
    Import,
}

pub(crate) fn parse(text: &str) -> Option<io::Result<Action>> {
    use Action::*;
    let value = crate::custom_commands::key(text);
    let value = value.strip_suffix(" пожалуйста").unwrap_or(&value);
    let value = value.strip_prefix("пожалуйста ").unwrap_or(value);
    let value = value.strip_suffix(" обмена").unwrap_or(value);
    Some(Ok(match value {
        "прочитай буфер"
        | "покажи буфер"
        | "что в буфере"
        | "что в буфере сейчас"
        | "read clipboard" => Read,
        "вставь"
        | "вставь буфер"
        | "вставь из буфера"
        | "вставь содержимое буфера"
        | "paste clipboard" => Paste,
        "очисти буфер" | "clear clipboard" => Clear,
        "сохрани буфер" | "сохрани в историю буфера" => Store,
        "покажи историю буфера" | "открой историю буфера" | "история буфера" => {
            History
        }
        "очисти историю буфера" => ClearHistory,
        "включи историю буфера" => Enable(true),
        "выключи историю буфера" | "отключи историю буфера" => {
            Enable(false)
        }
        _ => {
            let number = [
                "вставь из истории буфера ",
                "вставь из истории ",
                "вставь запись ",
            ]
            .into_iter()
            .find_map(|prefix| value.strip_prefix(prefix))?;
            match crate::system_intents::number(number.strip_prefix("номер ").unwrap_or(number))
            {
                Some(n) if (1..=MAX_ENTRIES as u16).contains(&n) => PasteEntry(usize::from(n)),
                _ => return Some(Err(io::Error::other("Укажите номер записи от 1 до 20."))),
            }
        }
    }))
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct History {
    automatic: bool,
    entries: Vec<String>,
}

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub automatic: bool,
    pub entries: Vec<String>,
    pub preview: String,
    pub status: String,
    pub revision: u64,
}

#[derive(Clone)]
pub(crate) struct Service(Arc<Mutex<State>>);

struct State {
    history: History,
    load_error: Option<String>,
    sequence: u32,
    path: PathBuf,
    snapshot: Snapshot,
}

impl Service {
    pub fn open(profile: &Path) -> Self {
        let path = profile.join("clipboard-history.json");
        let open = || -> io::Result<History> {
            let encrypted = crate::profile::read::<String>(&path)?;
            if encrypted.is_empty() {
                return Ok(History::default());
            }
            let bytes = STANDARD.decode(encrypted).map_err(io::Error::other)?;
            let mut history: History = serde_json::from_slice(&crate::hub::crypt(&bytes, false)?)
                .map_err(io::Error::other)?;
            history.entries.retain(|text| eligible(text));
            history.entries.truncate(MAX_ENTRIES);
            Ok(history)
        };
        let (history, load_error) = match open() {
            Ok(history) => (history, None),
            Err(error) => (History::default(), Some(error.to_string())),
        };
        let mut state = State {
            history,
            load_error,
            sequence: sequence(),
            path,
            snapshot: Snapshot::default(),
        };
        let status = state.load_error.as_ref().map_or(
            "История хранится в профиле Windows.".to_owned(),
            |error| format!("История недоступна. {error}"),
        );
        state.publish(status);
        Self(Arc::new(Mutex::new(state)))
    }

    /// A UI-independent, non-blocking snapshot. Unchanged state is not cloned.
    pub fn snapshot_since(&self, revision: Option<u64>) -> Option<Snapshot> {
        let state = self.0.try_lock().ok()?;
        (revision != Some(state.snapshot.revision)).then(|| state.snapshot.clone())
    }

    pub fn automatic(&self) -> bool {
        self.0.try_lock().is_ok_and(|state| state.history.automatic)
    }

    pub fn poll(&self) {
        let Ok(mut state) = self.0.try_lock() else {
            return;
        };
        if !state.history.automatic {
            return;
        }
        let next_sequence = sequence();
        if next_sequence == 0 || state.sequence == next_sequence {
            return;
        }
        if let Ok((text, observed)) = read(true) {
            state.sequence = observed;
            if let Some(text) = text.filter(|text| eligible(text)) {
                let mut history = state.history.clone();
                if remember(&mut history, text) {
                    if let Err(error) = state.save(history) {
                        state.publish(format!("Не удалось сохранить запись. {error}"));
                    } else {
                        state.publish("Новая запись сохранена.");
                    }
                }
            }
        }
    }

    pub fn perform(
        &self,
        action: Action,
        target: Option<crate::actions::Target>,
        owner: HWND,
    ) -> io::Result<String> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("История буфера недоступна."))?;
        use Action::*;
        let status = match action {
            Read => {
                let (text, _) = read(false)?;
                let message = if text.is_some() {
                    "Текст буфера открыт."
                } else {
                    "В буфере нет текста."
                };
                state.snapshot.preview = text.unwrap_or_default();
                message
            }
            Clear => {
                let _clipboard = Open::new(owner)?;
                unsafe { EmptyClipboard() }.map_err(io::Error::other)?;
                state.sequence = sequence();
                state.snapshot.preview.clear();
                "Текущий буфер очищен."
            }
            History => {
                state.snapshot.preview.clear();
                "Локальная история буфера открыта."
            }
            ClearHistory => {
                let mut history = state.history.clone();
                history.entries.clear();
                state.save(history)?;
                state.sequence = sequence();
                state.snapshot.preview.clear();
                "Локальная история буфера очищена."
            }
            Enable(enabled) => {
                let mut history = state.history.clone();
                history.automatic = enabled;
                state.save(history)?;
                state.sequence = sequence();
                if enabled {
                    "Автосохранение новых копирований включено."
                } else {
                    "Автосохранение выключено."
                }
            }
            Store => {
                let (text, _) = read(true)?;
                let text = text.filter(|text| eligible(text)).ok_or_else(|| {
                    io::Error::other(
                        "Нужен непустой текст до 4000 символов, разрешённый для истории.",
                    )
                })?;
                let mut history = state.history.clone();
                if remember(&mut history, text) {
                    state.save(history)?;
                }
                "Текст сохранён в локальную историю."
            }
            Paste => {
                let target = target.ok_or_else(no_target)?;
                {
                    let _clipboard = Open::new(HWND::default())?;
                    if unsafe { CountClipboardFormats() } == 0 {
                        return Err(io::Error::other("Буфер обмена пуст."));
                    }
                }
                target.paste_clipboard()?;
                "Запрос на вставку отправлен в выбранное поле."
            }
            PasteEntry(number) => {
                let target = target.ok_or_else(no_target)?;
                target.type_text(state.entry(number)?)?;
                "Текст из истории введён в выбранное поле."
            }
            CopyEntry(text) => {
                if !state.history.entries.contains(&text) {
                    return Err(io::Error::other("Запись больше не доступна."));
                }
                put(&text, owner)?;
                state.sequence = sequence();
                "Запись скопирована в буфер обмена."
            }
            Import => {
                let legacy = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .ok_or_else(|| io::Error::other("Профиль Windows недоступен."))?
                    .join("Lex/clipboard.sqlite3");
                if !legacy.is_file() {
                    return Err(io::Error::other("История Python-версии не найдена."));
                }
                let mut history = state.history.clone();
                for entry in crate::legacy_chats::clipboard_entries(&legacy)? {
                    if eligible(&entry)
                        && !history.entries.contains(&entry)
                        && history.entries.len() < MAX_ENTRIES
                    {
                        history.entries.push(entry);
                    }
                }
                state.save(history)?;
                "Доступные записи из Python импортированы."
            }
        };
        state.publish(status);
        Ok(status.into())
    }

    pub fn report_error(&self, error: &io::Error) {
        if let Ok(mut state) = self.0.lock() {
            state.publish(format!("Не получилось. {error}"));
        }
    }
}

fn no_target() -> io::Error {
    io::Error::other(
        "Выберите поле в другом приложении и произнесите команду через «Лекс» или горячую клавишу.",
    )
}

impl State {
    fn save(&mut self, history: History) -> io::Result<()> {
        if let Some(error) = &self.load_error {
            return Err(io::Error::other(format!(
                "Файл истории недоступен. {error}"
            )));
        }
        let bytes = serde_json::to_vec(&history).map_err(io::Error::other)?;
        crate::profile::write(
            &self.path,
            &STANDARD.encode(crate::hub::crypt(&bytes, true)?),
        )?;
        self.history = history;
        Ok(())
    }

    fn publish(&mut self, status: impl Into<String>) {
        self.snapshot.automatic = self.history.automatic;
        self.snapshot.entries.clone_from(&self.history.entries);
        self.snapshot.status = status.into();
        self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
    }

    fn entry(&self, number: usize) -> io::Result<&str> {
        number
            .checked_sub(1)
            .and_then(|index| self.history.entries.get(index))
            .map(String::as_str)
            .ok_or_else(|| io::Error::other("Запись с этим номером отсутствует."))
    }
}

fn eligible(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= MAX_RECORD
}

fn remember(history: &mut History, text: String) -> bool {
    if history.entries.first() == Some(&text) {
        return false;
    }
    history.entries.retain(|value| value != &text);
    history.entries.insert(0, text);
    history.entries.truncate(MAX_ENTRIES);
    true
}

struct Open;

impl Open {
    fn new(owner: HWND) -> io::Result<Self> {
        unsafe { OpenClipboard(owner) }
            .map_err(|_| io::Error::other("Буфер обмена занят. Повторите команду."))?;
        Ok(Self)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn read(history: bool) -> io::Result<(Option<String>, u32)> {
    let _clipboard = Open::new(HWND::default())?;
    let text = unsafe {
        if IsClipboardFormatAvailable(TEXT).is_err() || history && excluded() {
            None
        } else {
            let raw = GetClipboardData(TEXT).map_err(io::Error::other)?;
            let handle = HGLOBAL(raw.0 as *mut _);
            let text = memory(handle, 2 * (MAX_READ + 1), |bytes| {
                let units = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .take_while(|unit| *unit != 0)
                    .collect::<Vec<_>>();
                String::from_utf16_lossy(&units)
            })?;
            if text.chars().count() > MAX_READ || text.encode_utf16().count() > MAX_READ {
                if history {
                    None
                } else {
                    return Err(io::Error::other(
                        "Текст буфера превышает 12 000 единиц UTF‑16.",
                    ));
                }
            } else {
                Some(text)
            }
        }
    };
    Ok((text, sequence()))
}

unsafe fn excluded() -> bool {
    unsafe {
        let exclude = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        let history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
        if exclude == 0 || history == 0 || IsClipboardFormatAvailable(exclude).is_ok() {
            return true;
        }
        if IsClipboardFormatAvailable(history).is_err() {
            return false;
        }
        GetClipboardData(history).ok().is_none_or(|raw| {
            memory(HGLOBAL(raw.0 as *mut _), 4, |bytes| bytes == [0, 0, 0, 0]).unwrap_or(true)
        })
    }
}

unsafe fn memory<T>(handle: HGLOBAL, limit: usize, read: impl FnOnce(&[u8]) -> T) -> io::Result<T> {
    let length = unsafe { GlobalSize(handle) }.min(limit);
    let pointer = unsafe { GlobalLock(handle) }.cast::<u8>();
    if pointer.is_null() {
        return Err(io::Error::other("Данные буфера недоступны."));
    }
    let value = read(unsafe { std::slice::from_raw_parts(pointer, length) });
    unsafe {
        let _ = GlobalUnlock(handle);
    }
    Ok(value)
}

struct Memory(HGLOBAL);
impl Drop for Memory {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(self.0);
        }
    }
}
impl Memory {
    fn new(bytes: &[u8]) -> io::Result<Self> {
        let buffer =
            Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(io::Error::other)?);
        let pointer = unsafe { GlobalLock(buffer.0) }.cast::<u8>();
        if pointer.is_null() {
            return Err(io::Error::other("Не удалось выделить память для буфера."));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len());
            let _ = GlobalUnlock(buffer.0);
        }
        Ok(buffer)
    }
    fn publish(mut self, format: u32) -> io::Result<()> {
        unsafe { SetClipboardData(format, HANDLE(self.0 .0 as isize)) }
            .map_err(io::Error::other)?;
        self.0 = HGLOBAL::default();
        Ok(())
    }
}

pub(crate) fn put(text: &str, owner: HWND) -> io::Result<()> {
    let bytes: Vec<_> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let data = Memory::new(&bytes)?;
    let exclude = Memory::new(&[1])?;
    let format =
        unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    if format == 0 {
        return Err(io::Error::other(
            "Не удалось задать режим приватности буфера Windows.",
        ));
    }
    let _clipboard = Open::new(owner)?;
    unsafe { EmptyClipboard() }.map_err(io::Error::other)?;
    exclude.publish(format)?;
    data.publish(TEXT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_profile::TestProfile;

    fn seed(root: &Path, automatic: bool) -> Vec<u8> {
        // The pre-refactor format: JSON string containing base64 DPAPI data.
        let history = History {
            automatic,
            entries: vec!["Прежняя запись — English".into()],
        };
        let bytes = serde_json::to_vec(&history).unwrap();
        crate::profile::write(
            &root.join("clipboard-history.json"),
            &STANDARD.encode(crate::hub::crypt(&bytes, true).unwrap()),
        )
        .unwrap();
        std::fs::read(root.join("clipboard-history.json")).unwrap()
    }

    #[test]
    fn existing_encrypted_history_opens_without_a_ui_and_without_rewriting() {
        let root = TestProfile::new();
        let before = seed(root.path(), true);
        let service = Service::open(root.path());
        assert!(service.automatic());
        let snapshot = service.snapshot_since(None).unwrap();
        assert_eq!(snapshot.entries, vec!["Прежняя запись — English"]);
        assert!(service.snapshot_since(Some(snapshot.revision)).is_none());
        assert_eq!(
            std::fs::read(root.path().join("clipboard-history.json")).unwrap(),
            before
        );
    }

    #[test]
    fn settings_and_history_survive_headless_changes_and_reopen() {
        let root = TestProfile::new();
        seed(root.path(), true);
        let settings = b"{\"wake_enabled\":false}";
        std::fs::write(root.path().join("settings.json"), settings).unwrap();
        let service = Service::open(root.path());
        let before = service.snapshot_since(None).unwrap();
        let worker = service.clone();
        std::thread::spawn(move || {
            worker
                .perform(Action::Enable(false), None, HWND::default())
                .unwrap()
        })
        .join()
        .unwrap();
        let after = service.snapshot_since(Some(before.revision)).unwrap();
        assert!(!after.automatic);
        assert_eq!(after.entries, before.entries);
        drop(service);
        let reopened = Service::open(root.path());
        assert!(!reopened.automatic());
        assert_eq!(
            reopened.snapshot_since(None).unwrap().entries,
            before.entries
        );
        assert_eq!(
            std::fs::read(root.path().join("settings.json")).unwrap(),
            settings
        );
        let raw = std::fs::read_to_string(root.path().join("clipboard-history.json")).unwrap();
        assert!(!raw.contains("English"));
    }

    #[test]
    fn damaged_history_is_not_overwritten_by_setting_changes() {
        let root = TestProfile::new();
        let path = root.path().join("clipboard-history.json");
        std::fs::write(&path, b"\"invalid-base64\"").unwrap();
        let service = Service::open(root.path());
        assert!(service
            .perform(Action::Enable(true), None, HWND::default())
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"\"invalid-base64\"");
        assert!(!service.automatic());
    }

    #[test]
    fn snapshots_do_not_block_while_worker_holds_state() {
        let root = TestProfile::new();
        let service = Service::open(root.path());
        let lock = service.0.lock().unwrap();
        assert!(service.snapshot_since(None).is_none());
        assert!(!service.automatic());
        drop(lock);
        assert!(service.snapshot_since(None).is_some());
    }

    #[test]
    fn failed_save_keeps_previous_history_and_reports_error_as_data() {
        let root = TestProfile::new();
        seed(root.path(), false);
        let service = Service::open(root.path());
        let before = service.snapshot_since(None).unwrap();
        let blocked = root.path().join("blocked");
        std::fs::write(&blocked, b"file").unwrap();
        service.0.lock().unwrap().path = blocked.join("clipboard-history.json");
        let error = service
            .perform(Action::Enable(true), None, HWND::default())
            .unwrap_err();
        service.report_error(&error);
        let after = service.snapshot_since(Some(before.revision)).unwrap();
        assert_eq!(after.entries, before.entries);
        assert!(!after.automatic);
        assert!(after.status.starts_with("Не получилось."));
    }

    #[test]
    fn parses_index_and_does_not_take_questions_about_clipboards() {
        assert!(matches!(
            parse("вставь из истории номер три"),
            Some(Ok(Action::PasteEntry(3)))
        ));
        assert!(matches!(
            parse("Вставь из буфера обмена!"),
            Some(Ok(Action::Paste))
        ));
        assert!(parse("Как очистить буфер обмена?").is_none());
    }
    #[test]
    fn history_de_duplicates_and_keeps_twenty() {
        let mut history = History::default();
        for index in 0..21 {
            assert!(remember(&mut history, index.to_string()));
        }
        assert!(remember(&mut history, "14".into()));
        assert_eq!(history.entries.len(), 20);
        assert_eq!(history.entries[0], "14");
        assert_eq!(
            history.entries.iter().filter(|text| *text == "14").count(),
            1
        );
        assert!(!remember(&mut history, "14".into()));
    }
}

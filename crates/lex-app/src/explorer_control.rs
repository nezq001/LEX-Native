//! Local keyboard-free actions against the foreground File Explorer tab.
use std::{
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf, Prefix},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use windows::{
    core::{Interface, BSTR, VARIANT},
    Win32::{
        Foundation::HWND,
        Storage::FileSystem::GetDriveTypeW,
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, IServiceProvider, CLSCTX_ALL,
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        },
        UI::{
            Accessibility::*,
            Shell::{
                Folder2, IShellBrowser, IShellFolderViewDual, IShellWindows, IWebBrowserApp,
                SID_STopLevelBrowser, ShellWindows,
            },
            WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, IsWindowVisible},
        },
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    FocusAddress,
    SelectFolder(String),
    OpenSelected,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Intent {
    Action(Action),
    Cancel,
}

pub(crate) fn is_stop(text: &str, contextual: bool) -> bool {
    let text = crate::voice_input::strip_wake_word(text).unwrap_or(text);
    let words: Vec<_> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let Some((first, rest)) = words.split_first() else {
        return false;
    };
    let cancel = matches!(
        first.as_str(),
        "стоп" | "stop" | "отмена" | "отмени" | "останови" | "остановись"
    );
    cancel
        && (rest.is_empty()
            || ((contextual || rest.iter().any(|word| word.starts_with("проводник")))
                && rest.iter().all(|word| {
                    matches!(word.as_str(), "в" | "выбор" | "действие" | "команду")
                        || word.starts_with("проводник")
                })))
}

pub(crate) fn explicit_cancel(text: &str) -> bool {
    is_stop(text, false)
        && text
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.to_lowercase().starts_with("проводник"))
}

pub(crate) fn parse(text: &str) -> Option<Intent> {
    if is_stop(text, false) {
        return Some(Intent::Cancel);
    }
    use Action::*;
    use Intent::Action as Run;
    let text = text.trim().trim_end_matches(['.', '!', ',']).trim();
    let normalized = text
        .split_whitespace()
        .map(|word| word.trim_end_matches(','))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    match normalized.as_str() {
        "перейди в адресную строку"
        | "фокус на адресную строку"
        | "открой адресную строку"
        | "перейди к адресной строке" => return Some(Run(FocusAddress)),
        "открой выбранное"
        | "открой выбранные"
        | "открой выбранную папку"
        | "открой выделенную папку" => {
            return Some(Run(OpenSelected));
        }
        "стоп в проводнике" | "отмена в проводнике" | "отмени действие в проводнике" =>
        {
            return Some(Intent::Cancel);
        }
        _ => {}
    }
    if text.ends_with('?') {
        return None;
    }
    let (verb, rest) = text.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (kind, name) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let verb = verb.trim_end_matches(',').to_lowercase();
    let kind = kind.trim_end_matches(',').to_lowercase();
    if !matches!(verb.as_str(), "выбери" | "выдели") || kind != "папку" {
        return None;
    }
    let name = name.trim();
    let name = name.trim_matches(['"', '«', '»', '“', '”']).trim();
    Some(Run(SelectFolder(name.to_owned())))
}

pub(crate) fn is_explorer(handle: HWND) -> bool {
    let mut class = [0; 32];
    let len = unsafe { GetClassNameW(handle, &mut class) }.max(0) as usize;
    String::from_utf16_lossy(&class[..len]) == "CabinetWClass"
}

pub(crate) enum Outcome {
    Done(String),
    Opened(String, PathBuf),
    OpenedFile(
        String,
        Option<crate::document_window::Tab>,
        Option<ReturnPoint>,
    ),
    Selected(String),
    Clarify(crate::system_control::Window, String),
}

pub(crate) struct Apartment;

impl Apartment {
    pub(crate) fn init() -> io::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(io::Error::other)?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(crate) fn perform(
    action: Action,
    target: Option<crate::system_control::Window>,
    awaiting_name: bool,
    cancelled: &AtomicBool,
) -> io::Result<Outcome> {
    let handle = target
        .and_then(crate::system_control::Window::foreground_handle)
        .filter(|handle| is_explorer(*handle))
        .ok_or_else(|| io::Error::other("Откройте нужную папку в активном окне Проводника."))?;
    if matches!(action, Action::OpenSelected) && awaiting_name {
        return Err(io::Error::other(
            "Сначала уточните папку командой «Выбери папку» с её полным именем.",
        ));
    }
    check(handle, cancelled)?;
    let _com = Apartment::init()?;
    let api: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .map_err(io::Error::other)?;
    unsafe {
        api.SetConnectionTimeout(450).map_err(io::Error::other)?;
        api.SetTransactionTimeout(750).map_err(io::Error::other)?;
    }
    let root = unsafe { api.ElementFromHandle(handle) }.map_err(io::Error::other)?;
    if matches!(action, Action::FocusAddress) {
        let address = address_edit(&api, &root)?;
        check(handle, cancelled)?;
        unsafe { address.SetFocus() }.map_err(io::Error::other)?;
        wait_for(|| {
            check(handle, cancelled)?;
            // Explorer may replace its address edit as it enters edit mode.
            let address = address_edit(&api, &root)?;
            let focused = unsafe { api.GetFocusedElement() }.map_err(io::Error::other)?;
            unsafe { api.CompareElements(&address, &focused) }
                .map(|same| same.as_bool())
                .map_err(io::Error::other)
        })?;
        return Ok(Outcome::Done("Фокус в адресной строке Проводника".into()));
    }

    let (browser, tab) = active_tab(handle, cancelled)?;
    let base = local_folder(&browser)?;
    let list = item_list(&api, &root)?;
    match action {
        Action::SelectFolder(name) => {
            let path = match folder_matches(&base, &name, handle, cancelled)? {
                FolderMatch::One(path) => path,
                FolderMatch::Many(names) => {
                    return Ok(Outcome::Clarify(
                        target.expect("validated Explorer target"),
                        clarification(&names),
                    ));
                }
            };
            let label = file_name(&path)?;
            check_view(handle, tab, &browser, &base, cancelled)?;
            let element = item_by_name(&list, label)?;
            let selection: IUIAutomationSelectionItemPattern =
                unsafe { element.GetCurrentPatternAs(UIA_SelectionItemPatternId) }
                    .map_err(io::Error::other)?;
            check_view(handle, tab, &browser, &base, cancelled)?;
            unsafe { selection.Select() }.map_err(io::Error::other)?;
            check_view(handle, tab, &browser, &base, cancelled)?;
            if !same_path(&selected_folder(&browser)?, &path) {
                return Err(io::Error::other("Проводник не подтвердил выбор папки."));
            }
            check_view(handle, tab, &browser, &base, cancelled)?;
            unsafe { element.SetFocus() }.map_err(io::Error::other)?;
            let focused = unsafe { api.GetFocusedElement() }.map_err(io::Error::other)?;
            if !unsafe { api.CompareElements(&element, &focused) }
                .map_err(io::Error::other)?
                .as_bool()
            {
                return Err(io::Error::other(
                    "Проводник не подтвердил фокус на выбранной папке.",
                ));
            }
            Ok(Outcome::Selected(format!("Выбрана папка «{label}»")))
        }
        Action::OpenSelected => {
            let path = selected_folder(&browser)?;
            let label = file_name(&path)?;
            let selection: IUIAutomationSelectionPattern =
                unsafe { list.GetCurrentPatternAs(UIA_SelectionPatternId) }
                    .map_err(io::Error::other)?;
            let selected = unsafe { selection.GetCurrentSelection() }.map_err(io::Error::other)?;
            if unsafe { selected.Length() }.map_err(io::Error::other)? != 1 {
                return Err(io::Error::other("Выберите одну папку в Проводнике."));
            }
            let item = unsafe { selected.GetElement(0) }.map_err(io::Error::other)?;
            if unsafe { item.CurrentName() }.map_err(io::Error::other)? != label {
                return Err(io::Error::other("Выбор в Проводнике изменился."));
            }
            let invoke: IUIAutomationInvokePattern =
                unsafe { item.GetCurrentPatternAs(UIA_InvokePatternId) }
                    .map_err(io::Error::other)?;
            check_view(handle, tab, &browser, &base, cancelled)?;
            if path.parent().is_none_or(|parent| !same_path(parent, &base))
                || !same_path(&selected_folder(&browser)?, &path)
            {
                return Err(io::Error::other("Выбор в Проводнике изменился."));
            }
            check(handle, cancelled)?;
            unsafe { invoke.Invoke() }.map_err(io::Error::other)?;
            wait_for(|| {
                check(handle, cancelled)?;
                Ok(local_folder(&browser).is_ok_and(|current| same_path(&current, &path)))
            })?;
            Ok(Outcome::Opened(format!("Открыта папка «{label}»"), path))
        }
        Action::FocusAddress => unreachable!(),
    }
}

fn check(handle: HWND, cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"))
    } else if unsafe { GetForegroundWindow() } != handle {
        Err(io::Error::other(
            "Активное окно изменилось. Команда остановлена.",
        ))
    } else {
        Ok(())
    }
}

fn check_view(
    handle: HWND,
    tab: HWND,
    browser: &IWebBrowserApp,
    base: &Path,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    check(handle, cancelled)?;
    if !unsafe { IsWindowVisible(tab) }.as_bool() || !same_path(&local_folder(browser)?, base) {
        return Err(io::Error::other("Вкладка или папка Проводника изменилась."));
    }
    check(handle, cancelled)
}

fn wait_for(mut state: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        if state()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Проводник не подтвердил результат.",
            ));
        }
        thread::sleep(Duration::from_millis(35));
    }
}

fn active_tab(handle: HWND, cancelled: &AtomicBool) -> io::Result<(IWebBrowserApp, HWND)> {
    tab_for_window(handle, || check(handle, cancelled))
}

fn shell_tab(app: &IWebBrowserApp) -> windows::core::Result<HWND> {
    let provider: IServiceProvider = app.cast()?;
    let browser: IShellBrowser = unsafe { provider.QueryService(&SID_STopLevelBrowser)? };
    unsafe { browser.GetWindow() }
}

fn tab_for_window(
    handle: HWND,
    validate: impl Fn() -> io::Result<()>,
) -> io::Result<(IWebBrowserApp, HWND)> {
    let windows: IShellWindows =
        unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }.map_err(io::Error::other)?;
    let count = unsafe { windows.Count() }
        .map_err(io::Error::other)?
        .min(256);
    let mut apps = Vec::new();
    for index in 0..count {
        validate()?;
        let Ok(entry) = (unsafe { windows.Item(&VARIANT::from(index)) }) else {
            continue;
        };
        let Ok(app) = entry.cast::<IWebBrowserApp>() else {
            continue;
        };
        if unsafe { app.HWND() }.is_ok_and(|window| window.0 == handle.0) {
            apps.push(app);
        }
    }
    if apps.len() == 1 {
        return Ok((apps.pop().unwrap(), handle));
    }

    let mut found = None;
    for app in apps {
        validate()?;
        let tab = shell_tab(&app);
        if let Ok(tab) = tab {
            if tab != handle
                && unsafe { IsWindowVisible(tab) }.as_bool()
                && found.replace((app, tab)).is_some()
            {
                return Err(io::Error::other(
                    "Не удалось однозначно определить активную вкладку Проводника.",
                ));
            }
        }
    }
    found.ok_or_else(|| io::Error::other("Активная вкладка Проводника недоступна."))
}

fn view(browser: &IWebBrowserApp) -> windows::core::Result<IShellFolderViewDual> {
    unsafe { browser.Document()? }.cast()
}

pub(crate) fn foreground_directory(
    target: Option<crate::system_control::Window>,
    cancelled: &AtomicBool,
) -> io::Result<Option<PathBuf>> {
    let Some(handle) = target
        .and_then(crate::system_control::Window::foreground_handle)
        .filter(|handle| is_explorer(*handle))
    else {
        return Ok(None);
    };
    let _com = Apartment::init()?;
    let (browser, _) = active_tab(handle, cancelled)?;
    local_folder(&browser).map(Some)
}

pub(crate) fn wait_for_directory(
    expected: &Path,
    cancelled: &AtomicBool,
) -> io::Result<crate::system_control::Window> {
    use crate::system_control::Window;

    let mut confirmed = None;
    wait_for(|| {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"));
        }
        let active = Window::foreground();
        if foreground_directory(active, cancelled)
            .ok()
            .flatten()
            .is_some_and(|path| same_path(&path, expected))
        {
            confirmed = active;
        }
        Ok(confirmed.is_some())
    })?;
    confirmed.ok_or_else(|| io::Error::other("Проводник не подтвердил открытие папки."))
}

pub(crate) fn navigate_directory(
    target: Option<crate::system_control::Window>,
    base: &Path,
    expected: &Path,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    let handle = target
        .and_then(crate::system_control::Window::foreground_handle)
        .filter(|handle| is_explorer(*handle))
        .ok_or_else(|| io::Error::other("Активное окно Проводника изменилось."))?;
    let _com = Apartment::init()?;
    let (browser, tab) = active_tab(handle, cancelled)?;
    check_view(handle, tab, &browser, base, cancelled)?;
    let destination = BSTR::from(expected.to_string_lossy().as_ref());
    let empty = VARIANT::default();
    let optional = Some(&empty as *const VARIANT);
    unsafe { browser.Navigate(&destination, optional, optional, optional, optional) }
        .map_err(io::Error::other)?;
    wait_for(|| {
        check(handle, cancelled)?;
        Ok(local_folder(&browser).is_ok_and(|current| same_path(&current, expected)))
    })
}

pub(crate) struct ReturnPoint {
    window: crate::system_control::Window,
    tab: HWND,
    folder: PathBuf,
    parent: PathBuf,
}

impl ReturnPoint {
    pub(crate) fn capture(
        window: Option<crate::system_control::Window>,
        folder: &Path,
        cancelled: &AtomicBool,
    ) -> Option<Self> {
        let window = window?;
        let handle = window
            .foreground_handle()
            .filter(|handle| is_explorer(*handle))?;
        let parent = folder.parent()?.to_owned();
        let _com = Apartment::init().ok()?;
        let (browser, visible_tab) = active_tab(handle, cancelled).ok()?;
        let tab = shell_tab(&browser).unwrap_or(visible_tab);
        check_view(handle, tab, &browser, folder, cancelled).ok()?;
        Some(Self {
            window,
            tab,
            folder: folder.to_owned(),
            parent,
        })
    }

    pub(crate) fn go_back(self, cancelled: &AtomicBool) -> io::Result<Outcome> {
        let changed = || io::Error::other("Исходная вкладка или папка Проводника изменилась.");
        let handle = self
            .window
            .visible_handle()
            .filter(|handle| is_explorer(*handle))
            .ok_or_else(changed)?;
        let _com = Apartment::init()?;
        let check_target = || {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"));
            }
            if self.window.visible_handle() != Some(handle)
                || !unsafe { IsWindowVisible(self.tab) }.as_bool()
            {
                return Err(changed());
            }
            Ok(())
        };
        let (browser, visible_tab) = tab_for_window(handle, check_target)?;
        if shell_tab(&browser).unwrap_or(visible_tab) != self.tab
            || !same_path(&local_folder(&browser)?, &self.folder)
            || !plain_folder(&fs::symlink_metadata(&self.parent)?)
        {
            return Err(changed());
        }
        check_target()?;
        let destination = BSTR::from(self.parent.to_string_lossy().as_ref());
        let empty = VARIANT::default();
        let optional = Some(&empty as *const VARIANT);
        unsafe { browser.Navigate(&destination, optional, optional, optional, optional) }
            .map_err(io::Error::other)?;
        wait_for(|| {
            check_target()?;
            Ok(local_folder(&browser).is_ok_and(|current| same_path(&current, &self.parent)))
        })?;
        let label = self
            .parent
            .file_name()
            .unwrap_or(self.parent.as_os_str())
            .to_string_lossy();
        Ok(Outcome::Opened(
            format!("Возврат в папку «{label}» подтверждён."),
            self.parent,
        ))
    }
}

pub(crate) fn is_contextual_back(text: &str) -> bool {
    matches!(
        crate::custom_commands::key(text).as_str(),
        "теперь назад" | "а теперь назад" | "вернись в предыдущую папку"
    )
}

fn local_folder(browser: &IWebBrowserApp) -> io::Result<PathBuf> {
    let path = (|| -> windows::core::Result<_> {
        let folder: Folder2 = unsafe { view(browser)?.Folder()? }.cast()?;
        let item = unsafe { folder.Self_()? };
        Ok(PathBuf::from(unsafe { item.Path()? }.to_string()))
    })()
    .map_err(io::Error::other)?;
    let mut parts = path.components();
    if let Some(Component::Prefix(prefix)) = parts.next() {
        if let Prefix::Disk(drive) = prefix.kind() {
            let drive = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
            if parts.next() == Some(Component::RootDir)
                && unsafe { GetDriveTypeW(windows::core::PCWSTR(drive.as_ptr())) } == 3
            {
                return Ok(path);
            }
        }
    }
    Err(io::Error::other("Откройте папку на локальном диске."))
}

fn selected_folder(browser: &IWebBrowserApp) -> io::Result<PathBuf> {
    let selected =
        unsafe { view(browser).and_then(|view| view.SelectedItems()) }.map_err(io::Error::other)?;
    if unsafe { selected.Count() }.map_err(io::Error::other)? != 1 {
        return Err(io::Error::other("Выберите одну папку в Проводнике."));
    }
    let item = unsafe { selected.Item(&VARIANT::from(0_i32)) }.map_err(io::Error::other)?;
    if unsafe { item.IsFolder() }.map_err(io::Error::other)?.0 == 0 {
        return Err(io::Error::other("Выбранный объект не является папкой."));
    }
    let path = PathBuf::from(
        unsafe { item.Path() }
            .map_err(io::Error::other)?
            .to_string(),
    );
    if path
        .parent()
        .is_none_or(|parent| !local_folder(browser).is_ok_and(|base| same_path(&base, parent)))
        || !plain_folder(&fs::symlink_metadata(&path)?)
    {
        return Err(io::Error::other(
            "Выберите обычную папку в текущей вкладке.",
        ));
    }
    Ok(path)
}

fn address_edit(
    api: &IUIAutomation2,
    root: &IUIAutomationElement,
) -> io::Result<IUIAutomationElement> {
    let edit = unsafe {
        api.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_EditControlTypeId.0),
        )
    }
    .map_err(io::Error::other)?;
    for name in ["Адресная строка", "Address bar"] {
        let name = unsafe {
            api.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(BSTR::from(name)))
        }
        .map_err(io::Error::other)?;
        let condition =
            unsafe { api.CreateAndCondition(&edit, &name) }.map_err(io::Error::other)?;
        if let Ok(element) = unsafe { root.FindFirst(TreeScope_Descendants, &condition) } {
            return Ok(element);
        }
    }
    Err(io::Error::other(
        "Проводник не предоставил доступ к адресной строке.",
    ))
}

fn item_list(
    api: &IUIAutomation2,
    root: &IUIAutomationElement,
) -> io::Result<IUIAutomationElement> {
    let condition = unsafe {
        api.CreatePropertyCondition(
            UIA_ClassNamePropertyId,
            &VARIANT::from(BSTR::from("UIItemsView")),
        )
    }
    .map_err(io::Error::other)?;
    unsafe { root.FindFirst(TreeScope_Descendants, &condition) }
        .map_err(|_| io::Error::other("Список папок в активной вкладке Проводника недоступен."))
}

fn item_by_name(list: &IUIAutomationElement, name: &str) -> io::Result<IUIAutomationElement> {
    let container: IUIAutomationItemContainerPattern =
        unsafe { list.GetCurrentPatternAs(UIA_ItemContainerPatternId) }
            .map_err(io::Error::other)?;
    let name = VARIANT::from(BSTR::from(name));
    let item = unsafe { container.FindItemByProperty(None, UIA_NamePropertyId, &name) }
        .map_err(|_| io::Error::other("Папка не найдена в списке Проводника."))?;
    if unsafe { container.FindItemByProperty(&item, UIA_NamePropertyId, &name) }.is_ok() {
        return Err(io::Error::other(
            "В Проводнике несколько элементов с этим именем.",
        ));
    }
    if let Ok(virtualized) = unsafe {
        item.GetCurrentPatternAs::<IUIAutomationVirtualizedItemPattern>(
            UIA_VirtualizedItemPatternId,
        )
    } {
        unsafe { virtualized.Realize() }.map_err(io::Error::other)?;
    }
    Ok(item)
}

fn file_name(path: &Path) -> io::Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("Имя папки недоступно."))
}

pub(crate) fn same_path(left: &Path, right: &Path) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

fn plain_folder(meta: &fs::Metadata) -> bool {
    meta.is_dir() && meta.file_attributes() & 0x400 == 0
}

enum FolderMatch {
    One(PathBuf),
    Many(Vec<String>),
}

fn clarification(names: &[String]) -> String {
    format!(
        "Подходят несколько папок: {}. Скажите «Выбери папку» и полное имя.",
        names.join(", ")
    )
}

pub(crate) fn ambiguous_open(
    target: Option<crate::system_control::Window>,
    base: &Path,
    name: &str,
    cancelled: &AtomicBool,
) -> io::Result<Option<Outcome>> {
    let handle = target
        .and_then(crate::system_control::Window::foreground_handle)
        .filter(|handle| is_explorer(*handle))
        .ok_or_else(|| io::Error::other("Активное окно Проводника изменилось."))?;
    let _com = Apartment::init()?;
    let (browser, tab) = active_tab(handle, cancelled)?;
    check_view(handle, tab, &browser, base, cancelled)?;
    let found = folder_matches(base, name, handle, cancelled);
    check_view(handle, tab, &browser, base, cancelled)?;
    match found {
        Ok(FolderMatch::Many(names)) => Ok(Some(Outcome::Clarify(
            target.expect("validated Explorer target"),
            clarification(&names),
        ))),
        Ok(FolderMatch::One(_)) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn folder_matches(
    base: &Path,
    name: &str,
    handle: HWND,
    cancelled: &AtomicBool,
) -> io::Result<FolderMatch> {
    if name.is_empty() {
        return Err(io::Error::other("Скажите «Выбери папку» и её имя."));
    }
    let query = name.to_lowercase();
    let numeric = crate::file_intents::folder_number_alias(&query);
    let mut numeric_folder = None;
    let mut matches = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    for (index, entry) in fs::read_dir(base)?.enumerate() {
        check(handle, cancelled)?;
        if index >= 10_000 || Instant::now() >= deadline {
            return Err(io::Error::other(
                "Слишком много элементов. Укажите полное имя папки.",
            ));
        }
        let entry = entry?;
        let label = entry.file_name().to_string_lossy().into_owned();
        let normalized = label.to_lowercase();
        let is_numeric = numeric.as_deref() == Some(normalized.as_str());
        if !(normalized.starts_with(&query) || is_numeric)
            || !plain_folder(&fs::symlink_metadata(entry.path())?)
        {
            continue;
        }
        if normalized == query {
            return Ok(FolderMatch::One(entry.path()));
        }
        if is_numeric {
            numeric_folder = Some(entry.path());
        } else {
            matches.push((label, entry.path()));
        }
    }
    if let Some(path) = numeric_folder {
        return Ok(FolderMatch::One(path));
    }
    match matches.len() {
        0 => Err(io::Error::new(io::ErrorKind::NotFound, "Папка не найдена")),
        1 => Ok(FolderMatch::One(matches.pop().unwrap().1)),
        _ => {
            matches.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            Ok(FolderMatch::Many(
                matches.into_iter().take(6).map(|entry| entry.0).collect(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_commands_preserve_folder_names_and_do_not_capture_questions() {
        assert_eq!(
            parse("выбери папку, «Архив 2026»."),
            Some(Intent::Action(Action::SelectFolder("Архив 2026".into())))
        );
        assert_eq!(
            parse("перейди в адресную строку"),
            Some(Intent::Action(Action::FocusAddress))
        );
        assert_eq!(
            parse("открой выбранное"),
            Some(Intent::Action(Action::OpenSelected))
        );
        assert_eq!(parse("стоп в проводнике"), Some(Intent::Cancel));
        assert!(parse("открой папку Архив").is_none());
        assert!(parse("как выбрать папку?").is_none());
        assert!(is_stop("Лекс, стоп в Проводники.", true));
        assert!(is_stop("Stop?", true));
        assert!(is_stop("отмени действие", true));
        assert!(!is_stop("стоп, а какой сегодня день?", true));
        assert!(is_stop("Остановись!", false));
        assert!(!is_stop("Что означает слово стоп?", false));
        assert!(!is_stop("останови музыку", true));
    }

    #[test]
    #[ignore = "requires the foreground Explorer window on an explicit isolated fixture"]
    fn windows_explorer_focus_select_clarify_open_and_cancel() {
        let root = PathBuf::from(
            std::env::var_os("LEX_EXPLORER_QA_ROOT").expect("Provide an isolated Explorer fixture"),
        );
        let fixture = file_name(&root).unwrap();
        let handle = lex_windows::windows()
            .unwrap()
            .into_iter()
            .find_map(|entry| {
                let handle = HWND(entry.hwnd as isize);
                (entry.title.starts_with(fixture) && is_explorer(handle)).then_some(handle)
            })
            .expect("Cannot find the isolated Explorer window");
        let _com = Apartment::init().unwrap();
        let ui: IUIAutomation2 =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let ui_root = unsafe { ui.ElementFromHandle(handle) }.unwrap();
        unsafe { address_edit(&ui, &ui_root).unwrap().SetFocus().unwrap() };
        wait_for(|| Ok(unsafe { GetForegroundWindow() } == handle)).unwrap();
        let list = item_list(&ui, &ui_root).unwrap();
        let folder = item_by_name(&list, "Заметки").unwrap();
        unsafe { folder.SetFocus().unwrap() };
        assert_eq!(unsafe { GetForegroundWindow() }, handle);
        let window =
            crate::system_control::Window::foreground().expect("Activate the test Explorer window");
        let handle = window.foreground_handle().unwrap();
        assert!(is_explorer(handle));
        let ready = AtomicBool::new(false);
        let (browser, _) = active_tab(handle, &ready).unwrap();
        assert!(
            same_path(&local_folder(&browser).unwrap(), &root),
            "unexpected Explorer location"
        );
        let apply = |action, waiting| perform(action, Some(window), waiting, &ready);
        assert!(matches!(
            apply(Action::FocusAddress, false),
            Ok(Outcome::Done(_))
        ));
        assert!(matches!(
            apply(Action::SelectFolder("Заметки".into()), false),
            Ok(Outcome::Selected(_))
        ));
        assert!(same_path(
            &selected_folder(&browser).unwrap(),
            &root.join("Заметки")
        ));
        assert!(
            matches!(apply(Action::SelectFolder("Архив".into()), false), Ok(Outcome::Clarify(_, message)) if message.contains("Архив 2025") && message.contains("Архив 2026"))
        );
        assert!(same_path(
            &selected_folder(&browser).unwrap(),
            &root.join("Заметки")
        ));
        let short_name = crate::file_intents::Target {
            name: "Архив".into(),
            location: crate::file_intents::Location::Workspace,
        };
        assert!(matches!(crate::file_control::open_interactive(
                crate::file_intents::Kind::Folder,
                short_name,
                &root.join(".lex-qa-profile"),
                Some(window),
                None,
                &ready,
            ), Ok(Outcome::Clarify(_, message)) if message.contains("Архив 2025") && message.contains("Архив 2026")));
        assert!(apply(Action::OpenSelected, true).is_err());
        assert!(same_path(&local_folder(&browser).unwrap(), &root));
        let cancelled = AtomicBool::new(true);
        let result = perform(Action::OpenSelected, Some(window), false, &cancelled);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        assert!(same_path(&local_folder(&browser).unwrap(), &root));
        assert!(matches!(
            apply(Action::SelectFolder("Архив 2026".into()), true),
            Ok(Outcome::Selected(_))
        ));
        assert!(same_path(
            &selected_folder(&browser).unwrap(),
            &root.join("Архив 2026")
        ));
        assert!(
            matches!(folder_matches(&root, "Архив две тысячи двадцать шестой", handle, &ready),
                Ok(FolderMatch::One(path)) if same_path(&path, &root.join("Архив 2026")))
        );
        let wrong_context = root.join("Архив 2025");
        let target = crate::file_intents::Target {
            name: "Архив 2026".into(),
            location: crate::file_intents::Location::Workspace,
        };
        let blocked = crate::file_control::open_interactive(
            crate::file_intents::Kind::Folder,
            target,
            &root,
            Some(window),
            Some(&wrong_context),
            &ready,
        );
        assert!(matches!(blocked, Err(error) if error.to_string().contains("Каталог изменился")));
        assert!(same_path(&local_folder(&browser).unwrap(), &root));
        assert!(matches!(
            apply(Action::OpenSelected, false),
            Ok(Outcome::Opened(_, destination)) if same_path(&destination, &root.join("Архив 2026"))
        ));
        assert!(same_path(
            &local_folder(&browser).unwrap(),
            &root.join("Архив 2026")
        ));
        println!("explorer: address focus, selection, ambiguity, cancellation, changed directory and folder location confirmed");
    }
}

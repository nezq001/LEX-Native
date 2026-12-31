use std::{
    io,
    path::{Path, PathBuf},
};

use lex_core::commands::{Call, CloseArgs, Empty, OpenArgs};
use serde::{Deserialize, Serialize};
use windows::Win32::{
    Foundation::{HWND, WAIT_OBJECT_0},
    System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
            KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_CONTROL, VK_LWIN,
            VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_MENU,
            VK_RWIN, VK_SHIFT, VK_V,
        },
        WindowsAndMessaging::{
            FindWindowW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
            PostMessageW, GUITHREADINFO, WM_COMMAND,
        },
    },
};

use crate::{
    custom_commands::{self, Entry, Library, Step},
    profile,
    session::Session,
};

fn website_target(
    target: &str,
    is_registered_app: impl FnOnce(&str) -> bool,
) -> Option<io::Result<String>> {
    let target = target.trim();
    let explicit = if target.to_lowercase() == "сайт" {
        Some("")
    } else {
        target
            .split_once(char::is_whitespace)
            .and_then(|(kind, address)| (kind.to_lowercase() == "сайт").then(|| address.trim()))
    };
    let address = explicit.unwrap_or(target);
    let name = address
        .trim_end_matches(['.', '!', '?'])
        .trim_end()
        .to_lowercase();
    let known = match name.as_str() {
        "youtube" | "you tube" | "ютуб" | "ютюб" | "ютьюб" => {
            Some("https://www.youtube.com/")
        }
        "github" | "гитхаб" => Some("https://github.com/"),
        _ => None,
    };
    if let Some(url) = known.filter(|_| explicit.is_some() || !is_registered_app(&name)) {
        return Some(Ok(url.into()));
    }
    if explicit.is_some() || address.contains("://") {
        return Some(custom_commands::site(address));
    }
    None
}

#[cfg(test)]
mod website_tests {
    use super::website_target;

    #[test]
    fn opens_named_sites_and_preserves_explicit_url_components() {
        for name in ["YouTube", "ютуб", "САЙТ Ютьюб."] {
            assert_eq!(
                website_target(name, |_| false).unwrap().unwrap(),
                "https://www.youtube.com/"
            );
        }
        assert_eq!(
            website_target(
                "сайт https://example.com/SomePath?key=Value#Part",
                |_| false
            )
            .unwrap()
            .unwrap(),
            "https://example.com/SomePath?key=Value#Part",
        );
        assert!(website_target("https://example.com/", |_| false)
            .unwrap()
            .is_ok());
    }

    #[test]
    fn respects_registered_apps_and_rejects_unsupported_links() {
        assert!(website_target("YouTube", |name| name == "youtube").is_none());
        assert!(website_target("Steam", |_| false).is_none());
        assert!(website_target("сайт YouTube", |_| true).unwrap().is_ok());
        for target in [
            "сайт",
            "file:///C:/data",
            "сайт https://user:secret@example.com/",
        ] {
            assert!(
                website_target(target, |_| false).unwrap().is_err(),
                "{target}"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    window: HWND,
    pid: u32,
    focus: HWND,
}

type NativeSelection = (String, (u32, u32));

impl Target {
    pub fn capture() -> Option<Self> {
        unsafe {
            let window = GetForegroundWindow();
            let mut pid = 0;
            let thread = GetWindowThreadProcessId(window, Some(&mut pid));
            if thread == 0 || pid == std::process::id() {
                return None;
            }
            let mut gui = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            GetGUIThreadInfo(thread, &mut gui).ok()?;
            (gui.hwndFocus.0 != 0).then_some(Self {
                window,
                pid,
                focus: gui.hwndFocus,
            })
        }
    }

    pub(crate) fn paste_clipboard(self) -> io::Result<()> {
        if [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
            .iter()
            .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
        {
            return Err(io::Error::other(
                "Отпустите клавиши Ctrl, Alt, Shift и Win и повторите.",
            ));
        }
        if Self::capture() != Some(self) {
            return Err(io::Error::other("Окно или поле ввода сменилось."));
        }
        send(&[
            key_event(VK_CONTROL, 0, 0),
            key_event(VK_V, 0, 0),
            key_event(VK_V, 0, KEYEVENTF_KEYUP.0),
            key_event(VK_CONTROL, 0, KEYEVENTF_KEYUP.0),
        ])
    }

    pub(crate) fn process_id(self) -> u32 {
        self.pid
    }

    pub(crate) fn native_rich_edit(self) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        let mut class = [0u16; 64];
        let length = unsafe { GetClassNameW(self.focus, &mut class) }.max(0) as usize;
        let name = String::from_utf16_lossy(&class[..length]).to_ascii_lowercase();
        name.starts_with("richedit") || name.starts_with("windowsforms10.richedit")
    }

    pub(crate) fn uniform_rich_format(self) -> io::Result<bool> {
        use std::{ffi::c_void, mem::size_of};
        use windows::Win32::{
            Foundation::{CloseHandle, HANDLE, LPARAM, WPARAM},
            System::{
                Diagnostics::Debug::WriteProcessMemory,
                Memory::{
                    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
                    PAGE_READWRITE,
                },
                Threading::{PROCESS_VM_OPERATION, PROCESS_VM_WRITE},
            },
            UI::{
                Controls::RichEdit::*,
                WindowsAndMessaging::{SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK},
            },
        };

        if !self.native_rich_edit() || Self::capture() != Some(self) {
            return Ok(false);
        }
        // Rich Edit messages above WM_USER require a buffer in the editor's address space.
        // This buffer contains only the Windows CHARFORMAT2W header and receives formatting data.
        struct Buffer {
            process: HANDLE,
            remote: *mut c_void,
            in_use: bool,
        }
        impl Drop for Buffer {
            fn drop(&mut self) {
                unsafe {
                    // On a timed-out cross-process call Windows may still be using the buffer.
                    // The owning process will release the page when it exits.
                    if !self.remote.is_null() && !self.in_use {
                        let _ = VirtualFreeEx(self.process, self.remote, 0, MEM_RELEASE);
                    }
                    let _ = CloseHandle(self.process);
                }
            }
        }
        let size = size_of::<CHARFORMAT2W>();
        let mut buffer = Buffer {
            process: unsafe {
                OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_WRITE, false, self.pid)
            }
            .map_err(io::Error::other)?,
            remote: std::ptr::null_mut(),
            in_use: false,
        };
        buffer.remote = unsafe {
            VirtualAllocEx(
                buffer.process,
                None,
                size,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        if buffer.remote.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut header = CHARFORMAT2W::default();
        header.Base.cbSize = size as u32;
        unsafe {
            WriteProcessMemory(
                buffer.process,
                buffer.remote,
                (&header as *const CHARFORMAT2W).cast(),
                size,
                None,
            )
        }
        .map_err(io::Error::other)?;
        let mut shared_mask = 0;
        buffer.in_use = true;
        let ok = unsafe {
            SendMessageTimeoutW(
                self.focus,
                EM_GETCHARFORMAT,
                WPARAM(SCF_SELECTION as usize),
                LPARAM(buffer.remote as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                250,
                Some(&mut shared_mask),
            )
        };
        if ok.0 == 0 {
            return Err(io::Error::other("Rich Edit не подтвердил оформление."));
        }
        buffer.in_use = false;
        let mask = CFM_FACE
            | CFM_SIZE
            | CFM_COLOR
            | CFM_BACKCOLOR
            | CFM_BOLD
            | CFM_ITALIC
            | CFM_UNDERLINE
            | CFM_STRIKEOUT
            | CFM_LINK
            | CFM_PROTECTED;
        Ok(shared_mask as u32 & mask.0 == mask.0)
    }

    pub(crate) fn select_native_range(self, start: u32, end: u32) -> io::Result<()> {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::{
                Controls::EM_SETSEL,
                WindowsAndMessaging::{SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK},
            },
        };
        if Self::capture() != Some(self) {
            return Err(io::Error::other("Окно или поле ввода сменилось."));
        }
        let result = unsafe {
            SendMessageTimeoutW(
                self.focus,
                EM_SETSEL,
                WPARAM(start as usize),
                LPARAM(end as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                200,
                None,
            )
        };
        if result.0 == 0 {
            return Err(io::Error::other("Редактор не подтвердил новое выделение."));
        }
        Ok(())
    }

    pub(crate) fn native_selection(self, limit: usize) -> io::Result<Option<NativeSelection>> {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::{Controls::EM_GETSEL, WindowsAndMessaging::*},
        };
        if Self::capture() != Some(self) {
            return Err(io::Error::other("Окно или поле ввода сменилось."));
        }
        let mut name = [0u16; 64];
        let len = unsafe { GetClassNameW(self.focus, &mut name) }.max(0) as usize;
        let name = String::from_utf16_lossy(&name[..len]).to_ascii_lowercase();
        if name != "edit" && !name.starts_with("windowsforms10.edit.") && !self.native_rich_edit() {
            return Ok(None);
        }
        if unsafe { GetWindowLongW(self.focus, GWL_STYLE) } & ES_PASSWORD != 0 {
            return Err(io::Error::other(
                "Чтение выделения в поле пароля отключено.",
            ));
        }
        let message = |id, wparam, lparam| {
            let mut result = 0;
            let status = unsafe {
                SendMessageTimeoutW(
                    self.focus,
                    id,
                    wparam,
                    lparam,
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    200,
                    Some(&mut result),
                )
            };
            (status.0 != 0)
                .then_some(result)
                .ok_or_else(|| io::Error::other("Поле ввода не ответило."))
        };
        let (mut start, mut end) = (0u32, 0u32);
        message(
            EM_GETSEL,
            WPARAM(&mut start as *mut u32 as usize),
            LPARAM(&mut end as *mut u32 as isize),
        )?;
        if start == end {
            return Ok(Some((String::new(), (start, end))));
        }
        if end.saturating_sub(start) as usize > limit {
            return Err(io::Error::other("Выделите не более 4000 знаков."));
        }
        let length = message(WM_GETTEXTLENGTH, WPARAM(0), LPARAM(0))?;
        if length > 1_000_000 || end as usize > length || end < start {
            return Ok(None);
        }
        let mut text = vec![0u16; length + 1];
        let copied = message(
            WM_GETTEXT,
            WPARAM(text.len()),
            LPARAM(text.as_mut_ptr() as isize),
        )?;
        if end as usize > copied || Self::capture() != Some(self) {
            return Err(io::Error::other("Выделение изменилось."));
        }
        let (mut check_start, mut check_end) = (0u32, 0u32);
        message(
            EM_GETSEL,
            WPARAM(&mut check_start as *mut u32 as usize),
            LPARAM(&mut check_end as *mut u32 as isize),
        )?;
        if (start, end) != (check_start, check_end) {
            return Err(io::Error::other("Выделение изменилось."));
        }
        Ok(Some((
            String::from_utf16_lossy(&text[start as usize..end as usize]),
            (start, end),
        )))
    }

    pub(crate) fn type_text(self, text: &str) -> io::Result<()> {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::{
                GetClassNameW, GetWindowLongW, SendMessageTimeoutW, ES_PASSWORD, ES_READONLY,
                GWL_STYLE, SMTO_ABORTIFHUNG, SMTO_BLOCK,
            },
        };
        if Self::capture() != Some(self) {
            return Err(io::Error::other("Окно или поле ввода сменилось."));
        }
        // Standard Win32 text controls support cross-process EM_REPLACESEL.
        // Use their actual text insertion path, independent of keyboard layout and hooks.
        let mut class = [0u16; 64];
        let length = unsafe { GetClassNameW(self.focus, &mut class) }.max(0) as usize;
        let name = String::from_utf16_lossy(&class[..length]).to_ascii_lowercase();
        if name == "edit" || name.starts_with("windowsforms10.edit.") || self.native_rich_edit() {
            let style = unsafe { GetWindowLongW(self.focus, GWL_STYLE) };
            if style & (ES_PASSWORD | ES_READONLY) != 0 {
                return Err(io::Error::other(
                    "Поле защищено или доступно только для чтения.",
                ));
            }
            let wide: Vec<_> = text.encode_utf16().chain([0]).collect();
            let accepted = unsafe {
                SendMessageTimeoutW(
                    self.focus,
                    windows::Win32::UI::Controls::EM_REPLACESEL,
                    WPARAM(1),
                    LPARAM(wide.as_ptr() as isize),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    250,
                    None,
                )
            };
            return if accepted.0 != 0 {
                Ok(())
            } else {
                Err(io::Error::other("Поле Windows не приняло текст."))
            };
        }
        self.type_unicode(text)
    }

    pub(crate) fn type_unicode(self, text: &str) -> io::Result<()> {
        if [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
            .iter()
            .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
        {
            return Err(io::Error::other("Отпустите клавиши-модификаторы."));
        }
        let events: Vec<_> = text
            .encode_utf16()
            .flat_map(|unit| {
                [
                    key_event(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE.0),
                    key_event(
                        VIRTUAL_KEY(0),
                        unit,
                        (KEYEVENTF_UNICODE | KEYEVENTF_KEYUP).0,
                    ),
                ]
            })
            .collect();
        for batch in events.chunks(64) {
            if Self::capture() != Some(self) {
                return Err(io::Error::other("Окно или поле ввода сменилось."));
            }
            send(batch)?;
        }
        Ok(())
    }
}

fn key_event(key: VIRTUAL_KEY, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(flags),
                ..Default::default()
            },
        },
    }
}

fn send(events: &[INPUT]) -> io::Result<()> {
    let sent = unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize == events.len() {
        Ok(())
    } else {
        Err(io::Error::other("Windows не приняла весь ввод."))
    }
}

pub fn shutdown_same_installation() -> io::Result<()> {
    unsafe {
        let window = FindWindowW(windows::core::w!("LexNativeTrayWindow"), None);
        if window.0 == 0 {
            return Ok(());
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let process = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
        .map_err(io::Error::other)?;
        struct Process(windows::Win32::Foundation::HANDLE);
        impl Drop for Process {
            fn drop(&mut self) {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(self.0);
                }
            }
        }
        let process = Process(process);
        let mut buffer = vec![0u16; 32768];
        let mut len = buffer.len() as u32;
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
        .map_err(io::Error::other)?;
        let owner = PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]));
        if owner.canonicalize()? != std::env::current_exe()?.canonicalize()? {
            return Ok(());
        }
        PostMessageW(
            window,
            WM_COMMAND,
            windows::Win32::Foundation::WPARAM(103),
            windows::Win32::Foundation::LPARAM(0),
        )
        .map_err(io::Error::other)?;
        if WaitForSingleObject(process.0, 8000) != WAIT_OBJECT_0 {
            return Err(io::Error::other("Закройте LEX Native через трей."));
        }
        Ok(())
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Organizer {
    next_id: u64,
    items: Vec<Item>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) id: u64,
    pub(crate) kind: Kind,
    pub(crate) text: String,
    due: Option<u64>,
    pub(crate) done: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Note,
    Task,
    Reminder,
}

pub(crate) fn is_dictation_verb(verb: &str) -> bool {
    matches!(verb, "напиши" | "продиктуй")
}

pub(crate) fn local_time() -> String {
    // The binding supplies the output buffer and returns SYSTEMTIME by value.
    let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("Сейчас {:02}:{:02}.", now.wHour, now.wMinute)
}

const TIME_VERBS: [&str; 3] = ["скажи", "подскажи", "покажи"];

pub(crate) fn asks_local_time(text: &str) -> bool {
    // Quotes and symbols can change the question (e.g. a country flag).
    let text = text.trim().trim_end_matches(['.', '!', '?']);
    if !text
        .chars()
        .all(|c| c.is_alphabetic() || c.is_whitespace() || c == ',')
    {
        return false;
    }
    let key = crate::custom_commands::key(text);
    let normalized = key.as_str();
    let question = normalized.strip_prefix("а ").unwrap_or(normalized);
    let question = question.strip_prefix("пожалуйста ").unwrap_or(question);
    let request = question
        .split_once(' ')
        .and_then(|(verb, rest)| TIME_VERBS.contains(&verb).then_some(rest));
    let question = request
        .map(|words| words.strip_prefix("мне ").unwrap_or(words))
        .unwrap_or(question);
    let question = question.strip_prefix("пожалуйста ").unwrap_or(question);
    let question = question.strip_suffix(" пожалуйста").unwrap_or(question);
    // Match the complete question so a duration or another time zone goes to dialogue.
    matches!(
        question,
        "который час"
            | "который сейчас час"
            | "который час сейчас"
            | "какое сейчас время"
            | "какое время сейчас"
            | "сколько времени"
            | "сколько сейчас времени"
            | "сколько времени сейчас"
    ) || (request.is_some() && matches!(question, "время" | "текущее время"))
}

pub(crate) fn spoken_time_query(text: &str, is_custom: impl Fn(&str) -> bool) -> bool {
    if !asks_local_time(text) || is_custom(text) {
        return false;
    }
    // Vosk can hear «скажи» as «покажи». Keep the second pass for competing commands.
    let key = crate::custom_commands::key(text);
    let Some(verb) = key
        .split_whitespace()
        .find(|word| TIME_VERBS.contains(word))
    else {
        return true;
    };
    TIME_VERBS
        .iter()
        .all(|other| *other == verb || !is_custom(&key.replacen(verb, other, 1)))
}

pub(crate) fn app_command_warning(preview: &str) -> bool {
    let question = preview.strip_prefix("а ").unwrap_or(preview);
    let mut words = question.split_whitespace();
    preview
        .split_whitespace()
        .any(|w| matches!(w, "не" | "нет" | "нельзя" | "стоп"))
        // Vosk can lose the first consonant of «что означает» or «что такое».
        || matches!(
            (words.next(), words.next()),
            (Some("что" | "как" | "почему" | "зачем" | "объясни" | "объясните" | "значит" | "означает"), _)
                | (Some("то" | "так"), Some("значит" | "означает"))
                | (Some("то" | "ты"), Some("такое"))
                | (Some("можно" | "нужно"), Some("ли"))
        )
}

// Never turn an alternative transcription into an app command.
pub(crate) fn direct_app_command(text: &str) -> Option<(&'static str, &str)> {
    let (verb, target) = text.split_once(' ')?;
    match verb {
        "открой" | "откройте" | "открыть" | "запусти" | "запустить" | "запустите" | "open"
        | "launch" => Some(("open", target)),
        "закрой" | "закройте" | "закрыть" | "close" => Some(("close", target)),
        _ => None,
    }
}

// A noisy preview can veto a different app, never choose a target for execution.
fn preview_app_with_extra_vowel(name: &str) -> Option<String> {
    use crate::installed_apps::canonical_name;
    // Vosk can insert a vowel (хром → хором) or retain a case ending.
    if !(5..=10).contains(&name.chars().count()) || !name.chars().all(|c| matches!(c, 'а'..='я'))
    {
        return None;
    }
    name.char_indices()
        .filter(|(_, c)| "аеиоуыэюя".contains(*c))
        .find_map(|(i, _)| {
            let mut shorter = name.to_owned();
            shorter.remove(i);
            canonical_name(&shorter).is_some().then_some(shorter)
        })
}

fn close_reference(text: &str) -> bool {
    let command = text.strip_prefix("а ").unwrap_or(text);
    let command = command.strip_prefix("теперь ").unwrap_or(command);
    matches!(
        command,
        "закрой его" | "закрой ее" | "закрой это приложение" | "закрой последнее приложение"
    )
}

#[derive(Clone, Copy)]
pub(crate) enum ExecutedAction {
    OpenApplication,
    QuickRead(&'static str),
    Other,
}

pub(crate) struct LocalOutcome {
    pub answer: String,
    pub executed: Option<ExecutedAction>,
}

pub struct Actions {
    session: Session,
    root: PathBuf,
    organizer: Organizer,
    applications: crate::app_catalog::Service,
    pub(crate) custom: Library,
    pub(crate) custom_error: Option<String>,
}

impl Actions {
    pub(crate) fn can_answer_time(&self, text: &str) -> bool {
        asks_local_time(text) && self.custom.command(text).is_none()
    }

    pub(crate) fn app_explanation(&self, text: &str, in_dialogue: bool) -> Option<String> {
        let question = text.trim().trim_end_matches(['.', '?', '!']).to_lowercase();
        let brief = [
            " объясни в одном предложении",
            " объясни одним предложением",
            " ответь в одном предложении",
            " ответь одним предложением",
            " ничего не запускай",
            " ничего не выполняй",
        ]
        .iter()
        .find_map(|suffix| question.strip_suffix(suffix))
        .map(|base| base.trim_end_matches(['.', '?', '!', ',']));
        let base = brief.unwrap_or(&question);
        let command = base
            .strip_prefix("что значит ")
            .or_else(|| base.strip_prefix("что означает "))?;
        let explicit = command.starts_with("команда ");
        let command = command.strip_prefix("команда ").unwrap_or(command);
        let command = command.trim_matches(['«', '»', '"', '„', '“', '”']);
        let (verb, target) = command.split_once(' ')?;
        let name = target.strip_prefix("приложение ").unwrap_or(target);
        let id = crate::installed_apps::canonical_name(name)?;
        // Keep ambiguous nouns and abbreviations in the current conversation.
        if in_dialogue
            && !explicit
            && name == target
            && matches!(name, "телега" | "хром" | "тг" | "дс")
        {
            return None;
        }
        if self.custom.command(text).is_some()
            || brief.is_some_and(|q| self.custom.command(q).is_some())
            || self.custom.command(command).is_some()
            || self.custom.alias(target).is_some()
            || self.app_id(name) != id
        {
            return None;
        }
        let app = match id {
            "steam" => "Steam",
            "discord" => "Discord",
            "chrome" => "Google Chrome",
            "telegram" => "Telegram",
            _ => return None,
        };
        match verb {
            "открыть" | "запустить" => {
                Some(format!("В LEX это просьба запустить приложение {app}."))
            }
            "закрыть" if brief.is_some() => Some(format!(
                "В LEX это просьба закрыть окна {app}, при этом приложение может остаться в фоне."
            )),
            "закрыть" => Some(format!(
                "В LEX это просьба закрыть окна {app}. Приложение может продолжить работу в фоне."
            )),
            _ => None,
        }
    }

    pub(crate) fn can_answer_spoken_time(&self, text: &str) -> bool {
        spoken_time_query(text, |query| self.custom.command(query).is_some())
    }

    pub(crate) fn registered_apps(&self) -> Vec<String> {
        self.applications.registered_apps()
    }

    pub(crate) fn whisper_app_prompt(&self, preview: &str) -> String {
        self.applications.whisper_app_prompt(preview, &self.custom)
    }

    pub(crate) fn start_discovery(&mut self) {
        self.applications.start_discovery();
    }

    pub(crate) async fn poll_discovery(&mut self) -> Option<io::Result<(usize, bool)>> {
        let result = self.applications.poll_discovery(&self.custom).await?;
        Some(result.map(|discovery| {
            self.session.catalog(discovery.catalog);
            (discovery.count, discovery.partial)
        }))
    }

    pub fn open(root: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(root)?;
        let applications = crate::app_catalog::Service::open(root)?;
        let (custom, custom_error) =
            match profile::read::<Library>(&root.join("custom-commands.json")).and_then(|library| {
                library.validate()?;
                applications.merged(&library)?;
                Ok(library)
            }) {
                Ok(library) => (library, None),
                Err(error) => (Library::default(), Some(error.to_string())),
            };
        let merged = applications.merged(&custom)?;
        Ok(Self {
            applications,
            custom,
            custom_error,
            session: Session::open(merged, &root.join("history"))?,
            root: root.into(),
            organizer: profile::read(&root.join("organizer.json"))?,
        })
    }

    pub(crate) fn save_custom(&mut self, next: Library, updated: &[Entry]) -> io::Result<()> {
        if let Some(error) = &self.custom_error {
            return Err(io::Error::other(format!("Файл команд повреждён: {error}")));
        }
        next.validate()?;
        let catalog = self.applications.merged(&next)?;
        for entry in updated {
            if entry.kind == custom_commands::Kind::Alias {
                let id = entry.target()?;
                if !catalog.contains(&id) {
                    return Err(io::Error::other(format!(
                        "Приложение «{id}» отсутствует в каталоге."
                    )));
                }
            }
        }
        profile::write(&self.root.join("custom-commands.json"), &next)?;
        self.session.catalog(catalog);
        self.custom = next;
        Ok(())
    }

    fn app_id(&self, name: &str) -> String {
        self.applications.app_id(name, &self.custom)
    }

    pub(crate) fn system_alias(&self, name: &str) -> Option<String> {
        let id = self.app_id(name);
        if let Some(entry) = self.custom.alias(name) {
            let path = Path::new(entry.content.trim());
            if path.is_absolute() {
                return path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned());
            }
        }
        self.applications
            .catalog()
            .resolve(&id)
            .ok()
            .and_then(|(_, path)| {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
            })
    }

    pub(crate) fn custom_step(&mut self, step: Step) -> Result<String, Box<dyn std::error::Error>> {
        match step {
            Step::Deadlock(action) => {
                self.steam_start(&action);
                let result =
                    crate::steam::perform(action, &std::sync::atomic::AtomicBool::new(false))?;
                Ok(self.steam_finished(result))
            }
            Step::Open(name) => self.app_result(Call::OpenApp(OpenArgs {
                app_id: self.app_id(&name),
            })),
            Step::Close(name) => self.app_result(Call::CloseApp(CloseArgs {
                app_id: Some(self.app_id(&name)),
            })),
            Step::Note(text) => Ok(self.insert(Kind::Note, &text, None)?),
            Step::Task(text) => Ok(self.insert(Kind::Task, &text, None)?),
            Step::Site(url) => {
                use windows::{
                    core::{w, PCWSTR},
                    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
                };
                let wide: Vec<_> = url.encode_utf16().chain([0]).collect();
                let result = unsafe {
                    ShellExecuteW(
                        HWND::default(),
                        w!("open"),
                        PCWSTR(wide.as_ptr()),
                        None,
                        None,
                        SW_SHOWNORMAL,
                    )
                };
                if result.0 <= 32 {
                    return Err(io::Error::other("Windows не открыла сайт.").into());
                }
                Ok("Передал адрес браузеру.".into())
            }
            Step::Speak(_) | Step::Wait(_) | Step::System(_) => {
                unreachable!("handled by scenario runner")
            }
        }
    }

    pub fn run(&mut self, text: &str, target: Option<Target>) -> Option<String> {
        self.run_outcome(text, target).map(|outcome| outcome.answer)
    }

    pub(crate) fn run_outcome(
        &mut self,
        text: &str,
        target: Option<Target>,
    ) -> Option<LocalOutcome> {
        self.handle(text, target)
            .transpose()
            .map(|result| match result {
                Ok((answer, action)) => LocalOutcome {
                    answer,
                    executed: Some(action),
                },
                Err(error) => LocalOutcome {
                    answer: format!("Не получилось: {error}"),
                    executed: None,
                },
            })
    }

    fn handle(
        &mut self,
        text: &str,
        target: Option<Target>,
    ) -> Result<Option<(String, ExecutedAction)>, Box<dyn std::error::Error>> {
        use ExecutedAction::{OpenApplication, Other, QuickRead};

        if let Some(url) = self.website_request(text) {
            self.clear_command_context();
            return Ok(Some((self.custom_step(Step::Site(url?))?, Other)));
        }
        if let Some(action) = self.steam_deadlock_request(text) {
            return Ok(Some((self.custom_step(Step::Deadlock(action))?, Other)));
        }
        let clean = text.trim().trim_end_matches(['.', '!', '?']);
        let normalized = clean.to_lowercase().replace('ё', "е");
        let normalized = normalized.as_str();
        let response = match normalized {
            _ if self.can_answer_time(text) => local_time(),
            "что у меня открыто" | "покажи окна" | "список окон" =>
            {
                let result = self.session.voice(Call::WindowsList(Empty {}))?;
                let titles: Vec<_> = result
                    .windows
                    .ok_or_else(|| io::Error::other(result.receipt.result))?
                    .into_iter()
                    .take(6)
                    .map(|item| item.title)
                    .collect();
                let answer = if titles.is_empty() {
                    "Видимых окон нет.".into()
                } else {
                    format!("Открыто: {}.", titles.join(", "))
                };
                let phrase = match normalized {
                    "что у меня открыто" => "что у меня открыто",
                    "покажи окна" => "покажи окна",
                    _ => "список окон",
                };
                return Ok(Some((answer, QuickRead(phrase))));
            }
            _ if close_reference(normalized) => {
                self.app(Call::CloseApp(CloseArgs { app_id: None }))?
            }
            "покажи заметки" | "покажи задачи" | "покажи напоминания" | "покажи напоминание" =>
            {
                let (kind, phrase) = match normalized {
                    "покажи задачи" => (Kind::Task, "покажи задачи"),
                    "покажи заметки" => (Kind::Note, "покажи заметки"),
                    _ => (Kind::Reminder, "покажи напоминания"),
                };
                let list: Vec<_> = self
                    .organizer
                    .items
                    .iter()
                    .filter(|item| item.kind == kind && !item.done)
                    .rev()
                    .take(6)
                    .map(|item| format!("{}: {}", item.id, item.text))
                    .collect();
                let answer = if list.is_empty() {
                    "Список пуст.".into()
                } else {
                    list.join(". ")
                };
                return Ok(Some((answer, QuickRead(phrase))));
            }
            "дальше"
            | "следующий трек"
            | "назад"
            | "предыдущий трек"
            | "стоп"
            | "пауза музыки"
            | "пауза"
            | "продолжи музыку" => {
                let key = match normalized {
                    "дальше" | "следующий трек" => VK_MEDIA_NEXT_TRACK,
                    "назад" | "предыдущий трек" => VK_MEDIA_PREV_TRACK,
                    "стоп" => VK_MEDIA_STOP,
                    _ => VK_MEDIA_PLAY_PAUSE,
                };
                send(&[key_event(key, 0, 0), key_event(key, 0, KEYEVENTF_KEYUP.0)])?;
                "Отправил команду плееру.".into()
            }
            _ => {
                let Some((verb, tail)) = normalized.split_once(' ') else {
                    return Ok(None);
                };
                let original = clean.split_once(' ').map_or("", |(_, part)| part.trim());
                let tail = tail.trim();
                match verb {
                    "запусти" | "запустить" | "запустите" | "открой" | "открыть" | "откройте"
                    | "open" | "launch" => {
                        let answer = self.app(Call::OpenApp(OpenArgs {
                            app_id: self.app_id(tail),
                        }))?;
                        return Ok(Some((answer, OpenApplication)));
                    }
                    "закрой" | "закрыть" | "закройте" | "close" => {
                        self.app(Call::CloseApp(CloseArgs {
                            app_id: Some(self.app_id(tail)),
                        }))?
                    }
                    verb if is_dictation_verb(verb) => {
                        let target = target.ok_or_else(|| {
                            io::Error::other("Выберите поле и повторите с правым Alt.")
                        })?;
                        target.type_text(original)?;
                        "Текст введён.".into()
                    }
                    "запомни" | "заметка" => {
                        self.insert(Kind::Note, original, None)?
                    }
                    "задача" => self.insert(Kind::Task, original, None)?,
                    "выполнил" if tail.starts_with("задачу ") => {
                        let Some(id) = tail.strip_prefix("задачу ").and_then(number) else {
                            return Ok(Some(("Назовите номер задачи.".into(), Other)));
                        };
                        let mut next = self.organizer.clone();
                        let Some(item) = next
                            .items
                            .iter_mut()
                            .find(|item| item.id == id && item.kind == Kind::Task)
                        else {
                            return Ok(Some(("Такой задачи нет.".into(), Other)));
                        };
                        item.done = true;
                        self.save(next)?;
                        "Задача отмечена выполненной.".into()
                    }
                    "напомни" => {
                        let mut parts = original.splitn(4, char::is_whitespace);
                        let after = parts.next().unwrap_or_default().to_lowercase();
                        let amount = parts.next().and_then(|part| number(&part.to_lowercase()));
                        let unit = parts.next().unwrap_or_default().to_lowercase();
                        let title = parts.next().unwrap_or_default();
                        let factor = if unit.starts_with("минут") {
                            60
                        } else if unit.starts_with("час") {
                            3600
                        } else {
                            0
                        };
                        if after != "через"
                            || factor == 0
                            || title.trim().is_empty()
                            || !amount.is_some_and(|n| (1..=1440).contains(&n))
                        {
                            return Ok(Some((
                                "Скажите: напомни через пять минут, затем текст.".into(),
                                Other,
                            )));
                        }
                        self.insert(
                            Kind::Reminder,
                            title,
                            Some(profile::unix_seconds() + amount.unwrap_or(0) * factor),
                        )?
                    }
                    _ => return Ok(None),
                }
            }
        };
        Ok(Some((response, Other)))
    }

    pub(crate) fn website_request(&self, text: &str) -> Option<io::Result<String>> {
        let (verb, target) = text.trim().split_once(char::is_whitespace)?;
        if !matches!(
            verb.to_lowercase().as_str(),
            "открой" | "открыть" | "откройте"
        ) {
            return None;
        }
        website_target(target, |name| self.has_app(name))
    }

    // Resolve both names against the same catalog, including aliases. Never run the preview.
    pub(crate) fn disputed_app_request(&self, preview: &str, text: &str) -> bool {
        let heard = custom_commands::key(text);
        let Some((action, target)) = direct_app_command(&heard) else {
            return false;
        };
        if heard == preview {
            return false;
        }
        if app_command_warning(preview) {
            return true;
        }
        let Some((other, name)) = direct_app_command(preview) else {
            // The preview may lose the verb while retaining a clear name.
            return preview.split_whitespace().next_back().is_some_and(|last| {
                (crate::installed_apps::canonical_name(last).is_some()
                    || self.custom.alias(last).is_some())
                    && !preview
                        .strip_suffix(target)
                        .is_some_and(|s| s.is_empty() || s.ends_with(' '))
                    && self.app_id(last) != self.app_id(target)
            });
        };
        if other != action {
            return true;
        }
        if self.app_id(name) == self.app_id(target) {
            return false;
        }
        if crate::steam::is_deadlock(name)
            && crate::steam::is_deadlock(target)
            && !self.has_app(name)
            && !self.has_app(target)
        {
            return false;
        }
        self.has_app(name)
            || crate::installed_apps::canonical_name(name).is_some()
            || crate::steam::is_deadlock(name)
            || preview_app_with_extra_vowel(name)
                .is_some_and(|shorter| self.app_id(&shorter) != self.app_id(target))
    }

    pub(crate) fn has_app(&self, name: &str) -> bool {
        self.custom.alias(name).is_some()
            || self.applications.catalog().contains(&self.app_id(name))
    }

    pub(crate) fn steam_deadlock_request(&self, text: &str) -> Option<crate::steam::Action> {
        use crate::steam::Action;

        let normalized = custom_commands::key(text);
        if close_reference(&normalized) {
            return self
                .session
                .steam_context()
                .map(|path| Action::Close(Some(path)));
        }
        let (verb, target) = normalized.split_once(' ')?;
        if !crate::steam::is_deadlock(target)
            || self.custom.alias(target).is_some()
            || self.applications.catalog().contains(&self.app_id(target))
        {
            return None;
        }
        match verb {
            "открой" | "открыть" | "откройте" | "запусти" | "запустить" | "запустите" | "open"
            | "launch" => Some(Action::Launch),
            "закрой" | "закрыть" | "закройте" | "close" => {
                Some(Action::Close(None))
            }
            _ => None,
        }
    }

    pub(crate) fn clear_command_context(&mut self) {
        self.session.clear_open_context();
    }

    pub(crate) fn steam_start(&mut self, action: &crate::steam::Action) {
        if matches!(action, crate::steam::Action::Launch) {
            self.session.clear_open_context();
        }
    }

    pub(crate) fn steam_finished(&mut self, outcome: crate::steam::Outcome) -> String {
        self.session.steam_finished(&outcome);
        outcome.message()
    }

    fn app(&mut self, call: Call) -> Result<String, Box<dyn std::error::Error>> {
        self.app_result(call)
    }

    fn app_result(&mut self, call: Call) -> Result<String, Box<dyn std::error::Error>> {
        let action = call.tool();
        let receipt = self.session.voice(call)?.receipt;
        Ok(match (action, receipt.state) {
            (lex_core::commands::Tool::OpenApp, lex_core::journal::State::Completed) => {
                "Windows приняла запуск приложения.".into()
            }
            (lex_core::commands::Tool::CloseApp, lex_core::journal::State::Completed) => {
                "Отправил окну запрос на закрытие.".into()
            }
            _ if receipt.result.ends_with(crate::app_discovery::AMBIGUOUS) => {
                return Err(io::Error::other(
                    "Найдено несколько приложений с таким именем. Укажите уникальный псевдоним в своих командах.",
                ).into());
            }
            _ if receipt.result.starts_with("application is not registered:")
                && ["steam", "discord", "chrome", "telegram"]
                    .iter()
                    .any(|id| receipt.result.ends_with(&format!(": {id}"))) =>
            {
                return Err(io::Error::other(
                    "Приложение не найдено среди установленных. Укажите путь к EXE в разделе своих команд.",
                ).into());
            }
            _ => return Err(io::Error::other(receipt.result).into()),
        })
    }

    fn insert(&mut self, kind: Kind, text: &str, due: Option<u64>) -> io::Result<String> {
        if text.trim().is_empty() || text.len() > 3000 {
            return Err(io::Error::other("Укажите текст длиной до 3000 байт."));
        }
        let mut next = self.organizer.clone();
        if next.items.len() >= 5000 {
            return Err(io::Error::other("Достигнут лимит записей."));
        }
        let id = next
            .next_id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Лимит номеров"))?;
        next.next_id = id;
        next.items.push(Item {
            id,
            kind,
            text: text.trim().into(),
            due,
            done: false,
        });
        self.save(next)?;
        Ok(match kind {
            Kind::Note => format!("Сохранил заметку {id}."),
            Kind::Task => format!("Создал задачу {id}."),
            Kind::Reminder => format!("Установил напоминание {id}."),
        })
    }

    pub(crate) fn organizer_items(&self) -> &[Item] {
        &self.organizer.items
    }

    #[cfg(test)]
    pub(crate) fn organizer_text(&self) -> String {
        let mut text = String::new();
        use std::fmt::Write;
        for (kind, title) in [
            (Kind::Task, "Задачи"),
            (Kind::Note, "Заметки"),
            (Kind::Reminder, "Напоминания"),
        ] {
            let _ = writeln!(text, "{title}");
            let mut count = 0;
            for item in self
                .organizer
                .items
                .iter()
                .rev()
                .filter(|item| item.kind == kind)
            {
                let status = if item.done { "✓" } else { "·" };
                let _ = writeln!(text, "{status} #{}  {}", item.id, item.text);
                count += 1;
            }
            if count == 0 {
                let _ = writeln!(text, "Список пуст.");
            }
            text.push('\n');
        }
        text
    }

    pub(crate) fn organizer_add(&mut self, text: &str, task: bool) -> io::Result<()> {
        self.insert(if task { Kind::Task } else { Kind::Note }, text, None)
            .map(|_| ())
    }

    pub(crate) fn organizer_complete(&mut self, id: u64) -> io::Result<()> {
        let mut next = self.organizer.clone();
        let item = next
            .items
            .iter_mut()
            .find(|item| item.id == id && item.kind == Kind::Task)
            .ok_or_else(|| io::Error::other("Задача с таким номером не найдена."))?;
        item.done = true;
        self.save(next)
    }

    pub fn reminder(&mut self) -> io::Result<Option<String>> {
        let now = profile::unix_seconds();
        let Some(index) = self
            .organizer
            .items
            .iter()
            .position(|item| !item.done && item.due.is_some_and(|due| due <= now))
        else {
            return Ok(None);
        };
        let mut next = self.organizer.clone();
        next.items[index].done = true;
        let text = next.items[index].text.clone();
        self.save(next)?;
        Ok(Some(text))
    }

    fn save(&mut self, next: Organizer) -> io::Result<()> {
        profile::write(&self.root.join("organizer.json"), &next)?;
        self.organizer = next;
        Ok(())
    }
}

fn number(text: &str) -> Option<u64> {
    text.parse().ok().or_else(|| {
        Some(match text {
            "один" | "одну" => 1,
            "два" | "две" => 2,
            "три" => 3,
            "четыре" => 4,
            "пять" => 5,
            "шесть" => 6,
            "семь" => 7,
            "восемь" => 8,
            "девять" => 9,
            "десять" => 10,
            "пятнадцать" => 15,
            "двадцать" => 20,
            "тридцать" => 30,
            _ => return None,
        })
    })
}

#[cfg(test)]
mod bilingual_command_tests {
    use super::Actions;
    use crate::steam::Action;

    #[test]
    fn bilingual_steam_commands_preserve_targets_and_context() {
        let root = std::env::temp_dir().join(format!("lex-bilingual-{}", std::process::id()));
        let actions = Actions::open(&root).unwrap();
        for text in [
            "Open Deadlock",
            "Launch Deadlock",
            "Запусти Deadlock",
            "запусти додлок",
        ] {
            assert!(
                matches!(actions.steam_deadlock_request(text), Some(Action::Launch)),
                "{text}"
            );
        }
        for text in ["Close Deadlock", "Закрой Deadlock", "закрой дедлог"] {
            assert!(
                matches!(
                    actions.steam_deadlock_request(text),
                    Some(Action::Close(None))
                ),
                "{text}"
            );
        }
        for text in [
            "Теперь закрой его",
            "не открывай Deadlock",
            "open Deadlock on YouTube",
            "open",
            "close Discord",
            "open the window",
        ] {
            assert!(actions.steam_deadlock_request(text).is_none(), "{text}");
        }
    }
}

#[cfg(test)]
mod local_outcome_tests {
    use super::{Actions, ExecutedAction, LocalOutcome};
    use crate::test_profile::TestProfile;

    #[test]
    fn local_time_does_not_need_a_model_or_capture_other_questions() {
        let profile = TestProfile::new();
        let mut actions = Actions::open(profile.path()).unwrap();
        for request in [
            "Который час?",
            "Сколько времени",
            "Сколько сейчас времени?",
            "Который сейчас час.",
            "Который час сейчас?",
            "Какое сейчас время?",
            "Скажи, пожалуйста, который час?",
            "Пожалуйста, подскажи, сколько времени.",
            "Подскажи, сколько сейчас времени?",
            "Который час, пожалуйста?",
            "Скажи время.",
            "А сколько сейчас времени?",
            "Скажи мне, который  час?",
            "Покажи время.",
            "Покажи, который час?",
            "Покажи мне текущее время!",
            "А покажи, пожалуйста, сколько сейчас времени?",
        ] {
            let answer = actions.run(request, None).expect("local clock");
            let time = answer
                .strip_prefix("Сейчас ")
                .unwrap()
                .trim_end_matches('.');
            let (hour, minute) = time.split_once(':').unwrap();
            assert!(hour.parse::<u8>().unwrap() < 24);
            assert!(minute.len() == 2 && minute.parse::<u8>().unwrap() < 60);
        }
        for request in [
            "Сколько времени в Токио?",
            "Что означает слово стоп?",
            "Который час в Токио?",
            "Сколько времени нужно, чтобы выучить русский?",
            "Подскажи, сколько времени прошло?",
            "Не говори, который час.",
            "Скажи, который час и какая погода?",
            "Время.",
            "Что такое время?",
            "Каждый пожалуйста который час",
            "Не показывай время.",
            "Покажи время в Токио.",
            "Покажи время работы.",
            "Покажи время на экране.",
            "Покажи время и дату.",
            "Покажи таймер.",
            "Покажи «время».",
            "Который час 🇯🇵?",
            "Скажи «время».",
        ] {
            assert!(actions.run(request, None).is_none());
        }
    }

    #[test]
    fn clock_shortcuts_respect_custom_phrases() {
        use crate::custom_commands::{Entry, Kind};

        let profile = TestProfile::new();
        let mut actions = Actions::open(profile.path()).unwrap();
        actions.custom.entries.push(Entry {
            title: "Пример".into(),
            phrases: "скажи время".into(),
            kind: Kind::Command,
            content: "скажи Добрый день".into(),
        });
        assert!(!actions.can_answer_time("Скажи время!"));
        assert!(actions.can_answer_time("Который час?"));
        assert!(actions.can_answer_time("Покажи время!"));
        assert!(!actions.can_answer_spoken_time("Покажи время!"));
        assert!(!actions.can_answer_spoken_time("Подскажи время"));
        assert!(actions.can_answer_spoken_time("Покажи, который час?"));

        actions.custom.entries[0].phrases = "Покажи время; покажи мне время".into();
        assert!(!actions.can_answer_time("Покажи время!"));
        assert!(!actions.can_answer_spoken_time("Покажи время!"));
        assert!(!actions.can_answer_spoken_time("Скажи мне время."));
        assert!(actions.can_answer_time("Скажи мне время."));
    }

    #[test]
    fn app_explanations_respect_a_single_sentence_request() {
        let profile = TestProfile::new();
        let mut actions = Actions::open(profile.path()).unwrap();
        let question = "Что означает команда «закрыть Стим»? Объясни в одном предложении.";
        let answer = actions.app_explanation(question, true).unwrap();
        assert_eq!(
            actions
                .app_explanation(
                    "Что означает команда „закрыть Стим“? Объясни в одном предложении.",
                    true
                )
                .as_ref(),
            Some(&answer)
        );
        for question in [
            "Что значит «закрыть Стим»? Ничего не запускай.",
            "Что означает команда закрыть Стим, ничего не выполняй!",
        ] {
            assert_eq!(
                actions.app_explanation(question, true).as_ref(),
                Some(&answer)
            );
        }
        assert_eq!(answer.matches('.').count(), 1);
        assert!(answer.contains("закрыть окна Steam") && answer.contains("в фоне"));
        assert!(actions
            .app_explanation("Что значит открыть ДС, ответь одним предложением", false)
            .unwrap()
            .contains("Discord"));
        for text in [
            "Закрой Стим. Объясни в одном предложении.",
            "Закрой Стим. Ничего не запускай.",
            "Что значит закрыть Стим? Ничего не запускай и закрой его.",
            "Что значит закрыть Стим? Объясни в одном предложении и запусти его.",
            "Что означает команда не закрывать Стим? Ответь одним предложением.",
            "Что значит открыть ТГ и ДС? Объясни одним предложением.",
            "Что значит открыть Хром? Ответь одним предложением.",
        ] {
            assert!(actions.app_explanation(text, true).is_none(), "{text}");
        }
        for trigger in [
            question,
            "Что означает команда закрыть Стим",
            "закрыть Стим",
        ] {
            actions.custom.entries = vec![crate::custom_commands::Entry {
                title: "Свой ответ".into(),
                phrases: trigger.into(),
                kind: crate::custom_commands::Kind::Command,
                content: "скажи Привет".into(),
            }];
            assert!(
                actions.app_explanation(question, false).is_none(),
                "{trigger}"
            );
        }
    }

    #[test]
    fn app_explanations_require_a_whole_question_and_preserve_aliases() {
        let profile = TestProfile::new();
        let mut actions = Actions::open(profile.path()).unwrap();
        for (question, expected) in [
            (
                "Что значит открыть телега?",
                "запустить приложение Telegram",
            ),
            ("Что значит открыть ДС?", "запустить приложение Discord"),
            ("Что означает команда «закрыть Стим»?", "закрыть окна Steam"),
            ("Что означает команда „закрыть Стим“?", "закрыть окна Steam"),
            ("Что означает команда “закрыть Стим”?", "закрыть окна Steam"),
            (
                "Что значит запустить приложение Хром?",
                "запустить приложение Google Chrome",
            ),
        ] {
            assert!(actions
                .app_explanation(question, false)
                .unwrap()
                .contains(expected));
        }
        for text in [
            "Закрой Стим.",
            "Что значит не открывать Телеграм?",
            "Как открыть телегу?",
            "Что значит открыть телегу с сеном?",
            "Что значит открыть ТГ и ДС?",
            "Что значит открыть Team?",
            "Что значит открыть Steam++?",
        ] {
            assert!(actions.app_explanation(text, false).is_none(), "{text}");
        }
        for name in ["телега", "хром", "тг", "дс"] {
            assert!(actions
                .app_explanation(&format!("Что значит открыть {name}?"), true)
                .is_none());
            assert!(actions
                .app_explanation(&format!("Что значит открыть приложение {name}?"), true)
                .is_some());
        }
        assert!(actions
            .app_explanation("Что значит команда «открыть ТГ»?", true)
            .is_some());
        assert!(actions
            .app_explanation("Что значит закрыть Discord?", true)
            .is_some());
        actions.custom.entries.push(crate::custom_commands::Entry {
            title: "Особое действие".into(),
            phrases: "открыть тг".into(),
            kind: crate::custom_commands::Kind::Command,
            content: "скажи Добрый день".into(),
        });
        assert!(actions
            .app_explanation("Что значит команда «открыть ТГ»?", true)
            .is_none());
        actions.custom.entries.clear();
        actions.custom.entries.push(crate::custom_commands::Entry {
            title: "Мой клиент".into(),
            phrases: "тг".into(),
            kind: crate::custom_commands::Kind::Alias,
            content: "other".into(),
        });
        assert!(actions
            .app_explanation("Что значит открыть ТГ?", false)
            .is_none());
        actions.custom.entries[0].phrases = "приложение тг".into();
        assert!(actions
            .app_explanation("Что значит открыть приложение ТГ?", true)
            .is_none());
    }

    #[test]
    fn conflicting_spoken_apps_use_the_catalog_without_execution() {
        let profile = TestProfile::new();
        let exe = std::env::current_exe().unwrap();
        let apps = [
            "lego",
            "team",
            "telegram",
            "steam",
            "discord",
            "chrome",
            "notepad",
            "calculator",
        ]
        .map(
            |id| serde_json::json!({"id":id, "executable":exe,"args":[],"working_directory":null}),
        );
        std::fs::write(
            profile.path().join("catalog.json"),
            serde_json::to_vec(&serde_json::json!({"applications":apps})).unwrap(),
        )
        .unwrap();
        let mut actions = Actions::open(profile.path()).unwrap();
        for (preview, heard) in [
            ("открой телега", "Откройте Lego."),
            ("а то и телега", "Откройте Lego."),
            ("запусти хором", "Запусти Home."),
            ("запусти хрома", "Запусти Discord."),
            ("то значит открыть хром", "Открыть Chrome."),
            ("открой lego", "Открой Telegram."),
            ("закрой team", "Закрой Steam."),
            ("закрой калькулятор", "Закрой блокнот."),
            ("закрой стим", "Запусти Steam."),
            ("открой стим", "Запусти Discord"),
            ("не закрывай стим", "Закрой Steam."),
            ("что значит открыть телеграм", "Открыть Телеграм."),
        ] {
            assert!(
                actions.disputed_app_request(preview, heard),
                "{preview} / {heard}"
            );
        }
        for (preview, heard) in [
            ("открой телега", "Откройте Telegram."),
            ("а то и телега", "Откройте Telegram."),
            ("запусти хором", "Запусти Chrome."),
            ("открой стима", "Открой Steam."),
            ("запусти хором", "Запусти хором."),
            ("запусти хором", "Что значит запустить Home?"),
            ("открой кот", "Открой Discord."),
            ("за кого есть им", "Закрой Steam."),
            ("не закрывай стим", "Не закрывай Steam."),
            ("открой телега", "Что значит открыть Telegram?"),
            ("закрой team", "Закрой Team."),
        ] {
            assert!(
                !actions.disputed_app_request(preview, heard),
                "{preview} / {heard}"
            );
        }
        actions.custom.entries.push(crate::custom_commands::Entry {
            title: "Тест".into(),
            phrases: "кот".into(),
            kind: crate::custom_commands::Kind::Alias,
            content: "telegram".into(),
        });
        assert!(actions.disputed_app_request("открой кот", "Открой Discord."));
        assert!(!actions.disputed_app_request("открой кот", "Открой Telegram."));
        assert!(actions.disputed_app_request("а то и кот", "Открой Discord."));
        assert!(actions.disputed_app_request("а то и кот", "Открой Здесь Кот."));
        assert!(!actions.disputed_app_request("а то и кот", "Открой Telegram."));
        assert!(!actions.disputed_app_request("открой значит хром", "Открой Chrome."));
        actions.custom.entries.push(crate::custom_commands::Entry {
            title: "Браузер".into(),
            phrases: "хром".into(),
            kind: crate::custom_commands::Kind::Alias,
            content: "chromium-portable".into(),
        });
        assert!(!actions.disputed_app_request("запусти хором", "Запусти хром."));
        assert!(actions.disputed_app_request("запусти хором", "Запусти Chrome."));
        assert!(!actions.disputed_app_request("а то и гугл хром", "Открой Гугл Хром."));
    }

    #[test]
    fn app_open_aliases_share_failure_handling() {
        let profile = TestProfile::new();
        let mut actions = Actions::open(profile.path()).unwrap();
        for verb in [
            "открой",
            "ОТКРОЙ",
            "открыть",
            "откройте",
            "запусти",
            "запустить",
            "запустите",
            "open",
            "LAUNCH",
        ] {
            let result = actions.run_outcome(&format!("{verb} lex_missing_app_qa."), None);
            assert!(
                matches!(result, Some(LocalOutcome { executed: None, .. })),
                "{verb}"
            );
        }
        let journal: serde_json::Value = serde_json::from_slice(
            &std::fs::read(profile.path().join("history/actions.json")).unwrap(),
        )
        .unwrap();
        let receipts = journal["receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), 9);
        for receipt in receipts {
            assert_eq!(receipt["app_id"], "lex_missing_app_qa");
            assert_eq!(receipt["state"], "FAILED");
        }
    }

    #[test]
    fn quick_reads_report_the_canonical_command() {
        let profile = TestProfile::new();
        let mut actions = Actions::open(profile.path()).unwrap();
        for (input, expected) in [
            ("Покажи заметки!", "покажи заметки"),
            ("ПОКАЖИ ЗАДАЧИ.", "покажи задачи"),
            ("покажи напоминания", "покажи напоминания"),
            ("покажи напоминание", "покажи напоминания"),
        ] {
            assert!(matches!(
                actions.run_outcome(input, None).unwrap().executed,
                Some(ExecutedAction::QuickRead(phrase)) if phrase == expected
            ));
        }
        for verb in ["открой", "ОТКРОЙ", "откройте"] {
            let outcome = actions.run_outcome(&format!("{verb} сайт"), None).unwrap();
            assert!(outcome.executed.is_none());
        }
    }
}

pub fn scan_applications(root: &Path) -> io::Result<()> {
    let index = crate::app_catalog::scan_and_cache(root)?;
    let count = index.entries.len();
    let partial = index.partial;
    println!(
        "{}",
        serde_json::json!({"applications":count,"partial":partial})
    );
    Ok(())
}

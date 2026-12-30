use crate::ui_theme::card_surface;
mod controls;
pub(crate) use controls::{combo_style, draw_combo_item, draw_panel_item, install_combo};

use crate::{popup_motion, tray::Command};
use lex_capsule::motion::{Tween, NORMAL, POINTER_LEAVE};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicIsize, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::{
            CreateSolidBrush, DeleteObject, FillRect, GetStockObject, InvalidateRect,
            MapWindowPoints, SetBkMode, SetDCBrushColor, SetTextColor, DC_BRUSH, HDC, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{
                Dialogs::{GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW},
                InitCommonControlsEx, SetScrollInfo, BST_CHECKED, BST_UNCHECKED, DRAWITEMSTRUCT,
                EM_SETSEL, ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, MEASUREITEMSTRUCT, ODT_COMBOBOX,
                TBM_SETPOS, TBM_SETRANGEMAX, TBS_NOTICKS, TRACKBAR_CLASSW,
            },
            HiDpi::GetSystemMetricsForDpi,
            Input::KeyboardAndMouse::{
                EnableWindow, GetAsyncKeyState, GetFocus, IsWindowEnabled, SetFocus, VK_RETURN,
                VK_TAB,
            },
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
};

const MICROPHONE: usize = 401;
const CAPSULE_DISPLAY: usize = 502;
const HOTKEY: usize = 402;
const RECORD_HOTKEY: usize = 424;
const SAVE: usize = 404;
const BROWSE: usize = 406;
const IMPORT: usize = 407;
const SAVE_PALETTE: usize = 410;
const SHORTCUTS: usize = 411;
const IMPORT_SECTION: usize = 412;
const VOICE_HEADING: usize = 413;
const HEADPHONES: usize = 414;
const ACCESSIBILITY_HEADING: usize = 416;
const SPEAK_ANSWERS: usize = 417;
const MODEL_PACKS: usize = 418;
const VOICE_OPTIONS: usize = 419;
const APPEARANCE_OPTIONS: usize = 420;
const ABOUT: usize = 421;
const CHECK_UPDATES: usize = 425;
const GENERAL_HEADING: usize = 422;
const SESSION_SLIDER: usize = 423;
const SESSION_NUMBER: usize = 415;
// Trackbar position query (commctrl.h), omitted by windows 0.54 bindings.
const TBM_GETPOS: u32 = WM_USER;
const VOICE_SLIDER_SPAN: i32 = 32;
const SETTINGS_GROUP_SPAN: i32 = 76 + VOICE_SLIDER_SPAN;
const SHORTCUTS_HEIGHT: i32 = 76;
const IMPORT_HEIGHT: i32 = 80;
const SHORTCUTS_TOP: i32 = 259 + SETTINGS_GROUP_SPAN;
const IMPORT_TOP: i32 = 301 + SETTINGS_GROUP_SPAN;
const CATEGORY: usize = 440;
pub(crate) const INTERFACE: usize = CATEGORY + 5;
pub(crate) const DEVELOPER: usize = CATEGORY + 8;
const CATEGORIES: [&str; 10] = [
    "Общие",
    "Голос и озвучивание",
    "Микрофон",
    "Модели и ИИ",
    "Горячие клавиши",
    "Интерфейс",
    "О приложении",
    "Gaming Copilot",
    "Developer Hub",
    "Безопасность",
];
// Child creation order sets the native Tab order. Keep it aligned with the rail.
const CATEGORY_ORDER: [usize; CATEGORIES.len()] = [0, 1, 2, 3, 4, 5, 7, 8, 9, 6];
const CATEGORY_TITLE: usize = 472;
const CATEGORY_DESCRIPTION: usize = 473;
const VOICE_GROUP: usize = 474;
const APPEARANCE_GROUP: usize = 477;
const SUPPORT_GROUP: usize = 478;
const DESCRIPTIONS: [&str; 10] = [
    "Основные параметры работы LEX",
    "Озвучивание и управление голосовой сессией",
    "Устройство записи и голосовое прерывание",
    "Локальные модели и место на диске",
    "Клавиши активации, диктовки и команд",
    "Оформление и скорость интерфейса",
    "Справка, обновления и перенос бесед",
    "Игровые карточки, состояние игры и показатели",
    "Управление инструментами разработчика",
    "Разрешения приложений на использование микрофона",
];
const CATEGORY_ACTION: usize = 480;
const DEVELOPER_TAB: usize = 503;
const WINDOWS_STARTUP: usize = 498;
const WINDOWS_MOTION: usize = 499;
const WINDOWS_SCALE: usize = 500;
const SETTINGS_SCROLLBAR: usize = 501;
const WINDOWS_PREFERENCES: [(usize, PCWSTR, PCWSTR); 3] = [
    (
        WINDOWS_STARTUP,
        w!("Автозапуск"),
        w!("ms-settings:startupapps"),
    ),
    (
        WINDOWS_MOTION,
        w!("Уменьшение движения"),
        w!("ms-settings:easeofaccess-visualeffects"),
    ),
    (
        WINDOWS_SCALE,
        w!("Масштаб дисплея"),
        w!("ms-settings:display"),
    ),
];
const CATEGORY_ICONS: [usize; 10] = [
    controls::ICON_SETTINGS,
    controls::ICON_VOICE,
    controls::ICON_VOICE,
    controls::ICON_TOOLS,
    controls::ICON_CODE,
    controls::ICON_LAYOUT,
    controls::ICON_DOCS,
    controls::ICON_GAME,
    controls::ICON_CODE,
    controls::ICON_VOICE,
];
const MOTION_TIMER: usize = 2;
const FRAME_MS: u32 = 16;
const REVEAL_SCROLL_FOCUS: u32 = WM_APP + 1;

fn feedback_top(category: usize) -> i32 {
    match category {
        0 => 412,
        1 => 309,
        5 => 390,
        _ => 284,
    }
}

fn content_end(category: usize, shortcuts: i32, import: i32, feedback: bool) -> i32 {
    if feedback {
        return feedback_top(category) + 46;
    }
    // Keep the empty feedback slot from creating overflow by itself.
    match category {
        0 => 403,
        1 => 303,
        2 => 249,
        4 => (196 + shortcuts).max(194),
        5 => 382,
        6 => (202 + import).max(200),
        _ => 162,
    }
}

pub(crate) fn is_disclosure(id: usize) -> bool {
    matches!(id, SHORTCUTS | IMPORT_SECTION)
}

pub(crate) fn settings_key(settings: HWND, msg: &MSG) -> bool {
    if settings.0 == 0 {
        return false;
    }
    unsafe {
        if !IsWindowVisible(settings).as_bool() {
            return false;
        }
        if recording_hotkey() && capture_key(settings, msg) {
            return true;
        }
        if msg.message != WM_KEYDOWN {
            return false;
        }
        let parent = GetParent(settings);
        if msg.wParam.0 == usize::from(VK_TAB.0)
            && (msg.hwnd == parent || IsChild(parent, msg.hwnd).as_bool())
        {
            return IsDialogMessageW(parent, msg).as_bool();
        }
        if msg.wParam.0 == usize::from(VK_RETURN.0)
            && GetParent(msg.hwnd) == settings
            && (is_disclosure(GetDlgCtrlID(msg.hwnd) as usize)
                || (CATEGORY..CATEGORY + CATEGORIES.len())
                    .contains(&(GetDlgCtrlID(msg.hwnd) as usize))
                || matches!(
                    GetDlgCtrlID(msg.hwnd) as usize,
                    MODEL_PACKS
                        | VOICE_OPTIONS
                        | APPEARANCE_OPTIONS
                        | ABOUT
                        | CHECK_UPDATES
                        | RECORD_HOTKEY
                        | CATEGORY_ACTION
                        | WINDOWS_STARTUP
                        | WINDOWS_MOTION
                        | WINDOWS_SCALE
                ))
        {
            if msg.lParam.0 & (1 << 30) == 0 {
                SendMessageW(msg.hwnd, BM_CLICK, WPARAM(0), LPARAM(0));
            }
            return true;
        }
    }
    false
}

const RIGHT_CONTROL: i32 = 0xA3;
static RECORDING_OWNER: AtomicIsize = AtomicIsize::new(0);

pub(crate) fn recording_hotkey() -> bool {
    let owner = RECORDING_OWNER.load(Ordering::Acquire);
    owner != 0 && unsafe { GetForegroundWindow() }.0 == owner
}
pub(crate) const PALETTE_DEFAULT: &str = "Ctrl+Space";
pub(crate) const PALETTE_ALTERNATE: &str = "Alt+Shift+Space";

pub(crate) fn palette_shortcut(root: &Path) -> String {
    crate::user_profile::palette_shortcut(root)
}

pub(crate) fn palette_chord(value: &str) -> io::Result<(u32, u32)> {
    let mut modifiers = 0;
    let mut key = None;
    for code in parse_hotkey(value)? {
        match code {
            0x12 => modifiers |= 1,
            0x11 => modifiers |= 2,
            0x10 => modifiers |= 4,
            0x5b => modifiers |= 8,
            code if key.is_none()
                && (matches!(code, 0x20 | 0x30..=0x39 | 0x41..=0x5a | 0x70..=0x87)) =>
            {
                key = Some(code as u32)
            }
            _ => {
                return Err(io::Error::other(
                    "Палитра: укажите одну основную клавишу, например Ctrl+Space или Ctrl+Shift+K.",
                ))
            }
        }
    }
    key.filter(|_| modifiers != 0)
        .map(|key| (modifiers, key))
        .ok_or_else(|| {
            io::Error::other("Палитра: добавьте Ctrl, Alt, Shift или Win и одну основную клавишу.")
        })
}

#[cfg(test)]
mod palette_tests {
    use super::*;

    #[test]
    fn recording_preserves_a_single_right_modifier_and_canonicalizes_chords() {
        let msg = MSG {
            wParam: WPARAM(0x11),
            lParam: LPARAM(1 << 24),
            ..Default::default()
        };
        let code = captured_key(&msg);
        assert_eq!(captured_label(code, false).as_deref(), Some("Right Ctrl"));
        assert_eq!(captured_label(code, true).as_deref(), Some("Ctrl"));
        assert_eq!(captured_label(0x78, false).as_deref(), Some("F9"));
        assert!(captured_label(0x09, false).is_none());
        assert_eq!(parse_hotkey("Right Ctrl").unwrap(), [RIGHT_CONTROL]);
    }
    #[test]
    fn palette_shortcuts_require_modifiers_and_one_main_key() {
        assert_eq!(palette_chord("Shift+Ctrl+K").unwrap(), (6, 0x4b));
        for text in ["K", "Ctrl", "Right Alt", "Ctrl+K+L", "Ctrl+Ctrl+K"] {
            assert!(palette_chord(text).is_err(), "{text}");
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub capsule_display: String,
    pub microphone: Option<String>,
    pub hotkey: String,
    pub interrupt_in_headphones: bool,
    pub voice_session_seconds: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            microphone: None,
            capsule_display: String::new(),
            hotkey: "Right Alt".into(),
            interrupt_in_headphones: false,
            voice_session_seconds: 12,
        }
    }
}

impl Settings {
    pub(crate) const MAX_SESSION_SECONDS: u16 = 60;

    pub(crate) fn voice_session_seconds(&self) -> u16 {
        self.voice_session_seconds.min(Self::MAX_SESSION_SECONDS)
    }

    pub(crate) fn load(root: &Path) -> io::Result<Self> {
        crate::user_profile::read_input(root)
    }
}

pub(crate) fn parse_hotkey(value: &str) -> io::Result<Vec<i32>> {
    let mut keys = Vec::new();
    for part in value.split('+') {
        let name = part
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        let key = match name.as_str() {
            "RIGHT ALT" => 0xA5,
            "LEFT ALT" => 0xA4,
            "RIGHT CTRL" => RIGHT_CONTROL,
            "LEFT CTRL" => 0xA2,
            "RIGHT SHIFT" => 0xA1,
            "LEFT SHIFT" => 0xA0,
            "CTRL" => 0x11,
            "ALT" => 0x12,
            "SHIFT" => 0x10,
            "WIN" => 0x5B,
            "SPACE" => 0x20,
            "ENTER" => 0x0D,
            "ESC" => 0x1B,
            "CAPS LOCK" => 0x14,
            "SCROLL LOCK" => 0x91,
            "PAUSE" => 0x13,
            name if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() => {
                i32::from(name.as_bytes()[0])
            }
            name => name
                .strip_prefix('F')
                .and_then(|n| n.parse::<i32>().ok())
                .filter(|n| (1..=24).contains(n))
                .map(|n| 0x6F + n)
                .ok_or_else(|| {
                    io::Error::other("Неизвестная клавиша. Примеры: Right Alt, F8, Ctrl+Space.")
                })?,
        };
        if keys.contains(&key) || keys.len() == 4 {
            return Err(io::Error::other(
                "Укажите от одной до четырёх разных клавиш.",
            ));
        }
        keys.push(key);
    }
    Ok(keys)
}

pub(crate) fn key_down(keys: &[i32]) -> bool {
    !recording_hotkey()
        && !keys.is_empty()
        && keys.iter().all(|&key| unsafe { GetAsyncKeyState(key) < 0 })
}

pub(crate) fn dictation_key_down() -> bool {
    !recording_hotkey() && unsafe { GetAsyncKeyState(RIGHT_CONTROL) < 0 }
}

pub(crate) fn dictation_chord_has_other_key() -> bool {
    // Skip mouse buttons and the generic Ctrl state, which mirrors Right Ctrl.
    (0x08..=0xFE)
        .any(|key| key != RIGHT_CONTROL && key != 0x11 && unsafe { GetAsyncKeyState(key) < 0 })
}

pub(crate) use crate::notification_service::Feedback;

struct Panel {
    sender: UnboundedSender<Command>,
    tray: HWND,
    feedback: Feedback,
    microphones: Vec<String>,
    mic: HWND,
    display: HWND,
    displays: Vec<String>,
    headphones: HWND,
    speech: HWND,
    models: crate::model_packs::Store,
    session_timeout: HWND,
    session_slider: HWND,
    key: HWND,
    recorded: Option<RecordedKeys>,
    palette_key: HWND,
    file: HWND,
    status: HWND,
    displayed: String,
    custom_colors: bool,
    category: usize,
    widgets: Vec<(HWND, Block, [i32; 4])>,
    shortcuts: Disclosure,
    import: Disclosure,
    dpi: i32,
    scrollbar: HWND,
    scroll: i32,
    scroll_extent: i32,
    scroll_inset: i32,
    wheel_remainder: i32,
}

#[derive(Default)]
struct RecordedKeys {
    pressed: Vec<u32>,
    chord: Vec<u32>,
}

fn captured_key(msg: &MSG) -> u32 {
    let extended = msg.lParam.0 & (1 << 24) != 0;
    match msg.wParam.0 as u32 {
        0x10 if (msg.lParam.0 >> 16) & 0xff == 0x36 => 0xa1,
        0x10 => 0xa0,
        0x11 if extended => 0xa3,
        0x11 => 0xa2,
        0x12 if extended => 0xa5,
        0x12 => 0xa4,
        vk => vk,
    }
}

fn captured_label(vk: u32, chord: bool) -> Option<String> {
    let name = match vk {
        0xa0..=0xa1 if chord => "Shift",
        0xa2..=0xa3 if chord => "Ctrl",
        0xa4..=0xa5 if chord => "Alt",
        0xa0 => "Left Shift",
        0xa1 => "Right Shift",
        0xa2 => "Left Ctrl",
        0xa3 => "Right Ctrl",
        0xa4 => "Left Alt",
        0xa5 => "Right Alt",
        0x5b | 0x5c => "Win",
        0x20 => "Space",
        0x0d => "Enter",
        0x14 => "Caps Lock",
        0x91 => "Scroll Lock",
        0x13 => "Pause",
        0x30..=0x39 | 0x41..=0x5a => return char::from_u32(vk).map(|c| c.to_string()),
        0x70..=0x87 => return Some(format!("F{}", vk - 0x6f)),
        _ => return None,
    };
    Some(name.to_owned())
}

unsafe fn capture_key(window: HWND, msg: &MSG) -> bool {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut Panel;
    if panel.is_null() {
        return false;
    }
    let panel = unsafe { &mut *panel };
    if msg.hwnd != panel.key && msg.hwnd != unsafe { GetDlgItem(window, RECORD_HOTKEY as i32) } {
        return false;
    }
    let down = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
    if !down && !matches!(msg.message, WM_KEYUP | WM_SYSKEYUP) {
        return false;
    }
    let Some(recording) = &mut panel.recorded else {
        return false;
    };
    let key = captured_key(msg);
    if down && (key == 0x1b || key == 0x09) {
        panel.stop_recording(window, None);
        return key == 0x1b;
    }
    if down && captured_label(key, false).is_some() && !recording.pressed.contains(&key) {
        recording.pressed.push(key);
        if !recording.chord.contains(&key) {
            recording.chord.push(key);
        }
    }
    if !down {
        recording.pressed.retain(|&vk| vk != key);
        if recording.pressed.is_empty() && !recording.chord.is_empty() {
            let multi = recording.chord.len() > 1;
            let text = recording
                .chord
                .iter()
                .filter_map(|&vk| captured_label(vk, multi))
                .collect::<Vec<_>>()
                .join("+");
            let valid = parse_hotkey(&text).is_ok();
            panel.stop_recording(window, valid.then_some(text));
            if !valid {
                panel.feedback.set("Укажите до четырёх разных клавиш.");
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq)]
enum Block {
    Voice,
    ShortcutsHeader,
    Shortcuts,
    ImportHeader,
    Import,
    Feedback,
}

pub(crate) fn set_speech(settings: HWND, enabled: bool) {
    unsafe {
        let checkbox = GetDlgItem(settings, SPEAK_ANSWERS as i32);
        if checkbox.0 != 0 {
            let check = if enabled { BST_CHECKED } else { BST_UNCHECKED };
            SendMessageW(checkbox, BM_SETCHECK, WPARAM(check.0 as usize), LPARAM(0));
        }
    }
}

struct Disclosure {
    viewport: HWND,
    open: bool,
    motion: Tween,
}

impl Disclosure {
    fn new(viewport: HWND) -> Self {
        Self {
            viewport,
            open: false,
            motion: Tween::new(Instant::now()),
        }
    }

    fn height(&self, now: Instant, full_height: i32) -> i32 {
        (self.motion.sample(now) * full_height as f32).round() as i32
    }
}

pub(crate) fn embed(
    owner: HWND,
    tray: HWND,
    root: &Path,
    sender: UnboundedSender<Command>,
    feedback: Feedback,
    speech_enabled: bool,
    models: crate::model_packs::Store,
) -> HWND {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else {
            return HWND::default();
        };
        let instance = HINSTANCE(module.0);
        let class = w!("LexNativeInputSettings");
        RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: class,
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),

            ..Default::default()
        });
        let viewport_class = w!("LexNativeSettingsDisclosure");
        RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: viewport_class,
            lpfnWndProc: Some(viewport_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        });
        let window = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            class,
            w!("LEX Native · Настройки"),
            WS_CHILD | WS_CLIPCHILDREN,
            0,
            0,
            710,
            480,
            owner,
            None,
            instance,
            None,
        );
        if window.0 == 0 {
            return HWND::default();
        }
        let edit = WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP | WS_BORDER;
        let mut widgets = Vec::new();
        let mut viewports = [HWND::default(); 2];
        use Block::*;
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let mut control = |class, label, flags, id, block, rect: [i32; 4]| {
            let section = match block {
                Shortcuts => Some((0, SHORTCUTS_TOP)),
                Import => Some((1, IMPORT_TOP)),
                _ => None,
            };
            let (parent, top) = if let Some((index, top)) = section {
                let viewport = &mut viewports[index];
                if viewport.0 == 0 {
                    *viewport = CreateWindowExW(
                        WS_EX_CONTROLPARENT,
                        viewport_class,
                        w!(""),
                        WS_CHILD | WS_DISABLED | WS_CLIPCHILDREN,
                        0,
                        top,
                        710,
                        0,
                        window,
                        None,
                        instance,
                        None,
                    );
                }
                (*viewport, top)
            } else {
                (window, 0)
            };
            let [x, y, width, height] = rect;
            let y = y + if block == Voice {
                0
            } else {
                SETTINGS_GROUP_SPAN
            };
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                label,
                WS_CHILD | flags,
                x,
                y - top,
                width,
                height,
                parent,
                HMENU(id),
                instance,
                None,
            );
            widgets.push((hwnd, block, [x, y, width, height]));
            hwnd
        };
        control(
            w!("STATIC"),
            w!("Голосовой ввод"),
            WINDOW_STYLE(0),
            VOICE_HEADING as isize,
            Voice,
            [16, 14, 260, 25],
        );
        control(
            w!("STATIC"),
            w!("Микрофон"),
            WINDOW_STYLE(0),
            0,
            Voice,
            [16, 48, 170, 24],
        );
        let display = control(
            w!("COMBOBOX"),
            w!(""),
            WINDOW_STYLE(CBS_DROPDOWNLIST as u32)
                | WS_VSCROLL
                | WS_TABSTOP
                | controls::combo_style(),
            CAPSULE_DISPLAY as isize,
            Voice,
            [0, 0, 1, 1],
        );
        let mic = control(
            w!("COMBOBOX"),
            w!(""),
            WINDOW_STYLE(CBS_DROPDOWNLIST as u32)
                | WS_VSCROLL
                | WS_TABSTOP
                | controls::combo_style(),
            MICROPHONE as isize,
            Voice,
            [190, 44, 504, 200],
        );
        control(
            w!("STATIC"),
            w!("Удерживать для речи"),
            WINDOW_STYLE(0),
            0,
            Voice,
            [16, 84, 170, 24],
        );
        let key = control(
            w!("EDIT"),
            w!(""),
            edit | WINDOW_STYLE(ES_CENTER as u32),
            HOTKEY as isize,
            Voice,
            [190, 80, 176, 27],
        );
        control(
            w!("BUTTON"),
            w!("Записать…"),
            button,
            RECORD_HOTKEY as isize,
            Voice,
            [374, 80, 116, 27],
        );
        let headphones = control(
            w!("BUTTON"),
            w!("Голосовой «Стоп» в наушниках"),
            WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP,
            HEADPHONES as isize,
            Voice,
            [16, 111, 300, 30],
        );
        control(
            w!("STATIC"),
            w!("Сессия, сек.  ·  0 — выкл."),
            WINDOW_STYLE(0),
            0,
            Voice,
            [16, 153, 170, 24],
        );
        let session_timeout = control(
            w!("EDIT"),
            w!(""),
            edit | WINDOW_STYLE(ES_NUMBER as u32),
            SESSION_NUMBER as isize,
            Voice,
            [466, 147, 64, 30],
        );
        control(
            w!("BUTTON"),
            w!("Сохранить"),
            button,
            SAVE as isize,
            Voice,
            [550, 147, 124, 30],
        );
        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        });
        let session_slider = control(
            TRACKBAR_CLASSW,
            w!("Длительность голосовой сессии, 0–60 секунд"),
            WINDOW_STYLE(TBS_NOTICKS) | WS_TABSTOP,
            SESSION_SLIDER as isize,
            Voice,
            [190, 147, 264, 29],
        );
        SendMessageW(
            session_slider,
            TBM_SETRANGEMAX,
            WPARAM(1),
            LPARAM(Settings::MAX_SESSION_SECONDS as isize),
        );

        control(
            w!("STATIC"),
            w!("Озвучивание и модели"),
            WINDOW_STYLE(0),
            ACCESSIBILITY_HEADING as isize,
            Voice,
            [16, 157 + VOICE_SLIDER_SPAN, 390, 25],
        );
        for (id, label, _) in WINDOWS_PREFERENCES {
            control(w!("BUTTON"), label, button, id as isize, Voice, [0; 4]);
        }
        let developer = control(
            w!("BUTTON"),
            w!("Показывать Developer в навигации"),
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            DEVELOPER_TAB as isize,
            Voice,
            [0, 0, 1, 1],
        );
        let speech = control(
            w!("BUTTON"),
            w!("Озвучивать ответы"),
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            SPEAK_ANSWERS as isize,
            Voice,
            [16, 186 + VOICE_SLIDER_SPAN, 260, 30],
        );
        control(
            w!("BUTTON"),
            w!("Менеджер моделей…"),
            button,
            MODEL_PACKS as isize,
            Voice,
            [264, 186 + VOICE_SLIDER_SPAN, 196, 30],
        );
        control(
            w!("STATIC"),
            w!("Общие"),
            WINDOW_STYLE(0),
            GENERAL_HEADING as isize,
            Voice,
            [16, 228 + VOICE_SLIDER_SPAN, 260, 25],
        );
        control(
            w!("BUTTON"),
            w!("Пробуждение и микрофон"),
            button,
            VOICE_OPTIONS as isize,
            Voice,
            [16, 253 + VOICE_SLIDER_SPAN, 200, 32],
        );
        control(
            w!("BUTTON"),
            w!("Эффекты и скорость"),
            button,
            APPEARANCE_OPTIONS as isize,
            Voice,
            [232, 253 + VOICE_SLIDER_SPAN, 190, 32],
        );
        control(
            w!("BUTTON"),
            w!("Обновления"),
            button,
            CHECK_UPDATES as isize,
            Voice,
            [438, 253 + VOICE_SLIDER_SPAN, 154, 32],
        );
        control(
            w!("BUTTON"),
            w!("Справка"),
            button,
            ABOUT as isize,
            Voice,
            [438, 253 + VOICE_SLIDER_SPAN, 154, 32],
        );
        control(
            w!("BUTTON"),
            w!("▸  Сочетания клавиш"),
            button,
            SHORTCUTS as isize,
            ShortcutsHeader,
            [16, 225, 678, 34],
        );
        control(
            w!("STATIC"),
            w!("Например: Right Alt, F8 или Ctrl+Space"),
            WINDOW_STYLE(0),
            0,
            Shortcuts,
            [16, 298, 678, 20],
        );
        control(
            w!("STATIC"),
            w!("Клавиша палитры"),
            WINDOW_STYLE(0),
            0,
            Shortcuts,
            [16, 272, 170, 24],
        );
        let palette_key = control(
            w!("EDIT"),
            w!(""),
            edit,
            409,
            Shortcuts,
            [190, 267, 354, 27],
        );
        control(
            w!("BUTTON"),
            w!("Применить"),
            button,
            SAVE_PALETTE as isize,
            Shortcuts,
            [554, 265, 140, 30],
        );
        control(
            w!("STATIC"),
            w!("Диктовка: удерживать Right Ctrl    ·    Капсула: Ctrl+Shift+F10"),
            WINDOW_STYLE(0),
            0,
            Shortcuts,
            [16, 315, 678, 22],
        );
        control(
            w!("BUTTON"),
            w!("▸  Импорт бесед"),
            button,
            IMPORT_SECTION as isize,
            ImportHeader,
            [16, 267, 678, 34],
        );
        control(
            w!("STATIC"),
            w!("Архив Python LEX"),
            WINDOW_STYLE(0),
            0,
            Import,
            [16, 313, 170, 24],
        );
        let file = control(w!("EDIT"), w!(""), edit, 405, Import, [190, 309, 388, 27]);
        control(
            w!("BUTTON"),
            w!("Обзор…"),
            button,
            BROWSE as isize,
            Import,
            [588, 309, 106, 27],
        );
        control(
            w!("BUTTON"),
            w!("Импортировать беседы"),
            button,
            IMPORT as isize,
            Import,
            [494, 344, 200, 30],
        );
        let status = control(
            w!("STATIC"),
            w!(""),
            WINDOW_STYLE(0),
            408,
            Feedback,
            [16, 312, 678, 48],
        );
        for index in CATEGORY_ORDER {
            control(
                w!("BUTTON"),
                PCWSTR(wide(CATEGORIES[index]).as_ptr()),
                button,
                (CATEGORY + index) as isize,
                Voice,
                [0, 0, 1, 1],
            );
        }
        control(
            w!("STATIC"),
            w!("Общие"),
            WINDOW_STYLE(0),
            CATEGORY_TITLE as isize,
            Voice,
            [0, 0, 1, 1],
        );
        control(
            w!("STATIC"),
            w!("Основные параметры работы LEX"),
            WINDOW_STYLE(0),
            CATEGORY_DESCRIPTION as isize,
            Voice,
            [0, 0, 1, 1],
        );
        for (id, label) in [
            (VOICE_GROUP, "Голос"),
            (APPEARANCE_GROUP, "Внешний вид и модели"),
            (SUPPORT_GROUP, "Приложение"),
        ] {
            control(
                w!("STATIC"),
                PCWSTR(wide(label).as_ptr()),
                WINDOW_STYLE(0),
                id as isize,
                Voice,
                [0, 0, 1, 1],
            );
        }
        control(
            w!("BUTTON"),
            w!(""),
            button,
            CATEGORY_ACTION as isize,
            Voice,
            [0, 0, 1, 1],
        );
        if [
            developer,
            mic,
            display,
            headphones,
            speech,
            session_timeout,
            session_slider,
            key,
            palette_key,
            file,
            status,
            viewports[0],
            viewports[1],
        ]
        .iter()
        .any(|handle| handle.0 == 0)
        {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        let settings = Settings::load(root).unwrap_or_default();
        SendMessageW(
            session_slider,
            TBM_SETPOS,
            WPARAM(1),
            LPARAM(settings.voice_session_seconds() as isize),
        );
        set_speech(window, speech_enabled);
        let mut microphones = lex_audio::device::microphones().unwrap_or_default();
        if let Some(name) = &settings.microphone {
            if !microphones.contains(name) {
                microphones.push(name.clone());
            }
        }
        let mut displays = Vec::new();
        let mut add_display = |device: String, caption: &str| {
            let index = SendMessageW(
                display,
                CB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(caption).as_ptr() as isize),
            )
            .0;
            if index >= 0 {
                displays.insert(index as usize, device);
            }
        };
        add_display(String::new(), "Капсула · На экране запуска");
        add_display("active".into(), "Капсула · Следовать за активным окном");
        for (i, monitor) in lex_capsule::monitors()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
        {
            if let Some(device) = monitor.device_name() {
                let number = device
                    .trim_start_matches(r"\\.\DISPLAY")
                    .parse::<usize>()
                    .unwrap_or(i + 1);
                let primary = if monitor.primary {
                    " · основной"
                } else {
                    ""
                };
                add_display(
                    device,
                    &format!(
                        "Капсула · Экран {number} · {}×{}{primary}",
                        monitor.right - monitor.left,
                        monitor.bottom - monitor.top
                    ),
                );
            }
        }
        let selection = displays
            .iter()
            .position(|id| id == &settings.capsule_display)
            .unwrap_or_else(|| {
                let index = displays.len();
                SendMessageW(
                    display,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(wide("Капсула · Выбранный экран отключён").as_ptr() as isize),
                );
                displays.push(settings.capsule_display.clone());
                index
            });
        SendMessageW(display, CB_SETCURSEL, WPARAM(selection), LPARAM(0));
        let add = |text: &str| {
            SendMessageW(
                mic,
                CB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(text).as_ptr() as isize),
            );
        };
        add("Устройство Windows по умолчанию");
        for name in &microphones {
            add(name);
        }
        let selection = settings
            .microphone
            .as_ref()
            .and_then(|name| microphones.iter().position(|mic| mic == name))
            .map_or(0, |index| index + 1);
        SendMessageW(mic, CB_SETCURSEL, WPARAM(selection), LPARAM(0));
        let checked = if settings.interrupt_in_headphones {
            BST_CHECKED
        } else {
            BST_UNCHECKED
        };
        SendMessageW(
            headphones,
            BM_SETCHECK,
            WPARAM(checked.0 as usize),
            LPARAM(0),
        );
        set_text(key, &settings.hotkey);
        set_text(
            session_timeout,
            &settings.voice_session_seconds().to_string(),
        );
        set_text(palette_key, &palette_shortcut(root));
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            set_text(
                file,
                &PathBuf::from(base)
                    .join("Lex/conversations.sqlite3")
                    .to_string_lossy(),
            );
        }
        controls::install_combo(mic);
        controls::install_combo(display);
        for field in [key, session_timeout, palette_key, file] {
            controls::install_edit(field);
        }
        SendMessageW(
            developer,
            BM_SETCHECK,
            WPARAM(usize::from(crate::workspace::developer_visible(root))),
            LPARAM(0),
        );
        controls::install(developer, controls::Kind::Switch);
        controls::install(speech, controls::Kind::Switch);
        controls::install(headphones, controls::Kind::Checkbox);
        controls::install(session_slider, controls::Kind::Slider);
        let scrollbar = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("SCROLLBAR"),
            w!("Прокрутка настроек"),
            WS_CHILD | WINDOW_STYLE(SBS_VERT as u32),
            0,
            0,
            0,
            0,
            window,
            HMENU(SETTINGS_SCROLLBAR as isize),
            instance,
            None,
        );
        if scrollbar.0 != 0 {
            let _ = SetWindowSubclass(scrollbar, Some(settings_scrollbar_proc), 1, 0);
        }
        for &(child, _, _) in &widgets {
            if GetWindowLongPtrW(child, GWL_STYLE) as u32 & WS_TABSTOP.0 != 0 {
                let _ = SetWindowSubclass(child, Some(scroll_focus_proc), 1, window.0 as usize);
            }
        }
        let mut panel = Box::new(Panel {
            sender,
            tray,
            feedback,
            microphones,
            mic,
            display,
            displays,
            headphones,
            speech,
            models,
            session_timeout,
            session_slider,
            key,
            recorded: None,
            palette_key,
            file,
            status,
            displayed: String::new(),
            custom_colors: controls::custom_colors(),
            category: 0,
            widgets,
            shortcuts: Disclosure::new(viewports[0]),
            import: Disclosure::new(viewports[1]),
            dpi: 0,
            scrollbar,
            scroll: 0,
            scroll_extent: 0,
            scroll_inset: 0,
            wheel_remainder: 0,
        });
        set_text(GetDlgItem(window, CATEGORY as i32), "●   Общие");
        panel.layout(window, Instant::now(), true);
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(panel) as isize);
        SetTimer(window, 1, 150, None);
        window
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn set_text(window: HWND, text: &str) {
    unsafe {
        let _ = SetWindowTextW(window, PCWSTR(wide(text).as_ptr()));
    }
}

fn get_text(window: HWND, limit: usize) -> String {
    let mut data = vec![0; limit + 1];
    let size = unsafe { GetWindowTextW(window, &mut data) }.max(0) as usize;
    String::from_utf16_lossy(&data[..size]).trim().into()
}

impl Panel {
    fn layout(&mut self, window: HWND, now: Instant, resize: bool) {
        unsafe {
            let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
            let px = |x| x * dpi / 96;
            let mut rect = RECT::default();
            let _ = GetClientRect(window, &mut rect);
            let shortcuts = self.shortcuts.height(now, SHORTCUTS_HEIGHT);
            let import = self.import.height(now, IMPORT_HEIGHT);
            let step = ((rect.bottom * 96 / dpi - 36) / CATEGORY_ORDER.len() as i32).clamp(25, 40);
            let rail_end = 13 + CATEGORY_ORDER.len() as i32 * step;
            let end = content_end(self.category, shortcuts, import, !self.displayed.is_empty());
            let extent = px(end.max(rail_end) + 10);
            // Reserve space inside the child pane rather than adding a nonclient frame.
            let inset = if extent > rect.bottom && self.scrollbar.0 != 0 {
                GetSystemMetricsForDpi(SM_CXVSCROLL, dpi as u32).max(1) + px(4)
            } else {
                0
            };
            let previous_scroll = self.scroll;
            self.scroll = self.scroll.clamp(0, (extent - rect.bottom).max(0));
            let position_all =
                resize || self.scroll_inset != inset || previous_scroll != self.scroll;
            if (position_all || self.scroll_extent != extent) && self.scrollbar.0 != 0 {
                let flags = SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | if inset > 0 {
                        SWP_SHOWWINDOW
                    } else {
                        SWP_HIDEWINDOW
                    };
                let width = inset.saturating_sub(px(4));
                let _ = SetWindowPos(
                    self.scrollbar,
                    None,
                    rect.right - width,
                    0,
                    width,
                    rect.bottom,
                    flags,
                );
                let info = SCROLLINFO {
                    cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                    fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                    nMin: 0,
                    nMax: extent - 1,
                    nPage: rect.bottom.max(0) as u32,
                    nPos: self.scroll,
                    ..Default::default()
                };
                SetScrollInfo(self.scrollbar, SB_CTL, &info, !controls::custom_colors());
                if inset > 0 {
                    let _ = InvalidateRect(self.scrollbar, None, false);
                }
            }
            self.scroll_extent = extent;
            self.scroll_inset = inset;
            let total = ((rect.right - inset) * 96 / dpi).max(1);
            let rail = (total * 24 / 100).clamp(177, 292);
            let start = rail + 18;
            let available = (total - start - 10).max(1);
            let right_delta = available - 710;
            let label_delta = if available < 640 { -44 } else { 0 };
            for (section, y, height) in [
                (
                    &self.shortcuts,
                    196,
                    if self.category == 4 { shortcuts } else { 0 },
                ),
                (
                    &self.import,
                    202,
                    if self.category == 6 { import } else { 0 },
                ),
            ] {
                let _ = SetWindowPos(
                    section.viewport,
                    None,
                    px(start),
                    px(y) - self.scroll,
                    px(available),
                    px(height),
                    SWP_NOZORDER
                        | SWP_NOACTIVATE
                        | if height > 0 {
                            SWP_SHOWWINDOW
                        } else {
                            SWP_HIDEWINDOW
                        },
                );
                let enabled = section.open && !section.motion.running(now);
                if IsWindowEnabled(section.viewport).as_bool() != enabled {
                    let _ = EnableWindow(section.viewport, enabled);
                }
            }
            for &(child, block, [x, y, width, height]) in &self.widgets {
                if !position_all && !matches!(block, Block::ImportHeader | Block::Feedback) {
                    continue;
                }
                let id = GetDlgCtrlID(child) as usize;
                if dpi != self.dpi {
                    let font = if id == CATEGORY_TITLE {
                        crate::typography::at(child, lex_capsule::typography::Role::Title)
                    } else if matches!(
                        id,
                        VOICE_GROUP
                            | APPEARANCE_GROUP
                            | SUPPORT_GROUP
                            | VOICE_HEADING
                            | ACCESSIBILITY_HEADING
                            | GENERAL_HEADING
                    ) {
                        crate::typography::at(child, lex_capsule::typography::Role::Heading)
                    } else {
                        crate::typography::control(child)
                    };
                    SendMessageW(child, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
                }
                let [x, y, width, height] = if let Some(row) = CATEGORY_ORDER
                    .iter()
                    .position(|category| CATEGORY + category == id)
                {
                    [10, 15 + row as i32 * step, rail - 20, step - 2]
                } else if id == CATEGORY_TITLE {
                    [start + 65, 12, available - 76, 34]
                } else if id == CATEGORY_DESCRIPTION {
                    [start + 65, 45, available - 76, 28]
                } else if matches!(block, Block::Shortcuts | Block::Import) {
                    let top = if block == Block::Shortcuts {
                        SHORTCUTS_TOP
                    } else {
                        IMPORT_TOP
                    };
                    let (x, width) = match id {
                        SAVE_PALETTE | BROWSE | IMPORT => (x + right_delta, width),
                        405 | 409 => (x + label_delta, width + right_delta - label_delta),
                        _ if width >= 500 => (x, width + right_delta),
                        _ => (x, width + label_delta),
                    };
                    [x, y - top, width, height]
                } else {
                    let col = (available - 36) / 2;
                    let w = available - 24;
                    let geometry = match (self.category, id) {
                        (0, VOICE_GROUP) => Some([12, 76, w, 24]),
                        (0, VOICE_OPTIONS) => Some([10, 102, col + 2, 66]),
                        (0, SPEAK_ANSWERS) => Some([22 + col, 102, col + 2, 66]),
                        (0, APPEARANCE_GROUP) => Some([12, 192, w, 26]),
                        (0, APPEARANCE_OPTIONS) => Some([10, 222, col + 2, 66]),
                        (0, MODEL_PACKS) => Some([22 + col, 222, col + 2, 66]),
                        (0, SUPPORT_GROUP) => Some([12, 308, w, 24]),
                        (0, WINDOWS_STARTUP) => Some([10, 337, col + 2, 66]),
                        (0, CHECK_UPDATES) => Some([22 + col, 337, col + 2, 66]),
                        (1, SPEAK_ANSWERS) => Some([12, 87, w, 70]),
                        (1, VOICE_OPTIONS) => Some([154, 267, w - 142, 36]),
                        (1, 0) if y == 153 => Some([12, 183, w, 24]),
                        (1, SESSION_SLIDER) => Some([12, 216, w - 84, 33]),
                        (1, SESSION_NUMBER) => Some([w - 56, 216, 66, 33]),
                        (1 | 2 | 4 | 5, SAVE) => Some([
                            12,
                            match self.category {
                                1 => 267,
                                4 => 124,
                                5 => 350,
                                _ => 217,
                            },
                            130,
                            32,
                        ]),
                        (2, MICROPHONE) => Some([12, 88, w, 200]),
                        (2, HEADPHONES) => Some([12, 145, w, 36]),
                        (3, MODEL_PACKS) => Some([12, 88, w, 74]),
                        (4, HOTKEY) => Some([12, 83, col, 30]),
                        (4, RECORD_HOTKEY) => Some([24 + col, 83, col, 30]),
                        (4, SHORTCUTS) => Some([12, 162, w, 32]),
                        (5, APPEARANCE_OPTIONS) => Some([12, 88, w, 64]),
                        (5, WINDOWS_MOTION) => Some([12, 162, w, 64]),
                        (5, WINDOWS_SCALE) => Some([12, 236, w, 64]),
                        (5, CAPSULE_DISPLAY) => Some([12, 310, w, 210]),
                        (6, CHECK_UPDATES) => Some([12, 88, col, 42]),
                        (6, ABOUT) => Some([24 + col, 88, col, 42]),
                        (6, IMPORT_SECTION) => Some([12, 168, w, 32]),
                        (8, DEVELOPER_TAB) | (7 | 9, CATEGORY_ACTION) => Some([12, 88, w, 74]),
                        (_, 408) => Some([12, feedback_top(self.category), w, 46]),
                        _ => None,
                    };
                    let Some([local_x, y, width, height]) = geometry else {
                        let _ = ShowWindow(child, SW_HIDE);
                        continue;
                    };
                    [start + local_x, y, width, height]
                };
                let _ = SetWindowPos(
                    child,
                    None,
                    px(x),
                    px(y)
                        - if matches!(block, Block::Shortcuts | Block::Import) {
                            0
                        } else {
                            self.scroll
                        },
                    px(width.max(20)),
                    px(height),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            self.dpi = dpi;
        }
    }

    fn set_scroll(&mut self, window: HWND, target: i32) {
        let mut client = RECT::default();
        if unsafe { GetClientRect(window, &mut client) }.is_err() {
            return;
        }
        let target = target.clamp(0, (self.scroll_extent - client.bottom).max(0));
        if self.scroll != target {
            self.scroll = target;
            self.layout(window, Instant::now(), true);
            let _ = unsafe { InvalidateRect(window, None, true) };
        }
    }

    fn scroll_command(&mut self, window: HWND, request: SCROLLBAR_COMMAND) {
        let mut info = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_PAGE | SIF_TRACKPOS,
            ..Default::default()
        };
        if unsafe { GetScrollInfo(self.scrollbar, SB_CTL, &mut info) }.is_err() {
            return;
        }
        let line = 24 * self.dpi / 96;
        let page = (info.nPage as i32 - line).max(line);
        let target = match request {
            SB_LINEUP => self.scroll - line,
            SB_LINEDOWN => self.scroll + line,
            SB_PAGEUP => self.scroll - page,
            SB_PAGEDOWN => self.scroll + page,
            SB_THUMBPOSITION | SB_THUMBTRACK => info.nTrackPos,
            SB_TOP => 0,
            SB_BOTTOM => i32::MAX,
            _ => return,
        };
        self.set_scroll(window, target);
    }

    fn scroll_wheel(&mut self, window: HWND, delta: i32) -> bool {
        if !unsafe { IsWindowVisible(self.scrollbar) }.as_bool() {
            return false;
        }
        self.wheel_remainder += delta;
        let steps = self.wheel_remainder / WHEEL_DELTA as i32;
        self.wheel_remainder %= WHEEL_DELTA as i32;
        if steps != 0 {
            let mut lines = 3u32;
            let _ = unsafe {
                SystemParametersInfoW(
                    SPI_GETWHEELSCROLLLINES,
                    0,
                    Some((&mut lines as *mut u32).cast()),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                )
            };
            let line = 24 * self.dpi / 96;
            let mut client = RECT::default();
            let increment =
                if lines == u32::MAX && unsafe { GetClientRect(window, &mut client) }.is_ok() {
                    (client.bottom - line).max(line)
                } else {
                    line * lines.min(50) as i32
                };
            self.set_scroll(window, self.scroll - steps * increment);
        }
        true
    }

    fn reveal_focus(&mut self, window: HWND) {
        let mut client = RECT::default();
        let mut bounds = RECT::default();
        unsafe {
            let focus = GetFocus();
            if !IsWindowVisible(self.scrollbar).as_bool()
                || !IsChild(window, focus).as_bool()
                || focus == self.scrollbar
                || GetClientRect(window, &mut client).is_err()
                || GetWindowRect(focus, &mut bounds).is_err()
            {
                return;
            }
            let mut edges = [
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
                POINT {
                    x: bounds.right,
                    y: bounds.bottom,
                },
            ];
            MapWindowPoints(HWND::default(), window, &mut edges);
            let delta = if edges[0].y < 0 || edges[1].y - edges[0].y > client.bottom {
                edges[0].y
            } else {
                (edges[1].y - client.bottom).max(0)
            };
            self.set_scroll(window, self.scroll + delta);
        }
    }

    fn toggle(&mut self, window: HWND, id: usize) {
        let (section, title) = if id == SHORTCUTS {
            (&mut self.shortcuts, "Сочетания клавиш")
        } else {
            (&mut self.import, "Импорт бесед")
        };
        section.open = !section.open;
        let now = Instant::now();
        unsafe {
            let header = GetDlgItem(window, id as i32);
            if !section.open && IsChild(section.viewport, GetFocus()).as_bool() {
                let _ = SetFocus(header);
            }
            let marker = if section.open { "▾" } else { "▸" };
            set_text(header, &format!("{marker}  {title}"));
            if popup_motion::reduced_motion() || SetTimer(window, MOTION_TIMER, FRAME_MS, None) == 0
            {
                self.finish_motion();
            } else {
                let duration = if section.open { NORMAL } else { POINTER_LEAVE };
                section.motion.retarget(section.open, now, duration);
            }
            self.motion_frame(window, now);
        }
    }

    fn finish_motion(&mut self) {
        let now = Instant::now();
        for section in [&mut self.shortcuts, &mut self.import] {
            section.motion.retarget(section.open, now, Duration::ZERO);
        }
    }

    fn motion_frame(&mut self, window: HWND, now: Instant) {
        self.layout(window, now, false);
        if !self.shortcuts.motion.running(now) && !self.import.motion.running(now) {
            unsafe {
                let _ = KillTimer(window, MOTION_TIMER);
            }
        }
    }

    fn begin_recording(&mut self, window: HWND) {
        if self.recorded.is_some() {
            self.stop_recording(window, None);
            return;
        }
        self.recorded = Some(RecordedKeys::default());
        RECORDING_OWNER.store(unsafe { GetAncestor(window, GA_ROOT) }.0, Ordering::Release);
        let control = unsafe { GetDlgItem(window, RECORD_HOTKEY as i32) };
        set_text(control, "Esc — отмена");
        unsafe {
            let _ = SetFocus(self.key);
            let _ = SendMessageW(self.key, EM_SETSEL, WPARAM(0), LPARAM(-1));
        }
    }

    fn stop_recording(&mut self, window: HWND, chord: Option<String>) {
        if self.recorded.take().is_none() {
            return;
        }
        RECORDING_OWNER.store(0, Ordering::Release);
        set_text(
            unsafe { GetDlgItem(window, RECORD_HOTKEY as i32) },
            "Записать…",
        );
        if let Some(chord) = chord {
            set_text(self.key, &chord);
        }
    }

    fn command(&self, window: HWND, param: usize) {
        match param {
            VOICE_OPTIONS | APPEARANCE_OPTIONS => unsafe {
                let anchor = GetDlgItem(window, param as i32);
                let _ = SendMessageW(
                    self.tray,
                    crate::tray::SETTINGS_OPTIONS,
                    WPARAM(usize::from(param == VOICE_OPTIONS)),
                    LPARAM(anchor.0),
                );
            },
            WINDOWS_STARTUP | WINDOWS_MOTION | WINDOWS_SCALE => unsafe {
                if let Some((_, _, uri)) =
                    WINDOWS_PREFERENCES.iter().find(|(id, _, _)| *id == param)
                {
                    let result = windows::Win32::UI::Shell::ShellExecuteW(
                        window,
                        w!("open"),
                        *uri,
                        None,
                        None,
                        SW_SHOWNORMAL,
                    );
                    if result.0 <= 32 {
                        self.feedback.set("Не удалось открыть параметры Windows.");
                    }
                }
            },
            CHECK_UPDATES => unsafe {
                let _ = PostMessageW(
                    GetParent(window),
                    WM_COMMAND,
                    WPARAM(crate::workspace::UPDATES),
                    LPARAM(0),
                );
            },
            ABOUT => unsafe {
                let _ = SendMessageW(
                    GetParent(window),
                    WM_COMMAND,
                    WPARAM(crate::workspace::HELP),
                    LPARAM(0),
                );
            },
            MODEL_PACKS => {
                crate::model_packs_window::show(unsafe { GetParent(window) }, self.models.clone());
            }
            DEVELOPER_TAB => {
                let enabled = unsafe {
                    SendMessageW(
                        GetDlgItem(window, DEVELOPER_TAB as i32),
                        BM_GETCHECK,
                        WPARAM(0),
                        LPARAM(0),
                    )
                    .0 == BST_CHECKED.0 as isize
                };
                let _ = self.sender.send(Command::DeveloperTab(enabled));
            }
            SPEAK_ANSWERS => {
                let enabled = unsafe {
                    SendMessageW(self.speech, BM_GETCHECK, WPARAM(0), LPARAM(0)).0
                        == BST_CHECKED.0 as isize
                };
                let _ = self.sender.send(Command::Tts(enabled));
            }
            SAVE_PALETTE => {
                let text = get_text(self.palette_key, 128);
                let _ = self.sender.send(Command::PaletteShortcut(text));
            }
            SAVE => {
                let Some(voice_session_seconds) = get_text(self.session_timeout, 32)
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|seconds| *seconds <= Settings::MAX_SESSION_SECONDS)
                else {
                    self.feedback
                        .set("Укажите тайм-аут голосовой сессии от 0 до 60 секунд.");
                    return;
                };
                let index = unsafe { SendMessageW(self.mic, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
                let settings = Settings {
                    capsule_display: self
                        .displays
                        .get(unsafe {
                            SendMessageW(self.display, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0
                        } as usize)
                        .cloned()
                        .unwrap_or_default(),
                    microphone: usize::try_from(index - 1)
                        .ok()
                        .and_then(|index| self.microphones.get(index))
                        .cloned(),
                    hotkey: get_text(self.key, 128),
                    voice_session_seconds,
                    interrupt_in_headphones: unsafe {
                        SendMessageW(self.headphones, BM_GETCHECK, WPARAM(0), LPARAM(0)).0
                            == BST_CHECKED.0 as isize
                    },
                };
                if let Err(error) = parse_hotkey(&settings.hotkey) {
                    self.feedback.set(error.to_string());
                } else {
                    let _ = self.sender.send(Command::InputSettings(settings));
                }
            }
            IMPORT => {
                let path = get_text(self.file, 32767);
                if path.is_empty() {
                    self.feedback.set("Выберите файл conversations.sqlite3.");
                } else {
                    let _ = self.sender.send(Command::ImportChats(PathBuf::from(path)));
                }
            }
            _ => {}
        }
    }
}

unsafe fn erase_background(window: HWND, dc: WPARAM) -> LRESULT {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(window, &mut rect);
        let brush = CreateSolidBrush(crate::ui_theme::BG);
        FillRect(HDC(dc.0 as isize), &rect, brush);
        let _ = DeleteObject(brush);
    }
    LRESULT(1)
}

/// Draw the rail and its neighbouring detail surface into the background DC.
pub(crate) fn pane_edges(dc: HDC, bounds: RECT, rail_right: i32, gap: i32, radius: i32) {
    for (left, right) in [(1, rail_right), (rail_right + gap, bounds.right - 1)] {
        card_surface(
            dc,
            RECT {
                left,
                top: 1,
                right,
                bottom: bounds.bottom - 1,
            },
            radius,
            false,
        );
        crate::ui_theme::paint_workspace_wave(
            dc,
            RECT {
                left,
                right,
                top: bounds.bottom - radius * 2 - 4,
                bottom: bounds.bottom - 3,
            },
            radius as f32 / 24.,
        );
    }
}

/// Paint a parent's surface into a native label's clipped client DC.
pub(crate) fn paint_label_background(parent: HWND, child: HWND, dc: HDC, paint: impl FnOnce()) {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let mut bounds = RECT::default();
        if GetClientRect(child, &mut bounds).is_err() {
            return;
        }
        let mut point = [POINT::default()];
        MapWindowPoints(child, parent, &mut point);
        let saved = SaveDC(dc);
        if saved != 0 {
            let _ = IntersectClipRect(dc, 0, 0, bounds.right, bounds.bottom);
            let _ = OffsetViewportOrgEx(dc, -point[0].x, -point[0].y, None);
            paint();
            let _ = RestoreDC(dc, saved);
        }
    }
}

fn paint_settings(window: HWND, dc: HDC, fallback_category: usize) {
    unsafe {
        let panel = (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Panel).as_ref();
        let (category, scroll, inset) = panel.map_or((fallback_category, 0, 0), |panel| {
            (panel.category, panel.scroll, panel.scroll_inset)
        });
        let _ = erase_background(window, WPARAM(dc.0 as usize));
        let mut bounds = RECT::default();
        let _ = GetClientRect(window, &mut bounds);
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        bounds.right -= inset;
        let rail = (bounds.right * 24 / 100).clamp(177 * dpi / 96, 292 * dpi / 96);
        pane_edges(dc, bounds, rail, 12 * dpi / 96, 24 * dpi / 96);
        let px = |dip| dip * dpi / 96;
        let anchor = rail + px(18);
        let badge = RECT {
            left: anchor + px(10),
            top: px(14) - scroll,
            right: anchor + px(50),
            bottom: px(54) - scroll,
        };
        crate::ui_theme::lit_card_surface(dc, badge, px(42), true, 14.);
        crate::workspace::draw_sidebar_icon(
            dc,
            CATEGORY_ICONS[category],
            badge,
            dpi,
            crate::ui_theme::TEXT,
        );
        if category == 0 {
            use windows::Win32::Graphics::Gdi::*;
            let _ = SetDCBrushColor(dc, crate::ui_theme::DIVIDER);
            for y in [180, 299] {
                let separator = RECT {
                    left: anchor + px(12),
                    top: px(y) - scroll,
                    right: bounds.right - px(24),
                    bottom: px(y + 1) - scroll,
                };
                let _ = FillRect(dc, &separator, HBRUSH(GetStockObject(DC_BRUSH).0));
            }
        }
    }
}

unsafe extern "system" fn settings_scrollbar_proc(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        if message != WM_PAINT || !controls::custom_colors() {
            return DefSubclassProc(window, message, w, l);
        }
        let mut bar = SCROLLBARINFO {
            cbSize: std::mem::size_of::<SCROLLBARINFO>() as u32,
            ..Default::default()
        };
        let mut area = RECT::default();
        if GetScrollBarInfo(window, OBJID_CLIENT, &mut bar).is_err()
            || GetClientRect(window, &mut area).is_err()
        {
            return DefSubclassProc(window, message, w, l);
        }
        let mut paint = PAINTSTRUCT::default();
        let dc = BeginPaint(window, &mut paint);
        let stock = HBRUSH(GetStockObject(DC_BRUSH).0);
        let _ = SetDCBrushColor(dc, crate::ui_theme::BG);
        let _ = FillRect(dc, &area, stock);
        let mid = area.right / 2;
        let thumb_half_width = (area.right / 7).max(2);
        let track = RECT {
            left: mid - 1,
            top: bar.dxyLineButton,
            right: mid + 1,
            bottom: area.bottom - bar.dxyLineButton,
        };
        let _ = SetDCBrushColor(dc, crate::ui_theme::DIVIDER);
        let _ = FillRect(dc, &track, stock);
        let thumb = RECT {
            left: mid - thumb_half_width,
            top: bar.xyThumbTop,
            right: mid + thumb_half_width,
            bottom: bar.xyThumbBottom,
        };
        let _ = SetDCBrushColor(dc, crate::ui_theme::MUTED);
        let _ = FillRect(dc, &thumb, stock);
        let button = bar.dxyLineButton / 2;
        let pen = SelectObject(dc, GetStockObject(DC_PEN));
        let _ = SetDCPenColor(dc, crate::ui_theme::MUTED);
        for (y, direction) in [(button, -1), (area.bottom - button, 1)] {
            let _ = MoveToEx(dc, mid - thumb_half_width, y, None);
            let _ = LineTo(dc, mid, y + direction * thumb_half_width);
            let _ = LineTo(dc, mid + thumb_half_width, y);
        }
        let _ = SelectObject(dc, pen);
        let _ = EndPaint(window, &paint);
        LRESULT(0)
    }
}

unsafe extern "system" fn scroll_focus_proc(
    window: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    settings: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_SETFOCUS {
            let _ = PostMessageW(
                HWND(settings as isize),
                REVEAL_SCROLL_FOCUS,
                WPARAM(0),
                LPARAM(0),
            );
        }
        DefSubclassProc(window, msg, w, l)
    }
}

unsafe extern "system" fn viewport_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_DRAWITEM | WM_COMMAND => {
                SendMessageW(GetParent(window), msg, w, l)
            }
            WM_ERASEBKGND => erase_background(window, w),
            _ => DefWindowProcW(window, msg, w, l),
        }
    }
}

fn browse(owner: HWND, field: HWND) {
    let mut file = vec![0u16; 32768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrFilter: w!("Архив бесед SQLite\0*.sqlite3\0Все файлы\0*.*\0\0"),
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog).as_bool() && IsWindow(owner).as_bool() } {
        let end = file
            .iter()
            .position(|&value| value == 0)
            .unwrap_or(file.len());
        set_text(field, &String::from_utf16_lossy(&file[..end]));
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut Panel;
    if matches!(w.0, MICROPHONE | CAPSULE_DISPLAY) && l.0 != 0 {
        match msg {
            WM_MEASUREITEM => unsafe {
                let item = &mut *(l.0 as *mut MEASUREITEMSTRUCT);
                if item.CtlType == ODT_COMBOBOX {
                    let dpi = crate::ui_theme::window_dpi(window).max(96);
                    item.itemHeight = (26 * dpi + 48) / 96;
                    return LRESULT(1);
                }
            },
            WM_DRAWITEM => unsafe {
                let item = &*(l.0 as *const DRAWITEMSTRUCT);
                if item.CtlType == ODT_COMBOBOX {
                    controls::draw_combo_item(item);
                    return LRESULT(1);
                }
            },
            _ => {}
        }
    }
    if !panel.is_null() {
        match msg {
            WM_CTLCOLORSTATIC if unsafe { (*panel).custom_colors } => unsafe {
                let dc = HDC(w.0 as isize);
                let _ = SetBkMode(dc, TRANSPARENT);
                let id = GetDlgCtrlID(HWND(l.0));
                let subdued = matches!(id, 473 | 475 | 476 | 478 | 479);
                let _ = SetTextColor(
                    dc,
                    if subdued {
                        crate::ui_theme::MUTED
                    } else {
                        crate::ui_theme::TEXT
                    },
                );
                if (CATEGORY_TITLE as i32..=479).contains(&id) {
                    paint_label_background(window, HWND(l.0), dc, || {
                        paint_settings(window, dc, (*panel).category);
                    });
                    return LRESULT(GetStockObject(windows::Win32::Graphics::Gdi::NULL_BRUSH).0);
                }
                let _ = SetDCBrushColor(dc, crate::ui_theme::BG);
                return LRESULT(GetStockObject(DC_BRUSH).0);
            },
            WM_DRAWITEM if l.0 != 0 => unsafe {
                let item = &*(l.0 as *const DRAWITEMSTRUCT);
                let category = (*panel).category;
                let id = item.CtlID as usize;
                let presentation = if (CATEGORY..CATEGORY + CATEGORY_ICONS.len()).contains(&id) {
                    let index = id - CATEGORY;
                    Some((CATEGORY_ICONS[index], index == category, None))
                } else {
                    let detail = match (category, id) {
                        (0, VOICE_OPTIONS) => {
                            Some((controls::ICON_VOICE, "Пауза и активация «Лекс»"))
                        }
                        (0 | 5, APPEARANCE_OPTIONS) => {
                            Some((controls::ICON_LAYOUT, "Визуализатор и режим работы"))
                        }
                        (0 | 3, MODEL_PACKS) => {
                            Some((controls::ICON_TOOLS, "Локальные пакеты и занятое место"))
                        }
                        (0, WINDOWS_STARTUP) => {
                            Some((controls::ICON_SETTINGS, "Приложения при входе в Windows"))
                        }
                        (5, WINDOWS_MOTION) => {
                            Some((controls::ICON_LAYOUT, "Системное разрешение анимаций"))
                        }
                        (5, WINDOWS_SCALE) => Some((
                            controls::ICON_LAYOUT,
                            "Масштаб элементов на каждом мониторе",
                        )),
                        (0, CHECK_UPDATES) => {
                            Some((controls::ICON_UPDATE, "Версия и доступные обновления"))
                        }
                        (0, ABOUT) => Some((controls::ICON_DOCS, "Сведения и справка LEX")),
                        (7, CATEGORY_ACTION) => {
                            Some((controls::ICON_GAME, "Состояние игры и контекстные карточки"))
                        }
                        (9, CATEGORY_ACTION) => Some((
                            controls::ICON_VOICE,
                            "Управление доступом приложений к микрофону",
                        )),
                        _ => None,
                    };
                    detail.map(|(icon, detail)| (icon, false, Some(detail)))
                };
                if let Some((icon, selected, detail)) = presentation {
                    paint_label_background(window, item.hwndItem, item.hDC, || {
                        paint_settings(window, item.hDC, (*panel).category)
                    });
                    controls::draw_settings_item(item, icon, selected, detail);
                    return LRESULT(1);
                }
                return SendMessageW(GetParent(window), msg, w, l);
            },
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                return unsafe { SendMessageW(GetParent(window), msg, w, l) };
            }
            WM_PRINT if !unsafe { IsWindowVisible(window) }.as_bool() => return LRESULT(0),
            WM_ERASEBKGND | WM_PRINTCLIENT => unsafe {
                paint_settings(window, HDC(w.0 as isize), (*panel).category);
                return LRESULT(1);
            },
            WM_SIZE => unsafe {
                (*panel).layout(window, Instant::now(), true);
                let _ = PostMessageW(window, REVEAL_SCROLL_FOCUS, WPARAM(0), LPARAM(0));
            },
            REVEAL_SCROLL_FOCUS => unsafe {
                (*panel).reveal_focus(window);
                return LRESULT(0);
            },
            WM_MOUSEWHEEL
                if unsafe { (*panel).scroll_wheel(window, (w.0 >> 16) as i16 as i32) } =>
            {
                return LRESULT(0);
            }
            WM_VSCROLL if l.0 != 0 && l.0 == unsafe { (*panel).scrollbar.0 } => unsafe {
                (*panel).scroll_command(window, SCROLLBAR_COMMAND((w.0 & 0xffff) as i32));
                return LRESULT(0);
            },
            WM_SHOWWINDOW if w.0 == 0 => unsafe { (*panel).stop_recording(window, None) },
            WM_COMMAND if w.0 == RECORD_HOTKEY => unsafe { (*panel).begin_recording(window) },
            WM_COMMAND if w.0 & 0xffff == HOTKEY && w.0 >> 16 == EN_KILLFOCUS as usize => unsafe {
                if GetFocus() != GetDlgItem(window, RECORD_HOTKEY as i32) {
                    (*panel).stop_recording(window, None);
                }
            },
            WM_COMMAND if (CATEGORY..CATEGORY + CATEGORIES.len()).contains(&w.0) => unsafe {
                let panel = &mut *panel;
                let previous = panel.category;
                panel.category = w.0 - CATEGORY;
                if previous != panel.category {
                    panel.scroll = 0;
                    panel.wheel_remainder = 0;
                }
                if matches!(panel.category, 7 | 9) {
                    let caption = if panel.category == 7 {
                        "Открыть Gaming Copilot"
                    } else {
                        "Доступ к микрофону в Windows"
                    };
                    set_text(GetDlgItem(window, CATEGORY_ACTION as i32), caption);
                }
                set_text(
                    GetDlgItem(window, CATEGORY_TITLE as i32),
                    CATEGORIES[panel.category],
                );
                set_text(
                    GetDlgItem(window, CATEGORY_DESCRIPTION as i32),
                    DESCRIPTIONS[panel.category],
                );
                for (i, name) in CATEGORIES.iter().enumerate() {
                    let row = GetDlgItem(window, (CATEGORY + i) as i32);
                    if panel.category == i {
                        set_text(row, &format!("●   {name}"));
                    } else {
                        set_text(row, name);
                    }
                }
                panel.layout(window, Instant::now(), true);
                let _ = PostMessageW(window, REVEAL_SCROLL_FOCUS, WPARAM(0), LPARAM(0));
                let _ = InvalidateRect(window, None, true);
                for category in [previous, panel.category] {
                    let row = GetDlgItem(window, (CATEGORY + category) as i32);
                    let _ = InvalidateRect(row, None, false);
                }
            },
            WM_COMMAND if w.0 == CATEGORY_ACTION => unsafe {
                match (*panel).category {
                    7 => {
                        let command = crate::workspace::section_command(
                            crate::workspace_navigation::Section::Gaming,
                        );
                        let _ =
                            PostMessageW(GetParent(window), WM_COMMAND, WPARAM(command), LPARAM(0));
                    }
                    9 => {
                        let result = windows::Win32::UI::Shell::ShellExecuteW(
                            window,
                            w!("open"),
                            w!("ms-settings:privacy-microphone"),
                            None,
                            None,
                            SW_SHOWNORMAL,
                        );
                        if result.0 <= 32 {
                            (*panel)
                                .feedback
                                .set("Не удалось открыть настройки доступа Windows.");
                        }
                    }
                    _ => {}
                }
            },
            WM_COMMAND if is_disclosure(w.0) => unsafe { (*panel).toggle(window, w.0) },
            WM_COMMAND if w.0 == BROWSE => {
                browse(unsafe { GetParent(window) }, unsafe { (*panel).file })
            }
            WM_HSCROLL if unsafe { (*panel).session_slider.0 == l.0 } => unsafe {
                let position = SendMessageW(HWND(l.0), TBM_GETPOS, WPARAM(0), LPARAM(0)).0;
                set_text((*panel).session_timeout, &position.to_string());
            },
            WM_COMMAND if w.0 & 0xffff == SESSION_NUMBER && w.0 >> 16 == EN_CHANGE as usize => unsafe {
                if let Ok(value) = get_text((*panel).session_timeout, 32).parse::<u16>() {
                    if value <= Settings::MAX_SESSION_SECONDS {
                        SendMessageW(
                            (*panel).session_slider,
                            TBM_SETPOS,
                            WPARAM(1),
                            LPARAM(value as isize),
                        );
                    }
                }
            },
            WM_COMMAND if w.0 >> 16 == 0 => unsafe { (*panel).command(window, w.0) },
            WM_TIMER if w.0 == MOTION_TIMER => unsafe {
                if !IsWindowVisible(window).as_bool() {
                    (*panel).finish_motion();
                }
                (*panel).motion_frame(window, Instant::now());
            },
            WM_TIMER => {
                let panel = unsafe { &mut *panel };
                let was_empty = panel.displayed.is_empty();
                let displayed = &mut panel.displayed;
                let label = panel.status;
                panel.feedback.with_text(|status| {
                    if status != displayed {
                        set_text(label, status);
                        status.clone_into(displayed);
                    }
                });
                if was_empty != displayed.is_empty() {
                    panel.layout(window, Instant::now(), true);
                    let _ = unsafe { InvalidateRect(window, None, true) };
                }
            }
            WM_NCDESTROY => unsafe {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                let _ = KillTimer(window, 1);
                let _ = KillTimer(window, MOTION_TIMER);
                (*panel).stop_recording(window, None);
                drop(Box::from_raw(panel));
            },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(window, msg, w, l) }
}

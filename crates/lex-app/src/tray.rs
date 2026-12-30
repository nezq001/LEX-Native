use crate::{
    hub, input_settings, native_view,
    notification_service::{Delivery, Service as Notifications},
    performance::{name, Profile, MODES},
    update_service, web_search, workspace,
    workspace_navigation::{Result as NavigationResult, Section},
};
use lex_core::config::PerformanceMode;
use std::{
    cell::{Cell, RefCell},
    io,
    mem::size_of,
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    thread::{self, JoinHandle},
    time::Instant,
};

use tokio::sync::{mpsc as async_channel, watch};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW, MSAAMENUINFO, MSAA_MENU_SIG},
            Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_CHECKED, ODS_SELECTED, ODT_MENU},
            HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
};

const CALLBACK: u32 = WM_APP + 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const STATUS: u32 = WM_APP + 2;
const ACTIVE_PROFILE: u32 = WM_APP + 3;
const WEB_ANSWER: u32 = WM_APP + 4;
const REMINDER: u32 = WM_APP + 5;
const CAPSULE_TOOLS: u32 = WM_APP + 8;
const DESKTOP_NOTICE: u32 = WM_APP + 9;
const PALETTE_SHORTCUT: u32 = WM_APP + 20;
const RESULT_NOTICE: u32 = WM_APP + 21;
const NAVIGATE_WORKSPACE: u32 = WM_APP + 22;
const SPEECH_SETTING: u32 = WM_APP + 23;
const GAMING_NOTICE: u32 = WM_APP + 24;
const PALETTE_KEYS: [i32; 2] = [362, 363];
const READ_SCREEN: usize = 116;
const SELECTION_START: usize = 140;
const POWER_STATUS: u32 = WM_APP + 7;
pub(crate) const POWER_CANCEL: usize = 114;
const VISUALIZER: usize = 115;
const GAMING_CARDS: usize = 117;
pub(crate) const UPDATE_READY: u32 = WM_APP + 6;
const MODE_START: usize = 110;
const PAUSE: usize = 101;
const WAKE: usize = 102;
const EXIT: usize = 103;
const TTS: usize = 104;
const ANSWER: usize = 105;
const HUB: usize = 106;
const WEB: usize = 107;
const WORKSPACE: usize = 108;
const SETTINGS: usize = 109;
pub(crate) const SETTINGS_OPTIONS: u32 = WM_APP + 25;
const ICON_ID: u32 = 1;
const TRAY_MOTION_TIMER: usize = 31;

const TRAY_ITEMS: [(usize, PCWSTR); 4] = [
    (WORKSPACE, w!("Открыть LEX")),
    (TTS, w!("Озвучивание")),
    (SETTINGS, w!("Настройки")),
    (EXIT, w!("Выход")),
];

#[repr(C)]
struct TrayMenuItem {
    accessible: MSAAMENUINFO,
    dpi: u32,
}

fn tray_menu_label(id: u32, data: usize) -> Option<PCWSTR> {
    if data == 0 {
        return None;
    }
    TRAY_ITEMS
        .into_iter()
        .find_map(|(item, label)| (item == id as usize).then_some(label))
}

fn tray_menu_px(dpi: u32, dp: i32) -> i32 {
    (dp * dpi as i32 + 48) / 96
}

unsafe fn tray_menu_anchor(hwnd: HWND) -> (POINT, Option<TPMPARAMS>, u32) {
    let mut point = POINT::default();
    let exclude = unsafe {
        Shell_NotifyIconGetRect(&NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        })
    }
    .ok()
    .filter(|icon| icon.right > icon.left && icon.bottom > icon.top)
    .map(|icon| {
        point = POINT {
            x: icon.left + (icon.right - icon.left) / 2,
            y: icon.top + (icon.bottom - icon.top) / 2,
        };
        TPMPARAMS {
            cbSize: size_of::<TPMPARAMS>() as u32,
            rcExclude: icon,
        }
    });
    if exclude.is_none() {
        let _ = unsafe { GetCursorPos(&mut point) };
    }
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut dpi = 0;
    let mut dpi_y = 0;
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) }.is_err() {
        dpi = unsafe { GetDpiForWindow(hwnd) };
    }
    (point, exclude, dpi.max(96))
}

unsafe fn tray_popup_window(owner: HWND) -> HWND {
    // The menu class is private to Windows, but the thread check identifies this tray menu.
    let thread = unsafe { GetWindowThreadProcessId(owner, None) };
    let mut popup = HWND::default();
    loop {
        popup = unsafe { FindWindowExW(None, popup, w!("#32768"), None) };
        if popup.0 == 0
            || (unsafe { GetWindowThreadProcessId(popup, None) } == thread
                && unsafe { IsWindowVisible(popup) }.as_bool())
        {
            return popup;
        }
    }
}

unsafe fn round_tray_popup(popup: HWND, dpi: u32) -> bool {
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(popup, &mut bounds) }.is_err() {
        return false;
    }
    let radius = tray_menu_px(dpi, crate::ui_theme::ROW_RADIUS * 2);
    // Crop the system non-client frame so only the graphite surface is visible.
    let inset = tray_menu_px(dpi, 1);
    let region = unsafe {
        CreateRoundRectRgn(
            inset,
            inset,
            bounds.right - bounds.left - inset,
            bounds.bottom - bounds.top - inset,
            radius,
            radius,
        )
    };
    if region.0 == 0 {
        return false;
    }
    if unsafe { SetWindowRgn(popup, region, true) } == 0 {
        let _ = unsafe { DeleteObject(region) };
        return false;
    }
    let _ = unsafe { SetWindowSubclass(popup, Some(tray_popup_proc), 1, dpi as usize) };
    unsafe { paint_tray_popup_border(popup, dpi) };
    true
}

unsafe extern "system" fn tray_popup_proc(
    popup: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    dpi: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(popup, Some(tray_popup_proc), 1) };
    }
    let result = unsafe { DefSubclassProc(popup, message, wparam, lparam) };
    if matches!(message, WM_NCPAINT | WM_PAINT) {
        unsafe { paint_tray_popup_border(popup, dpi as u32) };
    }
    result
}

unsafe fn paint_tray_popup_border(popup: HWND, dpi: u32) {
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if region.0 == 0 {
        return;
    }
    if unsafe { GetWindowRgn(popup, region) }.0 > 1 {
        let dc = unsafe { GetWindowDC(popup) };
        if dc.0 != 0 {
            let brush = unsafe { CreateSolidBrush(crate::ui_theme::BORDER) };
            let outline = tray_menu_px(dpi, 1);
            let _ = unsafe { FrameRgn(dc, region, brush, outline, outline) };
            let _ = unsafe { DeleteObject(brush) };
            let _ = unsafe { ReleaseDC(popup, dc) };
        }
    }
    let _ = unsafe { DeleteObject(region) };
}

unsafe fn draw_tray_menu_item(item: &DRAWITEMSTRUCT, label: PCWSTR, dpi: u32, speech_glow: f32) {
    use crate::ui_theme::{BORDER, DIVIDER, HOVER, MUTED, SPACING, SURFACE, TEXT};
    let px = |dp| tray_menu_px(dpi, dp);
    let dc = item.hDC;
    let bounds = item.rcItem;
    let mid = (bounds.top + bounds.bottom) / 2;
    let id = item.itemID as usize;
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 {
        return;
    }

    let fill = unsafe { CreateSolidBrush(SURFACE) };
    let _ = unsafe { FillRect(dc, &bounds, fill) };
    let _ = unsafe { DeleteObject(fill) };
    if item.itemState.0 & ODS_SELECTED.0 != 0 {
        let highlight = unsafe { CreateSolidBrush(HOVER) };
        let old_fill = unsafe { SelectObject(dc, highlight) };
        let old_pen = unsafe { SelectObject(dc, GetStockObject(NULL_PEN)) };
        let _ = unsafe {
            RoundRect(
                dc,
                bounds.left + px(4),
                bounds.top + px(2),
                bounds.right - px(4),
                bounds.bottom - px(2),
                px(12),
                px(12),
            )
        };
        let _ = unsafe { SelectObject(dc, old_pen) };
        let _ = unsafe { SelectObject(dc, old_fill) };
        let _ = unsafe { DeleteObject(highlight) };
    }

    let line = |x, y, to_x, to_y| unsafe {
        let _ = MoveToEx(dc, x, y, None);
        let _ = LineTo(dc, to_x, to_y);
    };
    if id == EXIT {
        let divider = unsafe { CreatePen(PS_SOLID, px(1), DIVIDER) };
        let old_pen = unsafe { SelectObject(dc, divider) };
        line(
            bounds.left + px(12),
            bounds.top,
            bounds.right - px(12),
            bounds.top,
        );
        let _ = unsafe { SelectObject(dc, old_pen) };
        let _ = unsafe { DeleteObject(divider) };
    }

    let font = lex_capsule::typography::font(lex_capsule::typography::Role::Button, dpi);
    let _ = unsafe { SelectObject(dc, font) };
    let _ = unsafe { SetBkMode(dc, TRANSPARENT) };
    let _ = unsafe { SetTextColor(dc, TEXT) };
    let mut text = unsafe { label.as_wide() }.to_vec();
    let mut rect = bounds;
    rect.left += px(SPACING * 5);
    rect.right -= px(if id == TTS { 45 } else { SPACING * 2 });
    let _ = unsafe {
        DrawTextW(
            dc,
            &mut text,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        )
    };

    let x = bounds.left + px(14);
    let y = mid - px(8);
    let stroke = unsafe { CreatePen(PS_SOLID, px(1), MUTED) };
    let old_pen = unsafe { SelectObject(dc, stroke) };
    let icon_line = |x1, y1, x2, y2| line(x + px(x1), y + px(y1), x + px(x2), y + px(y2));
    if id == TTS {
        let checked = item.itemState.0 & ODS_CHECKED.0 != 0;
        let amplitude = if checked {
            speech_glow.clamp(0., 1.12)
        } else {
            0.
        };
        for (index, height) in [2., 5., 7., 5., 2.].into_iter().enumerate() {
            let y = (1. + height * amplitude).round() as i32;
            let x = 1 + index as i32 * 3;
            icon_line(x, 8 - y, x, 9 + y);
        }
    } else {
        for &(x1, y1, x2, y2) in tray_menu_icon(id) {
            icon_line(x1, y1, x2, y2);
        }
    }
    let _ = unsafe { SelectObject(dc, old_pen) };
    let _ = unsafe { DeleteObject(stroke) };

    if id == TTS {
        let checked = item.itemState.0 & ODS_CHECKED.0 != 0;
        let left = bounds.right - px(42);
        let right = bounds.right - px(14);
        let track = unsafe { CreateSolidBrush(if checked { TEXT } else { HOVER }) };
        let outline = unsafe { CreatePen(PS_SOLID, px(1), if checked { TEXT } else { MUTED }) };
        let old_fill = unsafe { SelectObject(dc, track) };
        let old_pen = unsafe { SelectObject(dc, outline) };
        let _ = unsafe { RoundRect(dc, left, mid - px(7), right, mid + px(7), px(14), px(14)) };
        let knob = unsafe { CreateSolidBrush(if checked { BORDER } else { MUTED }) };
        let _ = unsafe { SelectObject(dc, knob) };
        let _ = unsafe { SelectObject(dc, GetStockObject(NULL_PEN)) };
        let x = if checked { right - px(7) } else { left + px(7) };
        let _ = unsafe { Ellipse(dc, x - px(4), mid - px(4), x + px(4), mid + px(4)) };
        let _ = unsafe { SelectObject(dc, old_fill) };
        let _ = unsafe { SelectObject(dc, old_pen) };
        let _ = unsafe { DeleteObject(track) };
        let _ = unsafe { DeleteObject(outline) };
        let _ = unsafe { DeleteObject(knob) };
    }
    let _ = unsafe { RestoreDC(dc, saved) };
}

fn tray_menu_icon(id: usize) -> &'static [(i32, i32, i32, i32)] {
    match id {
        WORKSPACE => &[(1, 7, 6, 7), (10, 7, 15, 7), (1, 8, 6, 8), (10, 8, 15, 8)],
        SETTINGS => &[
            (1, 4, 15, 4),
            (1, 8, 15, 8),
            (1, 12, 15, 12),
            (5, 2, 5, 7),
            (10, 6, 10, 11),
            (7, 10, 7, 15),
        ],
        EXIT => &[
            (1, 2, 1, 14),
            (1, 2, 8, 2),
            (1, 14, 8, 14),
            (5, 8, 15, 8),
            (11, 4, 15, 8),
            (15, 8, 11, 13),
        ],
        _ => &[],
    }
}

#[derive(Debug)]
pub(crate) enum Command {
    Pause(bool),
    Wake(bool),
    Mode(PerformanceMode),
    Tts(bool),
    DeveloperTab(bool),
    Workspace(workspace::Input),
    CancelWorkspace,
    InputSettings(input_settings::Settings),
    PaletteShortcut(String),
    ImportChats(PathBuf),
    CancelPower,
    ReadScreen(Option<crate::perception::Target>),
    EditSelection(crate::selection::Edit, Option<crate::actions::Target>),
    Visualizer(bool),
    GamingCards(bool),
    NavigationResult(Section, NavigationResult),
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Status {
    Starting = 0,
    Ready = 1,
    Paused = 2,
    Listening = 3,
    Thinking = 4,
    Speaking = 5,
}

enum GameCard {
    Show(crate::perception::Target, String),
    Hide,
}

impl Status {
    fn text(value: usize) -> &'static str {
        match value {
            1 => "LEX Native · готов",
            2 => "LEX Native · микрофон на паузе",
            3 => "LEX Native · слушает",
            4 => "LEX Native · обрабатывает",
            5 => "LEX Native · отвечает",
            _ => "LEX Native · загружает модели",
        }
    }
}

pub(crate) struct Navigation(HWND);

impl Navigation {
    pub(crate) fn open(&self, section: Section) -> bool {
        unsafe {
            PostMessageW(
                self.0,
                NAVIGATE_WORKSPACE,
                WPARAM(section as usize),
                LPARAM(0),
            )
            .is_ok()
        }
    }
}

pub struct Tray {
    hwnd: HWND,
    worker: Option<JoinHandle<()>>,
    pub(crate) commands: async_channel::UnboundedReceiver<Command>,
    pub exit: watch::Receiver<bool>,
    notifications: Notifications,
    power: Arc<Mutex<Option<String>>>,
    game_card: Arc<Mutex<Option<GameCard>>>,
}

impl Tray {
    pub(crate) fn start(
        mode: PerformanceMode,
        settings: crate::profile::Settings,
        agents: hub::View,
        agent_profile: PathBuf,
        workspace_view: workspace::View,
        settings_feedback: input_settings::Feedback,
        model_packs: crate::model_packs::Store,
    ) -> io::Result<Self> {
        let power = Arc::new(Mutex::new(None::<String>));
        let power_view = power.clone();
        let game_card = Arc::new(Mutex::new(None));
        let game_card_view = game_card.clone();
        let (send, commands) = async_channel::unbounded_channel();
        let (shutdown, exit) = watch::channel(false);
        let (ready, startup) = mpsc::sync_channel(1);
        let notifications = Notifications::default();
        let ui_notifications = notifications.clone();
        let worker = thread::Builder::new()
            .name("lex-tray".into())
            .spawn(move || {
                let updater = update_service::Service::new(agent_profile.clone());
                let state = State {
                    send,
                    shutdown,
                    paused: Cell::new(false),
                    wake: Cell::new(settings.wake_enabled),
                    tts: Cell::new(settings.tts_enabled),
                    tray_speech_motion: RefCell::new(None),
                    tray_menu_style: Cell::new(None),
                    tray_popup: Cell::new(HWND::default()),
                    visualizer: Cell::new(settings.audio_visualizer),
                    gaming_cards: Cell::new(crate::game_context::cards_enabled(&agent_profile)),
                    agents,
                    agent_profile,
                    workspace_view,
                    model_packs,
                    updater,
                    workspace_window: Cell::new(HWND::default()),
                    palette_binding: Cell::new(None),
                    settings_feedback,
                    settings_window: Cell::new(HWND::default()),
                    notifications: ui_notifications,
                    power: power_view,
                    notification_window: Cell::new(HWND::default()),
                    gaming_window: Cell::new(HWND::default()),
                    game_card: game_card_view,
                    hub_window: Cell::new(HWND::default()),
                    web_window: Cell::new(HWND::default()),
                    web_popup: Cell::new(HWND::default()),
                    answer_window: Cell::new(HWND::default()),
                    documents_window: Cell::new(HWND::default()),
                    commands_window: Cell::new(HWND::default()),
                    clipboard_window: Cell::new(HWND::default()),
                    explorer: Cell::new(0),
                    icon: Cell::new(HICON::default()),
                    status: Cell::new(Status::Starting as usize),
                    mode: Cell::new(mode),
                    profile: Cell::new(None),
                };
                let hwnd = match state.open() {
                    Ok(hwnd) => hwnd,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(hwnd)).is_ok() {
                    let mut msg = MSG::default();
                    // The State stays on this thread and outlives the window and its callbacks.
                    unsafe {
                        state.restore_palette_shortcut(hwnd);
                        state.updater.refresh(move || {
                            let _ = PostMessageW(hwnd, UPDATE_READY, WPARAM(0), LPARAM(0));
                        });
                        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                            if native_view::web_key(
                                state.web_popup.get(),
                                state.web_window.get(),
                                &msg,
                            ) || workspace::palette_key(state.workspace_window.get(), &msg)
                                || workspace::navigation_key(state.workspace_window.get(), &msg)
                                || input_settings::settings_key(state.settings_window.get(), &msg)
                                || crate::model_packs_window::key(&msg)
                            {
                                continue;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if IsWindow(hwnd).as_bool() {
                            let _ = DestroyWindow(hwnd);
                        }
                        let _ = DestroyIcon(state.icon.get());
                    }
                }
            })?;
        let hwnd = startup
            .recv()
            .map_err(|_| io::Error::other("tray thread stopped"))??;
        Ok(Self {
            hwnd,
            worker: Some(worker),
            commands,
            exit,
            notifications,
            power,
            game_card,
        })
    }

    pub(crate) fn navigation(&self) -> Navigation {
        Navigation(self.hwnd)
    }

    pub(crate) fn clipboard(&self) {
        let _ = unsafe {
            PostMessageW(
                self.hwnd,
                WM_COMMAND,
                WPARAM(workspace::CLIPBOARD),
                LPARAM(0),
            )
        };
    }

    pub(crate) fn clipboard_owner(&self) -> HWND {
        self.hwnd
    }

    pub(crate) fn speech_setting(&self, enabled: bool) {
        let _ = unsafe {
            PostMessageW(
                self.hwnd,
                SPEECH_SETTING,
                WPARAM(enabled as usize),
                LPARAM(0),
            )
        };
    }

    pub fn open_capsule_tools(&self) {
        let _ = unsafe { PostMessageW(self.hwnd, CAPSULE_TOOLS, WPARAM(0), LPARAM(0)) };
    }

    pub(crate) fn gaming_card(&self, target: crate::perception::Target, body: String) {
        self.post_game_card(GameCard::Show(target, body));
    }

    pub(crate) fn hide_game_card(&self) {
        self.post_game_card(GameCard::Hide);
    }

    fn post_game_card(&self, card: GameCard) {
        if let Ok(mut slot) = self.game_card.lock() {
            let pending = slot.is_some();
            *slot = Some(card);
            if !pending
                && unsafe { PostMessageW(self.hwnd, GAMING_NOTICE, WPARAM(0), LPARAM(0)) }.is_err()
            {
                *slot = None;
            }
        }
    }
    pub(crate) fn command_result(&self, title: &'static str, body: &str) {
        self.notifications.command_result(title, body, || {
            let _ = unsafe { PostMessageW(self.hwnd, RESULT_NOTICE, WPARAM(0), LPARAM(0)) };
        });
    }

    pub(crate) fn set_palette_shortcut(&self, shortcut: &str) {
        unsafe {
            let text = shortcut.to_owned();
            let _ = SendMessageW(
                self.hwnd,
                PALETTE_SHORTCUT,
                WPARAM(0),
                LPARAM(&text as *const String as isize),
            );
        }
    }

    pub fn status(&self, status: Status) {
        unsafe {
            let _ = PostMessageW(self.hwnd, STATUS, WPARAM(status as usize), LPARAM(0));
        }
    }
    pub fn show_web(&self, answer: web_search::Answer) {
        self.notifications.show_web(answer, || {
            let _ = unsafe { PostMessageW(self.hwnd, WEB_ANSWER, WPARAM(0), LPARAM(0)) };
        });
    }
    pub fn show_answer(&self, text: String, notify: bool) {
        self.notifications.show_answer(text, notify, || {
            let _ = unsafe { PostMessageW(self.hwnd, DESKTOP_NOTICE, WPARAM(0), LPARAM(0)) };
        });
    }

    pub(crate) fn power_status(&self, status: Option<String>) {
        if let Ok(mut value) = self.power.lock() {
            if *value != status {
                *value = status;
                let _ = unsafe { PostMessageW(self.hwnd, POWER_STATUS, WPARAM(0), LPARAM(0)) };
            }
        }
    }

    pub fn reminder(&self, body: String) {
        self.notifications.reminder(body, || {
            let _ = unsafe { PostMessageW(self.hwnd, REMINDER, WPARAM(0), LPARAM(0)) };
        });
    }

    pub fn notify(&self, title: &str, body: &str) {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        for (out, unit) in data
            .szInfoTitle
            .iter_mut()
            .take(63)
            .zip(title.encode_utf16())
        {
            *out = unit;
        }
        for (out, unit) in data.szInfo.iter_mut().take(255).zip(body.encode_utf16()) {
            *out = unit;
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn profile(&self, profile: Option<Profile>) {
        let code = match profile {
            None => 0,
            Some(Profile::Eco) => 1,
            Some(Profile::Balanced) => 2,
            Some(Profile::Performance) => 3,
        };
        unsafe {
            let _ = PostMessageW(self.hwnd, ACTIVE_PROFILE, WPARAM(code), LPARAM(0));
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(self.hwnd, WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn show_error(error: &str) {
    let message: Vec<u16> = error.encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(message.as_ptr()),
            w!("LEX Native"),
            MB_OK | MB_ICONERROR,
        );
    }
}

struct State {
    send: async_channel::UnboundedSender<Command>,
    shutdown: watch::Sender<bool>,
    paused: Cell<bool>,
    wake: Cell<bool>,
    tts: Cell<bool>,
    tray_speech_motion: RefCell<Option<(lex_capsule::motion::Spring, Instant)>>,
    tray_menu_style: Cell<Option<(u32, Instant)>>,
    tray_popup: Cell<HWND>,
    visualizer: Cell<bool>,
    gaming_cards: Cell<bool>,
    agents: hub::View,
    agent_profile: PathBuf,
    workspace_view: workspace::View,
    workspace_window: Cell<HWND>,
    palette_binding: Cell<Option<(i32, (u32, u32))>>,
    updater: update_service::Service,
    settings_feedback: input_settings::Feedback,
    model_packs: crate::model_packs::Store,
    settings_window: Cell<HWND>,
    hub_window: Cell<HWND>,
    web_window: Cell<HWND>,
    web_popup: Cell<HWND>,
    answer_window: Cell<HWND>,
    documents_window: Cell<HWND>,
    commands_window: Cell<HWND>,
    clipboard_window: Cell<HWND>,
    notifications: Notifications,
    power: Arc<Mutex<Option<String>>>,
    notification_window: Cell<HWND>,
    gaming_window: Cell<HWND>,
    game_card: Arc<Mutex<Option<GameCard>>>,
    explorer: Cell<u32>,
    icon: Cell<HICON>,
    status: Cell<usize>,
    mode: Cell<PerformanceMode>,
    profile: Cell<Option<PerformanceMode>>,
}

impl State {
    fn open(&self) -> io::Result<HWND> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None).map_err(io::Error::other)?.0);
            let class = w!("LexNativeTrayWindow");
            if RegisterClassW(&WNDCLASSW {
                lpszClassName: class,
                hInstance: instance,
                lpfnWndProc: Some(window_proc),
                ..Default::default()
            }) == 0
            {
                return Err(io::Error::last_os_error());
            }
            // Single instance in this Windows session, including launches while loading.
            if FindWindowW(class, None).0 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "LEX Native уже запущен в трее",
                ));
            }
            self.explorer
                .set(RegisterWindowMessageW(w!("TaskbarCreated")));
            self.icon.set(create_icon()?);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class,
                w!("LEX Native"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                HWND::default(),
                HMENU::default(),
                instance,
                Some((self as *const State).cast()),
            );
            if hwnd.0 == 0 || !self.add_icon(hwnd) {
                if hwnd.0 != 0 {
                    let _ = DestroyWindow(hwnd);
                }
                let _ = DestroyIcon(self.icon.get());
                return Err(io::Error::other("Windows не приняла значок LEX Native"));
            }
            Ok(hwnd)
        }
    }

    fn icon_data(&self, hwnd: HWND) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: CALLBACK,
            hIcon: self.icon.get(),
            ..Default::default()
        };
        let power = self.power.lock().ok().and_then(|value| value.clone());
        let tip = power
            .as_deref()
            .unwrap_or_else(|| Status::text(self.status.get()));
        for (out, input) in data.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
            *out = input;
        }
        data
    }

    fn add_icon(&self, hwnd: HWND) -> bool {
        let mut data = self.icon_data(hwnd);
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                return false;
            }
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
        true
    }

    fn menu(&self, hwnd: HWND) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let mut contrast = HIGHCONTRASTW {
                cbSize: size_of::<HIGHCONTRASTW>() as u32,
                ..Default::default()
            };
            let custom = SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                contrast.cbSize,
                Some((&mut contrast as *mut HIGHCONTRASTW).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok()
                && contrast.dwFlags.0 & HCF_HIGHCONTRASTON.0 == 0;
            let (point, exclude, dpi) = tray_menu_anchor(hwnd);
            // These names remain valid throughout the modal Win32 menu and its destruction.
            let accessible = TRAY_ITEMS.map(|(_, label)| TrayMenuItem {
                accessible: MSAAMENUINFO {
                    dwMSAASignature: MSAA_MENU_SIG as u32,
                    cchWText: label.as_wide().len() as u32,
                    pszWText: PWSTR(label.as_ptr().cast_mut()),
                },
                dpi,
            });
            let brush = if custom {
                CreateSolidBrush(crate::ui_theme::SURFACE)
            } else {
                HBRUSH::default()
            };
            if custom {
                let _ = SetMenuInfo(
                    menu,
                    &MENUINFO {
                        cbSize: size_of::<MENUINFO>() as u32,
                        fMask: MIM_BACKGROUND,
                        hbrBack: brush,
                        ..Default::default()
                    },
                );
            }
            for ((id, label), name) in TRAY_ITEMS.into_iter().zip(&accessible) {
                let flags = if id == TTS && self.tts.get() {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                if AppendMenuW(menu, flags, id, label).is_ok() && custom {
                    let _ = SetMenuItemInfoW(
                        menu,
                        id as u32,
                        false,
                        &MENUITEMINFOW {
                            cbSize: size_of::<MENUITEMINFOW>() as u32,
                            fMask: MIIM_FTYPE | MIIM_DATA,
                            fType: MFT_OWNERDRAW,
                            dwItemData: name as *const TrayMenuItem as usize,
                            ..Default::default()
                        },
                    );
                }
            }
            let _ = SetForegroundWindow(hwnd);
            let flags =
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY | TPM_VERTICAL | TPM_CENTERALIGN;
            if custom && SetTimer(hwnd, TRAY_MOTION_TIMER, 16, None) != 0 {
                self.tray_menu_style.set(Some((dpi, Instant::now())));
                if self.tts.get() && !crate::popup_motion::reduced_motion() {
                    // A single spring reveals the compact speech bars. The menu never polls audio.
                    let mut spring = lex_capsule::motion::Spring::new(0.15, 270., 22.);
                    spring.aim(1.);
                    self.tray_speech_motion
                        .replace(Some((spring, Instant::now())));
                }
            }
            let command = TrackPopupMenuEx(
                menu,
                flags.0,
                point.x,
                point.y,
                hwnd,
                exclude.as_ref().map(|rect| rect as *const TPMPARAMS),
            );
            let _ = KillTimer(hwnd, TRAY_MOTION_TIMER);
            self.tray_speech_motion.replace(None);
            self.tray_menu_style.set(None);
            let popup = self.tray_popup.replace(HWND::default());
            if IsWindow(popup).as_bool() {
                let _ = RemoveWindowSubclass(popup, Some(tray_popup_proc), 1);
                let _ = SetWindowRgn(popup, HRGN::default(), false);
            }
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            if custom {
                let _ = DeleteObject(brush);
            }
            // Explorer restores focus asynchronously. Keep it in LEX when opening a window.
            if matches!(command.0 as usize, 0 | TTS) {
                let _ = Shell_NotifyIconW(NIM_SETFOCUS, &self.icon_data(hwnd));
            }
            self.command(hwnd, command.0 as usize);
        }
    }

    fn settings_menu(&self, hwnd: HWND, anchor: HWND, voice: bool) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let flags = |checked| MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
            if voice {
                let _ = AppendMenuW(menu, flags(self.paused.get()), PAUSE, w!("Пауза микрофона"));
                let _ = AppendMenuW(
                    menu,
                    flags(self.wake.get()),
                    WAKE,
                    w!("Пробуждение по слову «Лекс»"),
                );
            } else {
                let _ = AppendMenuW(
                    menu,
                    flags(self.visualizer.get()),
                    VISUALIZER,
                    w!("Аудиовизуализатор в чёлке"),
                );
                let _ = AppendMenuW(
                    menu,
                    flags(self.gaming_cards.get()),
                    GAMING_CARDS,
                    w!("Игровые карточки"),
                );
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                let profile = self.profile.get().map(name).unwrap_or("загрузка");
                let label: Vec<u16> = format!("Профиль: {profile}")
                    .encode_utf16()
                    .chain([0])
                    .collect();
                let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(label.as_ptr()));
                for (index, mode) in MODES.into_iter().enumerate() {
                    let label: Vec<u16> = name(mode).encode_utf16().chain([0]).collect();
                    let _ = AppendMenuW(
                        menu,
                        flags(mode == self.mode.get()),
                        MODE_START + index,
                        PCWSTR(label.as_ptr()),
                    );
                }
            }
            let mut bounds = RECT::default();
            if GetWindowRect(anchor, &mut bounds).is_err() {
                let _ = DestroyMenu(menu);
                return;
            }
            self.track_menu(
                hwnd,
                GetAncestor(anchor, GA_ROOT),
                menu,
                POINT {
                    x: bounds.left,
                    y: bounds.bottom,
                },
            );
        }
    }

    unsafe fn track_menu(&self, hwnd: HWND, owner: HWND, menu: HMENU, point: POINT) {
        unsafe {
            let command = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                owner,
                None,
            );
            let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            self.command(hwnd, command.0 as usize);
        }
    }

    fn open_workspace(&self, hwnd: HWND) -> HWND {
        let window = workspace::show(
            hwnd,
            &self.workspace_window,
            self.workspace_view.clone(),
            self.send.clone(),
            self.updater.clone(),
            &self.agent_profile,
        );
        self.sync_power(window);
        window
    }

    fn navigate(&self, owner: HWND, section: Section) -> NavigationResult {
        let command = match section {
            Section::Developer => HUB,
            Section::Settings => SETTINGS,
            Section::Web => WEB,
            _ => workspace::section_command(section),
        };
        let mut window = self.open_workspace(owner);
        if window.0 == 0 {
            return NavigationResult::Unavailable;
        }
        if matches!(
            command,
            HUB | SETTINGS
                | WEB
                | workspace::DOCUMENTS
                | workspace::CUSTOM_COMMANDS
                | workspace::CLIPBOARD
        ) {
            self.command(owner, command);
            window = self.workspace_window.get();
        } else {
            unsafe {
                SendMessageW(window, WM_COMMAND, WPARAM(command), LPARAM(0));
            }
        }
        let target = if command == HUB && !self.workspace_view.developer_tab() {
            SETTINGS
        } else {
            command
        };
        match unsafe { SendMessageW(window, workspace::FOCUS_SECTION, WPARAM(target), LPARAM(0)).0 }
        {
            1 => NavigationResult::Opened,
            2 => NavigationResult::FocusDenied,
            _ => NavigationResult::Unavailable,
        }
    }

    fn sync_power(&self, window: HWND) {
        if window.0 != 0 {
            let power = self.power.lock().ok().and_then(|value| value.clone());
            let _ = unsafe {
                SendMessageW(
                    window,
                    workspace::POWER_NOTICE,
                    WPARAM(0),
                    LPARAM(&power as *const Option<String> as isize),
                )
            };
        }
    }

    fn deliver_notice(&self, owner: HWND, delivery: Delivery) {
        match delivery {
            Delivery::Popup { title, body } => {
                native_view::notification(owner, &self.notification_window, title, body)
            }
            Delivery::Inline { text, transient } => {
                let _ = unsafe {
                    SendMessageW(
                        self.workspace_window.get(),
                        workspace::INLINE_NOTICE,
                        WPARAM(usize::from(transient)),
                        LPARAM(&text as *const String as isize),
                    )
                };
            }
            Delivery::Suppressed => {}
        }
    }

    fn bind_palette(&self, hwnd: HWND, text: &str, save: bool) -> io::Result<()> {
        let chord = input_settings::palette_chord(text)?;
        let current = self.palette_binding.get();
        let unchanged = current.is_some_and(|(_, bound)| bound == chord);
        let next = if unchanged {
            current.expect("unchanged binding").0
        } else {
            let id = if current.is_some_and(|(id, _)| id == PALETTE_KEYS[0]) {
                PALETTE_KEYS[1]
            } else {
                PALETTE_KEYS[0]
            };
            unsafe { RegisterHotKey(hwnd, id, HOT_KEY_MODIFIERS(chord.0) | MOD_NOREPEAT, chord.1) }
                .map_err(|_| io::Error::other("Комбинация занята или зарезервирована Windows."))?;
            id
        };
        if save {
            if let Err(error) = crate::user_profile::save_palette(&self.agent_profile, text) {
                if !unchanged {
                    let _ = unsafe { UnregisterHotKey(hwnd, next) };
                }
                return Err(error);
            }
        }
        if let Some((previous, _)) = current.filter(|_| !unchanged) {
            let _ = unsafe { UnregisterHotKey(hwnd, previous) };
        }
        self.palette_binding.set(Some((next, chord)));
        Ok(())
    }

    fn restore_palette_shortcut(&self, hwnd: HWND) {
        let configured = input_settings::palette_shortcut(&self.agent_profile);
        if self.bind_palette(hwnd, &configured, false).is_err() {
            let alternate = input_settings::PALETTE_ALTERNATE;
            if self.bind_palette(hwnd, alternate, false).is_ok() {
                self.settings_feedback.set(format!(
                    "Клавиша {configured} недоступна. Активна {alternate}."
                ));
            } else {
                self.settings_feedback
                    .set("Клавиша палитры недоступна. Откройте её из меню трея.");
            }
        }
    }

    fn command(&self, hwnd: HWND, command: usize) {
        let category = match command {
            workspace::CAPSULE_OPTIONS => Some(input_settings::INTERFACE),
            HUB if !self.workspace_view.developer_tab() => Some(input_settings::DEVELOPER),
            _ => None,
        };
        let command = if category.is_some() {
            SETTINGS
        } else {
            command
        };
        match command {
            VISUALIZER => {
                let enabled = !self.visualizer.get();
                self.visualizer.set(enabled);
                let _ = self.send.send(Command::Visualizer(enabled));
            }
            GAMING_CARDS => {
                let enabled = !self.gaming_cards.get();
                self.gaming_cards.set(enabled);
                if !enabled {
                    native_view::hide_gaming_card(&self.gaming_window);
                }
                let _ = self.send.send(Command::GamingCards(enabled));
            }
            POWER_CANCEL => {
                let _ = self.send.send(Command::CancelPower);
            }
            PAUSE => {
                self.paused.set(!self.paused.get());
                let _ = self.send.send(Command::Pause(self.paused.get()));
            }
            WAKE => {
                self.wake.set(!self.wake.get());
                let _ = self.send.send(Command::Wake(self.wake.get()));
            }
            TTS => {
                self.tts.set(!self.tts.get());
                let _ = self.send.send(Command::Tts(self.tts.get()));
            }
            WORKSPACE | workspace::CONVERSATION => {
                let window = self.open_workspace(hwnd);
                if window.0 != 0 && command == workspace::CONVERSATION {
                    unsafe {
                        SendMessageW(window, WM_COMMAND, WPARAM(command), LPARAM(0));
                    }
                }
            }
            workspace::PALETTE => {
                let foreground = unsafe { GetForegroundWindow() };
                let window = self.open_workspace(hwnd);
                if window.0 != 0 {
                    unsafe {
                        let _ = SendMessageW(
                            window,
                            workspace::OPEN_PALETTE,
                            WPARAM(0),
                            LPARAM(foreground.0),
                        );
                    }
                }
            }
            HUB
            | SETTINGS
            | WEB
            | ANSWER
            | workspace::DOCUMENTS
            | workspace::CUSTOM_COMMANDS
            | workspace::CLIPBOARD => {
                let window = self.open_workspace(hwnd);
                if window.0 == 0 {
                    return;
                }
                let child = match command {
                    workspace::CLIPBOARD => crate::clipboard_page::embed(
                        window,
                        &self.clipboard_window,
                        self.workspace_view.4.clone(),
                        self.send.clone(),
                    ),
                    workspace::CUSTOM_COMMANDS => crate::commands_page::embed(
                        window,
                        &self.commands_window,
                        self.workspace_view.3.clone(),
                        self.send.clone(),
                    ),
                    workspace::DOCUMENTS => crate::documents_page::embed(
                        window,
                        &self.documents_window,
                        self.workspace_view.2.clone(),
                        self.send.clone(),
                    ),
                    HUB => {
                        native_view::hub(
                            window,
                            &self.hub_window,
                            self.agents.clone(),
                            self.agent_profile.clone(),
                        );
                        self.hub_window.get()
                    }
                    SETTINGS => {
                        if !unsafe { IsWindow(self.settings_window.get()).as_bool() } {
                            self.settings_window.set(input_settings::embed(
                                window,
                                hwnd,
                                &self.agent_profile,
                                self.send.clone(),
                                self.settings_feedback.clone(),
                                self.tts.get(),
                                self.model_packs.clone(),
                            ));
                        }
                        self.settings_window.get()
                    }
                    WEB => {
                        let answer = self.notifications.last_web();
                        if let Some(answer) = answer {
                            native_view::web(window, &self.web_window, answer, true);
                            self.web_window.get()
                        } else {
                            native_view::answer(
                                window,
                                &self.web_window,
                                "В этом сеансе веб-ответов пока нет.".into(),
                            );
                            self.web_window.get()
                        }
                    }
                    _ => {
                        let answer = self
                            .notifications
                            .last_answer()
                            .unwrap_or_else(|| "В этом сеансе ответов пока нет.".into());
                        native_view::answer(window, &self.answer_window, answer);
                        self.answer_window.get()
                    }
                };
                if let Some(id) = category {
                    unsafe {
                        SendMessageW(child, WM_COMMAND, WPARAM(id), LPARAM(0));
                    }
                }
                let _ = unsafe {
                    SendMessageW(
                        window,
                        workspace::SELECT_PAGE,
                        WPARAM(command),
                        LPARAM(child.0),
                    )
                };
            }
            EXIT => {
                let _ = self.shutdown.send(true);
            }
            id if (MODE_START..MODE_START + MODES.len()).contains(&id) => {
                let mode = MODES[id - MODE_START];
                self.mode.set(mode);
                let _ = self.send.send(Command::Mode(mode));
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        // The creating thread owns this State until after DestroyWindow.
        let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        return LRESULT(1);
    }
    // Tray methods only run on the owning thread. Shell calls may dispatch other messages.
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State };
    if state.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    match message {
        WM_TIMER if wparam.0 == TRAY_MOTION_TIMER => {
            let running = {
                let mut motion = unsafe { (*state).tray_speech_motion.borrow_mut() };
                motion.as_mut().is_some_and(|(spring, previous)| {
                    let seconds = lex_capsule::motion::elapsed(Instant::now(), previous);
                    spring.advance(seconds, crate::popup_motion::reduced_motion());
                    spring.running()
                })
            };
            unsafe {
                let owner = &*state;
                if let Some((dpi, started)) = owner.tray_menu_style.get() {
                    let mut popup = owner.tray_popup.get();
                    if popup.0 == 0 {
                        popup = tray_popup_window(hwnd);
                        if popup.0 != 0 && round_tray_popup(popup, dpi) {
                            owner.tray_popup.set(popup);
                        }
                    }
                    if popup.0 != 0 {
                        let _ = InvalidateRect(popup, None, false);
                    }
                    if !running
                        && (owner.tray_popup.get().0 != 0 || started.elapsed().as_millis() > 240)
                    {
                        let _ = KillTimer(hwnd, TRAY_MOTION_TIMER);
                    }
                } else {
                    let _ = KillTimer(hwnd, TRAY_MOTION_TIMER);
                }
            }
            LRESULT(0)
        }
        WM_MEASUREITEM if lparam.0 != 0 => {
            let item = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
            if item.CtlType == ODT_MENU && tray_menu_label(item.itemID, item.itemData).is_some() {
                let data = unsafe { &*(item.itemData as *const TrayMenuItem) };
                item.itemWidth = tray_menu_px(data.dpi, 174) as u32;
                item.itemHeight = tray_menu_px(data.dpi, 33) as u32;
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_DRAWITEM if lparam.0 != 0 => {
            let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            if item.CtlType == ODT_MENU {
                if let Some(label) = tray_menu_label(item.itemID, item.itemData) {
                    let data = unsafe { &*(item.itemData as *const TrayMenuItem) };
                    let motion = unsafe { (*state).tray_speech_motion.borrow() };
                    let speech_glow = motion.as_ref().map_or(1., |(spring, _)| spring.value);
                    unsafe { draw_tray_menu_item(item, label, data.dpi, speech_glow) };
                    return LRESULT(1);
                }
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        CALLBACK
            if matches!(
                lparam.0 as u32 & 0xffff,
                WM_CONTEXTMENU | WM_RBUTTONUP | NIN_KEYSELECT | NIN_SELECT
            ) =>
        {
            unsafe {
                (*state).menu(hwnd);
            }
            LRESULT(0)
        }
        WM_HOTKEY
            if unsafe {
                (*state)
                    .palette_binding
                    .get()
                    .is_some_and(|(id, _)| id as usize == wparam.0)
            } =>
        {
            if !crate::input_settings::recording_hotkey() {
                unsafe { (*state).command(hwnd, workspace::PALETTE) };
            }
            LRESULT(0)
        }
        PALETTE_SHORTCUT if lparam.0 != 0 => unsafe {
            let text = &*(lparam.0 as *const String);
            let feedback = match (*state).bind_palette(hwnd, text, true) {
                Ok(()) => format!("Клавиша палитры сохранена: {text}."),
                Err(error) => format!("Клавиша палитры не изменена. {error}"),
            };
            (*state).settings_feedback.set(feedback);
            LRESULT(0)
        },
        SPEECH_SETTING => unsafe {
            let enabled = wparam.0 != 0;
            (*state).tts.set(enabled);
            input_settings::set_speech((*state).settings_window.get(), enabled);
            LRESULT(0)
        },
        NAVIGATE_WORKSPACE => unsafe {
            if let Some(section) = Section::from_id(wparam.0) {
                let result = (*state).navigate(hwnd, section);
                let _ = (*state)
                    .send
                    .send(Command::NavigationResult(section, result));
            }
            LRESULT(0)
        },
        SETTINGS_OPTIONS => {
            unsafe { (*state).settings_menu(hwnd, HWND(lparam.0), wparam.0 != 0) };
            LRESULT(0)
        }
        WM_COMMAND => {
            unsafe {
                (*state).command(hwnd, wparam.0 & 0xffff);
            }
            LRESULT(0)
        }
        STATUS => {
            unsafe {
                (*state).status.set(wparam.0);
                let _ = Shell_NotifyIconW(NIM_MODIFY, &(*state).icon_data(hwnd));
            }
            LRESULT(0)
        }
        POWER_STATUS => unsafe {
            (*state).sync_power((*state).workspace_window.get());
            let _ = Shell_NotifyIconW(NIM_MODIFY, &(*state).icon_data(hwnd));
            LRESULT(0)
        },
        CAPSULE_TOOLS => unsafe {
            let target = crate::perception::Target::foreground();
            let focused = crate::actions::Target::capture();
            let foreground = GetForegroundWindow();
            let edits = [
                (crate::selection::Edit::Correct, w!("Исправить выделенное")),
                (crate::selection::Edit::Shorten, w!("Сократить выделенное")),
                (
                    crate::selection::Edit::Translate,
                    w!("Перевести выделенное"),
                ),
                (
                    crate::selection::Edit::Custom,
                    w!("Своя правка выделения голосом"),
                ),
            ];
            if let Ok(menu) = CreatePopupMenu() {
                for (id, name) in [
                    (workspace::CONVERSATION, w!("Написать команду")),
                    (READ_SCREEN, w!("Прочитать экран")),
                    (ANSWER, w!("Последний ответ")),
                    (WEB, w!("Последний веб-ответ")),
                    (workspace::CLIPBOARD, w!("Буфер обмена")),
                ] {
                    let _ = AppendMenuW(menu, MF_STRING, id, name);
                }
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                for (index, (_, title)) in edits.iter().enumerate() {
                    let _ = AppendMenuW(menu, MF_STRING, SELECTION_START + index, *title);
                }
                let mut point = POINT::default();
                let _ = GetCursorPos(&mut point);
                let id = TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_NONOTIFY,
                    point.x,
                    point.y,
                    0,
                    hwnd,
                    None,
                );
                let _ = DestroyMenu(menu);
                let current = GetForegroundWindow();
                let mut pid = 0;
                GetWindowThreadProcessId(current, Some(&mut pid));
                if (current.0 == 0 || pid == std::process::id()) && foreground.0 != 0 {
                    let _ = SetForegroundWindow(foreground);
                }
                if let Some((edit, _)) = (id.0 as usize)
                    .checked_sub(SELECTION_START)
                    .and_then(|index| edits.get(index))
                {
                    let _ = (*state).send.send(Command::EditSelection(*edit, focused));
                } else if id.0 as usize == READ_SCREEN {
                    let _ = (*state).send.send(Command::ReadScreen(target));
                } else {
                    (*state).command(hwnd, id.0 as usize);
                }
            }
            LRESULT(0)
        },
        DESKTOP_NOTICE => unsafe {
            let state = &*state;
            if let Some((title, body)) = state.notifications.take_card() {
                state.deliver_notice(hwnd, Delivery::Popup { title, body });
            }
            LRESULT(0)
        },
        GAMING_NOTICE => unsafe {
            let state = &*state;
            let update = state.game_card.lock().ok().and_then(|mut slot| slot.take());
            match update {
                Some(GameCard::Show(target, body)) if state.gaming_cards.get() => {
                    native_view::gaming_card(hwnd, &state.gaming_window, target, body);
                }
                Some(GameCard::Hide) => native_view::hide_gaming_card(&state.gaming_window),
                _ => {}
            }
            LRESULT(0)
        },
        RESULT_NOTICE => unsafe {
            let state = &*state;
            if let Some(result) = state.notifications.take_result() {
                let workspace = state.workspace_window.get();
                let delivery = Notifications::result_delivery(
                    result,
                    GetForegroundWindow() == workspace && workspace.0 != 0,
                    crate::performance::fullscreen,
                );
                state.deliver_notice(hwnd, delivery);
            }
            LRESULT(0)
        },
        UPDATE_READY => unsafe {
            let state = &*state;
            let window = state.workspace_window.get();
            let delivery = Notifications::update_delivery(
                IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool(),
                || state.updater.status().0,
            );
            state.deliver_notice(hwnd, delivery);
            LRESULT(0)
        },
        REMINDER => unsafe {
            let state = &*state;
            if let Some(message) = state.notifications.take_reminder() {
                let window = state.workspace_window.get();
                let delivery = Notifications::reminder_delivery(
                    message,
                    IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool(),
                );
                state.deliver_notice(hwnd, delivery);
            }
            LRESULT(0)
        },
        WEB_ANSWER => unsafe {
            if let Some(answer) = (*state).notifications.last_web() {
                let window = (*state).workspace_window.get();
                if IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() {
                    // Keep typed replies inside Lex. Voice requests still use the desktop card.
                    native_view::web(window, &(*state).web_window, answer, true);
                } else {
                    native_view::web(hwnd, &(*state).web_popup, answer, false);
                }
            }
            LRESULT(0)
        },
        ACTIVE_PROFILE => {
            let mode = MODES
                .get(wparam.0)
                .copied()
                .filter(|mode| *mode != PerformanceMode::Auto);
            unsafe {
                (*state).profile.set(mode);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                if let Some((id, _)) = (*state).palette_binding.take() {
                    let _ = UnregisterHotKey(hwnd, id);
                }
                let workspace = (*state).workspace_window.take();
                if IsWindow(workspace).as_bool() {
                    let _ = DestroyWindow(workspace);
                }
                let _ = Shell_NotifyIconW(NIM_DELETE, &(*state).icon_data(hwnd));
                let _ = (*state).shutdown.send(true);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        },
        message if message == unsafe { (*state).explorer.get() } && message != 0 => {
            unsafe {
                (*state).add_icon(hwnd);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

pub(crate) fn create_icon() -> io::Result<HICON> {
    const SIDE: usize = 32;
    let mut xor = [0u8; SIDE * SIDE * 4];
    let mut and = [0u8; SIDE * SIDE / 8];
    let coverage = |x: f32, y: f32, half_line: f32, radius: f32| {
        let dx = (x.abs() - half_line).max(0.0);
        ((radius + 0.5) - (dx * dx + y * y).sqrt()).clamp(0.0, 1.0)
    };
    for y in 0..SIDE {
        for x in 0..SIDE {
            let px = x as f32 + 0.5 - SIDE as f32 / 2.0;
            let py = y as f32 + 0.5 - SIDE as f32 / 2.0;
            let alpha = coverage(px, py, 7.0, 7.0);
            if alpha == 0.0 {
                and[y * (SIDE / 8) + x / 8] |= 0x80 >> (x % 8);
            }
            let inner = coverage(px, py, 7.0, 6.3);
            let eye = coverage(px.abs() - 5.0, py, 1.9, 1.4);
            let shade = (20.0 * inner + 139.0 * (alpha - inner) + 235.0 * eye).round() as u8;
            let index = (y * SIDE + x) * 4;
            xor[index..index + 4].copy_from_slice(&[
                shade,
                shade,
                shade,
                (alpha * 255.0).round() as u8,
            ]);
        }
    }
    unsafe {
        CreateIcon(
            HINSTANCE::default(),
            SIDE as i32,
            SIDE as i32,
            1,
            32,
            and.as_ptr(),
            xor.as_ptr(),
        )
        .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    use std::time::Duration;
    use windows::Win32::{
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::{
            Accessibility::{CUIAutomation, IUIAutomation, UIA_ButtonControlTypeId},
            Input::KeyboardAndMouse::*,
        },
    };

    #[test]
    fn menu_geometry_scales_at_supported_windows_dpi() {
        let actual = [96, 120, 144, 192].map(|dpi| {
            [
                tray_menu_px(dpi, 174),
                tray_menu_px(dpi, 33),
                tray_menu_px(dpi, 24),
            ]
        });
        assert_eq!(
            actual,
            [[174, 33, 24], [218, 41, 30], [261, 50, 36], [348, 66, 48]]
        );
    }
    #[tokio::test]
    #[ignore = "uses real Windows foreground focus, UI Automation and one key press"]
    async fn windows_voice_navigation_focus_and_uia() {
        let root = crate::test_profile::TestProfile::new();
        let view = workspace::View::default();
        let mut tray = Tray::start(
            PerformanceMode::Eco,
            crate::profile::Settings::default(),
            hub::View::default(),
            root.path().into(),
            view,
            input_settings::Feedback::default(),
            crate::model_packs::Store::new(root.path(), root.path()),
        )
        .unwrap();
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _com = Com;
        let reader: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let read_focus = || unsafe {
            let item = reader.GetFocusedElement().unwrap();
            assert!(item.CurrentHasKeyboardFocus().unwrap().as_bool());
            assert_eq!(item.CurrentControlType().unwrap(), UIA_ButtonControlTypeId);
            item.CurrentName().unwrap().to_string()
        };

        async fn navigate(tray: &mut Tray, section: Section) -> NavigationResult {
            assert!(tray.navigation().open(section));
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = tray.commands.recv().await {
                    if let Command::NavigationResult(actual, status) = event {
                        assert_eq!(actual, section);
                        return status;
                    }
                }
                panic!("navigation result was not delivered");
            })
            .await
            .unwrap()
        }
        let history = navigate(&mut tray, Section::History).await;
        if matches!(history, NavigationResult::FocusDenied) {
            // Activate the QA window with a real click. No input is sent to other apps.
            unsafe {
                let window = FindWindowW(w!("LexNativeWorkspace"), None);
                let mut owner = 0;
                GetWindowThreadProcessId(window, Some(&mut owner));
                assert_eq!(owner, std::process::id());
                SetWindowPos(
                    window,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                )
                .unwrap();
                let mut rect = RECT::default();
                GetWindowRect(window, &mut rect).unwrap();
                let point = POINT {
                    x: rect.left + 150,
                    y: rect.top + 14,
                };
                let mut saved = POINT::default();
                GetCursorPos(&mut saved).unwrap();
                SetCursorPos(point.x, point.y).unwrap();
                let target = GetAncestor(WindowFromPoint(point), GA_ROOT);
                if target != window {
                    let _ = SetCursorPos(saved.x, saved.y);
                }
                assert_eq!(target, window);
                let click = [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP].map(|flags| INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                });
                let sent = SendInput(&click, size_of::<INPUT>() as i32);
                tokio::time::sleep(Duration::from_millis(180)).await;
                let _ = SetCursorPos(saved.x, saved.y);
                assert_eq!(sent, 2);
                assert_eq!(GetForegroundWindow(), window);
                SetWindowPos(
                    window,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                )
                .unwrap();
            }
        }
        assert!(matches!(
            navigate(&mut tray, Section::History).await,
            NavigationResult::Opened
        ));
        assert_eq!(read_focus(), "Разговор");
        let window = unsafe { GetForegroundWindow() };
        let caption = || unsafe {
            let mut text = [0; 80];
            let len = GetWindowTextW(GetDlgItem(window, 311), &mut text).max(0) as usize;
            String::from_utf16_lossy(&text[..len])
        };
        assert_eq!(caption(), "История");
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut pid));
        }
        assert_eq!(
            pid,
            std::process::id(),
            "keyboard input must target the test workspace"
        );
        let mut ui_flags = unsafe { SendMessageW(window, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)) }.0;
        assert_eq!(ui_flags & UISF_HIDEFOCUS as isize, 0);
        let down_and_up = [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_DOWN,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        });
        assert_eq!(
            unsafe { SendInput(&down_and_up, size_of::<INPUT>() as i32) },
            2
        );
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(unsafe { GetForegroundWindow() }, window);
        assert_ne!(read_focus(), "Разговор");
        assert!(matches!(
            navigate(&mut tray, Section::Settings).await,
            NavigationResult::Opened
        ));
        assert_eq!(read_focus(), "Настройки");
        assert!(matches!(
            navigate(&mut tray, Section::Dictation).await,
            NavigationResult::Opened
        ));
        assert_eq!(read_focus(), "Главная");
        assert_eq!(caption(), "");
        assert!(unsafe { IsWindowVisible(GetDlgItem(window, 392)).as_bool() });
        // The focused button stays named after a live page switch.
        ui_flags = unsafe { SendMessageW(window, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)) }.0;
        assert_eq!(ui_flags & UISF_HIDEFOCUS as isize, 0);
        println!("workspace_focus_and_uia=ok: История / Разговор → keyboard → Настройки → Диктовка / Главная");
    }
}

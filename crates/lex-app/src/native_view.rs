use crate::{
    agent_setup::{auth, Agent},
    hub,
    perception::Target,
    popup_motion::{self, Entrance},
    profile, web_search,
};
use std::{
    cell::Cell,
    path::PathBuf,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, SetBkColor, SetTextColor, HBRUSH, HDC},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{
                ShowScrollBar, BST_CHECKED, EM_GETFIRSTVISIBLELINE, EM_GETLINECOUNT, EM_LINESCROLL,
            },
            Input::KeyboardAndMouse::{
                GetFocus, GetKeyState, SetFocus, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB,
            },
            WindowsAndMessaging::*,
        },
    },
};

enum Content {
    Hub(hub::View, PathBuf),
    Web(web_search::Answer),
    Notification(String),
    Gaming(Target, String),
}

impl Content {
    fn compact(&self) -> bool {
        matches!(self, Self::Notification(_) | Self::Gaming(..))
    }

    fn passive(&self) -> bool {
        self.game_target().is_some()
    }

    fn game_target(&self) -> Option<Target> {
        match self {
            Self::Gaming(target, _) => Some(*target),
            _ => None,
        }
    }

    fn popup_entrance(&self, owner: HWND) -> Option<Entrance> {
        if let Some(target) = self.game_target() {
            Entrance::for_game_window(target.checked_handle().ok()?)
        } else {
            Entrance::for_popup(owner, self.compact())
        }
    }
}

struct Viewer {
    edit: HWND,
    content: Content,
    displayed: String,
    buttons: [HWND; Agent::ALL.len()],
    setup_label: HWND,
    integration_heading: HWND,
    integration_caption: HWND,
    account_button: HWND,
    account_status: [auth::Status; Agent::ALL.len()],
    account_job: Option<(usize, mpsc::Receiver<auth::Status>)>,
    connection_badge: HWND,
    history_toggle: HWND,
    history_collapsed: bool,
    agent_connection: Cell<Option<bool>>,
    hub_has_activity: bool,
    provider_heading: HWND,
    session_heading: HWND,
    provider_selector: HWND,
    provider_rows: [HWND; Agent::ALL.len()],
    hub_details: [HWND; 3],
    summary_labels: [HWND; 4],
    selected_agent: usize,
    setup_exe: PathBuf,
    card_header: HWND,
    close_button: HWND,
    sources_button: HWND,
    pin_button: HWND,
    fold_button: HWND,
    web_timeout: Option<Instant>,
    illustrations: Vec<Arc<crate::web_media::Illustration>>,
    image_results: Option<mpsc::Receiver<Arc<crate::web_media::Illustration>>>,
    entrance: Option<Entrance>,
    background: HBRUSH,
}

const NOTIFICATION_TIMEOUT: usize = 3;
const WEB_TIMEOUT: usize = 4;
const WEB_IDLE: Duration = Duration::from_secs(45);
const WEB_IDLE_GRACE: Duration = Duration::from_secs(10);
const GAMING_FOREGROUND_WATCH: usize = 5;
const SS_NOPREFIX: WINDOW_STYLE = WINDOW_STYLE(0x0080);
const CLOSE_CARD: usize = 190;
const ILLUSTRATIONS: usize = 192;
const WEB_SOURCES: usize = 191;
const WEB_TEXT: usize = 193;
const WEB_PIN: usize = 194;
const WEB_FOLD: usize = 195;

pub(crate) fn web_key(popup: HWND, page: HWND, message: &MSG) -> bool {
    if message.message != WM_KEYDOWN {
        return false;
    }
    unsafe {
        let in_popup =
            popup.0 != 0 && (message.hwnd == popup || IsChild(popup, message.hwnd).as_bool());
        let in_page = page.0 != 0 && IsChild(page, message.hwnd).as_bool();
        if !in_popup && !in_page {
            return false;
        }
        let key = message.wParam.0;
        if in_popup && key == usize::from(VK_ESCAPE.0) {
            let _ = PostMessageW(popup, WM_CLOSE, WPARAM(0), LPARAM(0));
            return true;
        }
        if in_popup && key == usize::from(VK_TAB.0) {
            let backwards = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
            let current = if message.hwnd == popup {
                HWND::default()
            } else {
                message.hwnd
            };
            let next = GetNextDlgTabItem(popup, current, backwards);
            if next.0 != 0 {
                SendMessageW(
                    next,
                    WM_CHANGEUISTATE,
                    WPARAM(UIS_CLEAR as usize | ((UISF_HIDEFOCUS as usize) << 16)),
                    LPARAM(0),
                );
                let _ = SetFocus(next);
            }
            return true;
        }
        let id = GetDlgCtrlID(message.hwnd) as usize;
        if matches!(id, WEB_SOURCES | CLOSE_CARD | WEB_PIN | WEB_FOLD)
            && key == usize::from(VK_RETURN.0)
        {
            if message.lParam.0 & (1 << 30) == 0 {
                let _ = PostMessageW(message.hwnd, BM_CLICK, WPARAM(0), LPARAM(0));
            }
            return true;
        }
    }
    false
}
const AGENT_BUTTON: usize = 201;
const AGENT_PROVIDER: usize = 209;
const HUB_PROVIDER_ROW: usize = 220;
const HUB_INTEGRATION: usize = 210;
const HUB_SESSIONS: usize = 211;
const HUB_STATUS: usize = 212;
const HUB_PROVIDER_LABEL: usize = 213;
const HUB_CONNECTION_BADGE: usize = 236;
const HUB_HISTORY_TOGGLE: usize = 237;
const HUB_ACCOUNT: usize = 238;

fn hub_rail_width(width: i32, scale: impl Fn(i32) -> i32) -> i32 {
    (width * 21 / 100).clamp(scale(167), scale(270)).min(width)
}

fn hub_title_width(window: HWND, title: &str) -> i32 {
    use windows::Win32::Graphics::Gdi::{GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject};
    let mut size = SIZE::default();
    let text = title.encode_utf16().collect::<Vec<_>>();
    unsafe {
        let dc = GetDC(window);
        if dc.0 != 0 {
            let font = crate::typography::at(window, lex_capsule::typography::Role::Title);
            let old = SelectObject(dc, font);
            let _ = GetTextExtentPoint32W(dc, &text, &mut size);
            let _ = SelectObject(dc, old);
            let _ = ReleaseDC(window, dc);
        }
    }
    size.cx
}

fn provider_icon(agent: Agent) -> usize {
    match agent {
        Agent::Codex | Agent::OpenCode => 106,
        Agent::Claude | Agent::ClaudeDesktop => 322,
        Agent::Gemini | Agent::Antigravity => 107,
        Agent::Cursor => crate::workspace::CLIPBOARD,
        Agent::Copilot => 368,
    }
}

pub(crate) fn hub(owner: HWND, slot: &Cell<HWND>, view: hub::View, root: PathBuf) {
    show(
        owner,
        slot,
        w!("Developer Hub"),
        Content::Hub(view, root),
        false,
        true,
    );
}

pub(crate) fn web(owner: HWND, slot: &Cell<HWND>, answer: web_search::Answer, embedded: bool) {
    show(
        owner,
        slot,
        w!("Веб-ответ и источники"),
        Content::Web(answer),
        !embedded,
        embedded,
    );
}

pub(crate) fn answer(owner: HWND, slot: &Cell<HWND>, text: String) {
    show(
        owner,
        slot,
        w!("Последний ответ"),
        Content::Notification(text),
        false,
        true,
    );
}

pub(crate) fn notification(owner: HWND, slot: &Cell<HWND>, title: &str, body: String) {
    let title: Vec<_> = title.encode_utf16().chain([0]).collect();
    show(
        owner,
        slot,
        PCWSTR(title.as_ptr()),
        Content::Notification(body),
        true,
        false,
    );
}

pub(crate) fn gaming_card(owner: HWND, slot: &Cell<HWND>, target: Target, body: String) {
    if target.check().is_err() {
        return;
    }
    show(
        owner,
        slot,
        w!("Gaming Copilot"),
        Content::Gaming(target, body),
        true,
        false,
    );
}

pub(crate) fn hide_gaming_card(slot: &Cell<HWND>) {
    let window = slot.replace(HWND::default());
    if unsafe { IsWindow(window).as_bool() } {
        // Hiding immediately avoids leaving old game context on screen after cancellation.
        let _ = unsafe { DestroyWindow(window) };
    }
}

fn show(
    owner: HWND,
    slot: &Cell<HWND>,
    title: PCWSTR,
    content: Content,
    automatic: bool,
    embedded: bool,
) {
    // Popup coordinates are in device pixels, independent of the tray thread's default DPI.
    let _dpi = (!embedded).then(popup_motion::DpiScope::enter);
    unsafe {
        if IsWindow(slot.get()).as_bool() {
            let window = slot.get();
            let viewer = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Viewer;
            if !viewer.is_null() {
                (*viewer).content = content;
                if matches!((*viewer).content, Content::Hub(..)) {
                    (*viewer).update_buttons();
                }
                (*viewer).refresh();
                (*viewer).update_card_controls();
                (*viewer).load_images(window);
                (*viewer).resize(window);
                let compact = (*viewer).content.compact();
                if !embedded && compact {
                    let _ = SetWindowTextW(window, title);
                    let _ = SetWindowTextW((*viewer).card_header, title);
                    SetTimer(window, NOTIFICATION_TIMEOUT, 7000, None);
                }
                let pinned = (*viewer).web_pinned();
                (*viewer).arm_web_timeout(window);
                let destination = (*viewer).content.popup_entrance(owner);
                if let Some(entrance) = &mut (*viewer).entrance {
                    if !pinned && GetForegroundWindow() != window {
                        if let Some(destination) = destination {
                            entrance.relocate(destination);
                        }
                    }
                    entrance.retarget(1.);
                    let motion = *entrance;
                    schedule_popup_motion(window, motion);
                }
            }
            if !automatic && !embedded {
                let _ = ShowWindow(window, SW_RESTORE);
                let _ = SetForegroundWindow(window);
            }
            return;
        }
        let class = w!("LexNativeReadOnlyPanel");
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let instance = HINSTANCE(module.0);
        RegisterClassW(&WNDCLASSW {
            lpszClassName: class,
            hInstance: instance,
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        });
        let is_hub = matches!(content, Content::Hub(..));
        let compact = !embedded && content.compact();
        let passive = content.passive();
        let entrance = (!embedded && !matches!(content, Content::Hub(..)))
            .then(|| content.popup_entrance(owner))
            .flatten();
        if passive && entrance.is_none() {
            return;
        }
        let ex_style = if entrance.is_some() {
            // Show and reposition without activation. Only notifications are never focusable.
            let activation = if compact {
                WS_EX_NOACTIVATE
            } else {
                WINDOW_EX_STYLE(0)
            };
            let pointer = if passive {
                // Windows passes pointer input through layered transparent windows to
                // windows underneath, including windows in other processes.
                WS_EX_TRANSPARENT
            } else {
                WINDOW_EX_STYLE(0)
            };
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | activation | pointer
        } else if embedded && is_hub {
            WS_EX_CONTROLPARENT
        } else {
            WINDOW_EX_STYLE(0)
        };
        let (x, y, width, height) =
            entrance.map_or((CW_USEDEFAULT, CW_USEDEFAULT, 740, 440), |motion| {
                let rect = motion.initial_bounds();
                (
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                )
            });
        let hwnd = CreateWindowExW(
            ex_style,
            class,
            title,
            if embedded {
                WS_CHILD | WS_CLIPCHILDREN | if is_hub { WINDOW_STYLE(0) } else { WS_TABSTOP }
            } else if entrance.is_some() {
                WS_POPUP
            } else {
                WS_OVERLAPPEDWINDOW
            },
            x,
            y,
            width,
            height,
            owner,
            HMENU::default(),
            instance,
            None,
        );
        if hwnd.0 == 0 {
            return;
        }
        let dark = embedded || !is_hub;
        let (body_class, body_style) = if passive {
            (w!("STATIC"), SS_NOPREFIX)
        } else {
            (
                w!("EDIT"),
                WS_VSCROLL
                    | WS_TABSTOP
                    | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_READONLY) as u32),
            )
        };
        let edit = CreateWindowExW(
            if dark {
                WINDOW_EX_STYLE(0)
            } else {
                WS_EX_CLIENTEDGE
            },
            body_class,
            w!(""),
            WS_CHILD | WS_VISIBLE | body_style,
            0,
            0,
            1,
            1,
            hwnd,
            HMENU(WEB_TEXT as isize),
            instance,
            None,
        );
        if edit.0 == 0 {
            let _ = DestroyWindow(hwnd);
            return;
        }
        SendMessageW(
            edit,
            WM_SETFONT,
            WPARAM(crate::typography::control(edit).0 as usize),
            LPARAM(1),
        );
        let mut viewer = Box::new(Viewer {
            edit,
            content,
            displayed: String::new(),
            entrance,
            background: if dark {
                CreateSolidBrush(if is_hub {
                    crate::ui_theme::BG
                } else {
                    crate::ui_theme::SURFACE
                })
            } else {
                HBRUSH::default()
            },
            buttons: [HWND::default(); Agent::ALL.len()],
            setup_label: HWND::default(),
            integration_heading: HWND::default(),
            integration_caption: HWND::default(),
            account_button: HWND::default(),
            account_status: Agent::ALL.map(|agent| {
                if agent.account().check.is_some() {
                    auth::Status::Unchecked
                } else {
                    auth::Status::InClient
                }
            }),
            account_job: None,
            connection_badge: HWND::default(),
            history_toggle: HWND::default(),
            history_collapsed: true,
            agent_connection: Cell::new(None),
            hub_has_activity: false,
            provider_heading: HWND::default(),
            session_heading: HWND::default(),
            provider_selector: HWND::default(),
            provider_rows: [HWND::default(); Agent::ALL.len()],
            hub_details: [HWND::default(); 3],
            summary_labels: [HWND::default(); 4],
            selected_agent: 0,
            card_header: HWND::default(),
            close_button: HWND::default(),
            sources_button: HWND::default(),
            pin_button: HWND::default(),
            fold_button: HWND::default(),
            web_timeout: None,
            illustrations: Vec::new(),
            image_results: None,
            setup_exe: std::env::current_exe()
                .map(|path| path.with_file_name("lex-native.exe"))
                .unwrap_or_default(),
        });
        if !embedded && viewer.entrance.is_some() {
            viewer.add_card_controls(hwnd, instance, title);
        }
        if matches!(viewer.content, Content::Hub(..)) {
            viewer.add_setup_controls(hwnd, instance);
        } else if embedded {
            viewer.add_sources_button(hwnd, instance);
        }
        viewer.update_card_controls();
        viewer.resize(hwnd);
        viewer.refresh();
        viewer.load_images(hwnd);
        if matches!(viewer.content, Content::Hub(..)) {
            SetTimer(hwnd, 1, 350, None);
        }
        let initial_motion = viewer.entrance;
        viewer.arm_web_timeout(hwnd);
        if compact {
            SetTimer(hwnd, NOTIFICATION_TIMEOUT, 7000, None);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(viewer) as isize);
        slot.set(hwnd);
        if passive && SetTimer(hwnd, GAMING_FOREGROUND_WATCH, 100, None) == 0 {
            hide_gaming_card(slot);
            return;
        }
        if let Some(motion) = initial_motion {
            schedule_popup_motion(hwnd, motion);
        }
        if !embedded {
            let _ = ShowWindow(
                hwnd,
                if automatic {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_SHOW
                },
            );
        }
        if !automatic && !embedded {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn schedule_popup_motion(window: HWND, mut motion: Entrance) {
    let done = motion.apply(window);
    if !done && unsafe { SetTimer(window, popup_motion::TIMER, 16, None) } != 0 {
        return;
    }
    // Reduced Motion and timer failures settle before showing an invisible frame.
    if !done {
        motion.finish();
        motion.apply(window);
    }
    unsafe {
        let _ = KillTimer(window, popup_motion::TIMER);
        if motion.closing() {
            let _ = DestroyWindow(window);
        }
    }
}

impl Viewer {
    fn add_card_controls(&mut self, window: HWND, instance: HINSTANCE, title: PCWSTR) {
        let child = |class, text, id| unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                WS_CHILD
                    | WS_VISIBLE
                    | if matches!(id, CLOSE_CARD | WEB_FOLD) {
                        WS_TABSTOP
                    } else {
                        WINDOW_STYLE(0)
                    },
                0,
                0,
                1,
                1,
                window,
                HMENU(id as isize),
                instance,
                None,
            )
        };
        self.card_header = child(w!("STATIC"), title, 0);
        if self.content.passive() {
            self.set_card_fonts();
            return;
        }
        self.close_button = child(w!("BUTTON"), w!("Закрыть"), CLOSE_CARD);
        if matches!(self.content, Content::Web(_)) {
            self.fold_button = child(w!("BUTTON"), w!("Свернуть"), WEB_FOLD);
        }
        for (control, role) in [
            (self.card_header, lex_capsule::typography::Role::Heading),
            (self.close_button, lex_capsule::typography::Role::Button),
        ] {
            unsafe {
                SendMessageW(
                    control,
                    WM_SETFONT,
                    WPARAM(crate::typography::at(control, role).0 as usize),
                    LPARAM(1),
                );
            }
        }
        if matches!(self.content, Content::Web(_)) {
            self.pin_button = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    w!("Закрепить"),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WINDOW_STYLE((BS_AUTOCHECKBOX | BS_PUSHLIKE) as u32),
                    0,
                    0,
                    1,
                    1,
                    window,
                    HMENU(WEB_PIN as isize),
                    instance,
                    None,
                )
            };
            self.add_sources_button(window, instance);
        }
    }

    fn web_pinned(&self) -> bool {
        self.pin_button.0 != 0
            && unsafe {
                SendMessageW(self.pin_button, BM_GETCHECK, WPARAM(0), LPARAM(0)).0
                    == BST_CHECKED.0 as isize
            }
    }

    fn cancel_web_timeout(&mut self, window: HWND) {
        if self.web_timeout.take().is_some() {
            unsafe {
                let _ = KillTimer(window, WEB_TIMEOUT);
            }
        }
    }

    fn arm_web_timeout(&mut self, window: HWND) {
        if self.pin_button.0 == 0 {
            return;
        }
        if self.web_pinned() || self.folded() {
            self.cancel_web_timeout(window);
        } else {
            self.set_web_timeout(window, Instant::now(), WEB_IDLE);
        }
    }

    fn set_web_timeout(&mut self, window: HWND, now: Instant, delay: Duration) {
        self.web_timeout = Some(now + delay);
        // Round up since a queued tick from a previous answer can arrive before its new deadline.
        let millis = delay.as_nanos().div_ceil(1_000_000) as u32;
        unsafe {
            SetTimer(window, WEB_TIMEOUT, millis, None);
        }
    }

    fn web_timeout_expired(&mut self, window: HWND, interacting: bool) -> bool {
        let Some(deadline) = self.web_timeout else {
            return false;
        };
        let now = Instant::now();
        if now < deadline {
            self.set_web_timeout(window, now, deadline - now);
        } else if interacting {
            self.set_web_timeout(window, now, WEB_IDLE_GRACE);
        } else {
            self.cancel_web_timeout(window);
            return true;
        }
        false
    }

    fn add_sources_button(&mut self, window: HWND, instance: HINSTANCE) {
        self.sources_button = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Источники ↗"),
                WS_CHILD | WS_TABSTOP,
                0,
                0,
                1,
                1,
                window,
                HMENU(WEB_SOURCES as isize),
                instance,
                None,
            )
        };
        self.set_card_fonts();
    }

    fn folded(&self) -> bool {
        self.entrance.is_some_and(|motion| motion.folded())
    }

    fn toggle_fold(&mut self, window: HWND) -> Option<Entrance> {
        let motion = self.entrance.as_mut()?;
        let folded = !motion.folded();
        motion.set_folded(folded);
        let transition = *motion;
        set_text(
            self.fold_button,
            if folded {
                "Развернуть"
            } else {
                "Свернуть"
            },
        );
        self.update_card_controls();
        self.arm_web_timeout(window);
        Some(transition)
    }

    fn update_card_controls(&self) {
        let folded = self.folded();
        if self.fold_button.0 != 0 {
            let visible = if folded { SW_HIDE } else { SW_SHOWNA };
            unsafe {
                if folded && [self.edit, self.sources_button, self.pin_button].contains(&GetFocus())
                {
                    let _ = SetFocus(self.fold_button);
                }
                let _ = ShowWindow(self.edit, visible);
                let _ = ShowWindow(self.pin_button, visible);
            }
        }
        if self.sources_button.0 != 0 {
            let show = !folded
                && matches!(&self.content, Content::Web(answer) if !answer.sources.is_empty());
            unsafe {
                if !show && GetFocus() == self.sources_button {
                    let _ = SetFocus(self.edit);
                }
                let _ = ShowWindow(self.sources_button, if show { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }

    fn set_card_fonts(&self) {
        use lex_capsule::typography::Role;
        for (control, role) in [
            (self.edit, Role::Body),
            (self.card_header, Role::Heading),
            (self.close_button, Role::Button),
            (self.sources_button, Role::Button),
            (self.pin_button, Role::Button),
            (self.fold_button, Role::Button),
        ] {
            if control.0 != 0 {
                unsafe {
                    SendMessageW(
                        control,
                        WM_SETFONT,
                        WPARAM(crate::typography::at(control, role).0 as usize),
                        LPARAM(1),
                    );
                }
            }
        }
    }

    fn load_images(&mut self, window: HWND) {
        self.illustrations.clear();
        self.image_results = None;
        let Content::Web(answer) = &self.content else {
            return;
        };
        if self.card_header.0 == 0 || answer.sources.is_empty() {
            return;
        }
        let sources: Vec<_> = answer.sources.iter().take(4).cloned().collect();
        let (send, results) = mpsc::channel();
        if std::thread::Builder::new()
            .name("lex-web-images".into())
            .spawn(move || {
                let mut loaded = 0;
                for source in sources {
                    if let Some(image) = crate::web_media::fetch(&source) {
                        if send.send(image).is_err() {
                            break;
                        }
                        loaded += 1;
                        if loaded == 2 {
                            break;
                        }
                    }
                }
            })
            .is_ok()
        {
            self.image_results = Some(results);
            unsafe { SetTimer(window, ILLUSTRATIONS, 120, None) };
        }
    }

    fn receive_images(&mut self, window: HWND) {
        let Some(results) = &self.image_results else {
            unsafe {
                let _ = KillTimer(window, ILLUSTRATIONS);
            }
            return;
        };
        let before = self.illustrations.len();
        loop {
            match results.try_recv() {
                Ok(image) => self.illustrations.push(image),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.image_results = None;
                    unsafe {
                        let _ = KillTimer(window, ILLUSTRATIONS);
                    }
                    break;
                }
            }
        }
        if self.illustrations.len() != before {
            self.resize(window);
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::InvalidateRect(window, None, true);
            }
        }
    }

    fn paint_images(&self, window: HWND, dc: HDC) {
        use windows::Win32::Graphics::Gdi::*;
        let mut area = RECT::default();
        if self.illustrations.is_empty()
            || unsafe { GetClientRect(window, &mut area) }.is_err()
            || area.bottom < 180
        {
            return;
        }
        let scale = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |n: i32| n * scale / 96;
        let width = ((area.right - px(40)) / 2).min(px(180));
        for (index, image) in self.illustrations.iter().enumerate() {
            let height = (width * image.height as i32 / image.width as i32).min(px(80));
            let width_scaled = height * image.width as i32 / image.height as i32;
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: image.width as i32,
                    biHeight: -(image.height as i32),
                    biPlanes: 1,
                    biBitCount: 24,
                    ..Default::default()
                },
                ..Default::default()
            };
            unsafe {
                StretchDIBits(
                    dc,
                    px(14) + index as i32 * (width + px(10)),
                    px(43),
                    width_scaled,
                    height,
                    0,
                    0,
                    image.width as i32,
                    image.height as i32,
                    Some(image.pixels.as_ptr().cast()),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            }
        }
    }

    fn source_links(&self) -> Vec<(String, String)> {
        let Content::Web(answer) = &self.content else {
            return Vec::new();
        };
        answer
            .sources
            .iter()
            .map(|source| (source.title.chars().take(100).collect(), source.url.clone()))
            .chain(self.illustrations.iter().map(|image| {
                (
                    format!("Автор и лицензия: {}", image.title),
                    image.credit.clone(),
                )
            }))
            .collect()
    }

    unsafe fn add_setup_controls(&mut self, window: HWND, instance: HINSTANCE) {
        for (index, button) in self.buttons.iter_mut().enumerate() {
            *button = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    0,
                    0,
                    1,
                    1,
                    window,
                    HMENU((AGENT_BUTTON + index) as isize),
                    instance,
                    None,
                )
            };
        }
        for (index, row) in self.provider_rows.iter_mut().enumerate() {
            let title: Vec<u16> = Agent::ALL[index].name().encode_utf16().chain([0]).collect();
            *row = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("BUTTON"),
                    PCWSTR(title.as_ptr()),
                    WS_CHILD | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    0,
                    0,
                    1,
                    1,
                    window,
                    HMENU((HUB_PROVIDER_ROW + index) as isize),
                    instance,
                    None,
                )
            };
        }
        self.provider_selector = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("COMBOBOX"),
                None,
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_VSCROLL
                    | WINDOW_STYLE((CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32),
                0,
                0,
                1,
                1,
                window,
                HMENU(AGENT_PROVIDER as isize),
                instance,
                None,
            )
        };
        unsafe {
            crate::input_settings::install_combo(self.provider_selector);
            for agent in Agent::ALL {
                let title: Vec<u16> = agent.name().encode_utf16().chain([0]).collect();
                SendMessageW(
                    self.provider_selector,
                    CB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(title.as_ptr() as isize),
                );
            }
            let row = crate::ui_theme::window_dpi(window).max(96) * 29 / 96;
            SendMessageW(
                self.provider_selector,
                CB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(row as isize),
            );
            SendMessageW(self.provider_selector, CB_SETCURSEL, WPARAM(0), LPARAM(0));
        }
        let label = |id, text| unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                text,
                WS_CHILD | WS_VISIBLE | SS_NOPREFIX,
                0,
                0,
                1,
                1,
                window,
                HMENU(id as isize),
                instance,
                None,
            )
        };
        self.provider_heading = label(HUB_PROVIDER_LABEL, w!("Интеграции"));
        self.integration_heading = label(HUB_INTEGRATION, w!(""));
        self.integration_caption = label(235, w!(""));
        self.connection_badge = label(HUB_CONNECTION_BADGE, w!(""));
        self.account_button = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Аккаунт"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                0,
                0,
                1,
                1,
                window,
                HMENU(HUB_ACCOUNT as isize),
                instance,
                None,
            )
        };
        self.history_toggle = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Открыть"),
                WS_CHILD | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                0,
                0,
                1,
                1,
                window,
                HMENU(HUB_HISTORY_TOGGLE as isize),
                instance,
                None,
            )
        };
        self.setup_label = label(HUB_STATUS, w!(""));
        self.session_heading = label(HUB_SESSIONS, w!("История сессий"));
        self.hub_details = [
            label(228, w!("Способ")),
            label(229, w!("")),
            label(230, w!("")),
        ];
        self.summary_labels = [
            label(231, w!("Статус")),
            label(232, w!("История")),
            label(233, w!("0")),
            label(234, w!("Параметры подключения")),
        ];
        unsafe {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            let _ = SetWindowPos(self.provider_selector, HWND_TOP, 0, 0, 0, 0, flags);
            let _ = SetWindowPos(self.edit, HWND_BOTTOM, 0, 0, 0, 0, flags);
        }
        self.set_hub_fonts();
        self.update_buttons();
    }

    fn set_hub_fonts(&self) {
        use lex_capsule::typography::Role;
        for (control, role) in [
            (self.provider_heading, Role::Heading),
            (self.integration_heading, Role::Title),
            (self.integration_caption, Role::Body),
            (self.account_button, Role::Button),
            (self.connection_badge, Role::Caption),
            (self.history_toggle, Role::Button),
            (self.setup_label, Role::Emphasis),
            (self.session_heading, Role::Button),
            (self.provider_selector, Role::Body),
            (self.hub_details[0], Role::Button),
            (self.hub_details[1], Role::Body),
            (self.hub_details[2], Role::Body),
            (self.summary_labels[0], Role::Caption),
            (self.summary_labels[1], Role::Caption),
            (self.summary_labels[2], Role::Emphasis),
            (self.summary_labels[3], Role::Button),
        ]
        .into_iter()
        .chain(
            self.buttons
                .into_iter()
                .chain(self.provider_rows)
                .map(|window| (window, Role::Button)),
        ) {
            if control.0 != 0 {
                unsafe {
                    SendMessageW(
                        control,
                        WM_SETFONT,
                        WPARAM(crate::typography::at(control, role).0 as usize),
                        LPARAM(1),
                    );
                }
            }
        }
    }

    fn update_buttons(&self) {
        if let Content::Hub(_, root) = &self.content {
            let index = self.selected_agent;
            let agent = Agent::ALL[index];
            let connected = agent.connected(&self.setup_exe, root).ok();
            self.agent_connection.set(connected);
            let action = match connected {
                Some(true) => "Отключить LEX",
                Some(false) => "Настроить LEX",
                None => "Перепроверить",
            };
            for (i, row) in self.provider_rows.into_iter().enumerate() {
                let name = Agent::ALL[i].name();
                if i == index {
                    set_text(row, &format!("●   {name}"));
                } else {
                    set_text(row, name);
                }
            }
            set_text(self.buttons[index], action);
            set_text(self.integration_heading, agent.name());
            let transport = match agent {
                Agent::ClaudeDesktop => "Сервер MCP",
                Agent::OpenCode => "Плагин",
                _ => "Хуки",
            };
            let status = match connected {
                Some(true) => "Настроено",
                Some(false) => "Не настроено",
                None => "Ошибка проверки",
            };
            set_text(self.connection_badge, status);
            set_text(self.hub_details[1], transport);
            set_text(self.hub_details[2], agent.account().guide);
            set_text(self.setup_label, status);
            self.update_account();
        }
    }

    fn update_account(&self) {
        set_text(
            self.integration_caption,
            self.account_status[self.selected_agent].label(),
        );
    }

    fn start_account_action(&mut self, action: auth::Action) {
        if self.account_job.is_some() {
            return;
        }
        let index = self.selected_agent;
        let account = Agent::ALL[index].account();
        let previous = self.account_status[index];
        let (sender, receiver) = mpsc::channel();
        self.account_status[index] = if matches!(action, auth::Action::Login) {
            auth::Status::Waiting
        } else {
            auth::Status::Checking
        };
        match std::thread::Builder::new()
            .name("lex-account".into())
            .spawn(move || {
                let _ = sender.send(auth::run(account, action, previous));
            }) {
            Ok(_) => self.account_job = Some((index, receiver)),
            Err(_) => self.account_status[index] = auth::Status::Failed,
        }
        self.update_account();
    }

    fn poll_account(&mut self) {
        let Some((index, work)) = &self.account_job else {
            return;
        };
        self.account_status[*index] = match work.try_recv() {
            Ok(status) => status,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => auth::Status::Failed,
        };
        self.account_job = None;
        self.update_account();
    }

    fn select_provider(&mut self, window: HWND) {
        let row =
            unsafe { SendMessageW(self.provider_selector, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
        let Ok(index) = usize::try_from(row) else {
            return;
        };
        if index >= Agent::ALL.len() || index == self.selected_agent {
            return;
        }
        self.selected_agent = index;
        unsafe {
            let line = SendMessageW(self.edit, EM_GETFIRSTVISIBLELINE, WPARAM(0), LPARAM(0)).0;
            if line > 0 {
                SendMessageW(self.edit, EM_LINESCROLL, WPARAM(0), LPARAM(-line));
            }
        }
        self.update_buttons();
        self.resize(window);
        self.refresh();
    }

    fn toggle_agent(&self, index: usize) {
        if let Content::Hub(_, root) = &self.content {
            let agent = Agent::ALL[index];
            let message = if self.agent_connection.get().is_none() {
                match agent.connected(&self.setup_exe, root) {
                    Ok(_) => agent.account().guide.to_owned(),
                    Err(error) => error.to_string(),
                }
            } else {
                match agent.toggle(&self.setup_exe, root) {
                Ok(true) if index == 0 => "Codex настроен. Откройте /hooks в CLI или Settings → Hooks и подтвердите hooks LEX.".into(),
                Ok(true) if index == 7 => "Claude Desktop настроен. Полностью перезапустите приложение для подключения MCP.".into(),
                Ok(true) => format!("{} настроен. Откройте новую сессию агента.", agent.name()),
                Ok(false) => format!("{} отключён. Перезапустите сессию агента.", agent.name()),
                Err(error) => format!("{}: {error}", agent.name()),
                }
            };
            self.update_buttons();
            let notice = if unsafe { IsWindowVisible(self.hub_details[2]) }.as_bool() {
                self.hub_details[2]
            } else {
                self.setup_label
            };
            set_text(notice, &message);
        }
    }

    unsafe fn resize_hub(&self, window: HWND, bounds: RECT) {
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let margin = px(16);
        let width = (bounds.right - margin * 2).max(1);
        let selector = hub_rail_width(width, px);
        let stacked = width < px(474);
        let row_step = ((bounds.bottom - px(74)) / Agent::ALL.len() as i32).clamp(px(39), px(44));
        let show_rows = !stacked && bounds.bottom >= px(393);
        let left = if stacked {
            margin
        } else {
            margin + selector + px(32)
        };
        let mut y = if stacked { px(88) } else { px(18) };
        let available = (bounds.right - margin - left).max(1);
        let action = px(135).min(available / 2).max(1);
        let separator = px(14);
        let button_x = left + available - action;
        let two_columns = available >= px(574);
        let needed = if two_columns { 242 } else { 286 };
        let show_details = bounds.bottom >= y + px(92 + needed) && available >= px(375);
        let show_badge = show_details && available >= px(644);
        let heading_inset = if show_details { px(76) } else { 0 };
        let usable_heading = available - action - separator - heading_inset;
        let text_width = if show_badge {
            (hub_title_width(
                self.integration_heading,
                Agent::ALL[self.selected_agent].name(),
            ) + px(4))
            .clamp(1, (usable_heading - px(134)).max(1))
        } else {
            usable_heading.max(1)
        };
        unsafe {
            let _ = MoveWindow(
                self.provider_heading,
                margin + px(33),
                px(16),
                selector - px(33),
                px(24),
                true,
            );
            let _ = MoveWindow(
                self.provider_selector,
                margin,
                px(42),
                selector,
                px(232),
                true,
            );
            let _ = ShowWindow(
                self.provider_selector,
                if show_rows { SW_HIDE } else { SW_SHOWNA },
            );
            for (index, row) in self.provider_rows.into_iter().enumerate() {
                if show_rows {
                    let _ = MoveWindow(
                        row,
                        margin,
                        px(53) + row_step * index as i32,
                        selector,
                        row_step - px(3),
                        true,
                    );
                }
                let _ = ShowWindow(row, if show_rows { SW_SHOWNA } else { SW_HIDE });
            }
            let _ = MoveWindow(
                self.integration_heading,
                left + heading_inset,
                y,
                text_width,
                px(34),
                true,
            );
            if show_badge {
                let badge_left = left + heading_inset + text_width + px(16);
                let _ = MoveWindow(
                    self.connection_badge,
                    badge_left,
                    y + px(8),
                    px(112),
                    px(24),
                    true,
                );
            }
            let _ = ShowWindow(
                self.connection_badge,
                if show_badge { SW_SHOWNA } else { SW_HIDE },
            );
            let _ = MoveWindow(
                self.integration_caption,
                left + heading_inset,
                y + px(51),
                (available - heading_inset - action - separator).max(1),
                px(28),
                true,
            );
            let _ = MoveWindow(
                self.account_button,
                button_x,
                y + px(49),
                action,
                px(32),
                true,
            );
            for (index, button) in self.buttons.into_iter().enumerate() {
                let selected = index == self.selected_agent;
                if selected {
                    let _ = MoveWindow(button, button_x, y + px(5), action, px(42), true);
                }
                let _ = ShowWindow(button, if selected { SW_SHOWNA } else { SW_HIDE });
            }
            y += px(92);
            if show_details {
                let gap = px(10);
                let column = (available - 2 * gap) / 3;
                for (index, (label, value)) in [
                    (self.summary_labels[0], self.setup_label),
                    (self.hub_details[0], self.hub_details[1]),
                    (self.summary_labels[1], self.summary_labels[2]),
                ]
                .into_iter()
                .enumerate()
                {
                    let x = left + index as i32 * (column + gap) + px(48);
                    let inner = column - px(58);
                    let _ = MoveWindow(label, x, y + px(9), inner, px(19), true);
                    let _ = MoveWindow(value, x, y + px(31), inner, px(35), true);
                }
                y += px(108);
                let details_width = if two_columns {
                    available * 60 / 100 - gap
                } else {
                    available
                };
                let _ = MoveWindow(
                    self.summary_labels[3],
                    left + px(16),
                    y + px(13),
                    details_width - px(32),
                    px(24),
                    true,
                );
                let _ = MoveWindow(
                    self.hub_details[2],
                    left + px(16),
                    y + px(46),
                    details_width - px(32),
                    px(if two_columns { 76 } else { 57 }),
                    true,
                );
                let history_left = if two_columns {
                    left + details_width + gap
                } else {
                    y += px(118);
                    left
                };
                self.layout_hub_history(
                    history_left,
                    y,
                    left + available - history_left,
                    bounds.bottom,
                    dpi,
                );
            } else {
                let _ = MoveWindow(self.setup_label, left, y, available, px(30), true);
                y += px(39);
                self.layout_hub_history(left, y, available, bounds.bottom, dpi);
            }
            for label in self.hub_details.into_iter().chain(self.summary_labels) {
                let _ = ShowWindow(label, if show_details { SW_SHOWNA } else { SW_HIDE });
            }
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(window, None, true);
        }
        self.update_hub_scrollbar();
    }

    fn layout_hub_history(&self, left: i32, top: i32, width: i32, bottom: i32, dpi: i32) {
        let px = |dip| (dip * dpi + 48) / 96;
        let toggle_width = px(82);
        let show_toggle = width >= px(170) && self.history_toggle.0 != 0;
        let show_journal = !show_toggle || !self.history_collapsed;
        let title_width =
            (width - px(32) - if show_toggle { toggle_width + px(8) } else { 0 }).max(1);
        let limit = if self.hub_has_activity { 170 } else { 42 };
        let height = (bottom - top - px(61)).clamp(1, px(limit));
        unsafe {
            let _ = MoveWindow(
                self.session_heading,
                left + px(16),
                top + px(13),
                title_width,
                px(22),
                true,
            );
            if show_toggle {
                let _ = MoveWindow(
                    self.history_toggle,
                    left + width - toggle_width - px(10),
                    top + px(8),
                    toggle_width,
                    px(28),
                    true,
                );
            }
            let _ = ShowWindow(
                self.history_toggle,
                if show_toggle { SW_SHOWNA } else { SW_HIDE },
            );
            let _ = MoveWindow(
                self.edit,
                left + px(16),
                top + px(46),
                (width - px(32)).max(1),
                height,
                true,
            );
            let _ = ShowWindow(self.edit, if show_journal { SW_SHOWNA } else { SW_HIDE });
        }
    }

    fn paint_background(&self, window: HWND, dc: HDC) {
        use windows::Win32::Graphics::Gdi::FillRect;
        unsafe {
            let mut bounds = RECT::default();
            let _ = GetClientRect(window, &mut bounds);
            let _ = FillRect(dc, &bounds, self.background);
            if matches!(self.content, Content::Hub(..)) {
                let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
                let px = |dip| (dip * dpi + 48) / 96;
                let margin = px(16);
                let width = bounds.right - margin * 2;
                if width >= px(474) {
                    let rail = hub_rail_width(width, px);
                    crate::input_settings::pane_edges(dc, bounds, 2 * margin + rail, px(8), px(24));
                }
                self.paint_hub_cards(window, dc, bounds, dpi);
            }
        }
    }

    fn paint_hub_cards(&self, window: HWND, dc: HDC, bounds: RECT, dpi: i32) {
        use windows::Win32::Graphics::Gdi::MapWindowPoints;
        let px = |dip| dip * dpi / 96;
        let client_rect = |handle| {
            let mut rect = RECT::default();
            unsafe {
                let _ = GetWindowRect(handle, &mut rect);
                let mut points = [
                    POINT {
                        x: rect.left,
                        y: rect.top,
                    },
                    POINT {
                        x: rect.right,
                        y: rect.bottom,
                    },
                ];
                MapWindowPoints(None, window, &mut points);
                RECT {
                    left: points[0].x,
                    top: points[0].y,
                    right: points[1].x,
                    bottom: points[1].y,
                }
            }
        };
        let provider = client_rect(self.provider_heading);
        let provider_badge = RECT {
            left: provider.left - px(32),
            right: provider.left - px(7),
            top: provider.top,
            bottom: provider.bottom,
        };
        crate::workspace::draw_sidebar_icon(dc, 368, provider_badge, dpi, crate::ui_theme::TEXT);
        if !unsafe { IsWindowVisible(self.summary_labels[0]) }.as_bool() {
            return;
        }
        let title = client_rect(self.integration_heading);
        let icon = RECT {
            left: title.left - px(76),
            right: title.left - px(13),
            top: title.top,
            bottom: title.top + px(62),
        };
        crate::ui_theme::card_surface(dc, icon, px(24), true);
        crate::workspace::draw_sidebar_icon(
            dc,
            provider_icon(Agent::ALL[self.selected_agent]),
            icon,
            dpi * 4 / 3,
            crate::ui_theme::TEXT,
        );
        if unsafe { IsWindowVisible(self.connection_badge) }.as_bool() {
            let badge = client_rect(self.connection_badge);
            let rect = RECT {
                left: badge.left - px(9),
                right: badge.right,
                ..badge
            };
            crate::ui_theme::card_surface(dc, rect, px(24), true);
        }
        for (label, glyph) in [
            (self.summary_labels[0], 109),
            (self.hub_details[0], 106),
            (self.summary_labels[1], 359),
        ] {
            let rect = client_rect(label);
            let tile = RECT {
                left: rect.left - px(48),
                top: rect.top - px(9),
                right: rect.right + px(10),
                bottom: rect.top + px(65),
            };
            crate::ui_theme::card_surface(dc, tile, px(26), true);
            let badge = RECT {
                left: tile.left + px(10),
                right: tile.left + px(42),
                top: tile.top + px(19),
                bottom: tile.top + px(51),
            };
            crate::ui_theme::card_surface(dc, badge, px(30), true);
            let color =
                if label == self.summary_labels[0] && self.agent_connection.get() == Some(true) {
                    COLORREF(0x58_d7_71)
                } else {
                    crate::ui_theme::TEXT
                };
            crate::workspace::draw_sidebar_icon(dc, glyph, badge, dpi, color);
        }
        let title = client_rect(self.summary_labels[3]);
        let hint = client_rect(self.hub_details[2]);
        let session = client_rect(self.session_heading);
        let journal = client_rect(self.edit);
        let journal_open = unsafe { IsWindowVisible(self.edit) }.as_bool();
        let sections = [
            (title, hint, hint.bottom + px(12)),
            (
                session,
                journal,
                if journal_open {
                    journal.bottom + px(12)
                } else {
                    session.bottom + px(11)
                },
            ),
        ];
        for (heading, body, bottom) in sections {
            crate::ui_theme::card_surface(
                dc,
                RECT {
                    left: heading.left - px(16),
                    top: heading.top - px(13),
                    right: body.right + px(16),
                    bottom: bottom.min(bounds.bottom - px(4)),
                },
                px(28),
                true,
            );
        }
    }

    fn update_hub_scrollbar(&self) {
        use windows::Win32::Graphics::Gdi::{
            GetDC, GetTextMetricsW, ReleaseDC, SelectObject, TEXTMETRICW,
        };
        unsafe {
            let dc = GetDC(self.edit);
            if dc.0 == 0 {
                return;
            }
            let font = crate::typography::body(self.edit);
            let old = SelectObject(dc, font);
            let mut metric = TEXTMETRICW::default();
            let measured = GetTextMetricsW(dc, &mut metric).as_bool();
            let _ = SelectObject(dc, old);
            let _ = ReleaseDC(self.edit, dc);
            let mut bounds = RECT::default();
            if !measured || GetClientRect(self.edit, &mut bounds).is_err() {
                return;
            }
            let lines = SendMessageW(self.edit, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32;
            let overflow =
                lines.saturating_mul(metric.tmHeight + metric.tmExternalLeading) > bounds.bottom;
            let visible = GetWindowLongPtrW(self.edit, GWL_STYLE) as u32 & WS_VSCROLL.0 != 0;
            if overflow != visible {
                let _ = ShowScrollBar(self.edit, SB_VERT, overflow);
            }
        }
    }

    fn resize(&self, hwnd: HWND) {
        let mut rect = RECT::default();
        unsafe {
            if GetClientRect(hwnd, &mut rect).is_ok() {
                if matches!(self.content, Content::Hub(..)) {
                    self.resize_hub(hwnd, rect);
                    return;
                }
                let scale = crate::ui_theme::window_dpi(hwnd).max(96) as i32;
                let px = |n: i32| n * scale / 96;
                let has_sources = self.sources_button.0 != 0
                    && matches!(&self.content, Content::Web(answer) if !answer.sources.is_empty());
                let has_pin = self.pin_button.0 != 0;
                let available = rect.right - px(28);
                let button_width = if has_sources && has_pin {
                    ((available - px(8)) / 2).max(1)
                } else {
                    available.max(1)
                };
                if has_sources {
                    let _ = MoveWindow(
                        self.sources_button,
                        px(14),
                        (rect.bottom - px(34)).max(0),
                        button_width.min(px(115)),
                        px(25),
                        true,
                    );
                }
                if has_pin {
                    let width = button_width.min(px(112));
                    let _ = MoveWindow(
                        self.pin_button,
                        (rect.right - px(14) - width).max(0),
                        (rect.bottom - px(34)).max(0),
                        width,
                        px(25),
                        true,
                    );
                }
                let (margin, top, bottom) = if self.card_header.0 != 0 {
                    let header = if self.content.passive() {
                        available
                    } else if self.fold_button.0 == 0 {
                        rect.right - px(112)
                    } else {
                        let close_left = (rect.right - px(92)).max(0);
                        let fold_width = (close_left - px(22)).clamp(1, px(106));
                        let fold_left = (close_left - px(8) - fold_width).max(0);
                        let _ = MoveWindow(
                            self.fold_button,
                            fold_left,
                            px(9),
                            fold_width,
                            px(24),
                            true,
                        );
                        fold_left - px(22)
                    };
                    let _ = MoveWindow(
                        self.card_header,
                        px(14),
                        px(11),
                        header.max(1),
                        px(26),
                        true,
                    );
                    if self.close_button.0 != 0 {
                        let _ = MoveWindow(
                            self.close_button,
                            (rect.right - px(92)).max(0),
                            px(9),
                            px(78),
                            px(24),
                            true,
                        );
                    }
                    let radius = px(22);
                    let region = windows::Win32::Graphics::Gdi::CreateRoundRectRgn(
                        0,
                        0,
                        rect.right + 1,
                        rect.bottom + 1,
                        radius,
                        radius,
                    );
                    if region.0 != 0
                        && windows::Win32::Graphics::Gdi::SetWindowRgn(hwnd, region, true) == 0
                    {
                        let _ = DeleteObject(region);
                    }
                    (
                        px(14),
                        px(if self.illustrations.is_empty() || rect.bottom < 180 {
                            42
                        } else {
                            132
                        }),
                        px(if has_sources || self.pin_button.0 != 0 {
                            42
                        } else {
                            10
                        }),
                    )
                } else {
                    (0, 0, if has_sources { px(42) } else { 0 })
                };
                let _ = MoveWindow(
                    self.edit,
                    margin,
                    top,
                    (rect.right - 2 * margin).max(0),
                    (rect.bottom - top - bottom).max(0),
                    true,
                );
            }
        }
    }
    fn refresh(&mut self) {
        let mut relayout = false;
        let text = match &self.content {
            Content::Hub(hub, _) => {
                let provider = Agent::ALL[self.selected_agent].name();
                let mut rows = hub.rows();
                rows.retain(|row| hub::agent_name(&row.agent) == provider);
                rows.sort_by_key(|row| std::cmp::Reverse(row.timestamp));
                let has_activity = !rows.is_empty();
                relayout = self.hub_has_activity != has_activity;
                self.hub_has_activity = has_activity;
                if rows.is_empty() {
                    "Нет событий от выбранного провайдера.".into()
                } else {
                    let now = profile::unix_seconds();
                    rows.iter()
                        .map(|row| {
                            let age = now.saturating_sub(row.timestamp);
                            let state = if age >= 600
                                && !matches!(
                                    row.event,
                                    "Stop"
                                        | "StopFailure"
                                        | "SessionEnd"
                                        | "Interrupt"
                                        | "McpDisconnected"
                                ) {
                                "Нет свежих событий"
                            } else {
                                row.state
                            };
                            let tool = if row.tool.is_empty() {
                                String::new()
                            } else {
                                format!(" · {}", row.tool)
                            };
                            let elapsed = if age < 60 {
                                "меньше минуты назад".to_owned()
                            } else {
                                format!("{} мин назад", age / 60)
                            };
                            if row.event == "WorkspaceOpen" {
                                format!("{state}\r\nСобытие редактора · {elapsed}")
                            } else {
                                format!("{state}{tool}\r\nСессия {} · {elapsed}", row.session)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\r\n\r\n")
                }
            }
            Content::Notification(body) | Content::Gaming(_, body) => body.replace('\n', "\r\n"),
            Content::Web(answer) => {
                let mut text = answer.text.replace('\n', "\r\n");
                text.push_str("\r\n\r\nИсточники\r\n\r\n");
                for (i, source) in answer.sources.iter().enumerate() {
                    text.push_str(&format!(
                        "[{}] {}\r\n{}\r\n\r\n",
                        i + 1,
                        source.title,
                        source.url
                    ));
                }
                text
            }
        };
        if text != self.displayed {
            let line = if matches!(&self.content, Content::Hub(..)) {
                unsafe { SendMessageW(self.edit, EM_GETFIRSTVISIBLELINE, WPARAM(0), LPARAM(0)) }.0
            } else {
                0
            };
            if let Content::Hub(view, _) = &self.content {
                let previous = Agent::ALL[self.selected_agent].name();
                let provider_rows: Vec<_> = view
                    .rows()
                    .into_iter()
                    .filter(|r| hub::agent_name(&r.agent) == previous && !r.session.is_empty())
                    .collect();
                let session_count = provider_rows.len();
                let label = if session_count == 0 {
                    "История сессий".to_owned()
                } else {
                    format!("История сессий   ·   {session_count}")
                };
                set_text(self.session_heading, &label);
                let live_count = provider_rows.iter().filter(|row| row.live()).count();
                if live_count > 0 {
                    set_text(self.summary_labels[1], "Активные MCP");
                    set_text(self.summary_labels[2], &live_count.to_string());
                } else {
                    set_text(self.summary_labels[1], "История");
                    set_text(self.summary_labels[2], &session_count.to_string());
                }
            }
            set_text(self.edit, &text);
            if line > 0 {
                unsafe {
                    SendMessageW(self.edit, EM_LINESCROLL, WPARAM(0), LPARAM(line));
                }
            }
            self.displayed = text;
            if matches!(self.content, Content::Hub(..)) {
                self.update_hub_scrollbar();
            }
        }
        if relayout {
            self.resize(unsafe { GetParent(self.edit) });
        }
    }
}

fn account_menu(
    window: HWND,
    button: HWND,
    account: auth::Account,
    busy: bool,
) -> Option<auth::Action> {
    use crate::dark_menu::{self, Item};
    unsafe {
        let mut items = Vec::with_capacity(3);
        if account.check.is_some() {
            items.push(Item {
                id: 1,
                label: "Проверить вход в CLI",
                enabled: !busy,
            });
        }
        if account.login.is_some() {
            items.push(Item {
                id: 2,
                label: "Войти через CLI…",
                enabled: !busy,
            });
        }
        items.push(Item {
            id: 3,
            label: "Как войти",
            enabled: true,
        });
        let mut rect = RECT::default();
        GetWindowRect(button, &mut rect).ok()?;
        let selected = dark_menu::track(
            window,
            POINT {
                x: rect.right,
                y: rect.bottom,
            },
            TPM_RIGHTALIGN,
            &items,
        );
        match selected {
            1 => Some(auth::Action::Check),
            2 => Some(auth::Action::Login),
            3 => {
                let link: Vec<_> = account.help.encode_utf16().chain([0]).collect();
                windows::Win32::UI::Shell::ShellExecuteW(
                    window,
                    w!("open"),
                    PCWSTR(link.as_ptr()),
                    None,
                    None,
                    SW_SHOWNORMAL,
                );
                None
            }
            _ => None,
        }
    }
}

fn open_source_menu(window: HWND, button: HWND, links: Vec<(String, String)>) {
    use crate::dark_menu::{self, Item};
    if links.is_empty() {
        return;
    }
    unsafe {
        let items: Vec<_> = links
            .iter()
            .enumerate()
            .map(|(index, (title, _))| Item {
                id: index as u32 + 1,
                label: title,
                enabled: true,
            })
            .collect();
        let mut rect = RECT::default();
        if GetWindowRect(button, &mut rect).is_err() {
            return;
        }
        let root = GetAncestor(window, GA_ROOT);
        let chosen = dark_menu::track(
            root,
            POINT {
                x: rect.left,
                y: rect.bottom,
            },
            TPM_LEFTALIGN,
            &items,
        );
        let Some(index) = (chosen as usize).checked_sub(1) else {
            return;
        };
        let Some((_, link)) = links.get(index) else {
            return;
        };
        let Ok(url) = url::Url::parse(link) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let wide: Vec<_> = url.as_str().encode_utf16().chain([0]).collect();
        windows::Win32::UI::Shell::ShellExecuteW(
            root,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

fn set_text(window: HWND, text: &str) {
    let wide: Vec<_> = text.encode_utf16().chain([0]).collect();
    unsafe {
        let _ = SetWindowTextW(window, PCWSTR(wide.as_ptr()));
    }
}

fn popup_hovered(window: HWND) -> bool {
    let mut point = POINT::default();
    let mut rect = RECT::default();
    (unsafe { GetCursorPos(&mut point).is_ok() && GetWindowRect(window, &mut rect).is_ok() })
        && (rect.left..rect.right).contains(&point.x)
        && (rect.top..rect.bottom).contains(&point.y)
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer };
    if !state.is_null() {
        match msg {
            WM_COMMAND if w.0 == CLOSE_CARD => unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            },
            WM_COMMAND if w.0 == WEB_FOLD => unsafe {
                if let Some(motion) = (*state).toggle_fold(hwnd) {
                    schedule_popup_motion(hwnd, motion);
                }
                return LRESULT(0);
            },
            WM_COMMAND if w.0 == WEB_PIN => unsafe {
                let viewer = &mut *state;
                set_text(
                    viewer.pin_button,
                    if viewer.web_pinned() {
                        "Открепить"
                    } else {
                        "Закрепить"
                    },
                );
                viewer.arm_web_timeout(hwnd);
                return LRESULT(0);
            },
            WM_COMMAND
                if w.0 == HUB_HISTORY_TOGGLE
                    && unsafe { matches!((*state).content, Content::Hub(..)) } =>
            unsafe {
                let viewer = &mut *state;
                viewer.history_collapsed = !viewer.history_collapsed;
                set_text(
                    viewer.history_toggle,
                    if viewer.history_collapsed {
                        "Открыть"
                    } else {
                        "Свернуть"
                    },
                );
                viewer.resize(hwnd);
                return LRESULT(0);
            },
            WM_COMMAND
                if w.0 == HUB_ACCOUNT
                    && unsafe { matches!((*state).content, Content::Hub(..)) } =>
            unsafe {
                let button = (*state).account_button;
                let account = Agent::ALL[(*state).selected_agent].account();
                let busy = (*state).account_job.is_some();
                let action = account_menu(GetAncestor(hwnd, GA_ROOT), button, account, busy);
                let current = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Viewer;
                if let (Some(action), Some(viewer)) = (action, current.as_mut()) {
                    viewer.start_account_action(action);
                }
                return LRESULT(0);
            },
            WM_COMMAND if w.0 == WEB_SOURCES => unsafe {
                let button = (*state).sources_button;
                let links = (*state).source_links();
                open_source_menu(hwnd, button, links);
                return LRESULT(0);
            },
            WM_COMMAND
                if (HUB_PROVIDER_ROW..HUB_PROVIDER_ROW + Agent::ALL.len()).contains(&w.0) =>
            unsafe {
                SendMessageW(
                    (*state).provider_selector,
                    CB_SETCURSEL,
                    WPARAM(w.0 - HUB_PROVIDER_ROW),
                    LPARAM(0),
                );
                (*state).select_provider(hwnd);
                return LRESULT(0);
            },
            WM_COMMAND if w.0 & 0xffff == AGENT_PROVIDER && w.0 >> 16 == CBN_SELCHANGE as usize => unsafe {
                (*state).select_provider(hwnd);
                return LRESULT(0);
            },
            WM_COMMAND
                if (w.0 >> 16) == 0
                    && (AGENT_BUTTON..AGENT_BUTTON + Agent::ALL.len()).contains(&w.0) =>
            unsafe {
                (*state).toggle_agent(w.0 - AGENT_BUTTON);
            },
            WM_CTLCOLORSTATIC if unsafe { (*state).background.0 != 0 } => unsafe {
                let dc = HDC(w.0 as isize);
                let is_hub = matches!((*state).content, Content::Hub(..));
                let fill = if is_hub {
                    crate::ui_theme::BG
                } else {
                    crate::ui_theme::SURFACE
                };
                let _ = SetBkColor(dc, fill);
                if is_hub && HWND(l.0) != (*state).edit {
                    use windows::Win32::Graphics::Gdi::{
                        GetStockObject, SetBkMode, NULL_BRUSH, TRANSPARENT,
                    };
                    let id = GetDlgCtrlID(HWND(l.0));
                    let color = if (id == HUB_STATUS as i32 || id == HUB_CONNECTION_BADGE as i32)
                        && (*state).agent_connection.get() == Some(true)
                    {
                        COLORREF(0x58_d7_71)
                    } else if matches!(id, 228 | 231 | 232 | 235) {
                        crate::ui_theme::MUTED
                    } else {
                        crate::ui_theme::TEXT
                    };
                    crate::input_settings::paint_label_background(hwnd, HWND(l.0), dc, || {
                        (*state).paint_background(hwnd, dc);
                    });
                    let _ = SetTextColor(dc, color);
                    let _ = SetBkMode(dc, TRANSPARENT);
                    return LRESULT(GetStockObject(NULL_BRUSH).0);
                }
                let _ = SetTextColor(dc, crate::ui_theme::TEXT);
                return LRESULT((*state).background.0);
            },
            WM_DRAWITEM if l.0 != 0 && unsafe { matches!((*state).content, Content::Hub(..)) } => unsafe {
                use windows::Win32::UI::Controls::DRAWITEMSTRUCT;
                let item = &*(l.0 as *const DRAWITEMSTRUCT);
                let id = item.CtlID as usize;
                let viewer = &*state;
                if (HUB_PROVIDER_ROW..HUB_PROVIDER_ROW + Agent::ALL.len()).contains(&id) {
                    let selected = id - HUB_PROVIDER_ROW == viewer.selected_agent;
                    let dpi = crate::ui_theme::window_dpi(hwnd).max(96) as i32;
                    let fits_badge = item.rcItem.right - item.rcItem.left >= (186 * dpi + 48) / 96;
                    let badge = (selected && fits_badge).then_some(
                        if viewer.agent_connection.get() == Some(true) {
                            COLORREF(0x58_d7_71)
                        } else {
                            crate::ui_theme::MUTED
                        },
                    );
                    crate::input_settings::paint_label_background(
                        hwnd,
                        item.hwndItem,
                        item.hDC,
                        || viewer.paint_background(hwnd, item.hDC),
                    );
                    crate::input_settings::draw_panel_item(
                        item,
                        provider_icon(Agent::ALL[id - HUB_PROVIDER_ROW]),
                        selected,
                        None,
                        badge,
                    );
                    return LRESULT(1);
                }
                return SendMessageW(GetParent(hwnd), msg, w, l);
            },
            WM_DRAWITEM
                if unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 != 0 } =>
            {
                return unsafe { SendMessageW(GetParent(hwnd), msg, w, l) };
            }
            WM_PRINT if !unsafe { IsWindowVisible(hwnd) }.as_bool() => return LRESULT(0),
            WM_ERASEBKGND | WM_PRINTCLIENT if unsafe { (*state).background.0 != 0 } => unsafe {
                (*state).paint_background(hwnd, HDC(w.0 as isize));
                return LRESULT(1);
            },
            WM_PAINT if unsafe { !(*state).illustrations.is_empty() } => unsafe {
                use windows::Win32::Graphics::Gdi::*;
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                (*state).paint_images(hwnd, dc);
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
            },
            WM_MOUSEACTIVATE
                if unsafe {
                    (*state).entrance.is_some() && matches!((*state).content, Content::Web(_))
                } =>
            {
                return LRESULT(MA_ACTIVATE as isize)
            }
            WM_SETFOCUS if unsafe { matches!((*state).content, Content::Web(_)) } => unsafe {
                let focus = if (*state).folded() {
                    (*state).fold_button
                } else {
                    (*state).edit
                };
                let _ = SetFocus(focus);
                return LRESULT(0);
            },
            WM_DPICHANGED | WM_DPICHANGED_AFTERPARENT => unsafe {
                (*state).set_card_fonts();
                if matches!((*state).content, Content::Hub(..)) {
                    (*state).set_hub_fonts();
                }
                (*state).resize(hwnd);
            },
            WM_SIZE => unsafe {
                (*state).resize(hwnd);
            },
            WM_CLOSE if unsafe { (*state).entrance.is_some() } => unsafe {
                (*state).cancel_web_timeout(hwnd);
                if let Some(entrance) = &mut (*state).entrance {
                    entrance.retarget(0.);
                    let motion = *entrance;
                    schedule_popup_motion(hwnd, motion);
                }
                return LRESULT(0);
            },
            WM_TIMER if w.0 == ILLUSTRATIONS => unsafe {
                (*state).receive_images(hwnd);
                return LRESULT(0);
            },
            WM_TIMER if w.0 == WEB_TIMEOUT => unsafe {
                let interacting = GetForegroundWindow() == hwnd || popup_hovered(hwnd);
                if (*state).web_timeout_expired(hwnd, interacting) {
                    SendMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return LRESULT(0);
            },
            WM_TIMER if w.0 == NOTIFICATION_TIMEOUT => unsafe {
                if !(*state).content.passive() && popup_hovered(hwnd) {
                    SetTimer(hwnd, NOTIFICATION_TIMEOUT, 1000, None);
                    return LRESULT(0);
                }
                let _ = KillTimer(hwnd, NOTIFICATION_TIMEOUT);
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            },
            WM_TIMER if w.0 == GAMING_FOREGROUND_WATCH => unsafe {
                if (*state)
                    .content
                    .game_target()
                    .is_some_and(|target| target.check().is_err())
                {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            },
            WM_TIMER if w.0 == popup_motion::TIMER => unsafe {
                // Applying geometry dispatches WM_SIZE synchronously. Copy the motion before
                // doing so to avoid borrowing the viewer across that callback.
                if let Some(entrance) = (*state).entrance {
                    if entrance.apply(hwnd) {
                        let _ = KillTimer(hwnd, popup_motion::TIMER);
                        if entrance.closing() {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                }
                return LRESULT(0);
            },
            WM_TIMER if unsafe { IsWindowVisible(hwnd).as_bool() } => unsafe {
                (*state).poll_account();
                (*state).refresh();
            },
            WM_NCDESTROY => unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = KillTimer(hwnd, 1);
                let _ = KillTimer(hwnd, ILLUSTRATIONS);
                let _ = KillTimer(hwnd, NOTIFICATION_TIMEOUT);
                let _ = KillTimer(hwnd, WEB_TIMEOUT);
                let _ = KillTimer(hwnd, GAMING_FOREGROUND_WATCH);
                let _ = KillTimer(hwnd, popup_motion::TIMER);
                if (*state).background.0 != 0 {
                    let _ = DeleteObject((*state).background);
                }
                drop(Box::from_raw(state));
            },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "uses the real foreground and pointer on a free Windows desktop"]
    fn windows_game_card_passes_input_to_other_process() {
        use std::os::windows::process::CommandExt;
        use std::process::{Child, Command, Stdio};
        use windows::Win32::UI::Input::KeyboardAndMouse::*;

        struct Desktop {
            fixture: Child,
            card: Cell<HWND>,
            focus: HWND,
            cursor: POINT,
        }
        impl Drop for Desktop {
            fn drop(&mut self) {
                hide_gaming_card(&self.card);
                let _ = self.fixture.kill();
                let _ = self.fixture.wait();
                unsafe {
                    let _ = SetForegroundWindow(self.focus);
                    let _ = SetCursorPos(self.cursor.x, self.cursor.y);
                }
            }
        }

        let _dpi = popup_motion::DpiScope::enter();
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor).unwrap() };
        let focus = unsafe { GetForegroundWindow() };
        let title = format!("LexGamingPointerTarget-{}", std::process::id());
        let script = r"
            Add-Type -AssemblyName System.Windows.Forms
            $form = New-Object System.Windows.Forms.Form
            $form.Text = $env:LEX_QA_GAME_CARD_TARGET
            $form.FormBorderStyle = 'None'
            $form.StartPosition = 'Manual'
            $form.SetBounds(100,100,400,200)
            $form.TopMost = $true
            $form.Add_MouseClick({ $form.Text = $form.Text + '!' })
            $other = New-Object System.Windows.Forms.Form
            $other.Text = $form.Text + '-other'
            $other.FormBorderStyle = 'None'
            $other.TopMost = $true
            $other.Show()
            [System.Windows.Forms.Application]::Run($form)
        ";
        let desktop = Desktop {
            fixture: Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
                .env("LEX_QA_GAME_CARD_TARGET", &title)
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
            card: Cell::new(HWND::default()),
            focus,
            cursor,
        };
        let lookup = |title: &str| {
            let wide: Vec<_> = title.encode_utf16().chain([0]).collect();
            unsafe { FindWindowW(None, PCWSTR(wide.as_ptr())) }
        };
        let wait = |condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !condition() {
                assert!(
                    Instant::now() < deadline,
                    "timed out in gaming overlay fixture"
                );
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&|| unsafe { IsWindowVisible(lookup(&title)).as_bool() });
        let target = lookup(&title);
        let other = lookup(&format!("{title}-other"));
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(target, Some(&mut pid));
            assert_eq!(pid, desktop.fixture.id());
            GetWindowThreadProcessId(other, Some(&mut pid));
            assert_eq!(pid, desktop.fixture.id());
            assert_ne!(other, target);

            let click = |expected: HWND, rect: RECT, phase: &str| {
                let point = POINT {
                    x: (rect.left + rect.right) / 2,
                    y: (rect.top + rect.bottom) / 2,
                };
                SetCursorPos(point.x, point.y).unwrap();
                assert_eq!(
                    GetAncestor(WindowFromPoint(point), GA_ROOT),
                    expected,
                    "{phase}: pointer must hit the underlying test process at {point:?}"
                );
                let input = [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP].map(|flags| INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                });
                assert_eq!(SendInput(&input, std::mem::size_of::<INPUT>() as i32), 2);
            };
            let mut rect = RECT::default();
            GetWindowRect(target, &mut rect).unwrap();
            click(target, rect, "before showing the overlay");
            wait(&|| lookup(&format!("{title}!")) == target);
            assert_eq!(GetForegroundWindow(), target);

            let binding = Target::foreground().unwrap();
            gaming_card(
                HWND::default(),
                &desktop.card,
                binding,
                "Проверка подсказки".into(),
            );
            let card = desktop.card.get();
            wait(&|| {
                IsWindowVisible(card).as_bool() && GetWindowLongPtrW(card, GWLP_USERDATA) != 0
            });
            let style = (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST).0;
            assert_eq!(GetWindowLongPtrW(card, GWL_EXSTYLE) as u32 & style, style);
            assert_eq!(GetForegroundWindow(), target);
            let state = &*(GetWindowLongPtrW(card, GWLP_USERDATA) as *const Viewer);
            assert_eq!(state.close_button, HWND::default());
            assert_eq!(
                GetWindowLongPtrW(state.edit, GWL_STYLE) as u32 & WS_TABSTOP.0,
                0
            );
            wait(&|| {
                let mut value = 0;
                GetLayeredWindowAttributes(card, None, Some(&mut value), None).is_ok()
                    && value > 220
            });
            GetWindowRect(card, &mut rect).unwrap();
            SetWindowPos(
                target,
                HWND::default(),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .unwrap();
            click(target, rect, "through the overlay");
            wait(&|| lookup(&format!("{title}!!")) == target);
            assert_eq!(GetForegroundWindow(), target);

            SetWindowPos(
                other,
                HWND::default(),
                rect.left,
                rect.bottom + 12,
                152,
                72,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .unwrap();
            let mut other_rect = RECT::default();
            GetWindowRect(other, &mut other_rect).unwrap();
            click(other, other_rect, "switching to the second window");
            wait(&|| GetForegroundWindow() == other && !IsWindow(card).as_bool());
            assert!(IsWindowVisible(target).as_bool());
            gaming_card(
                HWND::default(),
                &desktop.card,
                binding,
                "Устаревшая подсказка".into(),
            );
            assert!(!IsWindow(desktop.card.get()).as_bool());

            click(target, rect, "returning to the original window");
            wait(&|| GetForegroundWindow() == target);
            assert!(!IsWindow(desktop.card.get()).as_bool());
            gaming_card(
                HWND::default(),
                &desktop.card,
                Target::foreground().unwrap(),
                "Новая подсказка".into(),
            );
            let fresh_card = desktop.card.get();
            wait(&|| IsWindowVisible(fresh_card).as_bool());
            assert_eq!(GetForegroundWindow(), target);
            PostMessageW(target, WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap();
            wait(&|| !IsWindow(target).as_bool() && !IsWindow(fresh_card).as_bool());
        }
    }

    #[test]
    #[ignore = "uses the real cursor and keyboard on a free Windows desktop"]
    fn windows_web_card_click_to_keyboard() {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let _dpi = popup_motion::DpiScope::enter();
        let slot = Cell::new(HWND::default());
        let before = unsafe { GetForegroundWindow() };
        web(
            HWND::default(),
            &slot,
            web_search::Answer {
                text: "Проверка клавиатуры в веб-карточке".into(),
                sources: Vec::new(),
            },
            false,
        );
        let card = slot.get();
        assert_ne!(card.0, 0);
        struct TestInput(HWND, POINT);
        impl Drop for TestInput {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                    let _ = SetCursorPos(self.1.x, self.1.y);
                }
            }
        }
        let mut previous = POINT::default();
        unsafe { GetCursorPos(&mut previous).unwrap() };
        let _cleanup = TestInput(card, previous);
        let pump = |ms| {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if !web_key(card, HWND::default(), &msg) {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let send = |events: &[INPUT]| {
            assert_eq!(
                unsafe { SendInput(events, size_of::<INPUT>() as i32) },
                events.len() as u32
            );
        };
        let key = |vk| {
            assert_eq!(
                unsafe { GetForegroundWindow() },
                card,
                "keyboard input must target QA"
            );
            send(&[KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }));
            pump(350);
        };
        pump(350);
        unsafe {
            assert_eq!(
                GetForegroundWindow(),
                before,
                "automatic appearance stole focus"
            );
            let state = GetWindowLongPtrW(card, GWLP_USERDATA) as *const Viewer;
            assert!(!state.is_null());
            let mut rect = RECT::default();
            GetWindowRect((*state).edit, &mut rect).unwrap();
            let point = POINT {
                x: rect.left + 16,
                y: rect.top + 14,
            };
            SetCursorPos(point.x, point.y).unwrap();
            assert_eq!(
                GetAncestor(WindowFromPoint(point), GA_ROOT),
                card,
                "input target must be test card"
            );
            send(
                &[MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP].map(|flags| INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                }),
            );
            pump(180);
            assert_eq!(
                GetForegroundWindow(),
                card,
                "click did not give the card keyboard focus"
            );
            assert_eq!(GetFocus(), (*state).edit);
            key(VK_TAB);
            assert_eq!(GetFocus(), (*state).close_button);
            key(VK_TAB);
            assert_eq!(GetFocus(), (*state).fold_button);
            key(VK_RETURN);
            assert!((*state).folded());
            key(VK_RETURN);
            assert!(!(*state).folded());
            key(VK_ESCAPE);
            assert!(!IsWindow(card).as_bool());
        }
        println!("real_mouse_click_and_tab_enter_escape=ok");
    }

    #[test]
    #[ignore = "requires a Windows desktop and an isolated test capsule"]
    fn windows_web_card_cross_monitor_controls() {
        let _dpi = popup_motion::DpiScope::enter();
        let monitors = lex_capsule::monitors().unwrap();
        assert!(monitors.len() >= 2, "requires two active monitors");
        let strict = std::env::var_os("LEX_QA_REQUIRE_MIXED_DPI").is_some();

        unsafe extern "system" fn anchor_proc(
            hwnd: HWND,
            msg: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                if self.0 .0 != 0 {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
        }

        unsafe {
            let class = w!("LexNativeSlintCapsule");
            let title = w!("LEX Native Capsule");
            assert_eq!(
                FindWindowW(class, title).0,
                0,
                "another Lex capsule is active"
            );
            let instance = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpszClassName: class,
                    lpfnWndProc: Some(anchor_proc),
                    hInstance: instance,
                    ..Default::default()
                }),
                0
            );
            let anchor = TestWindow(CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                title,
                WS_POPUP,
                monitors[0].left + 100,
                monitors[0].top + 40,
                200,
                40,
                None,
                None,
                instance,
                None,
            ));
            assert_ne!(anchor.0 .0, 0);
            let _ = ShowWindow(anchor.0, SW_SHOWNOACTIVATE);
            let foreground = GetForegroundWindow();

            let slot = Cell::new(HWND::default());
            let mut card = TestWindow(HWND::default());
            let mut scales = Vec::new();
            use windows::Win32::{
                Graphics::Gdi::{
                    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
                },
                UI::HiDpi::GetDpiForWindow,
            };

            for monitor in monitors {
                SetWindowPos(
                    anchor.0,
                    None,
                    monitor.left + 100,
                    monitor.top + 40,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                )
                .unwrap();
                let answer = web_search::Answer {
                    text: "Windows QA · Ответ для проверки масштаба.".into(),
                    sources: vec![web_search::Source {
                        title: "Локальный тестовый источник".into(),
                        url: "https://example.invalid/scale".into(),
                        snippet: String::new(),
                    }],
                };
                web(HWND::default(), &slot, answer, false);
                if card.0 .0 == 0 {
                    card.0 = slot.get();
                }

                let end = Instant::now() + Duration::from_millis(350);
                while Instant::now() < end {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_ne!(card.0 .0, 0);
                assert_eq!(slot.get(), card.0);
                assert_eq!(GetForegroundWindow(), foreground);
                let physical = MonitorFromWindow(anchor.0, MONITOR_DEFAULTTONEAREST);
                assert_eq!(
                    MonitorFromWindow(card.0, MONITOR_DEFAULTTONEAREST),
                    physical
                );
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                assert!(GetMonitorInfoW(physical, &mut info).as_bool());
                let dpi = GetDpiForWindow(anchor.0);
                assert_eq!(GetDpiForWindow(card.0), dpi);
                scales.push(dpi);

                let viewer = GetWindowLongPtrW(card.0, GWLP_USERDATA) as *const Viewer;
                assert!(!viewer.is_null());
                let mut outer = RECT::default();
                GetWindowRect(card.0, &mut outer).unwrap();
                let work = info.rcWork;
                assert!(outer.left >= work.left && outer.right <= work.right);
                assert!(outer.top >= work.top && outer.bottom <= work.bottom);
                for button in [
                    (*viewer).fold_button,
                    (*viewer).sources_button,
                    (*viewer).close_button,
                ] {
                    let mut bounds = RECT::default();
                    GetWindowRect(button, &mut bounds).unwrap();
                    assert!(bounds.left >= outer.left && bounds.right <= outer.right);
                    assert!(bounds.top >= outer.top && bounds.bottom <= outer.bottom);
                    assert_eq!(
                        SendMessageW(button, WM_GETFONT, WPARAM(0), LPARAM(0)).0,
                        crate::typography::at(button, lex_capsule::typography::Role::Button).0
                    );
                }
                let mut pin = RECT::default();
                GetWindowRect((*viewer).pin_button, &mut pin).unwrap();
                assert_eq!(pin.bottom - pin.top, 25 * dpi as i32 / 96);
                assert!((*viewer).displayed.contains("example.invalid/scale"));
                println!(
                    "live_card origin={},{} dpi={dpi} button_height={}",
                    monitor.left,
                    monitor.top,
                    pin.bottom - pin.top
                );
            }
            scales.sort_unstable();
            scales.dedup();
            println!("live_card_distinct_dpi={scales:?}");
            if strict {
                assert!(
                    scales.len() >= 2,
                    "both physical monitors still have the same DPI"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires Deadlock running as a foreground borderless window"]
    fn windows_context_ui_borderless_focus() {
        use windows::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };
        let pid = std::env::var("LEX_QA_BORDERLESS_PID")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let _dpi = popup_motion::DpiScope::enter();
        unsafe {
            let game = GetForegroundWindow();
            let mut foreground_pid = 0;
            GetWindowThreadProcessId(game, Some(&mut foreground_pid));
            assert_eq!(foreground_pid, pid, "game must be in the foreground");
            let monitor = MonitorFromWindow(game, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            assert!(GetMonitorInfoW(monitor, &mut info).as_bool());
            let mut rect = RECT::default();
            GetWindowRect(game, &mut rect).unwrap();
            let style = GetWindowLongPtrW(game, GWL_STYLE) as u32;
            assert_ne!(
                style & WS_CAPTION.0,
                WS_CAPTION.0,
                "game still has a caption"
            );
            for offset in [
                rect.left - info.rcMonitor.left,
                rect.top - info.rcMonitor.top,
                rect.right - info.rcMonitor.right,
                rect.bottom - info.rcMonitor.bottom,
            ] {
                assert!(
                    offset.abs() <= 3,
                    "game window does not match the monitor: {offset}px"
                );
            }
            let slot = Cell::new(HWND::default());
            web(
                HWND::default(),
                &slot,
                web_search::Answer {
                    text: "Локальная проверка карточки поверх полноэкранного окна.".into(),
                    sources: Vec::new(),
                },
                false,
            );
            let card = slot.get();
            assert_ne!(card.0, 0);
            let until = Instant::now() + Duration::from_millis(400);
            while Instant::now() < until {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut card_bounds = RECT::default();
            let bounds = GetWindowRect(card, &mut card_bounds);
            let window_style = GetWindowLongPtrW(card, GWL_EXSTYLE) as u32;
            let shown = IsWindowVisible(card).as_bool();
            let after = GetForegroundWindow();
            let inside = POINT {
                x: (card_bounds.left + card_bounds.right) / 2,
                y: (card_bounds.top + card_bounds.bottom) / 2,
            };
            let outside = POINT {
                x: info.rcWork.right - 160,
                y: info.rcWork.bottom - 160,
            };
            let card_hit = GetAncestor(WindowFromPoint(inside), GA_ROOT);
            let game_hit = GetAncestor(WindowFromPoint(outside), GA_ROOT);
            let _ = DestroyWindow(card);
            assert!(bounds.is_ok() && shown);
            assert_eq!(window_style & WS_EX_NOACTIVATE.0, 0);
            assert_ne!(window_style & WS_EX_TOPMOST.0, 0);
            assert_eq!(after, game, "the web card stole the game's focus");
            assert_eq!(card_hit, card, "the web card is not above the game");
            assert_eq!(
                game_hit, game,
                "the game does not receive pointer hit testing outside the card"
            );
            assert!(card_bounds.left >= info.rcWork.left && card_bounds.right <= info.rcWork.right);
            assert!(card_bounds.top >= info.rcWork.top && card_bounds.bottom <= info.rcWork.bottom);
            println!(
                "borderless_foreground_preserved pid={pid}, game {rect:?}, card {card_bounds:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires a Windows desktop and message loop"]
    fn windows_web_card_pin_and_idle() {
        let slot = Cell::new(HWND::default());
        let answer = |text: &str, link: &str| web_search::Answer {
            text: text.into(),
            sources: vec![web_search::Source {
                title: "Источник проверки".into(),
                url: link.into(),
                snippet: String::new(),
            }],
        };
        let original = "https://example.invalid/original";
        let updated = "https://example.invalid/updated";
        web(
            HWND::default(),
            &slot,
            answer("Ответ для проверки", original),
            false,
        );
        let window = slot.get();
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe {
                    if IsWindow(self.0).as_bool() {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
        }
        let _cleanup = TestWindow(window);
        assert_ne!(window.0, 0);
        unsafe {
            let viewer = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Viewer;
            assert!(!viewer.is_null());
            assert!((*viewer).web_timeout.unwrap() > Instant::now());
            let pin = (*viewer).pin_button;
            assert_ne!(pin.0, 0);

            let fold = (*viewer).fold_button;
            let body = (*viewer).edit;
            let sources = (*viewer).sources_button;
            assert_ne!(fold.0, 0);
            assert!(IsWindowVisible(sources).as_bool());
            SendMessageW(fold, BM_CLICK, WPARAM(0), LPARAM(0));
            assert!((*viewer).folded());
            assert!(!IsWindowVisible(body).as_bool());
            assert!(!IsWindowVisible(sources).as_bool());
            assert_eq!((*viewer).source_links()[0].1, original);
            assert!((*viewer).web_timeout.is_none());
            web(
                HWND::default(),
                &slot,
                answer("Обновлено в свёрнутой карточке", updated),
                false,
            );
            assert!((*viewer).folded());
            assert_eq!(slot.get(), window);
            assert!((*viewer).web_timeout.is_none());
            SendMessageW(fold, BM_CLICK, WPARAM(0), LPARAM(0));
            assert!(!(*viewer).folded());
            assert!(IsWindowVisible(body).as_bool());
            assert!(IsWindowVisible(sources).as_bool());
            assert_eq!((*viewer).source_links()[0].1, updated);
            assert!((*viewer).displayed.contains(updated));
            assert!(!(*viewer).displayed.contains(original));
            assert!((*viewer)
                .displayed
                .contains("Обновлено в свёрнутой карточке"));
            assert!((*viewer).web_timeout.unwrap() > Instant::now());

            // A stale tick cannot close the card before the current answer's deadline.
            assert!(!(*viewer).web_timeout_expired(window, false));
            (*viewer).web_timeout = Some(Instant::now());
            assert!(!(*viewer).web_timeout_expired(window, true));
            assert!((*viewer).web_timeout.unwrap() > Instant::now());

            SendMessageW(pin, BM_CLICK, WPARAM(0), LPARAM(0));
            assert!((*viewer).web_pinned());
            assert!((*viewer).web_timeout.is_none());
            SendMessageW(window, WM_TIMER, WPARAM(WEB_TIMEOUT), LPARAM(0));
            web(
                HWND::default(),
                &slot,
                answer("Уточнённый ответ", updated),
                false,
            );
            assert_eq!(slot.get(), window);
            assert!((*viewer).web_pinned());
            assert!((*viewer).web_timeout.is_none());

            SendMessageW(pin, BM_CLICK, WPARAM(0), LPARAM(0));
            assert!(!(*viewer).web_pinned());
            assert!((*viewer).web_timeout.unwrap() > Instant::now());

            // End the interaction from BM_CLICK before exercising an inactive timeout.
            let _ = ShowWindow(window, SW_HIDE);
            // Move the test window off-screen so the desktop cursor cannot keep it open.
            SetWindowPos(
                window,
                HWND::default(),
                -32_000,
                -32_000,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            )
            .unwrap();
            assert_ne!(GetForegroundWindow(), window);
            assert!(!popup_hovered(window));
            (*viewer).set_web_timeout(window, Instant::now(), Duration::from_millis(25));
            let end = Instant::now() + Duration::from_millis(550);
            while IsWindow(window).as_bool() && Instant::now() < end {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!IsWindow(window).as_bool());
        }
    }
}

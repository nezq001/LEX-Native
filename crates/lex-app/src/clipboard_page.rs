use crate::{
    clipboard::{Action, Service, Snapshot},
    tray::Command,
    workspace::Input,
};
use std::{
    cell::Cell,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
};

/// UI state is owned by the presentation layer, never by Clipboard Service.
#[derive(Clone, Default)]
pub(crate) struct View(Arc<Mutex<Snapshot>>);

impl View {
    pub fn snapshot(&self) -> Snapshot {
        self.0
            .lock()
            .map_or_else(|_| Snapshot::default(), |state| state.clone())
    }
}

pub(crate) struct Presenter {
    view: View,
    revision: Option<u64>,
}

impl Presenter {
    pub fn new(view: View) -> Self {
        Self {
            view,
            revision: None,
        }
    }

    pub fn sync(&mut self, service: &Service) {
        if let Some(snapshot) = service.snapshot_since(self.revision) {
            if let Ok(mut state) = self.view.0.lock() {
                self.revision = Some(snapshot.revision);
                *state = snapshot;
            }
        }
    }
}

const FIRST: usize = 510;
const ENTRIES: usize = 518;
const PREVIEW: usize = 519;
const STATUS: usize = 520;
const BUTTONS: &[PCWSTR] = &[
    w!("Прочитать буфер"),
    w!("Сохранить в историю"),
    w!("Очистить буфер"),
    w!("Включить автосохранение"),
    w!("Копировать запись"),
    w!("Очистить историю"),
    w!("Импорт из Python"),
];
struct Panel {
    controls: [HWND; 10],
    view: View,
    sender: UnboundedSender<Command>,
    revision: Option<u64>,
    entries: Vec<String>,
    preview: String,
    automatic: bool,
}

pub(crate) fn embed(
    parent: HWND,
    slot: &Cell<HWND>,
    view: View,
    sender: UnboundedSender<Command>,
) -> HWND {
    unsafe {
        if IsWindow(slot.get()).as_bool() {
            return slot.get();
        }
        let Ok(module) = GetModuleHandleW(None) else {
            return HWND::default();
        };
        let instance = HINSTANCE(module.0);
        let class = w!("LexNativeClipboard");
        RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: class,
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        });
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Буфер обмена"),
            WS_CHILD | WS_CLIPCHILDREN,
            0,
            0,
            1,
            1,
            parent,
            None,
            instance,
            None,
        );
        if window.0 == 0 {
            return window;
        }
        let make = |class, label, id: usize, style| {
            let control = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                label,
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                1,
                1,
                window,
                HMENU(id as isize),
                instance,
                None,
            );
            SendMessageW(
                control,
                WM_SETFONT,
                WPARAM(crate::typography::control(control).0 as usize),
                LPARAM(1),
            );
            control
        };
        let mut controls = [HWND::default(); 10];
        for (i, label) in BUTTONS.iter().enumerate() {
            controls[i] = make(
                w!("BUTTON"),
                *label,
                FIRST + i,
                WINDOW_STYLE(BS_OWNERDRAW as u32) | WS_TABSTOP,
            );
        }
        controls[7] = make(
            w!("COMBOBOX"),
            w!(""),
            ENTRIES,
            WINDOW_STYLE(CBS_DROPDOWNLIST as u32)
                | WS_VSCROLL
                | WS_TABSTOP
                | crate::input_settings::combo_style(),
        );
        controls[8] = make(
            w!("EDIT"),
            w!(""),
            PREVIEW,
            WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32)
                | WS_VSCROLL
                | WS_TABSTOP,
        );
        controls[9] = make(w!("STATIC"), w!(""), STATUS, WINDOW_STYLE(0));
        if controls.iter().any(|item| item.0 == 0) {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        let combo = controls[7];
        crate::input_settings::install_combo(combo);
        let row = windows::Win32::UI::HiDpi::GetDpiForWindow(window).max(96) * 26 / 96;
        let _ = SendMessageW(combo, CB_SETITEMHEIGHT, WPARAM(0), LPARAM(row as isize));
        let mut panel = Box::new(Panel {
            controls,
            view,
            sender,
            revision: None,
            entries: Vec::new(),
            preview: String::new(),
            automatic: false,
        });
        panel.refresh();
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(panel) as isize);
        SetTimer(window, 1, 180, None);
        slot.set(window);
        window
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
fn set(handle: HWND, text: &str) {
    unsafe {
        let _ = SetWindowTextW(handle, PCWSTR(wide(text).as_ptr()));
    }
}

impl Panel {
    fn selected(&self) -> Option<usize> {
        unsafe {
            SendMessageW(self.controls[7], CB_GETCURSEL, WPARAM(0), LPARAM(0))
                .0
                .try_into()
                .ok()
        }
    }

    fn refresh(&mut self) {
        let state = self.view.snapshot();
        if self.revision == Some(state.revision) {
            return;
        }
        self.revision = Some(state.revision);
        if self.entries != state.entries {
            self.entries = state.entries;
            unsafe {
                let combo = self.controls[7];
                SendMessageW(combo, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
                for (i, text) in self.entries.iter().enumerate() {
                    let label: String = text
                        .trim()
                        .chars()
                        .take(72)
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    let label = wide(&format!("{}. {label}", i + 1));
                    SendMessageW(
                        combo,
                        CB_ADDSTRING,
                        WPARAM(0),
                        LPARAM(label.as_ptr() as isize),
                    );
                }
                SendMessageW(combo, CB_SETCURSEL, WPARAM(usize::MAX), LPARAM(0));
            }
        }
        self.automatic = state.automatic;
        set(
            self.controls[3],
            if self.automatic {
                "Выключить автосохранение"
            } else {
                "Включить автосохранение"
            },
        );
        set(
            self.controls[9],
            &format!(
                "{}\r\n{} · {} из 20 записей",
                state.status,
                if self.automatic {
                    "Автосохранение включено"
                } else {
                    "Автосохранение выключено"
                },
                self.entries.len()
            ),
        );
        if self.preview != state.preview {
            self.preview = state.preview;
            unsafe {
                SendMessageW(
                    self.controls[7],
                    CB_SETCURSEL,
                    WPARAM(usize::MAX),
                    LPARAM(0),
                );
            }
        }
        self.show_preview();
    }

    fn show_preview(&self) {
        let text = self
            .selected()
            .and_then(|i| self.entries.get(i))
            .map_or(self.preview.as_str(), String::as_str);
        set(
            self.controls[8],
            &text.replace("\r\n", "\n").replace('\n', "\r\n"),
        );
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                self.controls[4],
                self.selected().is_some(),
            );
        }
    }

    fn command(&self, id: usize, code: usize) {
        if id == ENTRIES && code == CBN_SELCHANGE as usize {
            self.show_preview();
            return;
        }
        if code != 0 {
            return;
        }
        let action = match id.checked_sub(FIRST) {
            Some(0) => Action::Read,
            Some(1) => Action::Store,
            Some(2) => Action::Clear,
            Some(3) => Action::Enable(!self.automatic),
            Some(4) => {
                let Some(index) = self.selected() else {
                    return;
                };
                let Some(text) = self.entries.get(index) else {
                    return;
                };
                Action::CopyEntry(text.clone())
            }
            Some(5) => Action::ClearHistory,
            Some(6) => Action::Import,
            _ => return,
        };
        let _ = self
            .sender
            .send(Command::Workspace(Input::Clipboard(action)));
    }

    fn resize(&self, window: HWND) {
        let mut rect = RECT::default();
        unsafe {
            if GetClientRect(window, &mut rect).is_err() {
                return;
            }
            let scale = windows::Win32::UI::HiDpi::GetDpiForWindow(window).max(96) as i32;
            let px = |v| v * scale / 96;
            let width = (rect.right * 96 / scale).max(400);
            let height = (rect.bottom * 96 / scale).max(340);
            let col = (width - 36) / 3;
            let place = |index: usize, x, y, w, h| {
                let _ = MoveWindow(self.controls[index], px(x), px(y), px(w), px(h), true);
            };
            for i in 0..3 {
                place(i, 12 + i as i32 * (col + 6), 12, col, 32);
            }
            place(3, 12, 54, width - 24, 31);
            place(7, 12, 96, width - 24, 240);
            place(8, 12, 140, width - 24, height - 248);
            for i in 0..3 {
                place(4 + i, 12 + i as i32 * (col + 6), height - 97, col, 32);
            }
            place(9, 12, height - 57, width - 24, 52);
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Panel };
    if !panel.is_null() {
        match msg {
            WM_COMMAND => unsafe { (*panel).command(w.0 & 0xffff, w.0 >> 16) },
            WM_SIZE => unsafe { (*panel).resize(window) },
            WM_TIMER if unsafe { IsWindowVisible(window).as_bool() } => unsafe {
                (*panel).refresh()
            },
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_DRAWITEM => {
                return unsafe { SendMessageW(GetParent(window), msg, w, l) }
            }
            WM_ERASEBKGND => unsafe {
                let mut rect = RECT::default();
                let _ = GetClientRect(window, &mut rect);
                let brush = CreateSolidBrush(crate::ui_theme::SURFACE);
                FillRect(HDC(w.0 as isize), &rect, brush);
                let _ = DeleteObject(brush);
                return LRESULT(1);
            },
            WM_NCDESTROY => unsafe {
                let _ = KillTimer(window, 1);
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                drop(Box::from_raw(panel));
            },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(window, msg, w, l) }
}

#[cfg(test)]
mod service_tests {
    use super::*;
    use crate::test_profile::TestProfile;

    #[test]
    fn presenter_delivers_changes_once_without_owning_service_state() {
        let root = TestProfile::new();
        let service = Service::open(root.path());
        let view = View::default();
        let mut presenter = Presenter::new(view.clone());
        presenter.sync(&service);
        let first = view.snapshot().revision;
        service
            .perform(Action::Enable(true), None, HWND::default())
            .unwrap();
        assert!(!view.snapshot().automatic); // Delivery belongs to the adapter.
        presenter.sync(&service);
        let updated = view.snapshot();
        assert!(updated.automatic);
        assert_ne!(first, updated.revision);
        presenter.sync(&service);
        assert_eq!(view.snapshot().revision, updated.revision);
    }

    #[test]
    #[ignore = "creates real Windows controls in an isolated non-activating test window"]
    fn responsibility_windows_clipboard_panel_tracks_service() {
        let root = TestProfile::new();
        let service = Service::open(root.path());
        let view = View::default();
        let mut presenter = Presenter::new(view.clone());
        presenter.sync(&service);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        unsafe {
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("LEX isolated clipboard QA"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                800,
                600,
                None,
                None,
                None,
                None,
            );
            assert_ne!(parent.0, 0);
            struct Window(HWND);
            impl Drop for Window {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            let _window = Window(parent);
            let panel = embed(parent, &Cell::new(HWND::default()), view, sender);
            assert_ne!(panel.0, 0);
            ShowWindow(parent, SW_SHOWNOACTIVATE);
            ShowWindow(panel, SW_SHOWNOACTIVATE);
            // Exercise the real panel refresh, revision filtering and Win32 controls.
            service
                .perform(Action::Enable(true), None, HWND::default())
                .unwrap();
            presenter.sync(&service);
            SendMessageW(panel, WM_TIMER, WPARAM(1), LPARAM(0));
            let control = GetDlgItem(panel, (FIRST + 3) as i32);
            let mut text = [0u16; 128];
            let len = GetWindowTextW(control, &mut text);
            assert_eq!(
                String::from_utf16_lossy(&text[..len as usize]),
                "Выключить автосохранение"
            );
            let reopened = Service::open(root.path());
            assert!(reopened.automatic());
            println!("Windows clipboard panel received service snapshot; setting survived reopen");
        }
    }
}

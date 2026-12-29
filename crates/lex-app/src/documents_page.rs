use crate::{documents::Source, tray::Command, workspace::Input};
use std::{
    cell::Cell,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::*},
    },
};

const ADD: usize = 462;
const INDEX: usize = 463;
const REMOVE: usize = 464;
const SEARCH: usize = 466;
const ANSWER: usize = 467;
const OPEN: usize = 470;
const IMPORT: usize = 472;

#[derive(Clone, Default)]
pub(crate) struct View(Arc<Mutex<State>>);

#[derive(Default, Clone)]
pub(crate) struct State {
    pub roots: Vec<String>,
    pub sources: Vec<Source>,
    pub output: String,
    pub status: String,
    pub busy: bool,
    revision: u64,
}

impl View {
    pub fn change(&self, edit: impl FnOnce(&mut State)) {
        if let Ok(mut state) = self.0.lock() {
            edit(&mut state);
            state.revision = state.revision.wrapping_add(1);
        }
    }
}

#[derive(Debug)]
pub(crate) enum Action {
    Add(PathBuf),
    Index(usize),
    Remove(usize),
    Search(String, bool),
    Open(usize, isize),
    Import,
}

struct Panel {
    view: View,
    sender: UnboundedSender<Command>,
    controls: [HWND; 12],
    roots: Vec<String>,
    sources: Vec<String>,
    last: Option<u64>,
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
        let class = w!("LexNativeDocuments");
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
            w!("Библиотека документов"),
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
        let field = WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP | WS_BORDER;
        let button = WINDOW_STYLE(BS_OWNERDRAW as u32) | WS_TABSTOP;
        let list = WINDOW_STYLE(CBS_DROPDOWNLIST as u32)
            | WS_TABSTOP
            | WS_VSCROLL
            | crate::input_settings::combo_style();
        let controls = [
            (w!("EDIT"), w!(""), 460, field),
            (w!("COMBOBOX"), w!(""), 461, list),
            (w!("BUTTON"), w!("Добавить папку"), ADD, button),
            (w!("BUTTON"), w!("Обновить индекс"), INDEX, button),
            (w!("BUTTON"), w!("Убрать папку"), REMOVE, button),
            (w!("EDIT"), w!(""), 465, field),
            (w!("BUTTON"), w!("Найти"), SEARCH, button),
            (w!("BUTTON"), w!("Ответить по документам"), ANSWER, button),
            (
                w!("EDIT"),
                w!(""),
                468,
                WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32) | WS_VSCROLL,
            ),
            (w!("COMBOBOX"), w!(""), 469, list),
            (w!("BUTTON"), w!("Открыть источник"), OPEN, button),
            (w!("BUTTON"), w!("Импорт из Python"), IMPORT, button),
        ]
        .map(|(class, label, id, flags)| {
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                label,
                WS_CHILD | WS_VISIBLE | flags,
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
                child,
                WM_SETFONT,
                WPARAM(crate::typography::control(child).0 as usize),
                LPARAM(1),
            );
            child
        });
        if controls.iter().any(|control| control.0 == 0) {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        for index in [1, 9] {
            let combo = controls[index];
            crate::input_settings::install_combo(combo);
            let row = windows::Win32::UI::HiDpi::GetDpiForWindow(window).max(96) * 26 / 96;
            let _ = SendMessageW(combo, CB_SETITEMHEIGHT, WPARAM(0), LPARAM(row as isize));
        }
        for (control, hint) in [
            (controls[0], w!("Путь к локальной папке")),
            (controls[5], w!("Поиск или вопрос по документам…")),
        ] {
            SendMessageW(control, 0x1501, WPARAM(1), LPARAM(hint.0 as isize));
        }
        let mut panel = Box::new(Panel {
            view,
            sender,
            controls,
            roots: Vec::new(),
            sources: Vec::new(),
            last: None,
        });
        panel.refresh();
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(panel) as isize);
        SetTimer(window, 1, 140, None);
        slot.set(window);
        window
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn text(control: HWND, limit: usize) -> String {
    let mut value = vec![0; limit];
    let n = unsafe { GetWindowTextW(control, &mut value) }.max(0) as usize;
    String::from_utf16_lossy(&value[..n]).trim().to_owned()
}

fn selection(control: HWND) -> Option<usize> {
    unsafe {
        SendMessageW(control, CB_GETCURSEL, WPARAM(0), LPARAM(0))
            .0
            .try_into()
            .ok()
    }
}

fn fill(control: HWND, old: &mut Vec<String>, values: Vec<String>) {
    if *old == values {
        return;
    }
    let index = selection(control)
        .unwrap_or(0)
        .min(values.len().saturating_sub(1));
    unsafe {
        SendMessageW(control, CB_RESETCONTENT, WPARAM(0), LPARAM(0));
        for value in &values {
            SendMessageW(
                control,
                CB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(value).as_ptr() as isize),
            );
        }
        if !values.is_empty() {
            SendMessageW(control, CB_SETCURSEL, WPARAM(index), LPARAM(0));
        }
    }
    *old = values;
}

impl Panel {
    fn refresh(&mut self) {
        let Ok(state) = self.view.0.lock() else {
            return;
        };
        if self.last == Some(state.revision) {
            return;
        }
        self.last = Some(state.revision);
        fill(self.controls[1], &mut self.roots, state.roots.clone());
        let sources = state
            .sources
            .iter()
            .enumerate()
            .map(|(i, source)| format!("[{}] {}", i + 1, source.label()))
            .collect();
        fill(self.controls[9], &mut self.sources, sources);
        let display = if state.status.is_empty() {
            state.output.clone()
        } else {
            format!("{}\n\n{}", state.status, state.output)
        };
        let display = display.replace("\r\n", "\n").replace('\n', "\r\n");
        unsafe {
            let _ = SetWindowTextW(self.controls[8], PCWSTR(wide(&display).as_ptr()));
            for index in [2, 3, 4, 6, 7, 10, 11] {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                    self.controls[index],
                    !state.busy,
                );
            }
        }
    }

    fn command(&self, window: HWND, id: usize) {
        let action = match id {
            ADD => Action::Add(PathBuf::from(text(self.controls[0], 32768))),
            INDEX | REMOVE => {
                let Some(index) = selection(self.controls[1]) else {
                    return;
                };
                if id == INDEX {
                    Action::Index(index)
                } else {
                    Action::Remove(index)
                }
            }
            SEARCH | ANSWER => Action::Search(text(self.controls[5], 1201), id == ANSWER),
            OPEN => {
                let Some(index) = selection(self.controls[9]) else {
                    return;
                };
                Action::Open(index, window.0)
            }
            IMPORT => Action::Import,
            _ => return,
        };
        let _ = self
            .sender
            .send(Command::Workspace(Input::Documents(action)));
    }

    fn resize(&self, window: HWND) {
        let mut rect = RECT::default();
        unsafe {
            if GetClientRect(window, &mut rect).is_err() {
                return;
            }
            let width = rect.right.max(420);
            let height = rect.bottom.max(330);
            let edge = width - 12;
            let positions = [
                (12, 12, width - 310, 28),
                (12, 49, width - 310, 240),
                (edge - 281, 11, 135, 29),
                (edge - 281, 48, 135, 30),
                (edge - 139, 48, 139, 30),
                (12, 96, width - 310, 29),
                (edge - 281, 95, 88, 31),
                (edge - 187, 95, 187, 31),
                (12, 144, width - 24, height - 201),
                (12, height - 44, width - 172, 200),
                (edge - 140, height - 45, 140, 31),
                (edge - 139, 11, 139, 29),
            ];
            for (child, (x, y, w, h)) in self.controls.into_iter().zip(positions) {
                let _ = MoveWindow(child, x, y, w, h, true);
            }
        }
    }
}

pub(crate) fn open(window: HWND, path: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    let path = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    unsafe {
        let _ = ShellExecuteW(
            window,
            w!("open"),
            PCWSTR(path.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Panel };
    if !panel.is_null() {
        match msg {
            WM_COMMAND if w.0 >> 16 == 0 => unsafe { (*panel).command(window, w.0) },
            WM_SIZE => unsafe { (*panel).resize(window) },
            WM_TIMER if unsafe { IsWindowVisible(window).as_bool() } => unsafe {
                (*panel).refresh()
            },
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_DRAWITEM => {
                return unsafe { SendMessageW(GetParent(window), msg, w, l) };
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

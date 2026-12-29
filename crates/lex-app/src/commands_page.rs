use crate::{
    custom_commands::{Entry, Kind},
    scenario_service::{Stage, Steps},
    tray::Command,
    workspace::Input,
};
use lex_capsule::motion::{elapsed, Spring};
use std::{
    cell::Cell,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::EM_SETLIMITTEXT, WindowsAndMessaging::*},
    },
};

const LIST: usize = 480;
const KIND: usize = 481;
const TITLE: usize = 482;
const PHRASES: usize = 483;
const CONTENT: usize = 484;
const NEW: usize = 485;
const SAVE: usize = 486;
const REMOVE: usize = 487;
const RUN: usize = 488;
const STATUS: usize = 489;
const GUIDE: usize = 490;
const STOP: usize = 491;
const IMPORT: usize = 492;
const STEPS: usize = 493;
const STEPS_TIMER: usize = 2;

#[derive(Clone, Default)]
pub(crate) struct View(Arc<Mutex<State>>);

impl View {
    pub(crate) fn palette_entries(&self) -> Vec<Entry> {
        self.0
            .lock()
            .map(|state| state.entries.clone())
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    revision: u64,
    selected: Option<usize>,
    status: String,
    steps: Option<Steps>,
    running: bool,
}

impl View {
    pub fn entries(&self, entries: Vec<Entry>, selected: Option<usize>) {
        if let Ok(mut state) = self.0.lock() {
            state.entries = entries;
            state.selected = selected;
            state.revision = state.revision.wrapping_add(1);
        }
    }

    pub fn current(&self, revision: u64) -> bool {
        self.0.lock().is_ok_and(|state| state.revision == revision)
    }

    pub fn status(&self, status: impl Into<String>, running: bool) {
        if let Ok(mut state) = self.0.lock() {
            state.status = status.into();
            state.running = running;
            if !running {
                state.steps = None;
            }
        }
    }

    pub(crate) fn scenario_status(
        &self,
        status: impl Into<String>,
        running: bool,
        steps: Option<Steps>,
    ) {
        if let Ok(mut state) = self.0.lock() {
            state.status = status.into();
            state.running = running;
            state.steps = steps;
        }
    }

    pub(crate) fn steps(&self, steps: Option<Steps>) {
        if let Ok(mut state) = self.0.lock() {
            state.steps = steps;
        }
    }
}

#[derive(Debug)]
pub(crate) enum Action {
    Save(u64, Option<usize>, Entry),
    Remove(u64, usize),
    Run(u64, usize),
    Stop,
    Import,
}

struct Panel {
    view: View,
    sender: UnboundedSender<Command>,
    controls: [HWND; 14],
    entries: Vec<Entry>,
    editing: Option<usize>,
    revision: Option<u64>,
    status: String,
    steps: Option<Steps>,
    steps_open: bool,
    reveal: Spring,
    motion_at: Instant,
    shown_elapsed: Option<u64>,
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
        let class = w!("LexNativeCustomCommands");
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
            w!("Команды и сценарии"),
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
        let combo = WINDOW_STYLE(CBS_DROPDOWNLIST as u32)
            | WS_VSCROLL
            | WS_TABSTOP
            | crate::input_settings::combo_style();
        let field = WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_BORDER | WS_TABSTOP;
        let multiline = WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32)
            | WS_VSCROLL
            | WS_BORDER
            | WS_TABSTOP;
        let button = WINDOW_STYLE(BS_OWNERDRAW as u32) | WS_TABSTOP;
        let controls = [
            (w!("COMBOBOX"), w!(""), LIST, combo),
            (w!("COMBOBOX"), w!(""), KIND, combo),
            (w!("EDIT"), w!(""), TITLE, field),
            (w!("EDIT"), w!(""), PHRASES, field),
            (w!("EDIT"), w!(""), CONTENT, multiline),
            (w!("BUTTON"), w!("Новая запись"), NEW, button),
            (w!("BUTTON"), w!("Сохранить"), SAVE, button),
            (w!("BUTTON"), w!("Удалить"), REMOVE, button),
            (w!("BUTTON"), w!("Выполнить"), RUN, button),
            (
                w!("EDIT"),
                w!(""),
                STATUS,
                WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32)
                    | WS_VSCROLL
                    | WS_TABSTOP,
            ),
            (w!("STATIC"), w!(""), GUIDE, WINDOW_STYLE(0)),
            (w!("BUTTON"), w!("Остановить"), STOP, button),
            (w!("BUTTON"), w!("Импорт из Python"), IMPORT, button),
            (w!("BUTTON"), w!("Шаги"), STEPS, button),
        ]
        .map(|(class, label, id, style)| {
            let child = CreateWindowExW(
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
                child,
                WM_SETFONT,
                WPARAM(crate::typography::control(child).0 as usize),
                LPARAM(1),
            );
            child
        });
        if controls.iter().any(|h| h.0 == 0) {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        for index in [0, 1] {
            let combo = controls[index];
            crate::input_settings::install_combo(combo);
            let row = windows::Win32::UI::HiDpi::GetDpiForWindow(window).max(96) * 26 / 96;
            let _ = SendMessageW(combo, CB_SETITEMHEIGHT, WPARAM(0), LPARAM(row as isize));
        }
        for (control, cue, limit) in [
            (controls[2], w!("Название"), 100),
            (
                controls[3],
                w!("Фразы или псевдонимы через точку с запятой"),
                4200,
            ),
            (controls[4], w!(""), 54000),
        ] {
            SendMessageW(control, 0x1501, WPARAM(1), LPARAM(cue.0 as isize));
            SendMessageW(control, EM_SETLIMITTEXT, WPARAM(limit), LPARAM(0));
        }
        for option in ["Своя команда", "Псевдоним приложения", "Сценарий"]
        {
            add(controls[1], option);
        }
        let mut panel = Box::new(Panel {
            view,
            sender,
            controls,
            entries: Vec::new(),
            editing: None,
            revision: None,
            status: String::new(),
            steps: None,
            steps_open: false,
            reveal: Spring::new(0., 280., 22.),
            motion_at: Instant::now(),
            shown_elapsed: None,
        });
        panel.refresh(window);
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(panel) as isize);
        SetTimer(window, 1, 120, None);
        slot.set(window);
        window
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn set(control: HWND, value: &str) {
    unsafe {
        let _ = SetWindowTextW(control, PCWSTR(wide(value).as_ptr()));
    }
}

fn read(control: HWND, limit: usize) -> String {
    let mut buffer = vec![0; limit];
    let len = unsafe { GetWindowTextW(control, &mut buffer) }.max(0) as usize;
    String::from_utf16_lossy(&buffer[..len]).trim().to_owned()
}

fn add(control: HWND, text: &str) {
    unsafe {
        SendMessageW(
            control,
            CB_ADDSTRING,
            WPARAM(0),
            LPARAM(wide(text).as_ptr() as isize),
        );
    }
}

fn select(control: HWND, index: Option<usize>) {
    unsafe {
        SendMessageW(
            control,
            CB_SETCURSEL,
            WPARAM(index.unwrap_or(usize::MAX)),
            LPARAM(0),
        );
    }
}

fn selected(control: HWND) -> Option<usize> {
    unsafe {
        SendMessageW(control, CB_GETCURSEL, WPARAM(0), LPARAM(0))
            .0
            .try_into()
            .ok()
    }
}

fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::Running => "Выполняется",
        Stage::Done => "Готово",
        Stage::Failed => "Ошибка",
        Stage::Cancelled => "Остановлено",
        Stage::Clarification => "Нужно уточнение",
    }
}

impl Panel {
    fn refresh(&mut self, window: HWND) {
        let Ok(state) = self.view.0.lock() else {
            return;
        };
        let changed = if self.revision != Some(state.revision) {
            self.revision = Some(state.revision);
            self.entries.clone_from(&state.entries);
            Some(state.selected)
        } else {
            None
        };
        let running = state.running;
        let steps_changed = self.steps != state.steps;
        let status_changed = self.status != state.status;
        if status_changed {
            self.status.clone_from(&state.status);
        }
        if steps_changed {
            self.steps.clone_from(&state.steps);
        }
        drop(state);
        if steps_changed || status_changed {
            self.update_steps();
        }
        self.refresh_steps_caption(steps_changed);
        if steps_changed {
            if self.steps.is_none() {
                self.steps_open = false;
                self.reveal.aim(0.);
                self.reveal.advance(0., true);
                unsafe {
                    let _ = KillTimer(window, STEPS_TIMER);
                }
            }
            self.resize(window);
        }
        if let Some(index) = changed {
            unsafe {
                SendMessageW(self.controls[0], CB_RESETCONTENT, WPARAM(0), LPARAM(0));
            }
            for entry in &self.entries {
                let label = match entry.kind {
                    Kind::Command => "Команда",
                    Kind::Alias => "Псевдоним",
                    Kind::Scenario => "Сценарий",
                };
                add(self.controls[0], &format!("{label} · {}", entry.title));
            }
            self.edit(index);
        }
        self.buttons(running);
    }

    fn refresh_steps_caption(&mut self, force: bool) {
        if let Some(steps) = &self.steps {
            let seconds = steps.elapsed_seconds();
            if !force && Some(seconds) == self.shown_elapsed {
                return;
            }
            self.shown_elapsed = Some(seconds);
            let marker = if self.steps_open { "▴" } else { "▾" };
            let stage = stage_label(steps.stage);
            set(
                self.controls[13],
                &format!(
                    "{marker}  Шаги {}/{} · {stage} · {seconds} с",
                    steps.results.len(),
                    steps.labels.len()
                ),
            );
        }
    }

    fn update_steps(&self) {
        let text = if let Some(steps) = &self.steps {
            let stage = stage_label(steps.stage);
            let mut text = steps.title.clone();
            for (index, label) in steps.labels.iter().enumerate() {
                let state = if index < steps.results.len() {
                    "Готово"
                } else if index >= steps.started {
                    "Не запущен"
                } else {
                    stage
                };
                text.push_str(&format!("\n{}. {label} · {state}", index + 1));
                if let Some(result) = steps.results.get(index) {
                    text.push_str(&format!("\n    {result}"));
                }
            }
            if matches!(
                steps.stage,
                Stage::Failed | Stage::Clarification | Stage::Cancelled
            ) {
                if let Some(status) = self.status.lines().next() {
                    text.push('\n');
                    text.push_str(status);
                }
            }
            text
        } else {
            self.status.clone()
        };
        let edit = self.controls[9];
        use windows::Win32::UI::Controls::{EM_GETFIRSTVISIBLELINE, EM_LINESCROLL};
        unsafe {
            let first = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, WPARAM(0), LPARAM(0)).0;
            set(edit, &text.replace('\n', "\r\n"));
            if first > 0 {
                SendMessageW(edit, EM_LINESCROLL, WPARAM(0), LPARAM(first));
            }
        }
    }

    fn toggle_steps(&mut self, window: HWND) {
        if self.steps.is_none() {
            return;
        }
        self.steps_open = !self.steps_open;
        self.reveal.aim(if self.steps_open { 1. } else { 0. });
        self.motion_at = Instant::now();
        self.refresh_steps_caption(true);
        if crate::popup_motion::reduced_motion()
            || unsafe { SetTimer(window, STEPS_TIMER, 16, None) } == 0
        {
            self.reveal.advance(0., true);
            self.resize(window);
        }
    }

    fn advance_steps(&mut self, window: HWND) {
        let visible = unsafe { IsWindowVisible(window).as_bool() };
        self.reveal.advance(
            elapsed(Instant::now(), &mut self.motion_at),
            !visible || crate::popup_motion::reduced_motion(),
        );
        self.resize(window);
        if !self.reveal.running() {
            unsafe {
                let _ = KillTimer(window, STEPS_TIMER);
            }
        }
    }

    fn buttons(&self, running: bool) {
        use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
        unsafe {
            let _ = EnableWindow(self.controls[7], self.editing.is_some() && !running);
            let _ = EnableWindow(self.controls[8], self.editing.is_some() && !running);
            let _ = EnableWindow(self.controls[11], running);
        }
    }

    fn edit(&mut self, index: Option<usize>) {
        self.editing = index;
        select(self.controls[0], index);
        let entry = index.and_then(|index| self.entries.get(index));
        let kind = entry.map_or(Kind::Command, |entry| entry.kind);
        select(
            self.controls[1],
            Some(match kind {
                Kind::Command => 0,
                Kind::Alias => 1,
                Kind::Scenario => 2,
            }),
        );
        set(self.controls[2], entry.map_or("", |entry| &entry.title));
        set(self.controls[3], entry.map_or("", |entry| &entry.phrases));
        set(
            self.controls[4],
            &entry.map_or(String::new(), |entry| {
                entry.content.lines().collect::<Vec<_>>().join("\r\n")
            }),
        );
        self.guide();
    }

    fn kind(&self) -> Kind {
        match selected(self.controls[1]) {
            Some(1) => Kind::Alias,
            Some(2) => Kind::Scenario,
            _ => Kind::Command,
        }
    }

    fn guide(&self) {
        set(self.controls[10], match self.kind() {
            Kind::Alias => "Укажите путь к EXE или ID из каталога. Для псевдонима «мой блокнот» скажите «открой мой блокнот».",
            Kind::Command => "Один шаг. Например: «открой блокнот», «заметка Мой текст» или «громкость 35».",
            Kind::Scenario => "По одному шагу в строке. Например: «создай папку Черновики», «громкость 35», «переведи компьютер в сон».",
        });
    }

    fn command(&mut self, window: HWND, id: usize, notification: usize) {
        if notification == CBN_SELCHANGE as usize {
            if id == LIST {
                self.edit(selected(self.controls[0]));
                self.refresh(window);
            }
            if id == KIND {
                self.guide();
            }
            return;
        }
        if notification != 0 {
            return;
        }
        let revision = self.revision.unwrap_or_default();
        let action = match id {
            NEW => {
                self.edit(None);
                self.refresh(window);
                return;
            }
            SAVE => Action::Save(
                revision,
                self.editing,
                Entry {
                    kind: self.kind(),
                    title: read(self.controls[2], 101),
                    phrases: read(self.controls[3], 4201),
                    content: read(self.controls[4], 54001).replace("\r\n", "\n"),
                },
            ),
            REMOVE => {
                let Some(i) = self.editing else {
                    return;
                };
                Action::Remove(revision, i)
            }
            RUN => {
                let Some(i) = self.editing else {
                    return;
                };
                Action::Run(revision, i)
            }
            STOP => Action::Stop,
            IMPORT => Action::Import,
            STEPS => return self.toggle_steps(window),
            _ => return,
        };
        let _ = self.sender.send(Command::Workspace(Input::Custom(action)));
    }

    fn resize(&self, window: HWND) {
        let mut rect = RECT::default();
        unsafe {
            if GetClientRect(window, &mut rect).is_err() {
                return;
            }
            let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(window).max(96) as i32;
            let px = |v| v * dpi / 96;
            let width = (rect.right * 96 / dpi).max(420);
            let height = (rect.bottom * 96 / dpi).max(350);
            let edge = width - 12;
            let opened_height = (height - 296).clamp(58, 120);
            let step_height =
                (opened_height as f32 * self.reveal.value.clamp(0., 1.)).round() as i32;
            let footer = if self.steps.is_some() {
                40 + step_height
            } else {
                98
            };
            let actions_y = height - footer - 38;
            let steps_y = height - footer;
            let positions = [
                (12, 12, width - 154, 230),
                (12, 51, 164, 200),
                (183, 52, width - 337, 27),
                (12, 90, width - 24, 28),
                (12, 158, width - 24, (actions_y - 169).max(12)),
                (edge - 123, 12, 123, 28),
                (12, actions_y, 83, 29),
                (101, actions_y, 75, 29),
                (182, actions_y, 91, 29),
                (
                    12,
                    if self.steps.is_some() {
                        steps_y + 31
                    } else {
                        steps_y
                    },
                    width - 24,
                    if self.steps.is_some() {
                        step_height.max(1)
                    } else {
                        87
                    },
                ),
                (12, 123, width - 24, 33),
                (279, actions_y, 94, 29),
                (edge - 132, 51, 132, 28),
                (12, steps_y, (width - 24).min(306), 28),
            ];
            let controls = self.controls.into_iter().zip(positions);
            if let Ok(mut batch) = BeginDeferWindowPos(self.controls.len() as i32) {
                let mut complete = true;
                for (child, (x, y, w, h)) in controls.clone() {
                    match DeferWindowPos(
                        batch,
                        child,
                        None,
                        px(x),
                        px(y),
                        px(w),
                        px(h),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    ) {
                        Ok(next) => batch = next,
                        Err(_) => {
                            complete = false;
                            break;
                        }
                    }
                }
                if !complete || EndDeferWindowPos(batch).is_err() {
                    for (child, (x, y, w, h)) in controls {
                        let _ = MoveWindow(child, px(x), px(y), px(w), px(h), true);
                    }
                }
            } else {
                for (child, (x, y, w, h)) in controls {
                    let _ = MoveWindow(child, px(x), px(y), px(w), px(h), true);
                }
            }
            let _ = ShowWindow(
                self.controls[13],
                if self.steps.is_some() {
                    SW_SHOWNA
                } else {
                    SW_HIDE
                },
            );
            let _ = ShowWindow(
                self.controls[9],
                if self.steps.is_none() || step_height > 0 {
                    SW_SHOWNA
                } else {
                    SW_HIDE
                },
            );
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Panel };
    if !panel.is_null() {
        match msg {
            WM_COMMAND => unsafe { (*panel).command(window, w.0 & 0xffff, w.0 >> 16) },
            WM_SIZE => unsafe { (*panel).resize(window) },
            WM_TIMER if w.0 == STEPS_TIMER => unsafe { (*panel).advance_steps(window) },
            WM_TIMER if unsafe { IsWindowVisible(window).as_bool() } => unsafe {
                (*panel).refresh(window)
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
                let _ = KillTimer(window, STEPS_TIMER);
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                drop(Box::from_raw(panel));
            },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(window, msg, w, l) }
}

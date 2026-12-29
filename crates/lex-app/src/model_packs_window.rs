//! Win32 settings dialog. Archive verification and file operations run off the UI thread.
use crate::model_packs::{physical_ram, Pack, Status, Store};
use crate::ui_theme;
use lex_capsule::{
    motion::{elapsed, Spring},
    typography::Role,
};
use std::{
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    time::Instant,
};
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::{
            BeginPaint, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
            GetMonitorInfoW, InflateRect, InvalidateRect, MonitorFromWindow, RoundRect,
            SelectObject, SetBkColor, SetBkMode, SetTextColor, DT_CENTER, DT_END_ELLIPSIS,
            DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HBRUSH, HDC, MONITORINFO,
            MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{
                Dialogs::{GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW},
                DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
            },
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                EnableWindow, IsWindowEnabled, SetFocus, VK_ESCAPE, VK_RETURN, VK_TAB,
            },
            WindowsAndMessaging::*,
        },
    },
};

const CLASS: PCWSTR = w!("LexNativeModelPacks");
const PACK_FIRST: usize = 714;
const INSTALL: usize = 702;
const CANCEL: usize = 703;
const REMOVE: usize = 704;
const CLOSE: usize = 705;
const ARCHIVE: usize = 709;
const BROWSE: usize = 710;
const ROLLBACK: usize = 712;
const PAUSE: usize = 713;
const PACK_CHOICES: std::ops::Range<usize> = PACK_FIRST..PACK_FIRST + Pack::ALL.len();
const CARD: [i32; 4] = [20, 96, 608, 263];
const ARCHIVE_BOX: [i32; 4] = [20, 298, 500, 330];
const DISK_METER: [i32; 4] = [36, 237, 592, 245];
const COPY_METER: [i32; 4] = [20, 352, 608, 356];

struct Job {
    transfer: Arc<Transfer>,
    result: mpsc::Receiver<io::Result<String>>,
    total: u64,
}

#[derive(Default)]
struct Transfer {
    cancel: AtomicBool,
    copied: AtomicU64,
    total: AtomicU64,
    paused: Mutex<bool>,
    changed: Condvar,
}

impl Transfer {
    fn progress(&self, bytes: u64) {
        let paused = self
            .paused
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.copied.store(bytes, Ordering::Relaxed);
        drop(self.changed.wait_while(paused, |paused| {
            *paused && !self.cancel.load(Ordering::Relaxed)
        }));
    }

    fn paused(&self) -> bool {
        *self
            .paused
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn copy_done(&self) -> bool {
        let total = self.total.load(Ordering::Relaxed);
        total != 0 && self.copied.load(Ordering::Relaxed) >= total
    }

    fn toggle_pause(&self) -> Option<bool> {
        let mut paused = self
            .paused
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.copy_done() && !*paused {
            return None;
        }
        *paused = !*paused;
        self.changed.notify_all();
        Some(*paused)
    }

    fn cancel(&self) {
        let _paused = self
            .paused
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.cancel.store(true, Ordering::Relaxed);
        self.changed.notify_all();
    }
}

struct Panel {
    store: Store,
    selected: usize,
    pack_name: HWND,
    description: HWND,
    details: HWND,
    storage: HWND,
    message: HWND,
    archive: HWND,
    job: Option<Job>,
    waiting_for_startup: bool,
    brush: HBRUSH,
    card_brush: HBRUSH,
    meter: Spring,
    meter_tick: Instant,
    controls: Vec<(HWND, [i32; 4], Role)>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.transfer.cancel();
        }
        unsafe {
            let _ = DeleteObject(self.brush);
            let _ = DeleteObject(self.card_brush);
        }
    }
}

pub(crate) fn key(msg: &MSG) -> bool {
    let code = msg.wParam.0;
    if msg.message != WM_KEYDOWN
        || ![VK_TAB, VK_ESCAPE, VK_RETURN]
            .iter()
            .any(|key| usize::from(key.0) == code)
    {
        return false;
    }
    unsafe {
        let dialog = FindWindowW(CLASS, None);
        if dialog.0 == 0 || (dialog != msg.hwnd && !IsChild(dialog, msg.hwnd).as_bool()) {
            return false;
        }
        if msg.wParam.0 == VK_ESCAPE.0 as usize {
            SendMessageW(dialog, WM_CLOSE, WPARAM(0), LPARAM(0));
            return true;
        }
        if code == usize::from(VK_RETURN.0) {
            let id = GetDlgCtrlID(msg.hwnd) as usize;
            if ((INSTALL..=CLOSE).contains(&id)
                || matches!(id, BROWSE | ROLLBACK | PAUSE)
                || PACK_CHOICES.contains(&id))
                && IsWindowEnabled(msg.hwnd).as_bool()
            {
                if msg.lParam.0 & (1 << 30) == 0 {
                    SendMessageW(msg.hwnd, BM_CLICK, WPARAM(0), LPARAM(0));
                }
                return true;
            }
            return false;
        }
        IsDialogMessageW(dialog, msg).as_bool()
    }
}

fn fit_dialog_origin(left: i32, top: i32, width: i32, height: i32, work: RECT) -> (i32, i32) {
    // Keep the title bar reachable when the fixed-size dialog exceeds the work area.
    (
        left.clamp(work.left, (work.right - width).max(work.left)),
        top.clamp(work.top, (work.bottom - height).max(work.top)),
    )
}

fn dialog_origin(anchor: HWND, left: i32, top: i32, width: i32, height: i32) -> (i32, i32) {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let monitor = MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            return fit_dialog_origin(left, top, width, height, info.rcWork);
        }
    }
    (left, top)
}

pub(crate) fn show(owner: HWND, store: Store) {
    unsafe {
        let existing = FindWindowW(CLASS, None);
        if existing.0 != 0 {
            let _ = SetForegroundWindow(existing);
            return;
        }
        let Ok(module) = GetModuleHandleW(None) else {
            return;
        };
        let instance = HINSTANCE(module.0);
        RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: CLASS,
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        });
        let dpi = GetDpiForWindow(owner).max(96) as i32;
        let px = |n| n * dpi / 96;
        let mut owner_rect = RECT::default();
        let _ = GetWindowRect(owner, &mut owner_rect);
        let width = px(646);
        let height = px(479);
        let (left, top) = dialog_origin(
            owner,
            owner_rect.left + (owner_rect.right - owner_rect.left - width) / 2,
            owner_rect.top + (owner_rect.bottom - owner_rect.top - height) / 2,
            width,
            height,
        );
        let dialog = CreateWindowExW(
            WS_EX_CONTROLPARENT | WS_EX_TOOLWINDOW,
            CLASS,
            w!("LEX Native · Менеджер моделей"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            left,
            top,
            width,
            height,
            owner,
            None,
            instance,
            None,
        );
        if dialog.0 == 0 {
            return;
        }
        crate::workspace::dark_title_bar(dialog);
        let mut controls = Vec::new();
        let mut control = |class, text, style, id: usize, rect: [i32; 4]| {
            let [x, y, width, height] = rect;
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                WS_CHILD | WS_VISIBLE | style,
                px(x),
                px(y),
                px(width),
                px(height),
                dialog,
                HMENU(id as isize),
                instance,
                None,
            );
            let role = match id {
                717 => Role::Title,
                718 => Role::Heading,
                706 | 719 => Role::Caption,
                _ if style == WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32) => Role::Button,
                _ => Role::Body,
            };
            let font = if id == ARCHIVE {
                crate::typography::control(child)
            } else {
                crate::typography::at(dialog, role)
            };
            SendMessageW(child, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
            controls.push((child, rect, role));
            child
        };
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let empty = WINDOW_STYLE(0);
        control(
            w!("STATIC"),
            w!("Пакеты моделей"),
            empty,
            717,
            [20, 16, 588, 31],
        );
        for (index, pack) in Pack::ALL.into_iter().enumerate() {
            let label = wide(pack.name());
            control(
                w!("BUTTON"),
                PCWSTR(label.as_ptr()),
                button,
                PACK_FIRST + index,
                [20 + index as i32 * 198, 55, 192, 32],
            );
        }
        let pack_name = control(w!("STATIC"), w!(""), empty, 718, [36, 106, 556, 24]);
        let description = control(w!("STATIC"), w!(""), empty, 706, [36, 134, 556, 25]);
        let details = control(w!("STATIC"), w!(""), empty, 707, [36, 161, 556, 55]);
        let storage = control(w!("STATIC"), w!(""), empty, 719, [36, 217, 556, 19]);
        control(
            w!("STATIC"),
            w!("Файл пакета"),
            empty,
            711,
            [20, 275, 588, 20],
        );
        let archive = control(
            w!("EDIT"),
            w!(""),
            WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            ARCHIVE,
            [26, 303, 467, 24],
        );
        control(
            w!("BUTTON"),
            w!("Обзор…"),
            button,
            BROWSE,
            [508, 298, 100, 32],
        );
        let message = control(w!("STATIC"), w!(""), empty, 708, [20, 361, 588, 42]);
        for (label, id, left, width) in [
            (w!("Установить"), INSTALL, 20, 136),
            (w!("Пауза"), PAUSE, 20, 118),
            (w!("Отменить"), CANCEL, 146, 103),
            (w!("Откатить"), ROLLBACK, 164, 89),
            (w!("Удалить"), REMOVE, 261, 87),
            (w!("Закрыть"), CLOSE, 516, 92),
        ] {
            control(w!("BUTTON"), label, button, id, [left, 407, width, 32]);
        }
        let waiting_for_startup = !store.operations_ready();
        let panel = Box::into_raw(Box::new(Panel {
            store,
            selected: 0,
            pack_name,
            description,
            details,
            storage,
            message,
            archive,
            job: None,
            waiting_for_startup,
            brush: CreateSolidBrush(ui_theme::BG),
            card_brush: CreateSolidBrush(ui_theme::SURFACE),
            meter: Spring::new(0., 260., 24.),
            meter_tick: Instant::now(),
            controls,
        }));
        SetWindowLongPtrW(dialog, GWLP_USERDATA, panel as isize);
        (*panel).refresh(dialog);
        if waiting_for_startup {
            text((*panel).message, "LEX проверяет пакеты при запуске…");
        }
        if waiting_for_startup {
            let _ = SetTimer(dialog, 1, 125, None);
        }
        let _ = ShowWindow(dialog, SW_SHOW);
        let _ = SetForegroundWindow(dialog);
        let _ = SetFocus(GetDlgItem(dialog, PACK_FIRST as i32));
    }
}

impl Panel {
    fn pack(&self) -> Pack {
        Pack::ALL[self.selected]
    }

    fn refresh(&mut self, dialog: HWND) {
        let pack = self.pack();
        let status = self.store.status(pack);
        let current_revision = self.store.installed_revision(pack);
        let rollback_revision = self.store.rollback_revision(pack);
        let catalog_revision = pack.catalog_revision();
        let space = self.store.disk_space().ok();
        let free = space.map(|(free, _)| free);
        if let Some((free, total)) = space.filter(|(_, total)| *total != 0) {
            let used = total.saturating_sub(free);
            self.meter.aim((used as f64 / total as f64) as f32);
            text(
                self.storage,
                &format!(
                    "Диск профиля · занято {} из {} · свободно {}",
                    size(used),
                    size(total),
                    size(free)
                ),
            );
        } else {
            self.meter.aim(0.);
            self.meter.advance(0., true);
            text(self.storage, "Не удалось проверить место на диске профиля");
        }
        if self.meter.running() {
            self.meter_tick = Instant::now();
            let _ = unsafe { SetTimer(dialog, 2, 16, None) };
        }
        let needed = pack.bytes() + 64 * 1024 * 1024;
        let can_transfer = status == Status::Missing || self.store.updatable(pack);
        let state = match status {
            Status::Missing => "Доступен для установки",
            Status::External => "Файлы установлены отдельно. Управляются исходной поставкой.",
            Status::Installed if self.store.pending_activation(pack) => {
                "Установлен. Активируется после перезапуска."
            }
            Status::Installed => "Установлен в профиле",
            Status::PendingRemoval => "Будет удалён после перезапуска",
            Status::Incomplete => "Пакет или папка требуют проверки",
        };
        let ram = physical_ram();
        let compatibility = if can_transfer && free.is_some_and(|bytes| bytes < needed) {
            "Для последней ревизии мало места"
        } else if ram.is_some_and(|bytes| bytes < pack.recommended_ram()) {
            "ОЗУ ниже рекомендации"
        } else if ram.is_none() || free.is_none() {
            "Часть требований не удалось проверить"
        } else {
            "Проверка места и ОЗУ пройдена"
        };
        text(self.pack_name, pack.name());
        text(
            self.description,
            &format!(
                "{} · ревизия каталога {}",
                pack.description(),
                catalog_revision
            ),
        );
        let mut state = state.to_owned();
        if let Some(revision) = current_revision {
            state.push_str(&format!(" · ревизия {revision}"));
        }
        if let Some(revision) = rollback_revision {
            state.push_str(&format!(" · откат {revision}"));
        }
        text(self.details,&format!(
            "{state} · файлы {}\r\nWindows 11 x64 · CPU · ОЗУ {} / рекомендовано {}\r\n{compatibility}",
            size(pack.bytes()),
            ram.map_or("—".into(),size),size(pack.recommended_ram()),
        ));
        unsafe {
            let busy = self.job.is_some();
            for id in PACK_CHOICES {
                let choice = GetDlgItem(dialog, id as i32);
                let _ = EnableWindow(choice, !busy);
                let _ = InvalidateRect(choice, None, false);
            }
            let _ = EnableWindow(self.archive, !busy);
            let _ = EnableWindow(GetDlgItem(dialog, BROWSE as i32), !busy);
            let action = GetDlgItem(dialog, INSTALL as i32);
            text(
                action,
                if matches!(status, Status::Installed | Status::PendingRemoval) {
                    if current_revision.is_some_and(|revision| revision < catalog_revision) {
                        "Обновить"
                    } else {
                        "Переустановить"
                    }
                } else {
                    "Установить"
                },
            );
            let install = !busy && can_transfer;
            let _ = ShowWindow(action, if install { SW_SHOW } else { SW_HIDE });
            let _ = EnableWindow(action, self.store.operations_ready() && install);
            let copying = self
                .job
                .as_ref()
                .filter(|job| job.total != 0 && !job.transfer.cancel.load(Ordering::Relaxed));
            let pause = GetDlgItem(dialog, PAUSE as i32);
            text(
                pause,
                if copying.is_some_and(|job| job.transfer.paused()) {
                    "Продолжить"
                } else {
                    "Пауза"
                },
            );
            for (id, available) in [
                (
                    PAUSE,
                    copying.is_some_and(|job| job.transfer.paused() || !job.transfer.copy_done()),
                ),
                (CANCEL, copying.is_some()),
                (ROLLBACK, !busy && self.store.can_rollback(pack)),
                (
                    REMOVE,
                    !busy && status != Status::PendingRemoval && self.store.removable(pack),
                ),
            ] {
                let control = GetDlgItem(dialog, id as i32);
                let _ = EnableWindow(control, available);
                let _ = ShowWindow(control, if available { SW_SHOW } else { SW_HIDE });
            }
            let _ = InvalidateRect(dialog, None, true);
        }
    }

    fn command(&mut self, dialog: HWND, id: usize) {
        match id {
            id if PACK_CHOICES.contains(&id) && self.job.is_none() => {
                self.selected = id - PACK_FIRST;
                text(self.message, "");
                self.refresh(dialog);
            }
            PAUSE => {
                if let Some(job) = self
                    .job
                    .as_ref()
                    .filter(|job| job.total != 0 && !job.transfer.cancel.load(Ordering::Relaxed))
                {
                    if let Some(paused) = job.transfer.toggle_pause() {
                        text(
                            self.message,
                            if paused {
                                "Копирование приостановлено."
                            } else {
                                "Продолжаем копирование…"
                            },
                        );
                    }
                    self.refresh(dialog);
                }
            }
            CANCEL | CLOSE if self.job.is_some() => {
                let job = self.job.as_ref().unwrap();
                if job.total != 0 {
                    job.transfer.cancel();
                    text(self.message, "Отменяем копирование…");
                    self.refresh(dialog);
                }
            }
            _ => {}
        }
    }

    fn start(
        &mut self,
        dialog: HWND,
        total: u64,
        initial_message: &str,
        work: impl FnOnce(Store, &Transfer) -> io::Result<String> + Send + 'static,
    ) {
        let store = self.store.clone();
        let transfer: Arc<Transfer> = Arc::default();
        let worker = transfer.clone();
        let (sender, result) = mpsc::channel();
        match std::thread::Builder::new()
            .name("lex-model-packs".into())
            .spawn(move || {
                let _ = sender.send(work(store, &worker));
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    transfer,
                    result,
                    total,
                });
                unsafe {
                    let _ = SetTimer(dialog, 1, 125, None);
                }
                text(self.message, initial_message);
                self.refresh(dialog);
                unsafe {
                    let _ = SetFocus(GetDlgItem(
                        dialog,
                        if total == 0 { CLOSE } else { CANCEL } as i32,
                    ));
                }
            }
            Err(error) => text(self.message, &error.to_string()),
        }
    }

    fn poll(&mut self, dialog: HWND) {
        if self.waiting_for_startup && self.store.operations_ready() {
            self.waiting_for_startup = false;
            self.refresh(dialog);
            text(self.message, "");
        }
        let Some(job) = self.job.as_ref() else {
            if !self.waiting_for_startup {
                unsafe {
                    let _ = KillTimer(dialog, 1);
                }
            }
            return;
        };
        let message = match job.result.try_recv() {
            Ok(Ok(message)) => message,
            Ok(Err(error)) => error.to_string(),
            Err(mpsc::TryRecvError::Disconnected) => "Операция прервана.".into(),
            Err(mpsc::TryRecvError::Empty) => {
                if job.total != 0
                    && !job.transfer.cancel.load(Ordering::Relaxed)
                    && !job.transfer.paused()
                {
                    let total = job.transfer.total.load(Ordering::Relaxed);
                    if total == 0 {
                        return;
                    }
                    if job.transfer.copy_done() {
                        unsafe {
                            let _ = ShowWindow(GetDlgItem(dialog, PAUSE as i32), SW_HIDE);
                        }
                    }
                    let done = job.transfer.copied.load(Ordering::Relaxed);
                    let _ =
                        unsafe { InvalidateRect(dialog, Some(&bounds(dialog, COPY_METER)), true) };
                    text(
                        self.message,
                        &if done >= total {
                            "Проверка и завершение установки…".to_owned()
                        } else {
                            format!(
                                "Копирование и проверка · {:.0}% · {} / {}",
                                (done as f64 * 100. / total as f64).floor(),
                                size(done),
                                size(total)
                            )
                        },
                    );
                }
                return;
            }
        };
        self.job = None;
        if !self.waiting_for_startup {
            unsafe {
                let _ = KillTimer(dialog, 1);
            }
        }
        self.refresh(dialog);
        text(self.message, &message);
        unsafe {
            let _ = SetFocus(GetDlgItem(dialog, (PACK_FIRST + self.selected) as i32));
        }
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1024 * 1024 * 1024 {
        format!("{:.0} МиБ", bytes as f64 / (1024. * 1024.))
    } else {
        format!("{:.2} ГиБ", bytes as f64 / (1024. * 1024. * 1024.))
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
fn text(hwnd: HWND, value: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide(value).as_ptr()));
    }
}

fn pick_file(dialog: HWND) -> Option<PathBuf> {
    let mut file = vec![0; 32768];
    let mut query = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: dialog,
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrFilter: w!("Пакет Lex\0*.lexpack\0\0"),
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    unsafe { GetOpenFileNameW(&mut query) }.as_bool().then(|| {
        let length = file
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(file.len());
        PathBuf::from(std::ffi::OsString::from_wide(&file[..length]))
    })
}

fn archive_path(hwnd: HWND) -> Option<PathBuf> {
    let length = unsafe { GetWindowTextLengthW(hwnd) };
    if length == 0 {
        return None;
    }
    let mut buffer = vec![0; length as usize + 1];
    let len = unsafe { GetWindowTextW(hwnd, &mut buffer) } as usize;
    (len != 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])))
}

fn confirm(dialog: HWND, prompt: &str) -> bool {
    let prompt = wide(prompt);
    (unsafe {
        MessageBoxW(
            dialog,
            PCWSTR(prompt.as_ptr()),
            w!("Менеджер моделей"),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        )
    }) == IDYES
}

fn bounds(window: HWND, [left, top, right, bottom]: [i32; 4]) -> RECT {
    let dpi = unsafe { GetDpiForWindow(window) }.max(96) as i32;
    let px = |dip| dpi * dip / 96;
    RECT {
        left: px(left),
        top: px(top),
        right: px(right),
        bottom: px(bottom),
    }
}

unsafe fn rounded(dc: HDC, rect: RECT, inside: COLORREF, edge: COLORREF, radius: i32) {
    unsafe {
        let fill = CreateSolidBrush(inside);
        let pen = CreatePen(PS_SOLID, 1, edge);
        let old_brush = SelectObject(dc, fill);
        let old_pen = SelectObject(dc, pen);
        let _ = RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        let _ = SelectObject(dc, old_pen);
        let _ = SelectObject(dc, old_brush);
        let _ = DeleteObject(pen);
        let _ = DeleteObject(fill);
    }
}

unsafe fn meter(dc: HDC, rect: RECT, ratio: f32) {
    let span = rect.right - rect.left;
    let filled = (span as f32 * ratio.clamp(0., 1.)).round() as i32;
    let radius = rect.bottom - rect.top;
    unsafe {
        rounded(dc, rect, ui_theme::BORDER, ui_theme::BORDER, radius);
        if filled > 0 {
            rounded(
                dc,
                RECT {
                    right: rect.left + filled,
                    ..rect
                },
                ui_theme::MUTED,
                ui_theme::MUTED,
                radius,
            );
        }
    }
}

unsafe fn draw_button(window: HWND, item: &DRAWITEMSTRUCT, selected: bool, backdrop: HBRUSH) {
    unsafe {
        let dc = item.hDC;
        // RoundRect leaves the corners untouched, including when Windows prints the child.
        FillRect(dc, &item.rcItem, backdrop);
        let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
        let down = item.itemState.0 & ODS_SELECTED.0 != 0;
        let focus = item.itemState.0 & ODS_FOCUS.0 != 0;
        let action = item.CtlID as usize == INSTALL && !disabled;
        let background = if action && down {
            ui_theme::FOCUS
        } else if action {
            ui_theme::TEXT
        } else if selected || down {
            ui_theme::PRESSED
        } else {
            ui_theme::SURFACE
        };
        let edge = if focus && !action {
            ui_theme::FOCUS
        } else if selected {
            ui_theme::MUTED
        } else {
            ui_theme::BORDER
        };
        let corner = bounds(window, [0, 0, 12, 0]).right;
        rounded(dc, item.rcItem, background, edge, corner);
        let mut words = [0u16; 80];
        let count = GetWindowTextW(item.hwndItem, &mut words).max(0) as usize;
        let font = SelectObject(dc, crate::typography::at(window, Role::Button));
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(
            dc,
            if action {
                ui_theme::BG
            } else if disabled {
                ui_theme::MUTED
            } else {
                ui_theme::TEXT
            },
        );
        let mut rect = item.rcItem;
        if action && focus {
            let mut inset = rect;
            let _ = InflateRect(&mut inset, -3, -3);
            rounded(dc, inset, background, ui_theme::PRESSED, corner);
        }
        let _ = DrawTextW(
            dc,
            &mut words[..count],
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = SelectObject(dc, font);
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Panel };
    if !panel.is_null() {
        unsafe {
            match message {
                WM_ERASEBKGND => {
                    let mut area = RECT::default();
                    let _ = GetClientRect(window, &mut area);
                    FillRect(HDC(w.0 as isize), &area, (*panel).brush);
                    return LRESULT(1);
                }
                WM_DPICHANGED if l.0 != 0 => {
                    let new_dpi = (w.0 & 0xffff).max(96) as i32;
                    let px = |dip| dip * new_dpi / 96;
                    let suggested = &*(l.0 as *const RECT);
                    let width = suggested.right - suggested.left;
                    let height = suggested.bottom - suggested.top;
                    let (left, top) =
                        dialog_origin(window, suggested.left, suggested.top, width, height);
                    let _ = SetWindowPos(
                        window,
                        None,
                        left,
                        top,
                        width,
                        height,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    for &(child, [x, y, width, height], role) in &(*panel).controls {
                        let _ = MoveWindow(child, px(x), px(y), px(width), px(height), true);
                        SendMessageW(
                            child,
                            WM_SETFONT,
                            WPARAM(lex_capsule::typography::font(role, new_dpi as u32).0 as usize),
                            LPARAM(1),
                        );
                    }
                    let _ = InvalidateRect(window, None, true);
                    return LRESULT(0);
                }
                WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
                    let dc = HDC(w.0 as isize);
                    let child = HWND(l.0);
                    let id = GetDlgCtrlID(child);
                    let inside_card = matches!(id, 706 | 707 | 718 | 719) || id == ARCHIVE as i32;
                    let _ = SetBkColor(
                        dc,
                        if inside_card {
                            ui_theme::SURFACE
                        } else {
                            ui_theme::BG
                        },
                    );
                    let _ = SetBkMode(dc, TRANSPARENT);
                    SetTextColor(
                        dc,
                        if matches!(id, 706 | 719) {
                            ui_theme::MUTED
                        } else {
                            ui_theme::TEXT
                        },
                    );
                    return LRESULT(if inside_card {
                        (*panel).card_brush.0
                    } else {
                        (*panel).brush.0
                    });
                }
                WM_DRAWITEM if l.0 != 0 => {
                    let item = &*(l.0 as *const DRAWITEMSTRUCT);
                    draw_button(
                        window,
                        item,
                        item.CtlID as usize == PACK_FIRST + (*panel).selected,
                        (*panel).brush,
                    );
                    return LRESULT(1);
                }
                WM_PAINT => {
                    let mut paint = PAINTSTRUCT::default();
                    let dc = BeginPaint(window, &mut paint);
                    if !dc.is_invalid() {
                        let radius = bounds(window, [0, 0, 18, 0]).right;
                        rounded(
                            dc,
                            bounds(window, CARD),
                            ui_theme::SURFACE,
                            ui_theme::BORDER,
                            radius,
                        );
                        rounded(
                            dc,
                            bounds(window, ARCHIVE_BOX),
                            ui_theme::SURFACE,
                            ui_theme::BORDER,
                            radius,
                        );
                        meter(dc, bounds(window, DISK_METER), (*panel).meter.value);
                        if let Some(job) = (*panel).job.as_ref().filter(|job| job.total != 0) {
                            let total = job.transfer.total.load(Ordering::Relaxed);
                            let copied = job.transfer.copied.load(Ordering::Relaxed);
                            let ratio = if total == 0 {
                                0.
                            } else {
                                copied as f64 / total as f64
                            };
                            meter(dc, bounds(window, COPY_METER), ratio as f32);
                        }
                    }
                    let _ = EndPaint(window, &paint);
                    return LRESULT(0);
                }
                WM_TIMER if w.0 == 2 => {
                    let dt = elapsed(Instant::now(), &mut (*panel).meter_tick);
                    (*panel)
                        .meter
                        .advance(dt, crate::popup_motion::reduced_motion());
                    let _ = InvalidateRect(window, Some(&bounds(window, DISK_METER)), false);
                    if !(*panel).meter.running() {
                        let _ = KillTimer(window, 2);
                    }
                    return LRESULT(0);
                }
                WM_TIMER => (*panel).poll(window),
                WM_CLOSE => {
                    if (*panel).job.is_some() {
                        (*panel).command(window, CLOSE);
                    } else {
                        let _ = DestroyWindow(window);
                    }
                    return LRESULT(0);
                }
                WM_COMMAND if w.0 == INSTALL && (*panel).job.is_none() => {
                    let pack = (*panel).pack();
                    let update = (*panel).store.updatable(pack);
                    if !update && (*panel).store.status(pack) != Status::Missing {
                        return LRESULT(0);
                    }
                    if let Some(path) = archive_path((*panel).archive) {
                        (*panel).start(
                            window,
                            pack.bytes(),
                            "Проверяем архив…",
                            move |store, transfer| {
                                let total = store.archive_payload_bytes(pack, &path)?;
                                transfer.total.store(total, Ordering::Relaxed);
                                let progress = |bytes| transfer.progress(bytes);
                                if update {
                                    store.update(pack, &path, &transfer.cancel, progress)?;
                                    Ok("Копия подготовлена. Перезапустите Lex для активации."
                                        .into())
                                } else {
                                    store.install(pack, &path, &transfer.cancel, progress)?;
                                    Ok("Пакет установлен. Перезапустите Lex для активации.".into())
                                }
                            },
                        );
                    } else {
                        text((*panel).message, "Выберите файл пакета .lexpack.");
                        let _ = SetFocus((*panel).archive);
                    }
                    return LRESULT(0);
                }
                WM_COMMAND if w.0 == BROWSE && (*panel).job.is_none() => {
                    if let Some(path) = pick_file(window) {
                        if GetWindowLongPtrW(window, GWLP_USERDATA) == panel as isize {
                            let name: Vec<u16> =
                                path.as_os_str().encode_wide().chain([0]).collect();
                            let _ = SetWindowTextW((*panel).archive, PCWSTR(name.as_ptr()));
                        }
                    }
                    return LRESULT(0);
                }
                WM_COMMAND if w.0 == REMOVE && (*panel).job.is_none() => {
                    let pack = (*panel).pack();
                    if (*panel).store.removable(pack)
                        && (*panel).store.status(pack) != Status::PendingRemoval
                        && confirm(
                            window,
                            &format!("Удалить пакет «{}» из профиля LEX?", pack.name()),
                        )
                        && GetWindowLongPtrW(window, GWLP_USERDATA) == panel as isize
                    {
                        (*panel).start(
                            window,
                            0,
                            "Удаляем пакет…",
                            move |store, _| {
                                Ok(if store.remove(pack)? {
                                    "Пакет удалён."
                                } else {
                                    "Пакет будет удалён при следующем запуске Lex."
                                }
                                .into())
                            },
                        );
                    }
                    return LRESULT(0);
                }
                WM_COMMAND if w.0 == ROLLBACK && (*panel).job.is_none() => {
                    let pack = (*panel).pack();
                    if (*panel).store.can_rollback(pack)
                        && confirm(
                            window,
                            &format!(
                                "Вернуть предыдущую ревизию пакета «{}» после перезапуска LEX?",
                                pack.name()
                            ),
                        )
                        && GetWindowLongPtrW(window, GWLP_USERDATA) == panel as isize
                    {
                        (*panel).start(
                            window,
                            0,
                            "Готовим откат…",
                            move |store, _| {
                                store.rollback(pack)?;
                                Ok(
                                    "Предыдущая копия выбрана. Перезапустите Lex для отката."
                                        .into(),
                                )
                            },
                        );
                    }
                    return LRESULT(0);
                }
                WM_COMMAND if w.0 == CLOSE => {
                    SendMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0));
                    return LRESULT(0);
                }
                WM_COMMAND if w.0 >> 16 == 0 => {
                    (*panel).command(window, w.0 & 0xffff);
                    return LRESULT(0);
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                    let _ = KillTimer(window, 1);
                    let _ = KillTimer(window, 2);
                    drop(Box::from_raw(panel));
                }
                _ => {}
            }
        }
    }
    unsafe { DefWindowProcW(window, message, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn model_manager_stays_in_the_work_area_when_it_fits() {
        let work = RECT {
            left: -1920,
            top: -100,
            right: 0,
            bottom: 940,
        };
        assert_eq!(fit_dialog_origin(-500, 800, 969, 718, work), (-969, 222));
        assert_eq!(
            fit_dialog_origin(-2000, -150, 646, 479, work),
            (-1920, -100)
        );
        assert_eq!(fit_dialog_origin(-1500, 40, 646, 479, work), (-1500, 40));
        assert_eq!(
            fit_dialog_origin(-500, 800, 2000, 1100, work),
            (-1920, -100)
        );
    }

    #[test]
    fn paused_copy_wakes_on_resume_or_cancel() {
        for cancel in [false, true] {
            let transfer: Arc<Transfer> = Arc::default();
            transfer.total.store(256, Ordering::Relaxed);
            assert_eq!(transfer.toggle_pause(), Some(true));
            let worker = transfer.clone();
            let (finished, result) = mpsc::channel();
            std::thread::spawn(move || {
                worker.progress(128);
                finished
                    .send(worker.cancel.load(Ordering::Relaxed))
                    .unwrap();
            });
            assert!(matches!(
                result.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            if cancel {
                transfer.cancel();
            } else {
                assert_eq!(transfer.toggle_pause(), Some(false));
            }
            assert_eq!(result.recv_timeout(Duration::from_secs(1)).unwrap(), cancel);
            assert_eq!(transfer.copied.load(Ordering::Relaxed), 128);
        }
    }
}

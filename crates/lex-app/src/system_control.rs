use crate::{
    custom_commands::key,
    system_intents::{Action, Level, WindowAction},
};
use std::{
    io,
    ptr::null,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Devices::Display::*,
    Foundation::{BOOL, HWND, RECT},
    Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        MONITOR_DEFAULTTOPRIMARY,
    },
    Media::Audio::{
        eMultimedia, eRender, Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator,
        MMDeviceEnumerator,
    },
    System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    },
    UI::WindowsAndMessaging::*,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    handle: HWND,
    pid: u32,
}

impl Window {
    pub fn foreground() -> Option<Self> {
        let handle = unsafe { GetForegroundWindow() };
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(handle, Some(&mut pid));
        }
        let window = Self { handle, pid };
        window.check().then_some(window)
    }

    pub(crate) fn visible_handle(self) -> Option<HWND> {
        self.check().then_some(self.handle)
    }

    pub(crate) fn foreground_handle(self) -> Option<HWND> {
        (self.check() && unsafe { GetForegroundWindow() } == self.handle).then_some(self.handle)
    }

    pub(crate) fn is_live(self) -> bool {
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(self.handle, Some(&mut pid)) };
        thread != 0 && pid == self.pid
    }

    pub(crate) fn is_notepad(self) -> bool {
        lex_windows::process_image(self.pid)
            .and_then(|path| path.file_name().map(std::ffi::OsStr::to_owned))
            .is_some_and(|name| name.eq_ignore_ascii_case("notepad.exe"))
    }

    fn check(self) -> bool {
        unsafe {
            let mut pid = 0;
            let mut class = [0u16; 256];
            let len = GetClassNameW(self.handle, &mut class).max(0) as usize;
            GetWindowThreadProcessId(self.handle, Some(&mut pid)) != 0
                && pid == self.pid
                && pid != std::process::id()
                && IsWindowVisible(self.handle).as_bool()
                && len > 0
                && !matches!(
                    String::from_utf16_lossy(&class[..len]).as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
                )
        }
    }
}

pub(crate) fn perform(
    action: Action,
    active: Option<Window>,
    alias: Option<String>,
    profile: &std::path::Path,
) -> io::Result<String> {
    match action {
        Action::Power(_) => unreachable!("power actions use the countdown"),
        Action::Clipboard(_) => unreachable!("clipboard uses its local service"),
        Action::Explorer(_) => unreachable!("Explorer actions use the cancellable Windows worker"),
        Action::File(action) => crate::file_control::perform(action, profile),
        Action::Volume(level) => audio(Some(level), None),
        Action::Mute(mute) => audio(None, Some(mute)),
        Action::Brightness(level) => brightness(&level, active),
        Action::Window(kind, name) => {
            let window = match name {
                Some(name) => find(&name, alias.as_deref())?,
                None => active.ok_or_else(|| {
                    io::Error::other("Выберите окно приложения или назовите его.")
                })?,
            };
            change_window(kind, window)
        }
    }
}

fn find(name: &str, alias: Option<&str>) -> io::Result<Window> {
    let name = key(name);
    let alias = alias.map(key);
    let mut highest = 0;
    let mut matches = Vec::new();
    for item in lex_windows::windows()? {
        let window = Window {
            handle: HWND(item.hwnd as isize),
            pid: item.pid,
        };
        if !window.check() {
            continue;
        }
        let title = key(&item.title);
        let process = key(&item.process);
        let score = if title == name {
            3
        } else if process == name || alias.as_ref().is_some_and(|alias| *alias == process) {
            2
        } else if format!(" {title} ").contains(&format!(" {name} ")) {
            1
        } else {
            0
        };
        if score > highest {
            highest = score;
            matches.clear();
        }
        if score > 0 && score == highest {
            matches.push((window, item.title));
        }
    }
    match matches.as_slice() {
        [(window, _)] => Ok(*window),
        [] => Err(io::Error::other(format!(
            "Не нашёл открытое окно «{name}»."
        ))),
        _ => Err(io::Error::other(format!(
            "Найдено несколько окон. Уточните заголовок. {}",
            matches
                .iter()
                .take(4)
                .map(|(_, title)| title.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        ))),
    }
}

fn observe(window: Window, predicate: impl Fn(HWND) -> bool) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(650);
    while window.check() {
        if predicate(window.handle) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::other(
        "Windows не подтвердила изменение состояния окна.",
    ))
}

fn change_window(kind: WindowAction, window: Window) -> io::Result<String> {
    if !window.check() {
        return Err(io::Error::other(
            "Выбранное окно уже закрыто или изменилось.",
        ));
    }
    let hwnd = window.handle;
    use WindowAction::*;
    let result = unsafe {
        match kind {
            Close => {
                PostMessageW(hwnd, WM_CLOSE, None, None).map_err(io::Error::other)?;
                "Отправил окну запрос на закрытие."
            }
            Focus => {
                if IsIconic(hwnd).as_bool() {
                    show(window, SW_RESTORE, |hwnd| !IsIconic(hwnd).as_bool())?;
                }
                let _ = SetForegroundWindow(hwnd);
                observe(window, |hwnd| GetForegroundWindow() == hwnd).map_err(|_| {
                    io::Error::other("Windows не переключила фокус. Щёлкните по нужному окну.")
                })?;
                "Переключился на окно."
            }
            Minimize => {
                show(window, SW_MINIMIZE, |hwnd| IsIconic(hwnd).as_bool())?;
                "Окно свёрнуто."
            }
            Maximize => {
                show(window, SW_MAXIMIZE, |hwnd| {
                    IsZoomed(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
                })?;
                "Окно развёрнуто."
            }
            Restore => {
                show(window, SW_RESTORE, |hwnd| {
                    !IsIconic(hwnd).as_bool() && !IsZoomed(hwnd).as_bool()
                })?;
                "Размер окна восстановлен."
            }
            Left | Right => {
                if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
                    show(window, SW_RESTORE, |hwnd| {
                        !IsIconic(hwnd).as_bool() && !IsZoomed(hwnd).as_bool()
                    })?;
                }
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                GetMonitorInfoW(monitor, &mut info)
                    .ok()
                    .map_err(io::Error::other)?;
                let mut bounds = info.rcWork;
                let split = bounds.left + (bounds.right - bounds.left) / 2;
                if kind == Left {
                    bounds.right = split;
                } else {
                    bounds.left = split;
                }
                SetWindowPos(
                    hwnd,
                    None,
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                )
                .map_err(io::Error::other)?;
                observe(window, |hwnd| {
                    let mut rect = RECT::default();
                    GetWindowRect(hwnd, &mut rect).is_ok()
                        && [
                            (rect.left, bounds.left),
                            (rect.top, bounds.top),
                            (rect.right, bounds.right),
                            (rect.bottom, bounds.bottom),
                        ]
                        .into_iter()
                        .all(|(actual, desired)| actual.abs_diff(desired) <= 8)
                })?;
                if kind == Left {
                    "Окно в левой половине экрана."
                } else {
                    "Окно в правой половине экрана."
                }
            }
        }
    };
    Ok(result.into())
}

fn show(
    window: Window,
    command: SHOW_WINDOW_CMD,
    predicate: impl Fn(HWND) -> bool,
) -> io::Result<()> {
    if !predicate(window.handle) {
        unsafe { ShowWindowAsync(window.handle, command) }
            .ok()
            .map_err(io::Error::other)?;
    }
    observe(window, predicate)
}

pub(crate) struct Com;

impl Com {
    pub fn start() -> io::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(io::Error::other)?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn audio(level: Option<Level>, mute: Option<bool>) -> io::Result<String> {
    let _com = Com::start()?;
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(io::Error::other)?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .map_err(|_| io::Error::other("Устройство вывода Windows недоступно."))?;
        let volume: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .map_err(io::Error::other)?;
        if let Some(mute) = mute {
            volume
                .SetMute(BOOL::from(mute), null())
                .map_err(io::Error::other)?;
        }
        if let Some(level @ (Level::Set(_) | Level::Change(_))) = level {
            let current = (volume
                .GetMasterVolumeLevelScalar()
                .map_err(io::Error::other)?
                * 100.)
                .round() as u8;
            let wanted = level.apply(current);
            volume
                .SetMasterVolumeLevelScalar(f32::from(wanted) / 100., null())
                .map_err(io::Error::other)?;
        }
        let current = (volume
            .GetMasterVolumeLevelScalar()
            .map_err(io::Error::other)?
            * 100.)
            .round() as u8;
        let muted = volume.GetMute().map_err(io::Error::other)?.as_bool();
        let state = if muted {
            " Звук выключен."
        } else if mute.is_some() {
            " Звук включён."
        } else {
            ""
        };
        Ok(format!("Громкость {current}%.{state}"))
    }
}

fn brightness(level: &Level, active: Option<Window>) -> io::Result<String> {
    let hwnd = match active {
        Some(window) if window.check() => window.handle,
        Some(_) => {
            return Err(io::Error::other(
                "Исходное окно закрыто. Повторите запрос на нужном экране.",
            ))
        }
        None => HWND::default(),
    };
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
    match ddc(level, monitor) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            crate::display_wmi::apply(monitor, level)
                .map_err(|wmi| io::Error::other(format!("{error} {wmi}")))
        }
        result => result,
    }
}

fn ddc(level: &Level, monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> io::Result<String> {
    use windows::Win32::Foundation::HANDLE;
    struct Physical(Vec<PHYSICAL_MONITOR>);
    impl Drop for Physical {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyPhysicalMonitors(&self.0);
            }
        }
    }
    fn range(handle: HANDLE) -> Option<(u32, u32, u32)> {
        let (mut low, mut current, mut high) = (0, 0, 0);
        let ok = unsafe { GetMonitorBrightness(handle, &mut low, &mut current, &mut high) } != 0;
        (ok && high > low && (low..=high).contains(&current)).then_some((low, current, high))
    }
    let unsupported = || {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "Монитор не предоставил управление яркостью через DDC/CI.",
        )
    };
    unsafe {
        let mut count = 0;
        GetNumberOfPhysicalMonitorsFromHMONITOR(monitor, &mut count).map_err(|_| unsupported())?;
        if count != 1 {
            if count == 0 {
                return Err(unsupported());
            }
            return Err(io::Error::other(
                "Этому экрану соответствует несколько физических мониторов.",
            ));
        }
        let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
        GetPhysicalMonitorsFromHMONITOR(monitor, &mut physical).map_err(|_| unsupported())?;
        let physical = Physical(physical);
        let handle = physical.0[0].hPhysicalMonitor;
        let (low, mut current, high) = range(handle).ok_or_else(unsupported)?;
        let percent = |value| {
            ((u64::from(value - low) * 100 + u64::from(high - low) / 2) / u64::from(high - low))
                as u8
        };
        if !matches!(level, Level::Read) {
            let requested = level.apply(percent(current));
            let native = low + ((u64::from(high - low) * u64::from(requested) + 50) / 100) as u32;
            if native != current {
                if SetMonitorBrightness(handle, native) == 0 {
                    return Err(io::Error::other("Монитор отклонил изменение яркости."));
                }
                let Some((new_low, actual, new_high)) = range(handle) else {
                    return Err(io::Error::other(
                        "Монитор не подтвердил новый уровень яркости.",
                    ));
                };
                if new_low != low || new_high != high || actual == current && actual != native {
                    return Err(io::Error::other(
                        "Монитор не подтвердил новый уровень яркости.",
                    ));
                }
                current = actual;
            }
        }
        Ok(format!("Яркость {}%.", percent(current)))
    }
}

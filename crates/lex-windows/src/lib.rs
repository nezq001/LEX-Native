#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]

use serde::Serialize;
use std::{
    collections::HashMap,
    ffi::{c_void, OsString},
    io,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

type Handle = *mut c_void;
type Hwnd = *mut c_void;

#[link(name = "user32")]
extern "system" {
    fn EnumWindows(callback: extern "system" fn(Hwnd, isize) -> i32, data: isize) -> i32;
    fn IsWindowVisible(window: Hwnd) -> i32;
    fn GetWindowLongW(window: Hwnd, index: i32) -> i32;
    fn GetWindowTextW(window: Hwnd, text: *mut u16, capacity: i32) -> i32;
    fn GetClassNameW(window: Hwnd, text: *mut u16, capacity: i32) -> i32;
    fn GetWindowThreadProcessId(window: Hwnd, pid: *mut u32) -> u32;
    fn PostMessageW(window: Hwnd, message: u32, wparam: usize, lparam: isize) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        text: *mut u16,
        len: *mut u32,
    ) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
}

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x00100000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const GWL_EXSTYLE: i32 = -20;
const WS_EX_TOOLWINDOW: i32 = 0x80;
const WM_CLOSE: u32 = 0x0010;

#[derive(Debug, Serialize)]
pub struct WindowInfo {
    pub hwnd: usize,
    pub pid: u32,
    pub title: String,
    pub process: String,
}

struct Process(Handle);

impl Process {
    fn open(pid: u32) -> Option<Self> {
        Self::open_with(pid, PROCESS_QUERY_LIMITED_INFORMATION)
    }

    fn open_with(pid: u32, access: u32) -> Option<Self> {
        // SAFETY: no pointers are passed. A successful handle is owned by Process.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        (!handle.is_null()).then_some(Self(handle))
    }

    fn image(&self) -> Option<PathBuf> {
        let mut buf = vec![0; 32768];
        let mut len = buf.len() as u32;
        // SAFETY: the handle is open and the buffer has len writable UTF-16 units.
        let ok = unsafe { QueryFullProcessImageNameW(self.0, 0, buf.as_mut_ptr(), &mut len) };
        (ok != 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner of the handle.
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn visible_windows() -> io::Result<Vec<usize>> {
    extern "system" fn collect(window: Hwnd, data: isize) -> i32 {
        // SAFETY: EnumWindows invokes the callback synchronously, with a pointer
        // to the same Vec on the calling thread and no competing access.
        let windows = unsafe { &mut *(data as *mut Vec<usize>) };
        if unsafe { IsWindowVisible(window) } != 0 {
            windows.push(window as usize);
        }
        1
    }

    let mut windows: Vec<usize> = Vec::new();
    let data = &mut windows as *mut Vec<usize> as isize;
    // SAFETY: data is live for the synchronous call.
    if unsafe { EnumWindows(collect, data) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(windows)
}

fn owner(window: Hwnd) -> Option<u32> {
    let mut pid = 0;
    // SAFETY: pid is writable and Windows validates the HWND.
    let thread = unsafe { GetWindowThreadProcessId(window, &mut pid) };
    (thread != 0 && pid != 0).then_some(pid)
}

pub fn windows() -> io::Result<Vec<WindowInfo>> {
    let mut processes = HashMap::<u32, String>::new();
    let mut result = Vec::new();
    for hwnd in visible_windows()? {
        let window = hwnd as Hwnd;
        let mut title = [0; 501];
        let mut class = [0; 256];
        // SAFETY: Windows validates HWND, and both buffers have the stated capacity.
        let (style, title_len, class_len) = unsafe {
            (
                GetWindowLongW(window, GWL_EXSTYLE),
                GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32),
                GetClassNameW(window, class.as_mut_ptr(), class.len() as i32),
            )
        };
        if style & WS_EX_TOOLWINDOW != 0 || title_len <= 0 || class_len <= 0 {
            continue;
        }
        let class = String::from_utf16_lossy(&class[..class_len as usize]);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
            continue;
        }
        let Some(pid) = owner(window) else { continue };
        let process = processes.entry(pid).or_insert_with(|| {
            Process::open(pid)
                .and_then(|process| process.image())
                .and_then(|path| {
                    path.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                })
                .unwrap_or_default()
        });
        let title = String::from_utf16_lossy(&title[..title_len as usize]);
        result.push(WindowInfo {
            hwnd,
            pid,
            title: title.chars().take(250).collect(),
            process: process.clone(),
        });
    }
    Ok(result)
}

pub fn process_image(pid: u32) -> Option<PathBuf> {
    Process::open(pid)?.image()
}

/// Dispatches a registered executable directly, with no shell expansion.
pub fn launch(executable: &Path, args: &[String]) -> io::Result<u32> {
    launch_in(executable, args, None)
}

pub fn launch_in(executable: &Path, args: &[String], directory: Option<&Path>) -> io::Result<u32> {
    Ok(launch_child_in(executable, args, directory)?.id())
}

pub fn launch_child_in(
    executable: &Path,
    args: &[String],
    directory: Option<&Path>,
) -> io::Result<Child> {
    let mut command = Command::new(executable);
    if let Some(parent) = directory.or_else(|| executable.parent()) {
        command.current_dir(parent);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[derive(Debug)]
pub struct CloseRequests {
    pub posted: usize,
    pub rejected: usize,
}

/// Sends WM_CLOSE to visible windows owned by the exact registered executable.
pub fn request_close(executable: &Path) -> io::Result<CloseRequests> {
    request_close_matching(executable, None)
}

/// Requests a close only on the unique window of the process we launched.
pub fn request_close_launched(
    executable: &Path,
    launched: &mut Child,
) -> io::Result<CloseRequests> {
    let pid = launched.id();
    let stale = || {
        io::Error::new(io::ErrorKind::NotFound, "Запущенное приложение уже закрылось или передало окно другому процессу. Назовите окно.")
    };
    if launched.try_wait()?.is_some()
        || process_image(pid)
            .and_then(|path| path.canonicalize().ok())
            .as_deref()
            != Some(executable)
    {
        return Err(stale());
    }
    let mut owned = visible_windows()?
        .into_iter()
        .filter(|handle| owner(*handle as Hwnd) == Some(pid));
    let window = owned.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "У запущенного процесса пока нет видимого окна. Назовите окно.",
        )
    })? as Hwnd;
    if owned.next().is_some() {
        return Err(io::Error::other(
            "У приложения несколько окон. Укажите название окна.",
        ));
    }
    if launched.try_wait()?.is_some() || owner(window) != Some(pid) {
        return Err(stale());
    }
    // The Child keeps the original process handle, preventing a reused PID from
    // becoming the target between inspection and dispatch.
    let posted = unsafe { PostMessageW(window, WM_CLOSE, 0, 0) } != 0;
    Ok(CloseRequests {
        posted: usize::from(posted),
        rejected: usize::from(!posted),
    })
}

/// Closes the matching application's windows and waits on the original process.
pub fn close_and_wait(
    executable: &Path,
    pid: u32,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    let process = Process::open_with(pid, PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE)
        .ok_or_else(io::Error::last_os_error)?;
    if process
        .image()
        .and_then(|path| path.canonicalize().ok())
        .as_deref()
        != Some(executable)
    {
        return Err(io::Error::other("Путь запущенного процесса изменился."));
    }
    let check_cancelled = || {
        if cancelled.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Проверка закрытия отменена.",
            ))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let result = request_close_matching(executable, Some(pid))?;
    if result.posted == 0 {
        // SAFETY: process owns a valid handle with SYNCHRONIZE access.
        if unsafe { WaitForSingleObject(process.0, 0) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        return Err(io::Error::other("Окно не приняло запрос на закрытие."));
    }
    loop {
        check_cancelled()?;
        // SAFETY: process owns a valid handle with SYNCHRONIZE access.
        match unsafe { WaitForSingleObject(process.0, 100) } {
            WAIT_OBJECT_0 => return Ok(()),
            WAIT_TIMEOUT if Instant::now() < deadline => {}
            WAIT_TIMEOUT => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Процесс ещё работает. Проверьте, не ждёт ли игра подтверждения.",
                ))
            }
            _ => return Err(io::Error::last_os_error()),
        }
    }
}

fn request_close_matching(executable: &Path, target_pid: Option<u32>) -> io::Result<CloseRequests> {
    let mut result = CloseRequests {
        posted: 0,
        rejected: 0,
    };
    let mut matching = HashMap::<u32, Option<Process>>::new();
    for hwnd in visible_windows()? {
        let window = hwnd as Hwnd;
        let Some(pid) = owner(window).filter(|pid| *pid != std::process::id()) else {
            continue;
        };
        if target_pid.is_some_and(|target| target != pid) {
            continue;
        }
        let process = matching.entry(pid).or_insert_with(|| {
            let process = Process::open(pid)?;
            let image = process.image()?.canonicalize().ok()?;
            (image == executable).then_some(process)
        });
        // Keep the matching process handle alive and check the HWND owner again.
        if process.is_none() || owner(window) != Some(pid) {
            continue;
        }
        // SAFETY: PostMessageW accepts integer parameters for WM_CLOSE. No
        // application memory is borrowed by Windows or the receiving process.
        if unsafe { PostMessageW(window, WM_CLOSE, 0, 0) } == 0 {
            result.rejected += 1;
        } else {
            result.posted += 1;
        }
    }
    Ok(result)
}

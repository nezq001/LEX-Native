use std::{
    io,
    mem::size_of,
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
};

use windows::Win32::{
    Foundation::{BOOL, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    UI::{
        HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
        WindowsAndMessaging::{
            GetClientRect, GetForegroundWindow, GetSystemMetrics, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsZoomed, SendMessageTimeoutW,
            PW_RENDERFULLCONTENT, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT,
            SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
            TITLEBARINFOEX, WM_GETTITLEBARINFOEX,
        },
    },
};

// Cancelling a future cannot interrupt an OS read already in progress.
// Share the limit between game selection and screen requests.
pub(crate) static GAME_CHECK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    window: HWND,
    pid: u32,
}

#[derive(Clone, Copy)]
pub(crate) enum CaptionButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

impl Target {
    pub(crate) fn live_owner_pid(self) -> Option<u32> {
        let mut current = 0;
        let thread = unsafe { GetWindowThreadProcessId(self.window, Some(&mut current)) };
        (thread != 0 && current == self.pid).then_some(current)
    }

    pub fn foreground() -> Option<Self> {
        unsafe {
            let window = GetForegroundWindow();
            let mut pid = 0;
            let thread = GetWindowThreadProcessId(window, Some(&mut pid));
            (thread != 0 && pid != std::process::id() && !IsIconic(window).as_bool())
                .then_some(Self { window, pid })
        }
    }

    pub fn check(self) -> io::Result<()> {
        if Self::foreground() == Some(self) {
            Ok(())
        } else {
            Err(io::Error::other(
                "Активное окно сменилось. Повторите запрос в нужном окне.",
            ))
        }
    }

    pub(crate) fn checked_handle(self) -> io::Result<HWND> {
        self.check()?;
        Ok(self.window)
    }

    pub(crate) fn process_id(self) -> u32 {
        self.pid
    }

    pub fn is_deadlock(self) -> bool {
        self.deadlock_identity().is_some()
    }

    pub(crate) fn deadlock_identity(self) -> Option<crate::steam::DeadlockIdentity> {
        self.check().ok()?;
        let image = lex_windows::process_image(self.pid)?;
        let identity = crate::steam::deadlock_identity(&image)?;
        self.check().ok()?;
        Some(identity)
    }

    pub(crate) fn window_bounds(self) -> io::Result<RECT> {
        let _dpi = Dpi::per_monitor()?;
        let mut bounds = RECT::default();
        unsafe { GetWindowRect(self.checked_handle()?, &mut bounds) }.map_err(io::Error::other)?;
        Ok(bounds)
    }

    pub(crate) fn caption_button(self, button: CaptionButton) -> io::Result<Option<RECT>> {
        use windows::Win32::UI::Controls::{
            STATE_SYSTEM_INVISIBLE, STATE_SYSTEM_OFFSCREEN, STATE_SYSTEM_UNAVAILABLE,
        };
        let _dpi = Dpi::per_monitor()?;
        let handle = self.checked_handle()?;
        let mut title = TITLEBARINFOEX {
            cbSize: size_of::<TITLEBARINFOEX>() as u32,
            ..Default::default()
        };
        // This system message only reads caption geometry. The window is in another
        // process, so Windows marshals the structure and the timeout bounds the wait.
        let read = unsafe {
            SendMessageTimeoutW(
                handle,
                WM_GETTITLEBARINFOEX,
                WPARAM(0),
                LPARAM((&mut title as *mut TITLEBARINFOEX) as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                250,
                None,
            )
        };
        self.check()?;
        if read.0 == 0 {
            return Ok(None);
        }
        let zoomed = unsafe { IsZoomed(handle).as_bool() };
        let index = match button {
            CaptionButton::Minimize => 2,
            CaptionButton::Maximize if !zoomed => 3,
            CaptionButton::Restore if zoomed => 3,
            CaptionButton::Close => 5,
            _ => return Ok(None),
        };
        let unavailable =
            STATE_SYSTEM_INVISIBLE.0 | STATE_SYSTEM_OFFSCREEN.0 | STATE_SYSTEM_UNAVAILABLE.0;
        let bounds = title.rgrect[index];
        let shown = title.rgstate[index] & unavailable == 0
            && bounds.left < bounds.right
            && bounds.top < bounds.bottom;
        Ok(shown.then_some(bounds))
    }

    pub(crate) fn capture_client(self) -> io::Result<Frame> {
        let _dpi = Dpi::per_monitor()?;
        let handle = self.checked_handle()?;
        let mut client = RECT::default();
        unsafe { GetClientRect(handle, &mut client) }.map_err(io::Error::other)?;
        let size = (client.right, client.bottom);
        if size.0 < 32 || size.1 < 32 || i64::from(size.0) * i64::from(size.1) > 8_300_000 {
            return Err(io::Error::other(
                "Область окна недоступна для безопасного чтения.",
            ));
        }
        let _capture = ClientCapture::begin()?;
        let print = |flags| {
            capture_pixels(size, |_, buffer| {
                self.check()?;
                unsafe { PrintWindow(handle, buffer, flags) }
                    .ok()
                    .map_err(|_| io::Error::other("Окно не предоставило изображение для OCR."))
            })
        };
        // Some compositor-backed windows return a uniform frame for the legacy
        // request. Retry the same HWND and client area, never the desktop.
        const PW_CLIENTONLY: u32 = 1;
        let frame = match print(PW_CLIENTONLY) {
            Ok(frame) if frame.has_detail() => frame,
            _ => print(PW_CLIENTONLY | PW_RENDERFULLCONTENT)?,
        };
        self.check()?;
        Ok(frame)
    }

    pub(crate) fn capture_game(self) -> io::Result<Frame> {
        // Desktop crops can include content from overlapping windows.
        let frame = self.capture_client()?;
        if frame.has_detail() {
            Ok(frame)
        } else {
            Err(io::Error::other(
                "Игра не предоставила кадр. Попробуйте оконный режим.",
            ))
        }
    }

    pub fn capture(self) -> io::Result<Frame> {
        let _dpi = Dpi::per_monitor()?;
        self.check()?;
        let mut client = RECT::default();
        let mut start = POINT::default();
        let mut end;
        unsafe {
            GetClientRect(self.window, &mut client).map_err(io::Error::other)?;
            end = POINT {
                x: client.right,
                y: client.bottom,
            };
            ClientToScreen(self.window, &mut start)
                .ok()
                .map_err(io::Error::other)?;
            ClientToScreen(self.window, &mut end)
                .ok()
                .map_err(io::Error::other)?;
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            start.x = start.x.max(x);
            start.y = start.y.max(y);
            end.x = end.x.min(x + GetSystemMetrics(SM_CXVIRTUALSCREEN));
            end.y = end.y.min(y + GetSystemMetrics(SM_CYVIRTUALSCREEN));
        }
        let (width, height) = (end.x - start.x, end.y - start.y);
        if width < 32 || height < 32 {
            return Err(io::Error::other("У активного окна нет видимой области."));
        }
        let scale = 1.0f64
            .min(1600.0 / f64::from(width))
            .min(1000.0 / f64::from(height));
        let size = (
            (f64::from(width) * scale).round() as i32,
            (f64::from(height) * scale).round() as i32,
        );
        let frame = capture(start, (width, height), size)?;
        self.check()?;
        Ok(frame)
    }
}

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(window: HWND, buffer: HDC, flags: u32) -> BOOL;
}

static CLIENT_CAPTURE_BUSY: AtomicBool = AtomicBool::new(false);

struct ClientCapture;
impl ClientCapture {
    fn begin() -> io::Result<Self> {
        CLIENT_CAPTURE_BUSY
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map(|_| Self)
            .map_err(|_| io::Error::other("Предыдущее чтение окна ещё завершается."))
    }
}
impl Drop for ClientCapture {
    fn drop(&mut self) {
        CLIENT_CAPTURE_BUSY.store(false, Ordering::Release);
    }
}

pub(crate) struct Dpi(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
impl Dpi {
    pub(crate) fn per_monitor() -> io::Result<Self> {
        let old =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if old.is_invalid() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(old))
        }
    }
}
impl Drop for Dpi {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct ScreenDc(HDC);
impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(HWND::default(), self.0);
        }
    }
}

struct MemoryDc(HDC);
impl Drop for MemoryDc {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct Bitmap {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
}
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
        }
    }
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

impl Frame {
    fn has_detail(&self) -> bool {
        self.rgb.get(..3).is_some_and(|first| {
            self.rgb
                .chunks_exact(3)
                .step_by(257)
                .any(|pixel| pixel != first)
        })
    }
}

fn capture(start: POINT, source: (i32, i32), size: (i32, i32)) -> io::Result<Frame> {
    capture_pixels(size, |screen, memory| {
        unsafe {
            SetStretchBltMode(memory, HALFTONE);
            StretchBlt(
                memory, 0, 0, size.0, size.1, screen, start.x, start.y, source.0, source.1, SRCCOPY,
            )
        }
        .ok()
        .map_err(io::Error::other)
    })
}

fn capture_pixels(
    size: (i32, i32),
    paint: impl FnOnce(HDC, HDC) -> io::Result<()>,
) -> io::Result<Frame> {
    let (width, height) = size;
    unsafe {
        let screen = GetDC(HWND::default());
        if screen.0 == 0 {
            return Err(io::Error::last_os_error());
        }
        let screen = ScreenDc(screen);
        let memory = CreateCompatibleDC(screen.0);
        if memory.0 == 0 {
            return Err(io::Error::last_os_error());
        }
        let memory = MemoryDc(memory);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bytes = null_mut();
        let bitmap = CreateDIBSection(
            memory.0,
            &info,
            DIB_RGB_COLORS,
            &mut bytes,
            HANDLE::default(),
            0,
        )
        .map_err(io::Error::other)?;
        let old = SelectObject(memory.0, bitmap);
        if old.0 == 0 || old.0 == -1 || bytes.is_null() {
            let _ = DeleteObject(bitmap);
            return Err(io::Error::other("Не удалось подготовить буфер кадра."));
        }
        let _bitmap = Bitmap {
            dc: memory.0,
            bitmap,
            old,
        };
        paint(screen.0, memory.0)?;
        GdiFlush().ok().map_err(io::Error::other)?;
        let pixels =
            std::slice::from_raw_parts(bytes.cast::<u8>(), width as usize * height as usize * 4);
        let rgb: Vec<_> = pixels
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect();
        let (min, max) = rgb
            .chunks_exact(3)
            .step_by(121)
            .map(|p| (u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2])) / 3)
            .fold((255, 0), |(lo, hi), x| (lo.min(x), hi.max(x)));
        if max.saturating_sub(min) < 9 {
            return Err(io::Error::other(
                "Кадр пустой. Откройте окно или включите оконный режим без рамки.",
            ));
        }
        Ok(Frame {
            width: width as u32,
            height: height as u32,
            rgb,
        })
    }
}

#[cfg(test)]
pub(crate) fn capture_qa_client(window: HWND) -> Frame {
    let mut r = RECT::default();
    unsafe { GetClientRect(window, &mut r) }.unwrap();
    capture_pixels((r.right, r.bottom), |_, memory| unsafe {
        PrintWindow(window, memory, 1)
            .ok()
            .map_err(io::Error::other)
    })
    .unwrap()
}

#[cfg(test)]
pub(crate) fn capture_qa_strip(x: i32, y: i32, width: i32, height: i32) -> Frame {
    capture_pixels((width, height), |screen, memory| unsafe {
        BitBlt(memory, 0, 0, width, height, screen, x, y, SRCCOPY).map_err(io::Error::other)
    })
    .unwrap()
}

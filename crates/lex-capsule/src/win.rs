use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::c_void,
    mem::size_of,
    ptr::{null_mut, NonNull},
    sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
};

use serde::Serialize;
use slint::platform::software_renderer::PremultipliedRgbaColor;
use windows::{
    core::{w, Error, Result},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::*,
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetKeyState, RegisterHotKey, SetFocus, UnregisterHotKey,
                MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_DOWN, VK_ESCAPE, VK_F10, VK_LBUTTON,
                VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
};

static WHEEL: AtomicI32 = AtomicI32::new(0);
const NO_POINT: u32 = u32::MAX;
static PRESS: AtomicU32 = AtomicU32::new(NO_POINT);
static CLICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
static DISPLAY_CHANGED: AtomicBool = AtomicBool::new(false);
const CONTROLS_HOTKEY: i32 = 1;

#[derive(Clone, Copy)]
pub(crate) enum ControlKey {
    Toggle,
    Previous,
    Next,
    Activate,
    Exit,
}

thread_local! {
    static CONTROL_KEYS: RefCell<VecDeque<ControlKey>> = const { RefCell::new(VecDeque::new()) };
}

#[derive(Clone, Copy, Serialize)]
pub struct Monitor {
    #[serde(skip)]
    handle: isize,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub primary: bool,
}

pub fn enable_per_monitor_dpi() -> Result<()> {
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.is_invalid() {
        return Err(Error::from_win32());
    }
    Ok(())
}

pub fn monitors() -> Result<Vec<Monitor>> {
    unsafe extern "system" fn collect(
        handle: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(handle, &mut info).as_bool() } {
            let rect = info.rcMonitor;
            // EnumDisplayMonitors invokes the callback synchronously with our live vector.
            let monitors = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
            monitors.push(Monitor {
                handle: handle.0,
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
                primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        TRUE
    }

    let mut monitors = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut Vec<Monitor> as isize),
        )
        .ok()?;
    }
    monitors.sort_by_key(|monitor: &Monitor| (!monitor.primary, monitor.left, monitor.top));
    Ok(monitors)
}

impl Monitor {
    pub fn effective_dpi(self) -> Result<u32> {
        let (mut x, mut y) = (0, 0);
        unsafe { GetDpiForMonitor(HMONITOR(self.handle), MDT_EFFECTIVE_DPI, &mut x, &mut y)? };
        Ok(x)
    }

    pub fn same_display(self, other: Self) -> bool {
        self.handle == other.handle
            && (self.left, self.top, self.right, self.bottom)
                == (other.left, other.top, other.right, other.bottom)
    }

    pub fn device_name(self) -> Option<String> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: cbSize describes the full structure, whose first member is MONITORINFO.
        if !unsafe { GetMonitorInfoW(HMONITOR(self.handle), &mut info.monitorInfo) }.as_bool() {
            return None;
        }
        let end = info.szDevice.iter().position(|&unit| unit == 0)?;
        String::from_utf16(&info.szDevice[..end]).ok()
    }

    pub fn foreground(self) -> Self {
        unsafe {
            let Some(window) = foreground_app() else {
                return self;
            };
            let handle = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
            monitor_info(handle).unwrap_or(self)
        }
    }

    pub fn current(self) -> Result<Option<Self>> {
        let active = monitors()?;
        Ok(active
            .iter()
            .copied()
            .find(|m| m.handle == self.handle)
            .or_else(|| active.first().copied()))
    }
}

fn monitor_info(handle: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool() {
        return None;
    }
    let rect = info.rcMonitor;
    Some(Monitor {
        handle: handle.0,
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
        primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

unsafe fn foreground_app() -> Option<HWND> {
    unsafe {
        let window = GetForegroundWindow();
        let mut pid = 0;
        if window.0 == 0
            || window == GetShellWindow()
            || !IsWindowVisible(window).as_bool()
            || IsIconic(window).as_bool()
            || GetWindowThreadProcessId(window, Some(&mut pid)) == 0
            || pid == std::process::id()
        {
            return None;
        }
        let mut class = [0u16; 128];
        let len = GetClassNameW(window, &mut class).max(0) as usize;
        (!matches!(
            String::from_utf16_lossy(&class[..len]).as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ))
        .then_some(window)
    }
}

fn covers(bounds: RECT, monitor: Monitor) -> bool {
    bounds.right > bounds.left
        && bounds.bottom > bounds.top
        && bounds.left <= monitor.left + 2
        && bounds.top <= monitor.top + 2
        && bounds.right >= monitor.right - 2
        && bounds.bottom >= monitor.bottom - 2
}

pub struct Overlay(HWND);

impl Overlay {
    pub fn new(monitor: Monitor) -> Result<Self> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = w!("LexNativeSlintCapsule");
            let atom = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            if atom == 0 {
                return Err(Error::from_win32());
            }
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class,
                w!("LEX Native Capsule"),
                WS_POPUP,
                (monitor.left + monitor.right) / 2,
                monitor.top,
                1,
                1,
                HWND::default(),
                HMENU::default(),
                instance,
                None,
            );
            if hwnd.0 == 0 {
                return Err(Error::from_win32());
            }
            Ok(Self(hwnd))
        }
    }

    pub fn hwnd(&self) -> isize {
        self.0 .0
    }

    pub fn register_controls_shortcut(&self) {
        unsafe {
            let _ = RegisterHotKey(
                self.0,
                CONTROLS_HOTKEY,
                MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                u32::from(VK_F10.0),
            );
        }
    }

    pub fn take_control_key(&self) -> Option<ControlKey> {
        CONTROL_KEYS.with(|keys| keys.borrow_mut().pop_front())
    }

    pub fn begin_keyboard(&self) -> Option<HWND> {
        unsafe {
            let previous = GetForegroundWindow();
            if previous.0 == 0 || previous == self.0 {
                return None;
            }
            let _ = SetForegroundWindow(self.0);
            if !self.keyboard_foreground() {
                return None;
            }
            let _ = SetFocus(self.0);
            Some(previous)
        }
    }

    pub fn keyboard_foreground(&self) -> bool {
        unsafe { GetForegroundWindow() == self.0 }
    }

    pub fn end_keyboard(&self, previous: HWND) {
        unsafe {
            if self.keyboard_foreground() {
                if IsWindow(previous).as_bool() && SetForegroundWindow(previous).as_bool() {
                    return;
                }
                // The previous window may have closed while the capsule was focused.
                // Let Windows choose another window without sending it the action.
                let _ = ShowWindow(self.0, SW_HIDE);
                self.show();
            }
        }
    }

    pub fn is_foreground(window: HWND) -> bool {
        unsafe { GetForegroundWindow() == window }
    }

    pub fn cursor(&self) -> POINT {
        let mut cursor = POINT::default();
        let _ = unsafe { GetCursorPos(&mut cursor) };
        cursor
    }

    pub fn take_wheel(&self) -> i32 {
        WHEEL.swap(0, Ordering::Relaxed)
    }

    pub fn take_click(&self) -> Option<(POINT, POINT)> {
        let click = CLICK.swap(u64::MAX, Ordering::Relaxed);
        (click != u64::MAX).then(|| (mouse_point((click >> 32) as u32), mouse_point(click as u32)))
    }

    pub fn clear_pointer(&self) {
        PRESS.store(NO_POINT, Ordering::Relaxed);
        CLICK.store(u64::MAX, Ordering::Relaxed);
        WHEEL.store(0, Ordering::Relaxed);
    }

    pub fn pressed_at(&self) -> Option<POINT> {
        if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0 {
            PRESS.store(NO_POINT, Ordering::Relaxed);
        }
        let point = PRESS.load(Ordering::Relaxed);
        (point != NO_POINT).then(|| mouse_point(point))
    }

    pub fn reduced_motion() -> bool {
        let mut animated = BOOL(1);
        unsafe {
            let _ = SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut animated as *mut BOOL).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
        !animated.as_bool()
    }

    pub fn fullscreen(&self, monitor: Monitor) -> bool {
        unsafe {
            let Some(window) = foreground_app() else {
                return false;
            };
            if MonitorFromWindow(window, MONITOR_DEFAULTTONULL).0 != monitor.handle {
                return false;
            }
            let mut client = RECT::default();
            if GetClientRect(window, &mut client).is_ok() {
                let mut a = POINT {
                    x: client.left,
                    y: client.top,
                };
                let mut b = POINT {
                    x: client.right,
                    y: client.bottom,
                };
                if ClientToScreen(window, &mut a).as_bool()
                    && ClientToScreen(window, &mut b).as_bool()
                    && covers(
                        RECT {
                            left: a.x,
                            top: a.y,
                            right: b.x,
                            bottom: b.y,
                        },
                        monitor,
                    )
                {
                    return true;
                }
            }
            let mut frame = RECT::default();
            let captioned = GetWindowLongW(window, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
            !captioned && GetWindowRect(window, &mut frame).is_ok() && covers(frame, monitor)
        }
    }

    pub fn hit_transparent(&self, transparent: bool) {
        unsafe {
            let style = GetWindowLongW(self.0, GWL_EXSTYLE);
            let flag = WS_EX_TRANSPARENT.0 as i32;
            let next = if transparent {
                style | flag
            } else {
                style & !flag
            };
            if next != style {
                SetWindowLongW(self.0, GWL_EXSTYLE, next);
            }
        }
    }

    pub fn dpi(&self) -> u32 {
        unsafe { GetDpiForWindow(self.0) }
    }

    pub fn position_on(&self, monitor: Monitor) -> Result<()> {
        unsafe {
            SetWindowPos(
                self.0,
                HWND_TOPMOST,
                (monitor.left + monitor.right) / 2,
                monitor.top,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE,
            )
        }
    }

    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.0, SW_SHOWNOACTIVATE);
        }
    }

    pub fn display_changed() -> bool {
        DISPLAY_CHANGED.swap(false, Ordering::Relaxed)
    }

    pub fn dispatch_messages() -> bool {
        let mut message = MSG::default();
        unsafe {
            while PeekMessageW(&mut message, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    return false;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        true
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.0).as_bool() {
                let _ = UnregisterHotKey(self.0, CONTROLS_HOTKEY);
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

fn mouse_point(raw: u32) -> POINT {
    POINT {
        x: (raw & 0xffff) as i16 as i32,
        y: (raw >> 16) as i16 as i32,
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY if w.0 == CONTROLS_HOTKEY as usize => {
            CONTROL_KEYS.with(|keys| keys.borrow_mut().push_back(ControlKey::Toggle));
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = match w.0 as u16 {
                key if key == VK_TAB.0 => {
                    Some(if unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0 {
                        ControlKey::Previous
                    } else {
                        ControlKey::Next
                    })
                }
                key if key == VK_LEFT.0 || key == VK_UP.0 => Some(ControlKey::Previous),
                key if key == VK_RIGHT.0 || key == VK_DOWN.0 => Some(ControlKey::Next),
                key if key == VK_ESCAPE.0 => Some(ControlKey::Exit),
                key if key == VK_RETURN.0 || key == VK_SPACE.0 => Some(ControlKey::Activate),
                _ => None,
            };
            if let Some(key) = key {
                if !matches!(key, ControlKey::Activate) || l.0 & (1 << 30) == 0 {
                    CONTROL_KEYS.with(|keys| keys.borrow_mut().push_back(key));
                }
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, w, l) }
            }
        }
        WM_MOUSEWHEEL => {
            WHEEL.fetch_add(((w.0 >> 16) as i16) as i32, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            PRESS.store(l.0 as u32, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let start = PRESS.swap(NO_POINT, Ordering::Relaxed);
            if start != NO_POINT {
                CLICK.store(
                    (u64::from(start) << 32) | u64::from(l.0 as u32),
                    Ordering::Relaxed,
                );
            }
            LRESULT(0)
        }
        WM_CANCELMODE | WM_CAPTURECHANGED => {
            PRESS.store(NO_POINT, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            DISPLAY_CHANGED.store(true, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

pub struct Label<'a> {
    pub text: &'a str,
    pub width: f32,
    pub top: f32,
    pub height: f32,
    pub opacity: f32,
    pub centered: bool,
    pub offset: f32,
}

pub struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    original: HGDIOBJ,
    pixels: NonNull<u8>,
    width: u32,
    height: u32,
}

impl Surface {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            if dc.0 == 0 {
                return Err(Error::from_win32());
            }
            let mut pixels: *mut c_void = null_mut();
            let bitmap = match CreateDIBSection(
                dc,
                &info,
                DIB_RGB_COLORS,
                &mut pixels,
                HANDLE::default(),
                0,
            ) {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    let _ = DeleteDC(dc);
                    return Err(error);
                }
            };
            let original = SelectObject(dc, bitmap);
            let Some(pixels) = NonNull::new(pixels.cast()) else {
                let _ = SelectObject(dc, original);
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
                return Err(Error::from_win32());
            };
            if original.0 == 0 || original.0 == -1 {
                let error = Error::from_win32();
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
                return Err(error);
            }
            Ok(Self {
                dc,
                bitmap,
                original,
                pixels,
                width,
                height,
            })
        }
    }

    pub fn submit(
        &mut self,
        overlay: &Overlay,
        origin: POINT,
        rgba: &[PremultipliedRgbaColor],
        labels: &[Label],
        scale: f32,
    ) -> Result<()> {
        let length = (self.width * self.height) as usize;
        assert_eq!(rgba.len(), length);
        // The DIB owns exactly width * height BGRA pixels and is exclusively borrowed.
        let bgra = unsafe { std::slice::from_raw_parts_mut(self.pixels.as_ptr(), length * 4) };
        for (out, pixel) in bgra.chunks_exact_mut(4).zip(rgba) {
            out.copy_from_slice(&[pixel.blue, pixel.green, pixel.red, pixel.alpha]);
        }
        if labels
            .iter()
            .any(|l| !l.text.is_empty() && l.opacity > 0.01)
        {
            self.draw_labels(labels, scale);
            let bgra = unsafe { std::slice::from_raw_parts_mut(self.pixels.as_ptr(), length * 4) };
            for (out, pixel) in bgra.chunks_exact_mut(4).zip(rgba) {
                if pixel.alpha == 255 {
                    out[3] = pixel.alpha;
                } else {
                    out.copy_from_slice(&[pixel.blue, pixel.green, pixel.red, pixel.alpha]);
                }
            }
        }
        let size = SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                overlay.0,
                HDC::default(),
                Some(&origin),
                Some(&size),
                self.dc,
                Some(&POINT::default()),
                COLORREF::default(),
                Some(&blend),
                ULW_ALPHA,
            )
        }
    }
}

impl Surface {
    fn draw_labels(&self, labels: &[Label], scale: f32) {
        unsafe {
            let font = crate::typography::font(
                crate::typography::Role::Caption,
                (96. * scale).round() as u32,
            );
            if font.0 == 0 {
                return;
            }
            let old_font = SelectObject(self.dc, font);
            let _ = SetBkMode(self.dc, TRANSPARENT);
            for label in labels
                .iter()
                .filter(|l| !l.text.is_empty() && l.opacity > 0.01)
            {
                let width = (label.width * scale).round() as i32;
                let left = (self.width as i32 - width) / 2 + (label.offset * scale).round() as i32;
                let top = (label.top * scale).round() as i32;
                let mut rect = RECT {
                    left,
                    top,
                    right: left + width,
                    bottom: top + (label.height * scale).round() as i32,
                };
                let tint = (9. + 229. * label.opacity.clamp(0., 1.)).round() as u32;
                let _ = SetTextColor(self.dc, COLORREF(tint * 0x010101));
                let alignment = if label.centered { DT_CENTER } else { DT_LEFT };
                let mut text: Vec<_> = label.text.encode_utf16().collect();
                let _ = DrawTextW(
                    self.dc,
                    &mut text,
                    &mut rect,
                    alignment | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
            let _ = GdiFlush();
            let _ = SelectObject(self.dc, old_font);
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.original);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

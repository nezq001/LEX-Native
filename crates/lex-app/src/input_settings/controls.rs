use super::TBM_GETPOS;
use crate::{popup_motion, ui_theme};
use lex_capsule::motion::{elapsed, Spring};
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::{
            GetComboBoxInfo, SetWindowTheme, BST_CHECKED, COMBOBOXINFO, DRAWITEMSTRUCT,
            EM_SETMARGINS, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, TBM_GETTHUMBRECT, TBM_SETPOS,
        },
        Input::KeyboardAndMouse::GetFocus,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

const FRAME: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Switch,
    Checkbox,
    Slider,
}

struct Control {
    kind: Kind,
    target: f32,
    position: Spring,
    accent: Spring,
    scale: Spring,
    previous: Instant,
}

pub(super) fn custom_colors() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some((&mut contrast as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
        && contrast.dwFlags.0 & HCF_HIGHCONTRASTON.0 == 0
}

pub(super) unsafe fn install(window: HWND, kind: Kind) {
    if window.0 == 0 || !custom_colors() {
        return;
    }
    let target = unsafe { target(window, kind) };
    let position = match kind {
        Kind::Switch => Spring::new(target, 320., 18.),
        Kind::Checkbox => Spring::new(target, 300., 24.),
        Kind::Slider => Spring::new(target, 900., 50.),
    };
    let accent = match kind {
        Kind::Switch => Spring::new(0., 300., 20.),
        Kind::Checkbox => Spring::new(target, 160., 20.),
        Kind::Slider => Spring::new(0., 420., 22.),
    };
    let state = Box::into_raw(Box::new(Control {
        kind,
        target,
        position,
        accent,
        scale: Spring::new(1., 520., 13.),
        previous: Instant::now(),
    }));
    if !unsafe { SetWindowSubclass(window, Some(control_proc), FRAME, state as usize) }.as_bool() {
        drop(unsafe { Box::from_raw(state) });
    }
}

unsafe fn target(window: HWND, kind: Kind) -> f32 {
    if kind == Kind::Slider {
        unsafe { SendMessageW(window, TBM_GETPOS, WPARAM(0), LPARAM(0)) }.0 as f32
    } else {
        (unsafe { SendMessageW(window, BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0
            == BST_CHECKED.0 as isize) as u8 as f32
    }
}

unsafe extern "system" fn control_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    reference: usize,
) -> LRESULT {
    let state = reference as *mut Control;
    match message {
        WM_NCDESTROY => unsafe {
            let _ = KillTimer(window, FRAME);
            let _ = RemoveWindowSubclass(window, Some(control_proc), FRAME);
            drop(Box::from_raw(state));
            DefSubclassProc(window, message, wparam, lparam)
        },
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(window, &mut paint);
            if dc.0 != 0 {
                (*state).paint(window, dc);
            }
            let _ = EndPaint(window, &paint);
            LRESULT(0)
        },
        WM_PRINTCLIENT => unsafe {
            (*state).paint(window, HDC(wparam.0 as isize));
            LRESULT(0)
        },
        WM_TIMER if wparam.0 == FRAME => unsafe {
            (*state).frame(window);
            LRESULT(0)
        },
        _ => {
            let result = unsafe { DefSubclassProc(window, message, wparam, lparam) };
            if matches!(
                message,
                BM_SETCHECK
                    | BM_CLICK
                    | TBM_SETPOS
                    | WM_KEYUP
                    | WM_KEYDOWN
                    | WM_LBUTTONDOWN
                    | WM_LBUTTONUP
                    | WM_MOUSEMOVE
                    | WM_MOUSEWHEEL
                    | WM_CAPTURECHANGED
                    | WM_SETFOCUS
                    | WM_KILLFOCUS
                    | WM_ENABLE
                    | WM_UPDATEUISTATE
            ) {
                let kind = unsafe { (*state).kind };
                if message == WM_MOUSEMOVE && kind != Kind::Slider {
                    return result;
                }
                let value = unsafe { target(window, kind) };
                let dragging = kind == Kind::Slider
                    && unsafe {
                        windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == window
                    };
                unsafe { (*state).update(window, value, dragging) };
            }
            result
        }
    }
}

impl Control {
    fn running(&self) -> bool {
        self.position.running() || self.accent.running() || self.scale.running()
    }

    unsafe fn update(&mut self, window: HWND, value: f32, dragging: bool) {
        let was_running = self.running();
        if value != self.target {
            self.target = value;
            self.position.aim(value);
            match self.kind {
                Kind::Switch => self.accent.kick(60.),
                Kind::Checkbox => {
                    self.accent.aim(value);
                    self.scale.value = if value == 1. { 0.7 } else { 0.85 };
                    self.scale.kick(5.);
                }
                Kind::Slider => {}
            }
        }
        if self.kind == Kind::Slider {
            self.position.tune(
                if dragging { 900. } else { 420. },
                if dragging { 50. } else { 34. },
            );
            self.accent.aim(if dragging { 1. } else { 0. });
        }
        if self.running() {
            if !was_running {
                self.previous = Instant::now();
            }
            if popup_motion::reduced_motion()
                || (!was_running && unsafe { SetTimer(window, FRAME, 16, None) } == 0)
            {
                self.position.advance(0., true);
                self.accent.advance(0., true);
                self.scale.advance(0., true);
            }
        }
        let _ = unsafe { InvalidateRect(window, None, false) };
    }

    unsafe fn frame(&mut self, window: HWND) {
        let dt = elapsed(Instant::now(), &mut self.previous);
        let reduced =
            popup_motion::reduced_motion() || !unsafe { IsWindowVisible(window) }.as_bool();
        self.position.advance(dt, reduced);
        self.accent.advance(dt, reduced);
        self.scale.advance(dt, reduced);
        let _ = unsafe { InvalidateRect(window, None, false) };
        if !self.running() {
            let _ = unsafe { KillTimer(window, FRAME) };
        }
    }

    unsafe fn paint(&self, window: HWND, dc: HDC) {
        let mut r = RECT::default();
        let _ = unsafe { GetClientRect(window, &mut r) };
        // Scale from the control itself so artwork and native hit regions use the same DPI.
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |n: i32| (n * dpi + 48) / 96;
        let mid = r.bottom / 2;
        let saved = unsafe { SaveDC(dc) };
        if saved == 0 {
            return;
        }
        let developer = unsafe { GetDlgCtrlID(window) } == super::DEVELOPER_TAB as i32;
        let speech_card = self.kind == Kind::Switch && r.bottom >= px(64);
        unsafe {
            let _ = SelectObject(dc, GetStockObject(DC_PEN));
            let _ = SelectObject(dc, GetStockObject(DC_BRUSH));
            let _ = SetDCBrushColor(dc, ui_theme::BG);
            let _ = FillRect(dc, &r, HBRUSH(GetStockObject(DC_BRUSH).0));
        }
        if speech_card {
            let parent = unsafe { GetParent(window) };
            super::paint_label_background(parent, window, dc, || {
                super::paint_settings(parent, dc, if developer { 8 } else { 0 })
            });
            ui_theme::lit_card_surface(dc, r, px(32), true, 8.);
            let icon = RECT {
                left: px(12),
                right: px(34),
                top: mid - px(11),
                bottom: mid + px(11),
            };
            ui_theme::lit_card_surface(
                dc,
                RECT {
                    left: icon.left - px(5),
                    right: icon.right + px(5),
                    top: icon.top - px(5),
                    bottom: icon.bottom + px(5),
                },
                px(32),
                true,
                12.,
            );
            crate::workspace::draw_sidebar_icon(
                dc,
                if developer { ICON_CODE } else { ICON_VOICE },
                icon,
                dpi,
                ui_theme::TEXT,
            );
        }
        let focused = unsafe { GetFocus() } == window
            && unsafe { SendMessageW(window, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)) }.0
                & UISF_HIDEFOCUS as isize
                == 0;
        let stroke = if focused {
            ui_theme::FOCUS
        } else {
            ui_theme::MUTED
        };
        let p = self.position.value.clamp(0., 1.);
        let fill = mix(ui_theme::HOVER, ui_theme::TEXT, p);

        match self.kind {
            Kind::Switch => {
                let left = if speech_card { r.right - px(43) } else { px(3) };
                let fill = mix(ui_theme::HOVER, COLORREF(0x32_b9_41), p);
                let stroke = if focused { ui_theme::FOCUS } else { fill };
                unsafe {
                    rounded(
                        dc,
                        [left, mid - px(8), left + px(31), mid + px(8)],
                        px(16),
                        fill,
                        stroke,
                    )
                };
                let grow = (self.accent.value.clamp(0., 1.) * px(5) as f32).round() as i32;
                let offset = (self.position.value * px(15) as f32).round() as i32;
                let x = (left + px(3) + offset - if self.target > 0.5 { grow } else { 0 })
                    .max(left + px(2));
                let right = (x + px(10) + grow).min(left + px(29));
                let knob = mix(ui_theme::MUTED, ui_theme::TEXT, p);
                unsafe { rounded(dc, [x, mid - px(5), right, mid + px(5)], px(10), knob, knob) };
            }
            Kind::Checkbox => {
                let w = ((px(9) as f32) * self.scale.value).round() as i32;
                let cx = px(16);
                unsafe { rounded(dc, [cx - w, mid - w, cx + w, mid + w], px(5), fill, stroke) };
                let progress = self.accent.value.clamp(0., 1.);
                if progress > 0. {
                    let points = [
                        (cx - px(4), mid),
                        (cx - px(1), mid + px(3)),
                        (cx + px(5), mid - px(4)),
                    ];
                    unsafe { draw_check(dc, points, progress) };
                }
            }
            Kind::Slider => {
                let mut thumb = RECT::default();
                let _ = unsafe {
                    SendMessageW(
                        window,
                        TBM_GETTHUMBRECT,
                        WPARAM(0),
                        LPARAM((&mut thumb as *mut RECT) as isize),
                    )
                };
                let half = (thumb.right - thumb.left) / 2;
                let a = px(4) + half;
                let b = (r.right - a).max(a);
                let pos = a
                    + (((b - a) as f32) * self.position.value / 60.)
                        .clamp(0., (b - a) as f32)
                        .round() as i32;
                let rise = (self.accent.value.clamp(0., 1.) * px(4) as f32).round() as i32;
                let knob = mid - rise;
                unsafe {
                    rounded(
                        dc,
                        [a, mid - px(2), b, mid + px(2)],
                        px(4),
                        ui_theme::HOVER,
                        ui_theme::BORDER,
                    );
                    if pos > a {
                        rounded(
                            dc,
                            [a, mid - px(2), pos, mid + px(2)],
                            px(4),
                            ui_theme::MUTED,
                            ui_theme::MUTED,
                        );
                    }
                    rounded(
                        dc,
                        [pos - px(6), knob - px(6), pos + px(6), knob + px(6)],
                        px(12),
                        ui_theme::TEXT,
                        stroke,
                    );
                }
            }
        }

        if self.kind != Kind::Slider {
            let mut text = [0u16; 128];
            let mut length = unsafe { GetWindowTextW(window, &mut text) }.max(0) as usize;
            r.left += px(42);
            if speech_card {
                r.left = px(53);
                r.right -= px(48);
                r.top = px(8);
                r.bottom = px(32);
            }
            let compact_speech = speech_card && r.right - r.left < px(170);
            if compact_speech {
                let caption = if developer {
                    w!("Developer")
                } else {
                    w!("Озвучивание")
                };
                let label = unsafe { caption.as_wide() };
                text[..label.len()].copy_from_slice(label);
                length = label.len();
            }
            unsafe {
                let _ = SelectObject(
                    dc,
                    crate::typography::at(window, lex_capsule::typography::Role::Button),
                );
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, ui_theme::TEXT);
                let _ = DrawTextW(
                    dc,
                    &mut text[..length],
                    &mut r,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                );
                if speech_card {
                    let description = if developer {
                        "Добавляет раздел Developer в нижнюю панель"
                    } else if compact_speech {
                        "Читать вслух"
                    } else {
                        "Читать ответы вслух"
                    };
                    let mut caption: Vec<_> = description.encode_utf16().collect();
                    r.top = px(35);
                    r.bottom = px(62);
                    let _ = SelectObject(
                        dc,
                        crate::typography::at(window, lex_capsule::typography::Role::Caption),
                    );
                    let _ = SetTextColor(dc, ui_theme::MUTED);
                    let _ = DrawTextW(
                        dc,
                        &mut caption,
                        &mut r,
                        DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
            }
        }
        let _ = unsafe { RestoreDC(dc, saved) };
    }
}

unsafe fn rounded(dc: HDC, [l, t, r, b]: [i32; 4], radius: i32, fill: COLORREF, stroke: COLORREF) {
    let _ = unsafe { SetDCBrushColor(dc, fill) };
    let _ = unsafe { SetDCPenColor(dc, stroke) };
    let _ = unsafe { RoundRect(dc, l, t, r, b, radius, radius) };
}

unsafe fn draw_check(dc: HDC, [first, middle, end]: [(i32, i32); 3], progress: f32) {
    let _ = unsafe { SetDCPenColor(dc, ui_theme::BG) };
    let _ = unsafe { MoveToEx(dc, first.0, first.1, None) };
    let lerp = |a: (i32, i32), b: (i32, i32), p: f32| {
        (
            a.0 + ((b.0 - a.0) as f32 * p).round() as i32,
            a.1 + ((b.1 - a.1) as f32 * p).round() as i32,
        )
    };
    let (x, y) = if progress > 0.4 {
        let _ = unsafe { LineTo(dc, middle.0, middle.1) };
        lerp(middle, end, (progress - 0.4) / 0.6)
    } else {
        lerp(first, middle, progress / 0.4)
    };
    let _ = unsafe { LineTo(dc, x, y) };
}

fn mix(from: COLORREF, to: COLORREF, p: f32) -> COLORREF {
    let mut result = 0;
    for shift in [0, 8, 16] {
        let a = ((from.0 >> shift) & 255) as f32;
        let b = ((to.0 >> shift) & 255) as f32;
        result |= (((a + (b - a) * p).round() as u32) & 255) << shift;
    }
    COLORREF(result)
}

pub(crate) fn combo_style() -> WINDOW_STYLE {
    if custom_colors() {
        WINDOW_STYLE((CBS_HASSTRINGS | CBS_OWNERDRAWFIXED) as u32)
    } else {
        WINDOW_STYLE(0)
    }
}

const COMBO_SUBCLASS: usize = 2;
const COMBO_TIMER: usize = 2;
const COMBO_TOGGLED: u32 = WM_APP + 3;

struct ComboMotion {
    popup: HWND,
    open: bool,
    previous: Instant,
    height: Spring,
    arrow: Spring,
    last_clip: Option<[i32; 5]>,
}

pub(crate) unsafe fn install_combo(window: HWND) {
    if !custom_colors() {
        return;
    }
    let mut info = COMBOBOXINFO {
        cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
        ..Default::default()
    };
    let _ = unsafe { GetComboBoxInfo(window, &mut info) };
    if info.hwndList.0 != 0 {
        let _ = unsafe { SetWindowTheme(info.hwndList, w!("DarkMode_Explorer"), PCWSTR::null()) };
        let _ = unsafe {
            SetWindowSubclass(
                info.hwndList,
                Some(combo_list_proc),
                COMBO_SUBCLASS,
                window.0 as usize,
            )
        };
    }
    let motion = Box::into_raw(Box::new(ComboMotion {
        popup: info.hwndList,
        open: false,
        previous: Instant::now(),
        height: Spring::new(0., 300., 23.),
        arrow: Spring::new(0., 300., 18.),
        last_clip: None,
    }));
    if !unsafe { SetWindowSubclass(window, Some(combo_proc), COMBO_SUBCLASS, motion as usize) }
        .as_bool()
    {
        drop(unsafe { Box::from_raw(motion) });
    }
}

unsafe extern "system" fn combo_list_proc(
    window: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    owner: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(window, Some(combo_list_proc), COMBO_SUBCLASS) };
    } else if msg == WM_SHOWWINDOW
        || (msg == WM_WINDOWPOSCHANGED
            && l.0 != 0
            && unsafe {
                (*(l.0 as *const WINDOWPOS)).flags.0 & (SWP_SHOWWINDOW | SWP_HIDEWINDOW).0 != 0
            })
    {
        let _ = unsafe { PostMessageW(HWND(owner as isize), COMBO_TOGGLED, WPARAM(0), LPARAM(0)) };
    }
    unsafe { DefSubclassProc(window, msg, w, l) }
}

unsafe extern "system" fn combo_proc(
    window: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let motion = data as *mut ComboMotion;
    match msg {
        WM_NCDESTROY => {
            let _ = unsafe { KillTimer(window, COMBO_TIMER) };
            let _ = unsafe { RemoveWindowSubclass(window, Some(combo_proc), COMBO_SUBCLASS) };
            drop(unsafe { Box::from_raw(motion) });
            return unsafe { DefSubclassProc(window, msg, w, l) };
        }
        WM_ERASEBKGND => return LRESULT(1),
        COMBO_TOGGLED => {
            unsafe { (*motion).reconcile(window, combo_open(window)) };
            return LRESULT(0);
        }
        WM_TIMER if w.0 == COMBO_TIMER => {
            unsafe { (*motion).frame(window) };
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(window, &mut paint) };
            if dc.0 != 0 {
                let arrow = unsafe { (*motion).arrow.value };
                unsafe { paint_combo(window, dc, arrow) };
            }
            let _ = unsafe { EndPaint(window, &paint) };
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let arrow = unsafe { (*motion).arrow.value };
            unsafe { paint_combo(window, HDC(w.0 as isize), arrow) };
            return LRESULT(0);
        }
        _ => {}
    }
    let result = unsafe { DefSubclassProc(window, msg, w, l) };
    if matches!(
        msg,
        CB_SETCURSEL
            | CB_SHOWDROPDOWN
            | WM_SETFOCUS
            | WM_KILLFOCUS
            | WM_KEYDOWN
            | WM_SYSKEYDOWN
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_CAPTURECHANGED
            | WM_ENABLE
    ) {
        let open = combo_open(window);
        unsafe { (*motion).reconcile(window, open) };
        let _ = unsafe { InvalidateRect(window, None, false) };
    }
    result
}

fn combo_open(window: HWND) -> bool {
    unsafe { SendMessageW(window, CB_GETDROPPEDSTATE, WPARAM(0), LPARAM(0)) }.0 != 0
}

impl ComboMotion {
    unsafe fn reconcile(&mut self, window: HWND, open: bool) {
        if self.open == open {
            return;
        }
        let running = self.height.running() || self.arrow.running();
        self.open = open;
        let active = if open { 1. } else { 0. };
        self.height.aim(active);
        self.arrow.aim(active);
        if !open {
            // Windows closes the native list immediately. Reset its hidden region before reopening.
            self.height.advance(0., true);
        }
        if !running {
            self.previous = Instant::now();
        }
        if popup_motion::reduced_motion()
            || (!running && unsafe { SetTimer(window, COMBO_TIMER, 16, None) } == 0)
        {
            self.height.advance(0., true);
            self.arrow.advance(0., true);
        }
        unsafe { self.clip_popup(window) };
    }

    unsafe fn frame(&mut self, window: HWND) {
        unsafe { self.reconcile(window, combo_open(window)) };
        let dt = elapsed(Instant::now(), &mut self.previous);
        let reduced =
            popup_motion::reduced_motion() || !unsafe { IsWindowVisible(window) }.as_bool();
        self.height.advance(dt, reduced);
        self.arrow.advance(dt, reduced);
        if self.open {
            unsafe { self.clip_popup(window) };
        }
        let _ = unsafe { InvalidateRect(window, None, false) };
        if !self.height.running() && !self.arrow.running() {
            let _ = unsafe { KillTimer(window, COMBO_TIMER) };
        }
    }

    unsafe fn clip_popup(&mut self, window: HWND) {
        if self.popup.0 == 0 {
            return;
        }
        let mut bounds = RECT::default();
        let mut trigger = RECT::default();
        if unsafe { GetWindowRect(self.popup, &mut bounds) }.is_err()
            || unsafe { GetWindowRect(window, &mut trigger) }.is_err()
        {
            return;
        }
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let inset = (dpi + 48) / 96;
        let radius = (18 * dpi + 48) / 96;
        let width = bounds.right - bounds.left;
        let full = bounds.bottom - bounds.top - inset * 2;
        if width <= inset * 2 || full < 1 {
            return;
        }
        let height = (full as f32 * self.height.value.clamp(0., 1.)).round() as i32;
        let height = height.max(inset).min(full);
        let top = if bounds.top < trigger.top {
            full - height + inset
        } else {
            inset
        };
        let bounds = [inset, top, width - inset, top + height, radius];
        if self.last_clip == Some(bounds) {
            return;
        }
        let [left, top, right, bottom, radius] = bounds;
        let region = unsafe { CreateRoundRectRgn(left, top, right, bottom, radius, radius) };
        if region.0 != 0 {
            if unsafe { SetWindowRgn(self.popup, region, true) } == 0 {
                let _ = unsafe { DeleteObject(region) };
            } else {
                self.last_clip = Some(bounds);
            }
        }
    }
}
unsafe fn paint_combo(window: HWND, destination: HDC, arrow: f32) {
    let mut bounds = RECT::default();
    if unsafe { GetClientRect(window, &mut bounds) }.is_err()
        || bounds.right <= 0
        || bounds.bottom <= 0
    {
        return;
    }
    unsafe {
        let buffer = CreateCompatibleDC(destination);
        let bitmap = CreateCompatibleBitmap(destination, bounds.right, bounds.bottom);
        if buffer.0 == 0 || bitmap.0 == 0 {
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(buffer);
            paint_combo_contents(window, destination, bounds, arrow);
            return;
        }
        let previous = SelectObject(buffer, bitmap);
        paint_combo_contents(window, buffer, bounds, arrow);
        let _ = BitBlt(
            destination,
            0,
            0,
            bounds.right,
            bounds.bottom,
            buffer,
            0,
            0,
            SRCCOPY,
        );
        let _ = SelectObject(buffer, previous);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(buffer);
    }
}

unsafe fn paint_combo_contents(window: HWND, dc: HDC, mut bounds: RECT, arrow: f32) {
    let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
    let dp = |n| (n * dpi + 48) / 96;
    let expanded = combo_open(window);
    let focus = unsafe { GetFocus() } == window;
    let background = if expanded {
        ui_theme::HOVER
    } else {
        ui_theme::SURFACE
    };
    let outline = if focus {
        ui_theme::FOCUS
    } else {
        ui_theme::BORDER
    };
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 {
        return;
    }
    unsafe {
        let brush = CreateSolidBrush(ui_theme::BG);
        let _ = FillRect(dc, &bounds, brush);
        let _ = DeleteObject(brush);
        let _ = SelectObject(dc, GetStockObject(DC_BRUSH));
        let _ = SelectObject(dc, GetStockObject(DC_PEN));
        rounded(
            dc,
            [0, 0, bounds.right, bounds.bottom],
            dp(9),
            background,
            outline,
        );
        let x = bounds.right - dp(16);
        let y = bounds.bottom / 2;
        let delta = (dp(2) as f32 * (1. - 2. * arrow.clamp(0., 1.))).round() as i32;
        let tip = y + delta;
        let edge = y - delta;
        let _ = SetDCPenColor(dc, ui_theme::MUTED);
        let _ = MoveToEx(dc, x - dp(4), edge, None);
        let _ = LineTo(dc, x, tip);
        let _ = LineTo(dc, x + dp(5), edge);
        bounds.left += dp(10);
        bounds.right -= dp(30);
        let value = SendMessageW(window, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 as u32;
        draw_combo_label(window, dc, bounds, value, ui_theme::TEXT);
        let _ = RestoreDC(dc, saved);
    }
}

pub(crate) unsafe fn draw_combo_item(item: &DRAWITEMSTRUCT) {
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    let color = if disabled {
        ui_theme::MUTED
    } else {
        ui_theme::TEXT
    };
    let brush = unsafe { CreateSolidBrush(ui_theme::SURFACE) };
    let _ = unsafe { FillRect(item.hDC, &item.rcItem, brush) };
    let _ = unsafe { DeleteObject(brush) };
    let mut bounds = item.rcItem;
    let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as i32;
    if selected || focused {
        let fill = if selected {
            ui_theme::HOVER
        } else {
            ui_theme::SURFACE
        };
        let stroke = if focused { ui_theme::FOCUS } else { fill };
        let saved = unsafe { SaveDC(item.hDC) };
        if saved != 0 {
            let offset = (4 * dpi + 48) / 96;
            let radius = (8 * dpi + 48) / 96;
            unsafe {
                let _ = SelectObject(item.hDC, GetStockObject(DC_BRUSH));
                let _ = SelectObject(item.hDC, GetStockObject(DC_PEN));
                rounded(
                    item.hDC,
                    [
                        bounds.left + offset,
                        bounds.top + 1,
                        bounds.right - offset,
                        bounds.bottom - 1,
                    ],
                    radius,
                    fill,
                    stroke,
                );
                let _ = RestoreDC(item.hDC, saved);
            }
        }
    }
    bounds.left += 10 * dpi / 96;
    bounds.right -= 8 * dpi / 96;
    unsafe { draw_combo_label(item.hwndItem, item.hDC, bounds, item.itemID, color) };
}

unsafe fn draw_combo_label(window: HWND, dc: HDC, mut bounds: RECT, index: u32, color: COLORREF) {
    if index == u32::MAX {
        return;
    }
    let length =
        unsafe { SendMessageW(window, CB_GETLBTEXTLEN, WPARAM(index as usize), LPARAM(0)) }.0;
    if length <= 0 {
        return;
    }
    let mut text = vec![0u16; length as usize + 1];
    let length = unsafe {
        SendMessageW(
            window,
            CB_GETLBTEXT,
            WPARAM(index as usize),
            LPARAM(text.as_mut_ptr() as isize),
        )
    }
    .0;
    if length <= 0 {
        return;
    }
    let saved = unsafe { SaveDC(dc) };
    if saved != 0 {
        unsafe {
            let _ = SelectObject(dc, crate::typography::body(window));
            let _ = SetTextColor(dc, color);
            let _ = SetBkMode(dc, TRANSPARENT);
            let _ = DrawTextW(
                dc,
                &mut text[..length as usize],
                &mut bounds,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = RestoreDC(dc, saved);
        }
    }
}

pub(super) unsafe fn install_edit(window: HWND) {
    if custom_colors() && unsafe { SetWindowSubclass(window, Some(edit_proc), 3, 0) }.as_bool() {
        unsafe { update_edit_edge(window) };
    }
}

unsafe extern "system" fn edit_proc(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(window, Some(edit_proc), 3) };
    }
    if message == WM_NCPAINT {
        unsafe { paint_edit_edge(window) };
        return LRESULT(0);
    }
    let result = unsafe { DefSubclassProc(window, message, w, l) };
    if matches!(message, WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE) {
        unsafe { paint_edit_edge(window) };
    } else if matches!(message, WM_SIZE | WM_DPICHANGED_AFTERPARENT) {
        unsafe { update_edit_edge(window) };
    }
    result
}

unsafe fn update_edit_edge(window: HWND) {
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(window, &mut bounds) }.is_err() {
        return;
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width < 12 || height < 12 {
        return;
    }
    let dpi = crate::ui_theme::window_dpi(window).max(96);
    let radius = (10 * dpi / 96) as i32;
    let region = unsafe { CreateRoundRectRgn(0, 0, width + 1, height + 1, radius, radius) };
    if region.0 != 0 && unsafe { SetWindowRgn(window, region, true) } == 0 {
        let _ = unsafe { DeleteObject(region) };
    }
    let margin = ((8 * dpi + 48) / 96) as isize;
    let packed = margin | (margin << 16);
    let _ = unsafe { SendMessageW(window, EM_SETMARGINS, WPARAM(3), LPARAM(packed)) };
}

unsafe fn paint_edit_edge(window: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    let region = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if region.0 == 0 {
        return;
    }
    if unsafe { GetWindowRgn(window, region) }.0 > 1 {
        let dc = unsafe { GetWindowDC(window) };
        if dc.0 != 0 {
            let color = if !unsafe { IsWindowEnabled(window) }.as_bool() {
                ui_theme::DIVIDER
            } else if unsafe { GetFocus() } == window {
                ui_theme::FOCUS
            } else {
                ui_theme::BORDER
            };
            let brush = unsafe { CreateSolidBrush(color) };
            let _ = unsafe { FrameRgn(dc, region, brush, 1, 1) };
            let _ = unsafe { DeleteObject(brush) };
            let _ = unsafe { ReleaseDC(window, dc) };
        }
    }
    let _ = unsafe { DeleteObject(region) };
}

/// Native glyph IDs shared with the workspace rasterizer. They preserve the
/// licensed Neat outline artwork when it is used inside another panel.
pub(super) const ICON_SETTINGS: usize = 109;
pub(super) const ICON_VOICE: usize = 411;
pub(super) const ICON_TOOLS: usize = 368;
pub(super) const ICON_DOCS: usize = crate::workspace::DOCUMENTS;
pub(super) const ICON_CODE: usize = 106;
pub(super) const ICON_GAME: usize = 329;
pub(super) const ICON_LAYOUT: usize = crate::workspace::CLIPBOARD;
pub(super) const ICON_UPDATE: usize = 315;

pub(crate) fn draw_panel_item(
    item: &DRAWITEMSTRUCT,
    icon: usize,
    selected: bool,
    detail: Option<&str>,
    trailing: Option<COLORREF>,
) {
    draw_item(item, icon, selected, detail, trailing, false);
}

pub(super) fn draw_settings_item(
    item: &DRAWITEMSTRUCT,
    icon: usize,
    selected: bool,
    detail: Option<&str>,
) {
    draw_item(item, icon, selected, detail, None, true);
}

fn draw_item(
    item: &DRAWITEMSTRUCT,
    icon: usize,
    selected: bool,
    detail: Option<&str>,
    trailing: Option<COLORREF>,
    settings: bool,
) {
    let dpi = ui_theme::window_dpi(item.hwndItem).max(96) as i32;
    let px = |v: i32| (v * dpi + 48) / 96;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let motion = crate::button_motion::visual(item.hwndItem, pressed, disabled);
    let mut row = item.rcItem;
    let edge = px(2);
    row.left += edge;
    row.right -= edge;
    row.top += edge;
    row.bottom -= edge;
    let saved = unsafe { SaveDC(item.hDC) };
    if saved == 0 {
        return;
    }
    unsafe {
        let _ = SelectObject(item.hDC, GetStockObject(DC_PEN));
        let _ = SelectObject(item.hDC, GetStockObject(DC_BRUSH));
    }
    if selected || detail.is_some() || motion.hover > 0.01 || motion.press > 0.01 {
        let base_light = match (settings, selected, detail.is_some()) {
            (true, true, _) => 57.,
            (false, true, _) => 13.,
            (true, false, true) => 8.,
            _ => 0.,
        };
        let light = base_light + 7. * motion.hover - 12. * motion.press;
        if selected || detail.is_some() {
            ui_theme::lit_card_surface(
                item.hDC,
                row,
                px(if settings {
                    32
                } else if detail.is_some() {
                    26
                } else {
                    24
                }),
                true,
                light,
            );
        } else {
            let bg = ui_theme::BG;
            let tint = (motion.hover * 0.5 + motion.press * 0.3).clamp(0., 1.);
            let fill = mix(bg, ui_theme::HOVER, tint);
            unsafe {
                rounded(
                    item.hDC,
                    [row.left, row.top, row.right, row.bottom],
                    px(22),
                    fill,
                    fill,
                );
            }
        }
    }
    let ink = if disabled {
        ui_theme::MUTED
    } else {
        ui_theme::TEXT
    };
    let mid = (row.top + row.bottom) / 2;
    let glyph = RECT {
        left: row.left + px(12),
        right: row.left + px(34),
        top: mid - px(11),
        bottom: mid + px(11),
    };
    if settings && detail.is_some() {
        ui_theme::lit_card_surface(
            item.hDC,
            RECT {
                left: glyph.left - px(6),
                right: glyph.right + px(6),
                top: glyph.top - px(6),
                bottom: glyph.bottom + px(6),
            },
            px(34),
            true,
            12.,
        );
    }
    crate::workspace::draw_sidebar_icon(item.hDC, icon, glyph, dpi, ink);
    let mut caption = [0u16; 160];
    let count = unsafe { GetWindowTextW(item.hwndItem, &mut caption) }.max(0) as usize;
    let prefix = if caption[..count].starts_with(&[0x25cf, 32, 32, 32]) {
        4
    } else {
        0
    };
    let mut label = RECT {
        left: row.left + px(if settings && detail.is_some() { 53 } else { 45 }),
        right: row.right - px(if trailing.is_some() { 24 } else { 12 }),
        top: row.top,
        bottom: row.bottom,
    };
    let flags = DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
    unsafe {
        let _ = SetBkMode(item.hDC, TRANSPARENT);
        let _ = SetTextColor(item.hDC, ink);
        let _ = SelectObject(
            item.hDC,
            crate::typography::at(
                item.hwndItem,
                if settings && (selected || detail.is_some()) {
                    lex_capsule::typography::Role::Emphasis
                } else if selected || detail.is_some() {
                    lex_capsule::typography::Role::Button
                } else {
                    lex_capsule::typography::Role::Body
                },
            ),
        );
        if let Some(detail) = detail {
            label.top += px(if settings { 7 } else { 10 });
            label.bottom = label.top + px(21);
            let _ = DrawTextW(item.hDC, &mut caption[prefix..count], &mut label, flags);
            label.top = label.bottom + px(if settings { 1 } else { 3 });
            label.bottom = row.bottom - px(4);
            let mut detail: Vec<_> = detail.encode_utf16().collect();
            let _ = SelectObject(
                item.hDC,
                crate::typography::at(item.hwndItem, lex_capsule::typography::Role::Caption),
            );
            let _ = SetTextColor(item.hDC, ui_theme::MUTED);
            let _ = DrawTextW(
                item.hDC,
                &mut detail,
                &mut label,
                DT_WORDBREAK | DT_NOPREFIX,
            );
        } else {
            let mut text_flags = flags | DT_VCENTER;
            if settings && label.right - label.left < px(148) {
                let wrap = DT_WORDBREAK | DT_NOPREFIX;
                let mut measured = label;
                let _ = DrawTextW(
                    item.hDC,
                    &mut caption[prefix..count],
                    &mut measured,
                    wrap | DT_CALCRECT,
                );
                let content_height = measured.bottom - measured.top;
                let row_height = label.bottom - label.top;
                if content_height <= row_height {
                    label.top += (row_height - content_height) / 2;
                    text_flags = wrap;
                }
            }
            let _ = DrawTextW(
                item.hDC,
                &mut caption[prefix..count],
                &mut label,
                text_flags,
            );
        }
        if let Some(color) = trailing {
            let x = row.right - px(16);
            rounded(
                item.hDC,
                [x - px(3), mid - px(3), x + px(3), mid + px(3)],
                px(6),
                color,
                color,
            );
        }
        if item.itemState.0 & ODS_FOCUS.0 != 0
            && SendMessageW(item.hwndItem, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)).0
                & UISF_HIDEFOCUS as isize
                == 0
        {
            let x = (row.left + row.right) / 2;
            rounded(
                item.hDC,
                [x - px(8), row.bottom - px(4), x + px(8), row.bottom - px(2)],
                px(2),
                ui_theme::FOCUS,
                ui_theme::FOCUS,
            );
        }
        let _ = RestoreDC(item.hDC, saved);
    }
}

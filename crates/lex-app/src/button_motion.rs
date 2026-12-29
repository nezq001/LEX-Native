use crate::popup_motion;
use lex_capsule::motion::{Tween, POINTER_ENTER, POINTER_LEAVE, PRESS};
use std::{
    mem::size_of,
    time::{Duration, Instant},
};
use windows::core::w;
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::InvalidateRect,
    UI::{
        Controls::WM_MOUSELEAVE,
        Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_SPACE},
        WindowsAndMessaging::*,
    },
};

const TIMER: usize = 1;

pub(crate) struct Visual {
    pub hover: f32,
    pub press: f32,
    pub reduced: bool,
}

struct Button {
    original_proc: isize,
    hover: Tween,
    press: Tween,
    hovering: bool,
    tracking: bool,
    mouse_down: bool,
    mouse_inside: bool,
    key_down: bool,
    pressed: bool,
    reduced: bool,
    pulse_until: Instant,
}

impl Button {
    fn new(now: Instant, original_proc: isize) -> Self {
        Self {
            original_proc,
            hover: Tween::new(now),
            press: Tween::new(now),
            hovering: false,
            tracking: false,
            mouse_down: false,
            mouse_inside: false,
            key_down: false,
            pressed: false,
            reduced: popup_motion::reduced_motion(),
            pulse_until: now,
        }
    }

    fn hover(&mut self, hwnd: HWND, hovering: bool, now: Instant) {
        if self.hovering != hovering {
            self.hovering = hovering;
            self.reduced = popup_motion::reduced_motion();
            let duration = if hovering {
                POINTER_ENTER
            } else {
                POINTER_LEAVE
            };
            self.hover.retarget(
                hovering,
                now,
                if self.reduced {
                    Duration::ZERO
                } else {
                    duration
                },
            );
            self.redraw(hwnd, now);
        }
    }

    fn update_press(&mut self, hwnd: HWND, now: Instant) {
        let pressed =
            (self.mouse_down && self.mouse_inside) || self.key_down || now < self.pulse_until;
        if self.pressed != pressed {
            self.pressed = pressed;
            self.reduced = popup_motion::reduced_motion();
            let duration = if pressed { PRESS } else { POINTER_LEAVE };
            self.press.retarget(
                pressed,
                now,
                if self.reduced {
                    Duration::ZERO
                } else {
                    duration
                },
            );
            self.redraw(hwnd, now);
        }
    }

    fn running(&self, now: Instant) -> bool {
        self.hover.running(now) || self.press.running(now) || now < self.pulse_until
    }

    fn redraw(&self, hwnd: HWND, now: Instant) {
        unsafe {
            if self.running(now) {
                SetTimer(hwnd, TIMER, 16, None);
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
    }
}

pub(crate) fn visual(hwnd: HWND, selected: bool, disabled: bool) -> Visual {
    let now = Instant::now();
    unsafe {
        let property = w!("LexNativeButtonMotion");
        let mut data = GetPropW(hwnd, property).0 as *mut Button;
        if data.is_null() {
            let original = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            if original != 0 {
                let state = Box::into_raw(Box::new(Button::new(now, original)));
                if SetPropW(hwnd, property, HANDLE(state as isize)).is_ok() {
                    if SetWindowLongPtrW(hwnd, GWLP_WNDPROC, button_proc as *const () as isize) != 0
                    {
                        data = state;
                    } else {
                        let _ = RemovePropW(hwnd, property);
                    }
                }
                if data.is_null() {
                    drop(Box::from_raw(state));
                }
            }
        }
        if data.is_null() {
            return Visual {
                hover: 0.,
                press: if selected && !disabled { 1. } else { 0. },
                reduced: true,
            };
        }
        // State belongs to this button, on the same thread as the owner drawing it.
        let state = &mut *data;
        Visual {
            hover: if disabled {
                0.
            } else {
                state.hover.sample(now)
            },
            press: if disabled {
                0.
            } else {
                state.press.sample(now)
            },
            reduced: state.reduced,
        }
    }
}

fn contains_point(hwnd: HWND, l: LPARAM) -> bool {
    let point = POINT {
        x: l.0 as i16 as i32,
        y: (l.0 >> 16) as i16 as i32,
    };
    let mut bounds = RECT::default();
    (unsafe { GetClientRect(hwnd, &mut bounds).is_ok() })
        && (bounds.left..bounds.right).contains(&point.x)
        && (bounds.top..bounds.bottom).contains(&point.y)
}

unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let property = w!("LexNativeButtonMotion");
        let data = GetPropW(hwnd, property).0 as *mut Button;
        if data.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        let state = &mut *data;
        let original = state.original_proc;
        // CallWindowProcW accepts Win32's opaque previous-procedure token.
        let previous = std::mem::transmute::<isize, WNDPROC>(original);
        let now = Instant::now();
        match msg {
            // The parent paints the complete owner-drawn control. A separate
            // system button-face erase can flash through between animated frames.
            WM_ERASEBKGND
                if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & 0xf == BS_OWNERDRAW as u32 =>
            {
                return LRESULT(1)
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP => {
                let inside = contains_point(hwnd, l);
                state.mouse_inside = inside;
                match msg {
                    WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => state.mouse_down = true,
                    WM_LBUTTONUP => state.mouse_down = false,
                    _ => {}
                }
                if inside && !state.tracking {
                    state.tracking = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    })
                    .is_ok();
                }
                state.hover(hwnd, inside && state.tracking, now);
                state.update_press(hwnd, now);
            }
            WM_MOUSELEAVE => {
                state.tracking = false;
                if !state.mouse_down {
                    state.hover(hwnd, false, now);
                }
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                state.mouse_down = false;
                state.update_press(hwnd, now);
            }
            WM_KEYDOWN | WM_KEYUP if w.0 == usize::from(VK_SPACE.0) => {
                state.key_down = msg == WM_KEYDOWN;
                state.update_press(hwnd, now);
            }
            WM_KILLFOCUS => {
                state.key_down = false;
                state.update_press(hwnd, now);
            }
            BM_CLICK => {
                state.pulse_until = now + PRESS;
                state.update_press(hwnd, now);
            }
            WM_ENABLE | WM_SHOWWINDOW if w.0 == 0 => {
                state.hover(hwnd, false, now);
                *state = Button::new(now, original);
                let _ = KillTimer(hwnd, TIMER);
            }
            WM_TIMER if w.0 == TIMER => {
                if !IsWindowVisible(hwnd).as_bool() {
                    *state = Button::new(now, original);
                }
                state.update_press(hwnd, now);
                if !state.running(now) {
                    let _ = KillTimer(hwnd, TIMER);
                }
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                let _ = KillTimer(hwnd, TIMER);
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, original);
                let _ = RemovePropW(hwnd, property);
                drop(Box::from_raw(data));
            }
            _ => {}
        }
        CallWindowProcW(previous, hwnd, msg, w, l)
    }
}

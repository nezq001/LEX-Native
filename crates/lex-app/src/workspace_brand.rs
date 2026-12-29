use crate::ui_theme::{BG, DIVIDER, TEXT};
use std::cell::RefCell;
use windows::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*};

pub(super) fn title_font(window: HWND) -> HFONT {
    let dpi = crate::ui_theme::window_dpi(window).max(96);
    lex_capsule::typography::font(lex_capsule::typography::Role::Title, dpi * 5 / 4)
}

pub(super) fn header_left(width: i32, home: bool) -> i32 {
    if home && width >= 920 {
        196
    } else if width < 900 {
        108
    } else {
        142
    }
}

pub(super) fn paint_brand(window: HWND, dc: HDC, scale: f32, home: bool) {
    let mut client = RECT::default();
    unsafe {
        if GetClientRect(window, &mut client).is_err() {
            return;
        }
    }
    let px = |v: f32| (v * scale).round() as i32;
    let left = header_left((client.right as f32 / scale) as i32, home);
    let wide_home = home && left == 196;
    let size = px(if wide_home {
        98.
    } else if left > 108 {
        76.
    } else {
        62.
    });
    let x = px(if wide_home {
        28.
    } else if left > 108 {
        15.
    } else {
        7.
    });
    let middle = if home { 77. } else { 51. };
    let y = px(middle) - size / 2;
    let dirty = RECT {
        left: x,
        top: y,
        right: px(left as f32),
        bottom: y + size,
    };
    unsafe {
        if !RectVisible(dc, &dirty).as_bool() {
            return;
        }
    }
    // The crescent is lit on its upper-left rim. Cache at device resolution so a
    // nav transition or a busy transcript does not regenerate this static image.
    thread_local! { static BRAND: RefCell<(i32, Vec<u32>)> = const { RefCell::new((0, Vec::new())) }; }
    BRAND.with_borrow_mut(|(last, pixels)| {
        if *last != size {
            *last = size;
            pixels.clear();
            for row in 0..size {
                for col in 0..size {
                    let nx = (col as f32 + 0.5) / size as f32 - 0.5;
                    let ny = (row as f32 + 0.5) / size as f32 - 0.5;
                    let edge = nx.hypot(ny) - 0.358;
                    let illumination = (0.40 - nx * 1.55 - ny * 0.85).clamp(0., 1.);
                    let rim = (-edge.abs() / if edge < 0. { 0.064 } else { 0.017 }).exp();
                    let halo = (-edge.abs() / 0.086).exp();
                    let base = (BG.0 & 255) as f32;
                    let value = (base + (197. * rim + 45. * halo) * illumination)
                        .round()
                        .min(255.) as u32;
                    pixels.push(value * 0x10101);
                }
            }
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let _ = SetDIBitsToDevice(
                dc,
                x,
                y,
                size as u32,
                size as u32,
                0,
                0,
                0,
                size as u32,
                pixels.as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
            );
        }
    });
    unsafe {
        let handle = SaveDC(dc);
        let font = if wide_home {
            title_font(window)
        } else {
            crate::typography::at(window, lex_capsule::typography::Role::Title)
        };
        let _ = SelectObject(dc, font);
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, TEXT);
        let mut rect = RECT {
            left: x + size * 41 / 100,
            top: y,
            right: px((left - 12) as f32),
            bottom: y + size,
        };
        let _ = DrawTextW(
            dc,
            &mut [76, 69, 88],
            &mut rect,
            DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        let rule = RECT {
            left: px((left - 13) as f32),
            top: px(middle - if wide_home { 27. } else { 19. }),
            right: px((left - 13) as f32) + px(1.).max(1),
            bottom: px(middle + if wide_home { 27. } else { 20. }),
        };
        let _ = SetDCBrushColor(dc, DIVIDER);
        let _ = FillRect(dc, &rule, HBRUSH(GetStockObject(DC_BRUSH).0));
        let _ = RestoreDC(dc, handle);
    }
}

/// Ask the Windows theme to keep the native caption buttons, resizing, system
/// menu and accessible window title while suppressing the duplicate caption.
pub(super) fn unify_caption(window: HWND) {
    use windows::Win32::UI::Controls::{
        SetWindowThemeAttribute, WTA_NONCLIENT, WTA_OPTIONS, WTNCA_NODRAWCAPTION, WTNCA_NODRAWICON,
    };
    // Some DWM versions suppress the caption text but still paint a fallback
    // application icon. Override only the small caption icon. Keep ICON_BIG for
    // the task switcher and leave the system menu and hit testing untouched.
    static EMPTY_CAPTION_ICON: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    let icon = *EMPTY_CAPTION_ICON.get_or_init(|| {
        unsafe {
            CreateIcon(
                HINSTANCE::default(),
                16,
                16,
                1,
                1,
                [255u8; 32].as_ptr(),
                [0u8; 32].as_ptr(),
            )
        }
        .map_or(0, |handle| handle.0)
    });
    if icon != 0 {
        unsafe {
            let _ = SendMessageW(
                window,
                WM_SETICON,
                WPARAM(ICON_SMALL as usize),
                LPARAM(icon),
            );
        }
    }
    let flags = WTNCA_NODRAWCAPTION | WTNCA_NODRAWICON;
    let options = WTA_OPTIONS {
        dwFlags: flags,
        dwMask: flags,
    };
    unsafe {
        let _ = SetWindowThemeAttribute(
            window,
            WTA_NONCLIENT,
            (&options as *const WTA_OPTIONS).cast(),
            std::mem::size_of::<WTA_OPTIONS>() as u32,
        );
    }
}

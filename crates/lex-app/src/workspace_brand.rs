use crate::ui_theme::{BG, DIVIDER, TEXT};
use std::cell::RefCell;
use windows::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*};

impl super::Panel {
    pub(super) fn draw_dashboard(&self, window: HWND, dc: HDC, scale: f32) {
        use super::{media::draw_text, messages, HomeStatus};
        use crate::{
            performance::Profile,
            ui_theme::{card_surface, paint_workspace_wave, MUTED},
        };
        use lex_capsule::typography::Role;
        let px = |n: i32| (n as f32 * scale).round() as i32;
        let [hero, activity] = self.bounds;
        let status = RECT {
            left: hero.right + px(14),
            right: activity.right,
            ..hero
        };
        for card in [hero, status, activity] {
            card_surface(dc, card, px(43), true);
        }
        let label = |area: RECT, caption: &str, role, color, align| unsafe {
            draw_text(window, dc, area, caption, role, color, align);
        };
        let inset = ((activity.right - hero.left) / 36).clamp(px(18), px(40));
        let x = hero.left + inset;
        let height = hero.bottom - hero.top;
        let wide = hero.right - x >= px(540);
        let text_right = if wide {
            x + (hero.right - x) * 56 / 100
        } else {
            x + px(236)
        };
        let title_top = hero.top + height / 5;
        let title_bottom = title_top + height / 4;
        let compact = height < px(186);
        paint_workspace_wave(dc, hero, scale);
        if !compact {
            label(
                RECT {
                    left: x,
                    right: hero.right - inset,
                    top: hero.top + px(5),
                    bottom: title_top,
                },
                if wide {
                    "П Е Р С О Н А Л Ь Н Ы Й   А С С И С Т Е Н Т"
                } else {
                    "ПЕРСОНАЛЬНЫЙ АССИСТЕНТ"
                },
                Role::Caption,
                MUTED,
                DT_LEFT,
            );
        }
        let title = match self.home_status {
            HomeStatus::Starting => "Запуск LEX",
            HomeStatus::TextOnly => "LEX · текст",
            _ => "LEX активен",
        };
        let mut title_rect = RECT {
            left: x,
            right: text_right,
            top: title_top,
            bottom: title_bottom,
        };
        unsafe {
            let dpi = crate::ui_theme::window_dpi(window).max(96);
            let font = lex_capsule::typography::font(
                Role::Title,
                if wide {
                    dpi * (height * 96 / dpi as i32 / 7).clamp(32, 48) as u32 / 24
                } else {
                    dpi
                },
            );
            let old = SelectObject(dc, font);
            let _ = SetBkMode(dc, TRANSPARENT);
            let _ = SetTextColor(dc, TEXT);
            let _ = DrawTextW(
                dc,
                &mut title.encode_utf16().collect::<Vec<_>>(),
                &mut title_rect,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            let _ = SelectObject(dc, old);
        }
        let lines = match self.home_status {
            HomeStatus::Starting => ["Подготовка к работе", "Можно открыть разговор."],
            HomeStatus::TextOnly => [
                "Голосовой ввод недоступен.",
                "Откройте «Разговор» для чата.",
            ],
            _ if wide => [
                "Капсула работает в фоновом режиме",
                "и готова к взаимодействию.",
            ],
            _ => ["Капсула работает в фоне.", ""],
        };
        let row = (height / 11).clamp(px(17), px(25));
        for (i, line) in lines.into_iter().enumerate() {
            let top = title_bottom + row * i as i32;
            if top + row <= hero.bottom - inset - px(34) {
                label(
                    RECT {
                        left: x,
                        right: text_right,
                        top,
                        bottom: top + row,
                    },
                    line,
                    Role::Body,
                    MUTED,
                    DT_LEFT,
                );
            }
        }
        let width = (hero.right - inset - text_right)
            .min(height * 11 / 10)
            .max(1);
        let right = hero.right - inset;
        let mid = hero.top + height * 42 / 100;
        messages::draw_avatar(
            dc,
            RECT {
                left: right - width,
                right,
                top: mid - width / 5,
                bottom: mid + width / 5,
            },
            true,
            px,
        );
        let pad = px(16);
        let inside = |r: RECT| RECT {
            left: r.left + pad,
            right: r.right - pad,
            ..r
        };
        let base = status.top + height / 5;
        label(
            RECT {
                top: status.top + px(3),
                bottom: base,
                ..inside(status)
            },
            "Состояние",
            Role::Heading,
            TEXT,
            DT_LEFT,
        );
        let (mic, voice, model) = self.indicators;
        let items = [
            (
                "Микрофон",
                match mic {
                    Some(true) => "Готов",
                    Some(false) => "Неактивен",
                    None => "Проверка",
                },
            ),
            (
                "Озвучивание",
                match voice {
                    Some(true) => "Вкл.",
                    Some(false) => "Выкл.",
                    None => "Проверка",
                },
            ),
            (
                "Модель ИИ",
                match model {
                    Some(Profile::Eco) => "Eco",
                    Some(Profile::Balanced) => "Balanced",
                    Some(Profile::Performance) => "Performance",
                    None => "Ожидание",
                },
            ),
        ];
        let step = (status.bottom - px(51) - base) / 3;
        for (i, (name, value)) in items.into_iter().enumerate() {
            let top = base + i as i32 * step;
            let area = RECT {
                top,
                bottom: top + step,
                ..inside(status)
            };
            let split = area.left + (area.right - area.left) * 54 / 100;
            label(
                RECT {
                    right: split,
                    ..area
                },
                name,
                Role::Body,
                MUTED,
                DT_LEFT,
            );
            label(
                RECT {
                    left: split,
                    ..area
                },
                value,
                Role::Emphasis,
                TEXT,
                DT_RIGHT,
            );
        }
        if self.dictation_open {
            return;
        }
        let head = activity.top + px(46);
        label(
            RECT {
                right: activity.right - px(137),
                top: activity.top + px(10),
                bottom: head,
                ..inside(activity)
            },
            if activity.right - activity.left >= px(375) {
                "Последняя активность"
            } else {
                "Активность"
            },
            Role::Heading,
            TEXT,
            DT_LEFT,
        );
        let mut recent: Vec<_> = self
            .titles
            .iter()
            .enumerate()
            .filter_map(|(i, title)| {
                let date = self.chat_dates.get(i).copied().flatten()?;
                Some((date, title))
            })
            .collect();
        recent.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
        let count = ((activity.bottom - head - px(8)) / px(26)).clamp(1, 4);
        let step = (activity.bottom - head - px(8)) / count;
        if recent.is_empty() {
            label(
                RECT {
                    top: head,
                    bottom: head + step,
                    ..inside(activity)
                },
                "Здесь появятся ваши беседы",
                Role::Body,
                MUTED,
                DT_LEFT,
            );
        }
        for (i, (date, title)) in recent.into_iter().take(count as usize).enumerate() {
            let top = head + step * i as i32;
            let area = RECT {
                top,
                bottom: top + step,
                ..inside(activity)
            };
            label(
                RECT {
                    right: area.right - px(90),
                    ..area
                },
                title,
                Role::Body,
                TEXT,
                DT_LEFT,
            );
            if let Some(time) = messages::conversation_date(date, false) {
                label(
                    RECT {
                        left: area.right - px(86),
                        ..area
                    },
                    &time,
                    Role::Caption,
                    MUTED,
                    DT_RIGHT,
                );
            }
        }
    }
}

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
        80.
    } else if left > 108 {
        76.
    } else {
        62.
    });
    let x = px(if wide_home {
        16.
    } else if left > 108 {
        15.
    } else {
        7.
    });
    let middle = if home { 47. } else { 51. };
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
        if !home {
            let _ = FillRect(dc, &rule, HBRUSH(GetStockObject(DC_BRUSH).0));
        }
        let _ = RestoreDC(dc, handle);
    }
}

/// Ask the Windows theme to keep the native caption buttons, resizing, system
/// menu and accessible window title while suppressing the duplicate caption.
pub(super) fn unify_caption(window: HWND) {
    use windows::Win32::UI::Controls::{
        SetWindowThemeAttribute, WTA_NONCLIENT, WTA_OPTIONS, WTNCA_NODRAWCAPTION, WTNCA_NODRAWICON,
    };
    // Windows borrows these handles for the lifetime of every workspace.
    static ICON: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    let icon = *ICON.get_or_init(|| crate::tray::create_icon().map_or(0, |handle| handle.0));
    if icon != 0 {
        for size in [ICON_SMALL, ICON_BIG] {
            unsafe {
                SendMessageW(window, WM_SETICON, WPARAM(size as usize), LPARAM(icon));
            }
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

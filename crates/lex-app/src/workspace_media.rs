use super::*;
use lex_capsule::typography::Role;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::GetCapture,
    Shell::{DefSubclassProc, SetWindowSubclass},
};

const SEEK_PADDING: i32 = 4;

fn artwork_side(width: i32, height: i32) -> i32 {
    (width * 23 / 100).clamp(51, 74).min((height - 118).max(0))
}

pub(super) fn control_layout(width: i32, height: i32) -> [(i32, i32, i32, i32); 10] {
    let side = artwork_side(width, height);
    let metadata_left = 27 + side;
    let metadata_top = 16 + (side - 46) / 2;
    let metadata_width = (width - metadata_left - 48).max(0);
    let middle = width / 2;
    let spacing = (width / 6).clamp(27, 64);
    let toggle = spacing.min(45);
    let control = (spacing - 4).clamp(21, 36);
    let transport_y = height - 39;
    [
        (metadata_left, metadata_top, metadata_width, 26),
        (metadata_left, metadata_top + 26, metadata_width, 20),
        (
            middle - spacing - control / 2,
            transport_y - control / 2,
            control,
            control,
        ),
        (
            middle - toggle / 2,
            transport_y - toggle / 2,
            toggle,
            toggle,
        ),
        (
            middle + spacing - control / 2,
            transport_y - control / 2,
            control,
            control,
        ),
        (width - 42, metadata_top + 8, 30, 30),
        (
            middle - 2 * spacing - control / 2,
            transport_y - control / 2,
            control,
            control,
        ),
        (
            middle + 2 * spacing - control / 2,
            transport_y - control / 2,
            control,
            control,
        ),
        (width - 41, 8, 27, 15),
        (12, height - 96, (width - 24).max(0), 30),
    ]
}

pub(super) fn attach_seek(control: HWND) {
    unsafe {
        let _ = SetWindowSubclass(control, Some(seek_proc), MUSIC_SEEK, 0);
    }
}

unsafe extern "system" fn seek_proc(
    control: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if IsWindowEnabled(control).as_bool() {
            if message == WM_LBUTTONUP && GetCapture() == control {
                let x = i32::from(l.0 as i16);
                let y = i32::from((l.0 >> 16) as i16);
                let mut rect = RECT::default();
                if GetClientRect(control, &mut rect).is_ok()
                    && (0..rect.right).contains(&x)
                    && (0..rect.bottom).contains(&y)
                {
                    let dpi = crate::ui_theme::window_dpi(control);
                    let padding = (SEEK_PADDING as u32 * dpi + 48) as i32 / 96;
                    let span = (rect.right - 2 * padding).max(1);
                    let _ = lex_capsule::seek_music((x - padding) as f32 / span as f32);
                }
            }
            if message == WM_KEYDOWN && matches!(w.0 as u16, k if k == VK_LEFT.0 || k == VK_RIGHT.0)
            {
                if let Some(track) = lex_capsule::current_music().filter(|track| track.can_seek) {
                    let step = if w.0 as u16 == VK_LEFT.0 { -1 } else { 1 };
                    let target = track.playback_position().saturating_add(step * 50_000_000);
                    let _ = lex_capsule::seek_music(target as f32 / track.duration as f32);
                }
                return LRESULT(0);
            }
        }
        DefSubclassProc(control, message, w, l)
    }
}

pub(super) unsafe fn draw_track(
    window: HWND,
    dc: HDC,
    card: RECT,
    track: &lex_capsule::Music,
    scale: f32,
) {
    let px = |dip: i32| (dip as f32 * scale).round() as i32;
    let width = ((card.right - card.left) as f32 / scale).round() as i32;
    let height = ((card.bottom - card.top) as f32 / scale).round() as i32;
    let side = artwork_side(width, height);
    let art = RECT {
        left: card.left + px(16),
        top: card.top + px(16),
        right: card.left + px(16 + side),
        bottom: card.top + px(16 + side),
    };
    unsafe {
        crate::ui_theme::card_surface(dc, art, px(15), true);
        if track.artwork.is_some() {
            crate::music_artwork::draw(dc, art, track.artwork.as_ref(), px(15));
        } else {
            draw_text(window, dc, art, "♪", Role::Title, MUTED, DT_CENTER);
        }
    }
}

fn dictation_bounds(state: &Panel, dpi: f32) -> RECT {
    RECT {
        top: state.music_bounds.bottom + (14. * dpi).round() as i32,
        bottom: state.bounds[1].bottom,
        ..state.music_bounds
    }
}

pub(super) fn draw(window: HWND, item: &DRAWITEMSTRUCT, state: &Panel) -> bool {
    let id = item.CtlID as usize;
    let music = matches!(
        id,
        MUSIC_PREVIOUS
            | MUSIC_TOGGLE
            | MUSIC_NEXT
            | MUSIC_FAVORITE
            | MUSIC_SHUFFLE
            | MUSIC_REPEAT
            | MUSIC_METER
            | MUSIC_SEEK
    );
    if !music
        && !matches!(
            id,
            DICTATION_TITLE
                | DICTATION_STATE
                | DICTATION_METER
                | DICTATION_SETTINGS
                | DICTATION_CONFIRM
                | DICTATION_CANCEL
                | DICTATION_COPY
        )
    {
        return false;
    }
    let dc = item.hDC;
    let dpi = crate::ui_theme::window_dpi(window).max(96) as f32 / 96.;
    let px = |dip: f32| (dip * dpi).round() as i32;
    let bounds = if music {
        state.music_bounds
    } else {
        dictation_bounds(state, dpi)
    };
    paint_card_under_control(window, item.hwndItem, dc, bounds, true);
    unsafe {
        if id == MUSIC_METER {
            draw_music_meter(dc, item.rcItem, state.music_meter_peak, dpi);
        } else if id == MUSIC_SEEK {
            if let Some(track) = state.music.as_ref() {
                draw_progress(window, item, track, dpi);
            }
        } else if id == DICTATION_TITLE {
            let r = item.rcItem;
            let icon = RECT {
                right: r.left + px(29.),
                bottom: r.top + px(30.),
                ..r
            };
            draw_sidebar_icon(dc, DICTATION_TITLE, icon, (dpi * 96.) as i32, FG);
            draw_text(
                window,
                dc,
                RECT {
                    left: icon.right + px(4.),
                    right: r.right - px(63.),
                    ..icon
                },
                "Диктовка",
                Role::Heading,
                FG,
                DT_LEFT,
            );
            let keycap = RECT {
                left: r.right - px(65.),
                top: r.top + px(2.),
                bottom: r.top + px(26.),
                ..r
            };
            crate::ui_theme::card_surface(dc, keycap, px(15.), true);
            draw_text(
                window,
                dc,
                keycap,
                "Right Ctrl",
                Role::Caption,
                FG,
                DT_CENTER,
            );
        } else if id == DICTATION_STATE {
            let live = state.dictation_active
                && !state.dictation_paused
                && state.dictation_status == "Слушаю…";
            let mut r = item.rcItem;
            if live {
                let font = SelectObject(dc, crate::typography::at(window, Role::Emphasis));
                let label: Vec<_> = state.dictation_status.encode_utf16().collect();
                let mut size = SIZE::default();
                let _ = GetTextExtentPoint32W(dc, &label, &mut size);
                let _ = SelectObject(dc, font);
                let dot = px(7.);
                let gap = px(7.);
                let left = ((r.left + r.right - size.cx - dot - gap) / 2).max(r.left);
                let top = (r.top + r.bottom - dot) / 2;
                let brush = CreateSolidBrush(COLORREF(0x65d353));
                let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
                let old_brush = SelectObject(dc, brush);
                let _ = Ellipse(dc, left, top, left + dot, top + dot);
                let _ = SelectObject(dc, old_brush);
                let _ = SelectObject(dc, old_pen);
                let _ = DeleteObject(brush);
                r.left = left + dot + gap;
            }
            draw_text(
                window,
                dc,
                r,
                state.dictation_status,
                Role::Emphasis,
                if live { FG } else { MUTED },
                if live { DT_LEFT } else { DT_CENTER },
            );
        } else if id == DICTATION_METER {
            draw_meter(dc, item.rcItem, state, dpi);
        } else {
            let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
            let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
            let visual = button_motion::visual(item.hwndItem, pressed, disabled);
            let mut button = item.rcItem;
            let _ = InflateRect(&mut button, -px(1.), -px(1.));
            let color = if disabled { COLORREF(0x7b7b7b) } else { FG };
            let selected = state.music.as_ref().is_some_and(|track| match id {
                MUSIC_SHUFFLE => track.shuffle == Some(true),
                MUSIC_REPEAT => track
                    .repeat
                    .is_some_and(|mode| mode != lex_capsule::MusicRepeat::Off),
                _ => false,
            });
            crate::ui_theme::lit_card_surface(
                dc,
                button,
                if id == MUSIC_TOGGLE {
                    button.bottom - button.top
                } else {
                    px(25.)
                },
                !disabled,
                (if id == MUSIC_TOGGLE && !disabled {
                    38.
                } else {
                    0.
                }) + (if selected { 18. } else { 0. })
                    + 14. * visual.hover
                    - 9. * visual.press,
            );
            if id == MUSIC_TOGGLE {
                draw_music_switch(item, state.music_switch.value);
            } else if matches!(id, MUSIC_PREVIOUS | MUSIC_NEXT) {
                transport_glyph(dc, button, dpi, color, id == MUSIC_NEXT);
            } else if id == MUSIC_FAVORITE {
                draw_text(window, dc, button, "♡", Role::Heading, color, DT_CENTER);
            } else if matches!(id, MUSIC_SHUFFLE | MUSIC_REPEAT) {
                draw_order_icon(dc, button, dpi, color, id == MUSIC_SHUFFLE);
                if id == MUSIC_REPEAT
                    && state
                        .music
                        .as_ref()
                        .is_some_and(|track| track.repeat == Some(lex_capsule::MusicRepeat::Track))
                {
                    draw_text(window, dc, button, "1", Role::Caption, color, DT_CENTER);
                }
            } else if id == DICTATION_SETTINGS && !state.dictation_active {
                draw_sidebar_icon(dc, DICTATION_TITLE, button, (dpi * 96.) as i32, color);
            } else {
                let glyph = match id {
                    DICTATION_CONFIRM => "✓",
                    DICTATION_CANCEL => "×",
                    DICTATION_COPY => "⧉",
                    _ if state.dictation_paused => "▶",
                    _ => "Ⅱ",
                };
                draw_text(window, dc, button, glyph, Role::Heading, color, DT_CENTER);
            }
            draw_keyboard_focus(item, px(14.), px(2.));
        }
    }
    true
}

unsafe fn draw_music_meter(dc: HDC, rect: RECT, peak: Option<u8>, dpi: f32) {
    let px = |dip: f32| (dip * dpi).round() as i32;
    let middle = (rect.left + rect.right) / 2;
    let base = (rect.top + rect.bottom) / 2;
    let amplitude = peak.map_or(0., |level| f32::from(level) / 100.);
    let width = px(1.5).max(1);
    let ink = if amplitude > 0. { FG } else { BORDER };
    unsafe {
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        let _ = SetDCBrushColor(dc, ink);
        for (index, profile) in [0.36, 0.62, 1., 0.65, 0.39].into_iter().enumerate() {
            let x = middle + px((index as f32 - 2.) * 4.);
            let height = px(profile * amplitude * 12.).max(width);
            let top = base - height / 2;
            let _ = RoundRect(dc, x, top, x + width, top + height, width, width);
        }
        let _ = SelectObject(dc, brush);
        let _ = SelectObject(dc, pen);
    }
}

unsafe fn draw_progress(
    window: HWND,
    item: &DRAWITEMSTRUCT,
    track: &lex_capsule::Music,
    scale: f32,
) {
    let px = |dip: i32| (dip as f32 * scale).round() as i32;
    let rect = item.rcItem;
    let left = rect.left + px(SEEK_PADDING);
    let right = rect.right - px(SEEK_PADDING);
    let position = track.playback_position();
    let known = track.duration > 0;
    let fraction = if known {
        position as f64 / track.duration as f64
    } else {
        0.
    };
    let knob = left + ((right - left) as f64 * fraction).round() as i32;
    let top = rect.top + px(6);
    let visual = button_motion::visual(
        item.hwndItem,
        item.itemState.0 & ODS_SELECTED.0 != 0,
        !track.can_seek,
    );
    unsafe {
        let line = RECT {
            left,
            right,
            top,
            bottom: top + px(2).max(1),
        };
        let base = CreateSolidBrush(BORDER);
        let active = CreateSolidBrush(FG);
        let _ = FillRect(item.hDC, &line, base);
        if known {
            let _ = FillRect(
                item.hDC,
                &RECT {
                    right: knob,
                    ..line
                },
                active,
            );
            let pen = SelectObject(item.hDC, GetStockObject(NULL_PEN));
            let brush = SelectObject(item.hDC, active);
            let radius = px(3) + (visual.hover * scale).round() as i32;
            let _ = Ellipse(
                item.hDC,
                knob - radius,
                top + 1 - radius,
                knob + radius + 1,
                top + radius + 2,
            );
            let _ = SelectObject(item.hDC, brush);
            let _ = SelectObject(item.hDC, pen);
        }
        let _ = DeleteObject(active);
        let _ = DeleteObject(base);
        let time_rect = RECT {
            left,
            right,
            top: top + px(7),
            bottom: rect.bottom - px(1),
        };
        for (ticks, align) in [(position, DT_LEFT), (track.duration, DT_RIGHT)] {
            let text = if known {
                let seconds = ticks / 10_000_000;
                format!("{}:{:02}", seconds / 60, seconds % 60)
            } else {
                "—".to_owned()
            };
            draw_text(
                window,
                item.hDC,
                time_rect,
                &text,
                Role::Caption,
                MUTED,
                align,
            );
        }
        draw_keyboard_focus(item, px(14), px(2));
    }
}

unsafe fn draw_order_icon(dc: HDC, rect: RECT, scale: f32, color: COLORREF, shuffle: bool) {
    let center = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
    let point = |(x, y): (i32, i32)| POINT {
        x: center.0 + (x as f32 * scale).round() as i32,
        y: center.1 + (y as f32 * scale).round() as i32,
    };
    let paths: [&[(i32, i32)]; 4] = if shuffle {
        [
            &[(-8, -5), (-5, -5), (5, 5), (8, 5)],
            &[(-8, 5), (-5, 5), (5, -5), (8, -5)],
            &[(5, -8), (8, -5), (5, -2)],
            &[(5, 2), (8, 5), (5, 8)],
        ]
    } else {
        [
            &[(-8, 0), (-8, -3), (-6, -5), (7, -5)],
            &[(8, 0), (8, 3), (6, 5), (-7, 5)],
            &[(4, -8), (7, -5), (4, -2)],
            &[(-4, 2), (-7, 5), (-4, 8)],
        ]
    };
    unsafe {
        let pen = CreatePen(PS_SOLID, (1.4 * scale).round().max(1.) as i32, color);
        let old = SelectObject(dc, pen);
        for path in paths {
            let path: Vec<_> = path.iter().copied().map(point).collect();
            let _ = Polyline(dc, &path);
        }
        let _ = SelectObject(dc, old);
        let _ = DeleteObject(pen);
    }
}

unsafe fn transport_glyph(dc: HDC, rect: RECT, dpi: f32, color: COLORREF, next: bool) {
    let cx = (rect.left + rect.right) / 2;
    let cy = (rect.top + rect.bottom) / 2;
    let direction = if next { 1. } else { -1. };
    let point = |x: f32, y: f32| POINT {
        x: cx + (dpi * direction * x).round() as i32,
        y: cy + (dpi * y).round() as i32,
    };
    unsafe {
        let brush = CreateSolidBrush(color);
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let old_brush = SelectObject(dc, brush);
        let _ = Polygon(dc, &[point(-5., -5.), point(3., 0.), point(-5., 5.)]);
        let bar = point(4., -5.);
        let _ = FillRect(
            dc,
            &RECT {
                left: bar.x,
                top: bar.y,
                right: bar.x + (1.5 * dpi).round() as i32,
                bottom: point(4., 5.).y,
            },
            brush,
        );
        let _ = SelectObject(dc, old_brush);
        let _ = SelectObject(dc, old_pen);
        let _ = DeleteObject(brush);
    }
}

unsafe fn draw_text(
    window: HWND,
    dc: HDC,
    mut bounds: RECT,
    caption: &str,
    role: Role,
    color: COLORREF,
    alignment: DRAW_TEXT_FORMAT,
) {
    unsafe {
        let font = SelectObject(dc, crate::typography::at(window, role));
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, color);
        let mut text: Vec<_> = caption.encode_utf16().collect();
        let _ = DrawTextW(
            dc,
            &mut text,
            &mut bounds,
            alignment | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = SelectObject(dc, font);
    }
}

unsafe fn draw_meter(dc: HDC, r: RECT, state: &Panel, dpi: f32) {
    const COUNT: i32 = 35;
    let mid = (r.top + r.bottom) / 2;
    let usable = (r.right - r.left) as f32 * 0.83;
    let start = (r.right + r.left) as f32 / 2. - usable / 2.;
    let active =
        state.dictation_active && !state.dictation_paused && state.dictation_status == "Слушаю…";
    unsafe {
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        for index in 0..COUNT {
            let x = start + usable * index as f32 / (COUNT - 1) as f32;
            let phase = 2. * index as f32 / (COUNT - 1) as f32 - 1.;
            let envelope = (1. - phase.abs()).powf(1.4);
            let variation = [0.92, 0.69, 1., 0.61, 0.81][index.min(COUNT - 1 - index) as usize % 5];
            let amplitude = if active {
                state.dictation_level.sqrt()
            } else {
                0.
            };
            let half = (dpi + amplitude * envelope * variation * (r.bottom - r.top) as f32 * 0.46)
                .round() as i32;
            let gray = (if active {
                80. + 174. * envelope
            } else {
                43. + 53. * envelope
            }) as u32;
            let thickness = (2. * dpi).round().max(1.) as i32;
            let _ = SetDCBrushColor(dc, COLORREF(gray * 0x010101));
            let _ = RoundRect(
                dc,
                x.round() as i32,
                mid - half,
                x.round() as i32 + thickness,
                mid + half,
                thickness,
                thickness,
            );
        }
        let _ = SelectObject(dc, brush);
        let _ = SelectObject(dc, pen);
    }
}

#[cfg(test)]
mod tests {
    use super::{artwork_side, control_layout};

    #[test]
    fn player_keeps_artwork_timeline_and_controls_separate() {
        let overlaps = |a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)| {
            a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
        };
        for width in [218, 280, 365, 440] {
            for height in [174, 192, 224, 285] {
                let side = artwork_side(width, height);
                let elements = control_layout(width, height);
                for (index, &rect) in elements.iter().enumerate() {
                    assert!(rect.0 >= 0 && rect.1 >= 0);
                    assert!(rect.0 + rect.2 <= width && rect.1 + rect.3 <= height);
                    assert!(
                        !overlaps(rect, (16, 16, side, side)),
                        "artwork overlaps {index}"
                    );
                    for &next in &elements[index + 1..] {
                        assert!(
                            !overlaps(rect, next),
                            "controls overlap at {width} × {height}"
                        );
                    }
                }
            }
        }
    }
}

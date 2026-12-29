use super::*;

pub(super) const PREFIX: &str = "Озвучивается: ";

pub(super) fn label_range(word: &Option<Range<usize>>) -> Option<Range<usize>> {
    word.as_ref()
        .map(|range| range.start + PREFIX.len()..range.end + PREFIX.len())
}

pub(super) fn draw(window: HWND, item: &DRAWITEMSTRUCT, state: &Panel) {
    crate::ui_theme::buffered_control(item.hDC, item.rcItem, |dc, mut area| unsafe {
        if matches!(state.page, Page::Home | Page::Conversation | Page::History) {
            paint_card_under_control(window, item.hwndItem, dc, state.bounds[1], true);
        } else {
            let _ = FillRect(dc, &area, state.field);
        }
        let mut units = [0u16; 1024];
        let count = GetWindowTextW(item.hwndItem, &mut units).max(0) as usize;
        let units = &mut units[..count];
        let font = crate::typography::at(window, lex_capsule::typography::Role::Caption);
        let old_font = SelectObject(dc, font);
        let _ = SetBkMode(dc, TRANSPARENT);
        let text = String::from_utf16_lossy(units);
        let base = if text.starts_with(PREFIX) { MUTED } else { FG };
        let _ = SetTextColor(dc, base);
        let utf16 = |mark: &Range<usize>| {
            let prefix = text.get(..mark.start)?.encode_utf16().count();
            let word = text.get(mark.clone())?.encode_utf16().count();
            Some(prefix..prefix + word)
        };
        if let Some(anchor) = state.spoken_anchor.as_ref().and_then(utf16) {
            let mut through = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &units[..anchor.end], &mut through);
            let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
            let margin = 12 * dpi / 96;
            let shift = (through.cx + margin - (area.right - area.left)).max(0);
            let x = area.left - shift;
            let y = (area.top + area.bottom - through.cy) / 2;
            let _ = ExtTextOutW(
                dc,
                x,
                y,
                ETO_CLIPPED,
                Some(&area),
                PCWSTR(units.as_ptr()),
                count as u32,
                None,
            );
            if let Some(mark) = state.spoken_mark.as_ref().and_then(utf16) {
                let mut before = SIZE::default();
                let _ = GetTextExtentPoint32W(dc, &units[..mark.start], &mut before);
                let _ = SetTextColor(dc, FG);
                let highlighted = &units[mark];
                let _ = ExtTextOutW(
                    dc,
                    x + before.cx,
                    y,
                    ETO_CLIPPED,
                    Some(&area),
                    PCWSTR(highlighted.as_ptr()),
                    highlighted.len() as u32,
                    None,
                );
            }
        } else {
            let _ = DrawTextW(
                dc,
                units,
                &mut area,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
        let _ = SelectObject(dc, old_font);
    });
}

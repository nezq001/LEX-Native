use std::mem::size_of;
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW, MSAAMENUINFO, MSAA_MENU_SIG},
            Controls::{
                DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_DISABLED, ODS_GRAYED, ODS_SELECTED, ODT_MENU,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
};

const SUBCLASS: usize = 0x4c_4d;

pub(crate) struct Item<'a> {
    pub id: u32,
    pub label: &'a str,
    pub enabled: bool,
}

struct Label {
    id: u32,
    text: Vec<u16>,
    accessibility: MSAAMENUINFO,
}

struct Style {
    labels: Vec<Label>,
    width: u32,
    dpi: u32,
    font: HFONT,
}

impl Label {
    fn new(item: &Item<'_>) -> Self {
        let mut text: Vec<_> = item.label.encode_utf16().chain([0]).collect();
        Self {
            id: item.id,
            accessibility: MSAAMENUINFO {
                dwMSAASignature: MSAA_MENU_SIG as u32,
                cchWText: (text.len() - 1) as u32,
                pszWText: PWSTR(text.as_mut_ptr()),
            },
            text,
        }
    }

    fn text(&self) -> &[u16] {
        &self.text[..self.text.len() - 1]
    }

    fn data(&self) -> usize {
        &self.accessibility as *const MSAAMENUINFO as usize
    }
}

impl Style {
    fn new(window: HWND, items: &[Item<'_>]) -> Self {
        let dpi = crate::ui_theme::window_dpi(window).max(96);
        let font = lex_capsule::typography::font(lex_capsule::typography::Role::Button, dpi);
        let labels: Vec<_> = items.iter().map(Label::new).collect();
        let mut width = px(dpi, 148);
        unsafe {
            let dc = GetDC(window);
            if dc.0 != 0 {
                let previous = SelectObject(dc, font);
                for label in &labels {
                    let mut size = SIZE::default();
                    if !label.text().is_empty()
                        && GetTextExtentPoint32W(dc, label.text(), &mut size).as_bool()
                    {
                        width = width.max(size.cx + px(dpi, 32));
                    }
                }
                let _ = SelectObject(dc, previous);
                let _ = ReleaseDC(window, dc);
            }
        }
        Self {
            labels,
            width: width.min(px(dpi, 410)) as u32,
            dpi,
            font,
        }
    }
}

fn px(dpi: u32, dip: i32) -> i32 {
    (dip * dpi as i32 + 48) / 96
}

pub(crate) fn track(
    owner: HWND,
    anchor: POINT,
    align: TRACK_POPUP_MENU_FLAGS,
    items: &[Item<'_>],
) -> i32 {
    if items.is_empty() {
        return 0;
    }
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let style = Style::new(owner, items);
        let mut contrast = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        let allow_custom = SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some((&mut contrast as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && contrast.dwFlags.0 & HCF_HIGHCONTRASTON.0 == 0;
        let custom = allow_custom
            && SetWindowSubclass(
                owner,
                Some(owner_proc),
                SUBCLASS,
                &style as *const Style as usize,
            )
            .as_bool();
        let brush = if custom {
            let brush = CreateSolidBrush(crate::ui_theme::SURFACE);
            let _ = SetMenuInfo(
                menu,
                &MENUINFO {
                    cbSize: size_of::<MENUINFO>() as u32,
                    fMask: MIM_BACKGROUND,
                    hbrBack: brush,
                    ..Default::default()
                },
            );
            brush
        } else {
            HBRUSH::default()
        };
        for (item, label) in items.iter().zip(&style.labels) {
            let flags = if item.enabled {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            let native_text: Vec<_> = item
                .label
                .replace('&', "&&")
                .encode_utf16()
                .chain([0])
                .collect();
            if AppendMenuW(menu, flags, item.id as usize, PCWSTR(native_text.as_ptr())).is_ok()
                && custom
            {
                let _ = SetMenuItemInfoW(
                    menu,
                    item.id,
                    false,
                    &MENUITEMINFOW {
                        cbSize: size_of::<MENUITEMINFOW>() as u32,
                        fMask: MIIM_FTYPE | MIIM_DATA,
                        fType: MFT_OWNERDRAW,
                        dwItemData: label.data(),
                        ..Default::default()
                    },
                );
            }
        }
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | align,
            anchor.x,
            anchor.y,
            0,
            owner,
            None,
        );
        let _ = DestroyMenu(menu);
        if custom {
            let _ = RemoveWindowSubclass(owner, Some(owner_proc), SUBCLASS);
            if brush.0 != 0 {
                let _ = DeleteObject(brush);
            }
        }
        chosen.0
    }
}

unsafe extern "system" fn owner_proc(
    window: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    // The style remains live for the complete modal TrackPopupMenu call.
    let style = unsafe { &*(data as *const Style) };
    match msg {
        WM_MEASUREITEM if l.0 != 0 && w.0 == 0 => {
            let item = unsafe { &mut *(l.0 as *mut MEASUREITEMSTRUCT) };
            if item.CtlType == ODT_MENU
                && style
                    .labels
                    .iter()
                    .any(|label| label.id == item.itemID && label.data() == item.itemData)
            {
                item.itemWidth = style.width;
                item.itemHeight = px(style.dpi, 32) as u32;
                return LRESULT(1);
            }
        }
        WM_DRAWITEM if l.0 != 0 && w.0 == 0 => {
            let item = unsafe { &*(l.0 as *const DRAWITEMSTRUCT) };
            if item.CtlType == ODT_MENU {
                if let Some(label) = style
                    .labels
                    .iter()
                    .find(|label| label.id == item.itemID && label.data() == item.itemData)
                {
                    paint(item, label, style);
                    return LRESULT(1);
                }
            }
        }
        WM_NCDESTROY => {
            let _ = unsafe { RemoveWindowSubclass(window, Some(owner_proc), SUBCLASS) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(window, msg, w, l) }
}

fn paint(item: &DRAWITEMSTRUCT, label: &Label, style: &Style) {
    use crate::ui_theme::{HOVER, MUTED, SURFACE, TEXT};
    let bounds = item.rcItem;
    let dc = item.hDC;
    let px = |dip| px(style.dpi, dip);
    let disabled = item.itemState.0 & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        let brush = HBRUSH(GetStockObject(DC_BRUSH).0);
        let _ = SetDCBrushColor(dc, SURFACE);
        let _ = FillRect(dc, &bounds, brush);
        if item.itemState.0 & ODS_SELECTED.0 != 0 && !disabled {
            let _ = SelectObject(dc, brush);
            let _ = SelectObject(dc, GetStockObject(NULL_PEN));
            let _ = SetDCBrushColor(dc, HOVER);
            let _ = RoundRect(
                dc,
                bounds.left + px(3),
                bounds.top + px(2),
                bounds.right - px(3),
                bounds.bottom - px(2),
                px(12),
                px(12),
            );
        }
        let _ = SelectObject(dc, style.font);
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, if disabled { MUTED } else { TEXT });
        let mut text = label.text().to_vec();
        if !text.is_empty() {
            let mut rect = RECT {
                left: bounds.left + px(14),
                right: bounds.right - px(12),
                ..bounds
            };
            let _ = DrawTextW(
                dc,
                &mut text,
                &mut rect,
                DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
        }
        let _ = RestoreDC(dc, saved);
    }
}

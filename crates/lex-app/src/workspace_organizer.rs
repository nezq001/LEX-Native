use super::{
    draw_keyboard_focus, draw_sidebar_icon, wide, HEADER_NOTICE, ORGANIZER, ORGANIZER_DONE_ICON,
    SECOND_ACTION, THIRD_ACTION,
};
use crate::{
    actions::{Item, Kind},
    typography,
    ui_theme::{self, DIVIDER, MUTED, SURFACE, TEXT},
};
use lex_capsule::typography::Role;
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        Controls::{DRAWITEMSTRUCT, ODS_SELECTED},
        Input::KeyboardAndMouse::VK_SPACE,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

pub(super) const CONTROL: usize = 437;
pub(super) const ROW_HEIGHT: i32 = 46;

pub(super) const CHECK_TASK: u32 = WM_APP + 49;
const CHECK_SUBCLASS: usize = 0x4c_43;
const PRESS: windows::core::PCWSTR = windows::core::w!("LEX.OrganizerCheckPress");

pub(super) fn install(list: HWND) {
    unsafe {
        let _ = SetWindowSubclass(list, Some(checkbox_proc), CHECK_SUBCLASS, 0);
    }
}

fn checkbox_hit(list: HWND, point: LPARAM) -> Option<usize> {
    let x = i32::from(point.0 as i16);
    let dpi = ui_theme::window_dpi(list).max(96) as i32;
    if !(0..(42 * dpi + 48) / 96).contains(&x) {
        return None;
    }
    unsafe {
        let hit = SendMessageW(list, LB_ITEMFROMPOINT, WPARAM(0), point).0 as u32;
        if hit >> 16 != 0 {
            return None;
        }
        let row = (hit & 0xffff) as usize;
        let y = i32::from((point.0 >> 16) as i16);
        let mut bounds = RECT::default();
        let result = SendMessageW(
            list,
            LB_GETITEMRECT,
            WPARAM(row),
            LPARAM(&mut bounds as *mut RECT as isize),
        );
        (result.0 >= 0 && (bounds.top..bounds.bottom).contains(&y)).then_some(row)
    }
}

unsafe extern "system" fn checkbox_proc(
    list: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_LBUTTONDOWN => {
                let _ = RemovePropW(list, PRESS);
                if let Some(row) = checkbox_hit(list, l) {
                    let _ = SetPropW(list, PRESS, HANDLE(row as isize + 1));
                }
            }
            WM_LBUTTONUP => {
                let pressed = RemovePropW(list, PRESS);
                let result = DefSubclassProc(list, msg, w, l);
                if let Some(row) = checkbox_hit(list, l) {
                    if pressed.is_ok_and(|value| value.0 == row as isize + 1) {
                        SendMessageW(GetParent(list), CHECK_TASK, WPARAM(row), LPARAM(0));
                    }
                }
                return result;
            }
            WM_KEYDOWN if w.0 == usize::from(VK_SPACE.0) => {
                if l.0 & (1 << 30) == 0 {
                    let selected = SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    if selected >= 0 {
                        SendMessageW(
                            GetParent(list),
                            CHECK_TASK,
                            WPARAM(selected as usize),
                            LPARAM(0),
                        );
                    }
                }
                return LRESULT(0);
            }
            WM_CANCELMODE | WM_CAPTURECHANGED => {
                let _ = RemovePropW(list, PRESS);
            }
            WM_NCDESTROY => {
                let _ = RemovePropW(list, PRESS);
                let _ = RemoveWindowSubclass(list, Some(checkbox_proc), CHECK_SUBCLASS);
            }
            _ => {}
        }
        DefSubclassProc(list, msg, w, l)
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) items: Vec<Item>,
    pub(super) notice: Option<String>,
}

pub(super) enum Row {
    Entry(Item),
    Notice(String),
    Empty,
}

impl Row {
    pub(super) fn from_snapshot(snapshot: &Snapshot) -> Vec<Self> {
        let mut rows = Vec::with_capacity(snapshot.items.len() + 1);
        if let Some(notice) = &snapshot.notice {
            rows.push(Self::Notice(notice.clone()));
        }
        for kind in [Kind::Task, Kind::Note, Kind::Reminder] {
            rows.extend(
                snapshot
                    .items
                    .iter()
                    .rev()
                    .filter(|item| item.kind == kind)
                    .cloned()
                    .map(Self::Entry),
            );
        }
        if rows.is_empty() {
            rows.push(Self::Empty);
        }
        rows
    }

    fn title(&self) -> &str {
        match self {
            Self::Entry(item) => &item.text,
            Self::Notice(text) => text,
            Self::Empty => "Список пока пуст",
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Entry(item) => match (item.kind, item.done) {
                (Kind::Task, false) => "Задача",
                (Kind::Task, true) => "Задача завершена",
                (Kind::Note, _) => "Заметка",
                (Kind::Reminder, false) => "Напоминание",
                (Kind::Reminder, true) => "Напоминание отправлено",
            },
            Self::Notice(_) => "",
            Self::Empty => "Добавьте первую задачу или заметку",
        }
    }

    fn icon(&self) -> usize {
        match self {
            Self::Entry(item) => match item.kind {
                Kind::Task if item.done => ORGANIZER_DONE_ICON,
                Kind::Task => THIRD_ACTION,
                Kind::Note => SECOND_ACTION,
                Kind::Reminder => HEADER_NOTICE,
            },
            Self::Notice(_) => HEADER_NOTICE,
            Self::Empty => ORGANIZER,
        }
    }

    pub(super) fn id(&self) -> Option<u64> {
        match self {
            Self::Entry(item) => Some(item.id),
            _ => None,
        }
    }

    pub(super) fn open_task_id(&self) -> Option<u64> {
        match self {
            Self::Entry(item) if item.kind == Kind::Task && !item.done => Some(item.id),
            _ => None,
        }
    }

    pub(super) fn accessible_text(&self) -> String {
        match self.id() {
            Some(id) if self.open_task_id().is_some() => {
                format!("{}. Задача #{id}. Пробел — завершить.", self.title())
            }
            Some(id) => format!("{}. {} #{id}", self.title(), self.description()),
            None if self.description().is_empty() => self.title().to_owned(),
            None => format!("{}. {}", self.title(), self.description()),
        }
    }
}

pub(super) fn selected(list: HWND, rows: &[Row]) -> Option<&Row> {
    let index = unsafe { SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    rows.get(usize::try_from(index).ok()?)
}

pub(super) fn populate(list: HWND, rows: &[Row], selected_id: Option<u64>) {
    unsafe {
        // Update only on snapshot changes and keep the keyboard selection on the same record.
        let top = SendMessageW(list, LB_GETTOPINDEX, WPARAM(0), LPARAM(0))
            .0
            .max(0);
        SendMessageW(list, WM_SETREDRAW, WPARAM(0), LPARAM(0));
        SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        for row in rows {
            let caption = wide(&row.accessible_text());
            SendMessageW(
                list,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(caption.as_ptr() as isize),
            );
        }
        if let Some(id) = selected_id {
            if let Some(index) = rows.iter().position(|row| row.id() == Some(id)) {
                SendMessageW(list, LB_SETCURSEL, WPARAM(index), LPARAM(0));
            }
        }
        SendMessageW(
            list,
            LB_SETTOPINDEX,
            WPARAM((top as usize).min(rows.len().saturating_sub(1))),
            LPARAM(0),
        );
        SendMessageW(list, WM_SETREDRAW, WPARAM(1), LPARAM(0));
        let _ = InvalidateRect(list, None, true);
    }
}

pub(super) fn draw(item: &DRAWITEMSTRUCT, rows: &[Row]) {
    unsafe {
        let area = item.rcItem;
        let brush = HBRUSH(GetStockObject(DC_BRUSH).0);
        let _ = SetDCBrushColor(item.hDC, SURFACE);
        let _ = FillRect(item.hDC, &area, brush);
        let Some(row) = rows.get(item.itemID as usize) else {
            return;
        };
        let dpi = ui_theme::window_dpi(item.hwndItem).max(96) as i32;
        let px = |dip: i32| (dip * dpi + 48) / 96;
        if item.itemState.0 & ODS_SELECTED.0 != 0 {
            let mut face = area;
            let _ = InflateRect(&mut face, -px(2), -px(2));
            ui_theme::card_surface(item.hDC, face, px(17), true);
        } else if (item.itemID as usize) + 1 < rows.len() {
            let divider = RECT {
                left: area.left + px(46),
                right: area.right - px(11),
                top: area.bottom - px(1),
                ..area
            };
            let _ = SetDCBrushColor(item.hDC, DIVIDER);
            let _ = FillRect(item.hDC, &divider, brush);
        }
        let badge = RECT {
            left: area.left + px(7),
            right: area.left + px(39),
            top: area.top + px(7),
            bottom: area.bottom - px(7),
        };
        ui_theme::card_surface(item.hDC, badge, px(13), true);
        draw_sidebar_icon(item.hDC, row.icon(), badge, dpi, TEXT);

        let label = |text: &str, mut rect: RECT, role, color, align| {
            let old = SelectObject(item.hDC, typography::at(item.hwndItem, role));
            let _ = SetTextColor(item.hDC, color);
            let mut text: Vec<_> = text.encode_utf16().collect();
            let _ = DrawTextW(
                item.hDC,
                &mut text,
                &mut rect,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX | align,
            );
            let _ = SelectObject(item.hDC, old);
        };
        let _ = SetBkMode(item.hDC, TRANSPARENT);
        let end = area.right - px(if row.id().is_some() { 72 } else { 9 });
        let body = RECT {
            left: area.left + px(48),
            right: end,
            top: area.top + px(4),
            bottom: area.bottom - px(20),
        };
        label(
            row.title(),
            if row.description().is_empty() {
                RECT {
                    top: area.top,
                    bottom: area.bottom,
                    ..body
                }
            } else {
                body
            },
            Role::Emphasis,
            TEXT,
            DT_LEFT,
        );
        if !row.description().is_empty() {
            label(
                row.description(),
                RECT {
                    top: area.top + px(23),
                    bottom: area.bottom - px(3),
                    ..body
                },
                Role::Caption,
                MUTED,
                DT_LEFT,
            );
        }
        if let Some(id) = row.id() {
            label(
                &format!("#{id}"),
                RECT {
                    left: end + px(4),
                    right: area.right - px(12),
                    ..area
                },
                Role::Caption,
                MUTED,
                DT_RIGHT,
            );
        }
        draw_keyboard_focus(item, px(20), px(2));
    }
}

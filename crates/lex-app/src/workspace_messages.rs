use std::{
    cell::RefCell,
    collections::HashMap,
    ops::Range,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        Controls::{
            RichEdit::{CHARRANGE, EM_GETSCROLLPOS, EM_GETTEXTRANGE, EM_SETSCROLLPOS, TEXTRANGEW},
            DRAWITEMSTRUCT, EM_GETRECT, EM_GETSEL, EM_LINEFROMCHAR, EM_LINEINDEX, EM_LINELENGTH,
            EM_SETRECTNP, EM_SETSEL, ODS_DISABLED, ODS_SELECTED,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

use super::{
    COMPOSE_ADD, COMPOSE_COMMAND, COMPOSE_MENTION, COPY_REPLY, FIELD, POSITION_REPLY_ACTIONS, SEND,
    STOP_REPLY,
};
use windows::core::{w, PCWSTR};

pub(super) fn configure_date_picker(control: HWND) {
    use windows::Win32::UI::Controls::DTM_SETFORMATW;
    unsafe {
        SendMessageW(
            control,
            DTM_SETFORMATW,
            WPARAM(0),
            LPARAM(w!("yyyy-MM-dd").as_ptr() as isize),
        );
    }
    clear_date_picker(control);
}

pub(super) fn clear_date_picker(control: HWND) {
    use windows::Win32::UI::Controls::{DTM_SETSYSTEMTIME, GDT_NONE};
    unsafe {
        SendMessageW(
            control,
            DTM_SETSYSTEMTIME,
            WPARAM(GDT_NONE.0 as usize),
            LPARAM(0),
        );
    }
}

pub(super) fn read_date_picker(control: HWND) -> Result<Option<u64>, ()> {
    use windows::Win32::UI::Controls::{DTM_GETSYSTEMTIME, GDT_NONE, GDT_VALID};
    let mut date = SYSTEMTIME::default();
    let status = unsafe {
        SendMessageW(
            control,
            DTM_GETSYSTEMTIME,
            WPARAM(0),
            LPARAM((&mut date as *mut SYSTEMTIME) as isize),
        )
    }
    .0;
    if status == GDT_NONE.0 as isize {
        return Ok(None);
    }
    if status != GDT_VALID.0 as isize {
        return Err(());
    }
    super::parse_date(&format!(
        "{:04}-{:02}-{:02}",
        date.wYear, date.wMonth, date.wDay
    ))
}

const SUBCLASS_ID: usize = 0x4c65;
const MESSAGE_ROWS: windows::core::PCWSTR = windows::core::w!("LEX.Workspace.MessageRows");

#[derive(Clone, Copy, PartialEq, Eq)]
struct Row {
    start: i32,
    body_start: i32,
    next_start: Option<i32>,
    end: i32,
    assistant: bool,
}

#[derive(Default)]
struct Transcript {
    rows: Vec<Row>,
    entering: Vec<IncomingWord>,
    layout_width: i32,
    buffers: Option<TranscriptBuffers>,
}

struct TranscriptBuffers {
    size: SIZE,
    text: Canvas,
    composed: Canvas,
    edge: Option<Canvas>,
}

struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    original: HGDIOBJ,
    bits: *mut u32,
}

impl Canvas {
    fn new(target: HDC, size: SIZE) -> Option<Self> {
        unsafe {
            let dc = CreateCompatibleDC(target);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size.cx,
                    biHeight: -size.cy,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(target, &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            let original = SelectObject(dc, bitmap);
            Some(Self {
                dc,
                bitmap,
                original,
                bits: bits.cast(),
            })
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.original);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

pub(super) fn install(editor: HWND) {
    let ranges = Box::into_raw(Box::new(Transcript::default()));
    unsafe {
        if SetPropW(editor, MESSAGE_ROWS, HANDLE(ranges as isize)).is_err()
            || !SetWindowSubclass(editor, Some(editor_proc), SUBCLASS_ID, ranges as usize).as_bool()
        {
            let _ = RemovePropW(editor, MESSAGE_ROWS);
            drop(Box::from_raw(ranges));
        }
    }
}

struct IncomingWord {
    range: Range<i32>,
    start: Instant,
}

fn queue_words(
    words: &mut Vec<IncomingWord>,
    draft: &str,
    previous: i32,
    mut end: i32,
    now: Instant,
) {
    if previous == 0 {
        words.clear();
    }
    let first_new = words.len();
    let mut rest = draft;
    // An engine can deliver several words at once. Never queue a whole paragraph.
    while end > previous && !rest.is_empty() && words.len() - first_new < 4 {
        let trimmed = rest.trim_end();
        end -= super::caption_units(&rest[trimmed.len()..]);
        if end <= previous || trimmed.is_empty() {
            break;
        }
        let word = trimmed.split_whitespace().next_back().unwrap_or_default();
        if word.is_empty() {
            break;
        }
        let at = end - super::caption_units(word);
        if at < previous {
            if let Some(last) = words.iter_mut().find(|w| w.range.start == at) {
                last.range.end = end;
            }
            break;
        }
        words.push(IncomingWord {
            range: at..end,
            start: now,
        });
        rest = &trimmed[..trimmed.len() - word.len()];
        end = at;
    }
    words[first_new..].reverse();
    if words.len() > first_new {
        // A new burst can arrive before the previous stagger has finished.
        for word in &mut words[..first_new] {
            word.start = word.start.min(now);
        }
        for (i, word) in words[first_new..].iter_mut().enumerate() {
            word.start += Duration::from_millis(70 * i as u64);
        }
    }
}

#[test]
fn streamed_fragments_keep_the_word_clock_and_use_rich_edit_offsets() {
    let now = Instant::now();
    let mut words = Vec::new();
    queue_words(&mut words, "Кэ", 0, 6, now);
    queue_words(
        &mut words,
        "Кэш и\r\n🪐",
        6,
        12,
        now + Duration::from_millis(30),
    );
    assert_eq!(words[0].range, 4..7);
    assert_eq!(words[0].start, now);
    assert_eq!(words[1].range, 8..9);
    assert_eq!(words[2].range, 10..12);
    assert_eq!(words[2].start - words[1].start, Duration::from_millis(70));
    queue_words(&mut words, "Новый", 0, 9, now);
    assert_eq!(words.len(), 1);
    queue_words(&mut words, "a b c d", 0, 7, now);
    queue_words(
        &mut words,
        "a b c d e f",
        7,
        11,
        now + Duration::from_millis(120),
    );
    assert_eq!(words.len(), 6);
    assert!(words.windows(2).all(|w| w[0].start <= w[1].start));
    assert_eq!(words[4].start - now, Duration::from_millis(120));
}

pub(super) fn update(
    editor: HWND,
    speakers: &[(i32, i32, bool)],
    draft: Option<i32>,
    end: i32,
    stream: Option<(&str, i32)>,
) {
    let mut rows: Vec<_> = speakers
        .iter()
        .map(|&(start, header_end, assistant)| Row {
            start,
            body_start: header_end + 1,
            next_start: None,
            end,
            assistant,
        })
        .collect();
    if let Some(start) = draft {
        rows.push(Row {
            start,
            body_start: start + 4,
            next_start: None,
            end,
            assistant: true,
        });
    }
    for index in 1..rows.len() {
        rows[index - 1].next_start = Some(rows[index].start);
        rows[index - 1].end = (rows[index].start - 2).max(rows[index - 1].start);
    }
    unsafe {
        let reference = GetPropW(editor, MESSAGE_ROWS);
        if reference.0 != 0 {
            let transcript = &mut *(reference.0 as *mut Transcript);
            if let Some((text, previous)) = stream {
                queue_words(
                    &mut transcript.entering,
                    text,
                    previous,
                    end,
                    Instant::now(),
                );
                if !transcript.entering.is_empty() && SetTimer(editor, SUBCLASS_ID, 16, None) == 0 {
                    transcript.entering.clear();
                }
            } else {
                transcript.entering.clear();
                let _ = KillTimer(editor, SUBCLASS_ID);
            }
            if transcript.rows != rows {
                transcript.rows = rows;
                let _ = InvalidateRect(editor, None, false);
            }
        }
    }
}

unsafe extern "system" fn editor_proc(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    reference: usize,
) -> LRESULT {
    let transcript = reference as *mut Transcript;
    unsafe {
        match message {
            WM_TIMER if w.0 == SUBCLASS_ID => {
                let now = Instant::now();
                let words = &mut (*transcript).entering;
                words.retain(|word| {
                    now.saturating_duration_since(word.start) < lex_capsule::motion::WORD_ENTRANCE
                });
                if words.is_empty() {
                    let _ = KillTimer(window, SUBCLASS_ID);
                }
                let _ = InvalidateRect(window, None, false);
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                let _ = KillTimer(window, SUBCLASS_ID);
                let _ = RemovePropW(window, MESSAGE_ROWS);
                let _ = RemoveWindowSubclass(window, Some(editor_proc), SUBCLASS_ID);
                drop(Box::from_raw(transcript));
            }
            WM_PAINT if !(*transcript).rows.is_empty() => {
                // Native scrolling can move pixels from the previous composite. Paint
                // the entire frame even when RichEdit invalidates only an exposed strip.
                let _ = InvalidateRect(window, None, false);
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &mut paint);
                compose(window, dc, &mut *transcript);
                let _ = EndPaint(window, &paint);
                return LRESULT(0);
            }
            WM_PRINTCLIENT if !(*transcript).rows.is_empty() && w.0 != 0 => {
                compose(window, HDC(w.0 as isize), &mut *transcript);
                return LRESULT(0);
            }
            WM_ERASEBKGND if !(*transcript).rows.is_empty() => return LRESULT(1),
            WM_CONTEXTMENU if !(*transcript).rows.is_empty() => {
                if let Some((screen, value)) = message_at(window, &(*transcript).rows, l) {
                    let owner = GetParent(window);
                    if context_menu(owner, screen, &[w!("Копировать сообщение")]) == 1
                    {
                        copy_notice(owner, &value);
                    }
                    return LRESULT(0);
                }
            }
            WM_SIZE => {
                let result = DefSubclassProc(window, message, w, l);
                let mut client = RECT::default();
                let _ = GetClientRect(window, &mut client);

                if client.bottom > 12 {
                    let mut format = RECT::default();
                    SendMessageW(
                        window,
                        EM_GETRECT,
                        WPARAM(0),
                        LPARAM((&mut format as *mut RECT) as isize),
                    );
                    let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
                    format.top = (5 * dpi + 48) / 96;
                    format.bottom = (client.bottom - (5 * dpi + 48) / 96).max(format.top + 1);
                    SendMessageW(
                        window,
                        EM_SETRECTNP,
                        WPARAM(0),
                        LPARAM((&format as *const RECT) as isize),
                    );
                }
                if client.right > 0 && (*transcript).layout_width != client.right {
                    (*transcript).layout_width = client.right;
                    reflow(window, &(*transcript).rows);
                }

                // Resizing a native child can retain pixels from its old layout.
                let _ = InvalidateRect(window, None, true);
                return result;
            }
            WM_MOUSEWHEEL | WM_VSCROLL | WM_KEYUP => {
                let result = DefSubclassProc(window, message, w, l);
                // RichEdit scrolls existing pixels, but the backdrop and bubbles are composited.
                let _ = RedrawWindow(window, None, None, RDW_INVALIDATE | RDW_UPDATENOW);
                let _ = PostMessageW(
                    GetParent(window),
                    POSITION_REPLY_ACTIONS,
                    WPARAM(0),
                    LPARAM(0),
                );
                return result;
            }
            _ => {}
        }
        DefSubclassProc(window, message, w, l)
    }
}

pub(super) fn menu_point(control: HWND, packed: LPARAM) -> (POINT, bool) {
    let keyboard = packed.0 == -1;
    let mut point = POINT {
        x: (packed.0 as u16 as i16).into(),
        y: ((packed.0 >> 16) as u16 as i16).into(),
    };
    if keyboard {
        point = POINT { x: 12, y: 26 };
        unsafe {
            let _ = ClientToScreen(control, &mut point);
        }
    }
    (point, keyboard)
}

pub(super) fn context_menu(window: HWND, point: POINT, labels: &[PCWSTR]) -> i32 {
    use crate::dark_menu::{self, Item};
    let labels: Vec<_> = labels
        .iter()
        .map(|label| String::from_utf16_lossy(unsafe { label.as_wide() }))
        .collect();
    let items: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| Item {
            id: index as u32 + 1,
            label,
            enabled: true,
        })
        .collect();
    dark_menu::track(window, point, TPM_RIGHTBUTTON, &items)
}

fn message_at(editor: HWND, rows: &[Row], packed: LPARAM) -> Option<(POINT, String)> {
    use windows::Win32::UI::Controls::EM_CHARFROMPOS;
    let (screen, keyboard) = menu_point(editor, packed);
    let mut point = screen;
    unsafe {
        let offset = if keyboard {
            let mut position = 0u32;
            SendMessageW(
                editor,
                EM_GETSEL,
                WPARAM((&mut position as *mut u32) as usize),
                LPARAM(0),
            );
            // Ctrl+End can land in the space reserved for Copy.
            (position as i32).min(rows.last()?.end)
        } else {
            let _ = ScreenToClient(editor, &mut point);
            SendMessageW(
                editor,
                EM_CHARFROMPOS,
                WPARAM(0),
                LPARAM((&point as *const POINT) as isize),
            )
            .0 as i32
        };
        let row = rows
            .iter()
            .find(|row| row.start <= offset && offset <= row.end)?;
        if !keyboard {
            let mut client = RECT::default();
            GetClientRect(editor, &mut client).ok()?;
            let dpi = crate::ui_theme::window_dpi(editor).max(96) as i32;
            let bounds = message_bounds(editor, *row, client.right, |dip| (dip * dpi + 48) / 96);
            if !PtInRect(&bounds, point).as_bool() {
                return None;
            }
        }
        let count = row.end - row.body_start;
        if count < 1 {
            return None;
        }
        let mut buffer = vec![0u16; count as usize * 2 + 1];
        let range = TEXTRANGEW {
            chrg: CHARRANGE {
                cpMin: row.body_start,
                cpMax: row.end,
            },
            lpstrText: windows::core::PWSTR(buffer.as_mut_ptr()),
        };
        let copied = SendMessageW(
            editor,
            EM_GETTEXTRANGE,
            WPARAM(0),
            LPARAM((&range as *const TEXTRANGEW) as isize),
        )
        .0;
        let len = copied.clamp(0, buffer.len() as isize - 1) as usize;
        let value = String::from_utf16_lossy(&buffer[..len]);
        (!value.is_empty()).then_some((screen, value))
    }
}

#[cfg(test)]
pub(super) fn keyboard_message(editor: HWND) -> Option<String> {
    let state = unsafe { (GetPropW(editor, MESSAGE_ROWS).0 as *const Transcript).as_ref()? };
    message_at(editor, &state.rows, LPARAM(-1)).map(|(_, value)| value)
}

pub(super) fn copy_notice(window: HWND, value: &str) {
    let outcome = if crate::clipboard::put(value, window).is_ok() {
        "Скопировано"
    } else {
        "Буфер обмена недоступен"
    }
    .to_owned();
    unsafe {
        SendMessageW(
            window,
            super::INLINE_NOTICE,
            WPARAM(1),
            LPARAM((&outcome as *const String) as isize),
        );
    }
}

const EDGE_FADE: i32 = 14;
const DATE_BACKDROP: i32 = 46;

fn edge_alpha(distance: i32, depth: i32) -> u8 {
    let t = distance as f32 / (depth - 1).max(1) as f32;
    (255. * (1. - t * t * (3. - 2. * t))).round() as u8
}

#[test]
fn edge_fades_only_into_the_backdrop() {
    for depth in [14, 18, 21, 25, 28] {
        let ramp: Vec<_> = (0..depth).map(|i| edge_alpha(i, depth)).collect();
        assert_eq!((ramp[0], ramp.last()), (255, Some(&0)));
        assert!(ramp.windows(2).all(|w| w[0] >= w[1]));
    }
}

impl TranscriptBuffers {
    fn animate(&mut self, editor: HWND, words: &[IncomingWord], dpi: i32) {
        let now = Instant::now();
        let scale = dpi as f32 / 96.;
        let line = (19. * scale).round() as i32;
        let width = self.size.cx;
        let height = self.size.cy;
        if self.text.bits.is_null() || !unsafe { GdiFlush() }.as_bool() {
            return;
        }
        let (mut anchor, mut caret) = (0u32, 0u32);
        unsafe {
            SendMessageW(
                editor,
                EM_GETSEL,
                WPARAM((&mut anchor as *mut u32) as usize),
                LPARAM((&mut caret as *mut u32) as isize),
            );
        }
        for word in words {
            if anchor != caret
                && (anchor.min(caret) as i32) < word.range.end
                && (anchor.max(caret) as i32) > word.range.start
            {
                continue;
            }
            let start = character_position(editor, word.range.start);
            let end = character_position(editor, word.range.end);
            if start.y != end.y
                || start.y < 0
                || start.y >= height
                || start.x < 0
                || start.x >= width
            {
                continue;
            }
            let w = (end.x.min(width) - start.x).max(0) as u32;
            let h = line.min(height - start.y) as u32;
            if w == 0 || h == 0 {
                continue;
            }
            // The top-down 32-bit DIB is owned by this buffer. All GDI writes
            // have completed and no GDI calls run during the exclusive borrow.
            let bits = unsafe {
                std::slice::from_raw_parts_mut(self.text.bits, width as usize * height as usize)
            };
            let index = |x: u32, y: u32| {
                (start.y as usize + y as usize) * width as usize + start.x as usize + x as usize
            };
            let bg = FIELD.0 as u8;
            let mut ink = image::GrayImage::from_fn(w, h, |x, y| {
                image::Luma([(bits[index(x, y)] as u8).saturating_sub(bg)])
            });
            lex_capsule::motion::reveal_word(
                &mut ink,
                now.saturating_duration_since(word.start),
                scale,
            );
            for (x, y, value) in ink.enumerate_pixels() {
                bits[index(x, y)] = u32::from(bg.saturating_add(value[0])) * 0x010101;
            }
        }
    }
}

fn compose(window: HWND, target: HDC, transcript: &mut Transcript) {
    unsafe {
        let mut r = RECT::default();
        if target.is_invalid()
            || GetClientRect(window, &mut r).is_err()
            || r.right == 0
            || r.bottom == 0
        {
            return;
        }
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |dip: i32| (dip * dpi + 48) / 96;
        let size = SIZE {
            cx: r.right,
            cy: r.bottom,
        };
        if !transcript
            .buffers
            .as_ref()
            .is_some_and(|buffers| buffers.size == size)
        {
            transcript.buffers = Canvas::new(target, size).and_then(|text| {
                let composed = Canvas::new(target, size)?;
                Some(TranscriptBuffers {
                    size,
                    text,
                    composed,
                    edge: Canvas::new(
                        target,
                        SIZE {
                            cx: r.right,
                            cy: px(DATE_BACKDROP) + px(EDGE_FADE),
                        },
                    ),
                })
            });
        }
        let Some(buffers) = &mut transcript.buffers else {
            DefSubclassProc(
                window,
                WM_PRINTCLIENT,
                WPARAM(target.0 as usize),
                LPARAM(PRF_CLIENT as isize),
            );
            return;
        };
        let source = buffers.text.dc;
        let dc = buffers.composed.dc;
        let brush = CreateSolidBrush(FIELD);
        let _ = FillRect(source, &r, brush);
        DefSubclassProc(
            window,
            WM_PRINTCLIENT,
            WPARAM(source.0 as usize),
            LPARAM(PRF_CLIENT as isize),
        );
        if !transcript.entering.is_empty() {
            buffers.animate(window, &transcript.entering, dpi);
        }
        let _ = FillRect(dc, &r, brush);
        let day = super::paint_transcript_backdrop(window, dc);
        // Match the cards to the RichEdit viewport, including the rounded edges.
        let mut viewport = RECT::default();
        SendMessageW(
            window,
            EM_GETRECT,
            WPARAM(0),
            LPARAM((&mut viewport as *mut RECT) as isize),
        );
        let saved = SaveDC(dc);
        let top = (viewport.top - px(5)).max(0);
        let bottom = (viewport.bottom + px(5)).min(r.bottom);
        let depth = px(EDGE_FADE).min((bottom - top) / 3);
        let mut info = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_ALL,
            ..Default::default()
        };
        let scroll = depth > 0 && GetScrollInfo(window, SB_VERT, &mut info).is_ok();
        let above = scroll && info.nPos > info.nMin;
        let below = scroll && i64::from(info.nPos) + i64::from(info.nPage) <= i64::from(info.nMax);
        // Save the backdrop before drawing. The text buffer is still in use.
        let mut edges = [None, None];
        if above || below {
            if let Some(edge) = &buffers.edge {
                for (index, (active, y)) in [(above, top), (below, bottom - depth)]
                    .into_iter()
                    .enumerate()
                {
                    if active
                        && BitBlt(
                            edge.dc,
                            0,
                            index as i32 * px(DATE_BACKDROP),
                            r.right,
                            if index == 0 {
                                px(DATE_BACKDROP).min(r.bottom - y)
                            } else {
                                depth
                            },
                            dc,
                            0,
                            y,
                            SRCCOPY,
                        )
                        .is_ok()
                    {
                        edges[index] = Some(y);
                    }
                }
            }
        }
        if saved != 0 && viewport.bottom > viewport.top {
            let _ = IntersectClipRect(
                dc,
                0,
                viewport.top - px(5),
                r.right,
                viewport.bottom + px(5),
            );
        }
        let rows = &transcript.rows;
        let first = rows.partition_point(|row| character_position(window, row.end).y + px(27) < 0);

        for row in rows[first..].iter().copied() {
            let rect = message_bounds(window, row, r.right, px);
            if rect.top >= r.bottom {
                break;
            }
            if rect.bottom <= rect.top || rect.bottom <= top {
                continue;
            }
            let radius = 34;
            // Size the paint surface to the viewport for multi-screen replies.
            let visible = RECT {
                top: rect.top.max(-px(radius)),
                bottom: rect.bottom.min(r.bottom + px(radius)),
                ..rect
            };
            crate::ui_theme::lit_card_surface(
                dc,
                visible,
                px(radius),
                true,
                if row.assistant { 8. } else { 3. },
            );
            let (avatar_left, width, height) = if row.assistant {
                ((rect.left - px(65)).max(px(4)), 55, 18)
            } else {
                (rect.left + px(10), 31, 31)
            };
            let avatar = RECT {
                left: avatar_left,
                top: rect.top + px(10),
                right: avatar_left + px(width),
                bottom: rect.top + px(10 + height),
            };
            if avatar.bottom < rect.bottom {
                draw_avatar(dc, avatar, row.assistant, px);
            }
        }
        let _ = GdiTransparentBlt(
            dc, 0, 0, r.right, r.bottom, source, 0, 0, r.right, r.bottom, FIELD.0,
        );
        if saved != 0 {
            let _ = RestoreDC(dc, saved);
        }
        if let Some(edge) = &buffers.edge {
            for (index, y) in edges.into_iter().enumerate() {
                let Some(y) = y else { continue };
                for line in 0..depth {
                    let distance = if index == 0 { line } else { depth - 1 - line };
                    let _ = AlphaBlend(
                        dc,
                        0,
                        y + line,
                        r.right,
                        1,
                        edge.dc,
                        0,
                        index as i32 * px(DATE_BACKDROP) + line,
                        r.right,
                        1,
                        BLENDFUNCTION {
                            BlendOp: AC_SRC_OVER as u8,
                            BlendFlags: 0,
                            SourceConstantAlpha: edge_alpha(distance, depth),
                            AlphaFormat: 0,
                        },
                    );
                }
            }
        }
        let backdrop = buffers
            .edge
            .as_ref()
            .filter(|_| edges[0] == Some(0))
            .map(|edge| edge.dc);
        draw_conversation_labels(window, dc, r, day, backdrop);
        let _ = BitBlt(target, 0, 0, r.right, r.bottom, dc, 0, 0, SRCCOPY);
        let _ = DeleteObject(brush);
    }
}

fn reflow(editor: HWND, rows: &[Row]) {
    if rows.is_empty() {
        return;
    }
    let mut start = 0_u32;
    let mut end = 0_u32;
    let mut scroll = POINT::default();
    unsafe {
        SendMessageW(
            editor,
            EM_GETSEL,
            WPARAM((&mut start as *mut u32) as usize),
            LPARAM((&mut end as *mut u32) as isize),
        );
        SendMessageW(
            editor,
            EM_GETSCROLLPOS,
            WPARAM(0),
            LPARAM((&mut scroll as *mut POINT) as isize),
        );
        for row in rows {
            super::set_message_indent(editor, row.start, row.end, row.assistant);
        }
        SendMessageW(
            editor,
            EM_SETSEL,
            WPARAM(start as usize),
            LPARAM(end as isize),
        );
        SendMessageW(
            editor,
            EM_SETSCROLLPOS,
            WPARAM(0),
            LPARAM((&scroll as *const POINT) as isize),
        );
    }
}

pub(super) struct Viewport {
    start: u32,
    end: u32,
    scroll: POINT,
}

pub(super) fn preserved_view(editor: HWND) -> Option<Viewport> {
    unsafe {
        let mut saved = Viewport {
            start: 0,
            end: 0,
            scroll: POINT::default(),
        };
        SendMessageW(
            editor,
            EM_GETSEL,
            WPARAM((&mut saved.start as *mut u32) as usize),
            LPARAM((&mut saved.end as *mut u32) as isize),
        );
        let mut info = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_ALL,
            ..Default::default()
        };
        let reading_earlier = GetScrollInfo(editor, SB_VERT, &mut info).is_ok()
            && i64::from(info.nPos) + i64::from(info.nPage) + 10 < i64::from(info.nMax);
        if saved.start == saved.end && !reading_earlier {
            return None;
        }
        SendMessageW(
            editor,
            EM_GETSCROLLPOS,
            WPARAM(0),
            LPARAM((&mut saved.scroll as *mut POINT) as isize),
        );
        Some(saved)
    }
}

pub(super) fn restore_view(editor: HWND, saved: Viewport, end: i32) {
    unsafe {
        SendMessageW(
            editor,
            EM_SETSEL,
            WPARAM(saved.start.min(end as u32) as usize),
            LPARAM(saved.end.min(end as u32) as isize),
        );
        SendMessageW(
            editor,
            EM_SETSCROLLPOS,
            WPARAM(0),
            LPARAM((&saved.scroll as *const POINT) as isize),
        );
    }
}

// RichEdit 4.1 accepts a POINTL pointer and a UTF-16 offset for this message.
fn character_position(editor: HWND, index: i32) -> POINT {
    let mut position = POINT::default();
    unsafe {
        SendMessageW(
            editor,
            WM_USER + 38,
            WPARAM((&mut position as *mut POINT) as usize),
            LPARAM(index as isize),
        );
    }
    position
}

fn message_bounds(editor: HWND, row: Row, width: i32, px: impl Fn(i32) -> i32) -> RECT {
    let first = character_position(editor, row.start);
    let last = (row.end - 1).max(row.start);
    let last_position = character_position(editor, last);
    let left = (first.x - px(if row.assistant { 18 } else { 43 })).max(0);
    let maximum_right = width - px(if row.assistant { 18 } else { 3 });
    let first_line = unsafe {
        SendMessageW(
            editor,
            EM_LINEFROMCHAR,
            WPARAM(row.start as usize),
            LPARAM(0),
        )
    }
    .0;
    let last_line =
        unsafe { SendMessageW(editor, EM_LINEFROMCHAR, WPARAM(last as usize), LPARAM(0)) }.0;
    let right = if !row.assistant
        || first_line < 0
        || last_line < first_line
        || last_line - first_line > 24
    {
        maximum_right
    } else {
        let mut longest = last_position.x;
        for line in first_line..=last_line {
            let line_start =
                unsafe { SendMessageW(editor, EM_LINEINDEX, WPARAM(line as usize), LPARAM(0)) }.0;
            if line_start < 0 {
                continue;
            }
            let length = unsafe {
                SendMessageW(
                    editor,
                    EM_LINELENGTH,
                    WPARAM(line_start as usize),
                    LPARAM(0),
                )
            }
            .0;
            let line_end = (line_start + length.max(1) - 1).min(last as isize);
            longest = longest.max(character_position(editor, line_end as i32).x);
        }
        let minimum = if row.assistant && last_line - first_line >= 2 {
            (width * 69 / 100).max(px(169))
        } else {
            px(169)
        };
        (longest + px(22)).max(left + minimum).min(maximum_right)
    };
    RECT {
        left,
        top: first.y - px(5),
        right,
        bottom: card_bottom(
            first.y,
            last_position.y,
            row.next_start
                .map(|index| character_position(editor, index).y),
            px,
        ),
    }
}

fn card_bottom(first: i32, last: i32, next: Option<i32>, px: impl Fn(i32) -> i32) -> i32 {
    let bottom = (last + px(22)).max(first + px(32));
    // The next card starts five DIPs above its header. Keep a gap even
    // when RichEdit's measured lines are shorter than the design minimum.
    next.map_or(bottom, |y| bottom.min(y - px(8)))
}

#[test]
fn adjacent_cards_never_overlap_at_viewport_edges() {
    for scale in [96, 120, 144, 192] {
        let px = |v| (v * scale + 48) / 96;
        for y in [-200, -4, 0, 300] {
            let next = y + px(35);
            assert!(card_bottom(y, y + px(20), Some(next), px) < next - px(5));
            assert_eq!(card_bottom(y, y, None, px), y + px(32));
        }
    }
}

// The user card starts near the right edge for short turns and grows inward
// until it reaches the normal wrapping width.
pub(super) fn conversation_user_indent(
    editor: HWND,
    start: i32,
    end: i32,
    width: i32,
    dpi: i32,
) -> i32 {
    const LIMIT: usize = 384;
    let px = |dip| (dip * dpi + 48) / 96;
    let max_text = (width * 67 / 100 - px(66)).max(px(54));
    let min_text = px(102).min(max_text);
    let count = end.saturating_sub(start) as usize;
    let mut widest = max_text;
    if count != 0 && count <= LIMIT {
        let mut text = [0_u16; LIMIT * 2 + 1];
        let mut range = TEXTRANGEW {
            chrg: CHARRANGE {
                cpMin: start,
                cpMax: end,
            },
            lpstrText: windows::core::PWSTR(text.as_mut_ptr()),
        };
        unsafe {
            let copied = SendMessageW(
                editor,
                EM_GETTEXTRANGE,
                WPARAM(0),
                LPARAM((&mut range as *mut TEXTRANGEW) as isize),
            )
            .0
            .clamp(0, text.len() as isize) as usize;
            let dc = GetDC(editor);
            if dc.0 != 0 {
                let font = HFONT(SendMessageW(editor, WM_GETFONT, WPARAM(0), LPARAM(0)).0);
                let old = SelectObject(dc, font);
                widest = min_text;
                for line in text[..copied].split(|&unit| unit == 10 || unit == 13) {
                    let mut size = SIZE::default();
                    if GetTextExtentPoint32W(dc, line, &mut size).as_bool() {
                        widest = widest.max(size.cx);
                    }
                }
                let _ = SelectObject(dc, old);
                let _ = ReleaseDC(editor, dc);
            }
        }
    }
    (width - widest.clamp(min_text, max_text) - px(26)).max(px(46))
}

fn local_seconds(unix: u64) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;

    const WINDOWS_EPOCH: u64 = 11_644_473_600;
    const TICKS_PER_SECOND: u64 = 10_000_000;
    let ticks = unix
        .checked_add(WINDOWS_EPOCH)?
        .checked_mul(TICKS_PER_SECOND)?;
    let utc = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut local = FILETIME::default();
    unsafe { FileTimeToLocalFileTime(&utc, &mut local) }.ok()?;
    let ticks = (u64::from(local.dwHighDateTime) << 32) | u64::from(local.dwLowDateTime);
    (ticks / TICKS_PER_SECOND).checked_sub(WINDOWS_EPOCH)
}

pub(super) fn local_date_in_range(unix: u64, (start, end): (Option<u64>, Option<u64>)) -> bool {
    local_seconds(unix).is_some_and(|date| {
        start.is_none_or(|start| date >= start) && end.is_none_or(|end| date < end)
    })
}

pub(super) fn conversation_date(unix: u64, day_marker: bool) -> Option<String> {
    const DAY: u64 = 86_400;
    const MONTHS: [&str; 12] = [
        "янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ];
    let local = local_seconds(unix)?;
    let mut days = local / DAY;
    if let Some(today) = local_seconds(crate::profile::unix_seconds()).map(|now| now / DAY) {
        if days == today {
            return Some(if day_marker {
                "Сегодня".into()
            } else {
                let minute = local % DAY / 60;
                format!("{:02}:{:02}", minute / 60, minute % 60)
            });
        }
        if days.checked_add(1) == Some(today) {
            return Some("Вчера".into());
        }
    }
    if days > 2_932_896 {
        return None;
    }
    let leap = |year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let mut year = 1970 + days / 366;
    let leaps = |y| y / 4 - y / 100 + y / 400;
    days -= (year - 1970) * 365 + leaps(year - 1) - leaps(1969);
    while days >= 365 + u64::from(leap(year)) {
        days -= 365 + u64::from(leap(year));
        year += 1;
    }
    let month_lengths = [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    for (month, length) in MONTHS.into_iter().zip(month_lengths) {
        if days < length {
            return Some(if day_marker {
                format!("{} {month} {year}", days + 1)
            } else {
                format!("{} {}", days + 1, month)
            });
        }
        days -= length;
    }
    None
}

pub(super) fn reply_bounds(editor: HWND, start: i32) -> Option<RECT> {
    unsafe {
        let reference = GetPropW(editor, MESSAGE_ROWS);
        let state = (reference.0 as *const Transcript).as_ref()?;
        let row = state
            .rows
            .iter()
            .rev()
            .find(|row| row.start == start && row.assistant)?;
        let mut client = RECT::default();
        GetClientRect(editor, &mut client).ok()?;
        let dpi = crate::ui_theme::window_dpi(editor).max(96) as i32;
        let bounds = message_bounds(editor, *row, client.right, |dip| (dip * dpi + 48) / 96);
        (bounds.bottom > 0 && bounds.bottom <= client.bottom).then_some(bounds)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mark {
    Emphasis,
    Code,
}

pub(super) type Span = (Range<i32>, Mark);

#[derive(Default)]
pub(super) struct Body {
    pub text: String,
    pub spans: Vec<Span>,
    units: i32,
}

impl Body {
    fn push(&mut self, text: &str, mark: Option<Mark>) {
        if text.is_empty() {
            return;
        }
        let start = self.units;
        self.text.push_str(text);
        self.units += super::caption_units(text);
        if let Some(mark) = mark {
            self.spans.push((start..self.units, mark));
        }
    }

    fn inline(&mut self, mut line: &str) {
        while let Some(at) = line.find(['*', '`']) {
            let token = if line[at..].starts_with("**") {
                "**"
            } else {
                &line[at..at + 1]
            };
            let mark = match token {
                "**" => Some(Mark::Emphasis),
                "`" => Some(Mark::Code),
                _ => None,
            };
            self.push(&line[..at], None);
            let tail = &line[at + token.len()..];
            if let Some((mark, end)) = mark.zip(tail.find(token)).filter(|&(_, end)| end != 0) {
                self.push(&tail[..end], Some(mark));
                line = &tail[end + token.len()..];
            } else {
                self.push(token, None);
                line = tail;
            }
        }
        self.push(line, None);
    }
}

pub(super) fn format_body(value: &str) -> Body {
    let mut body = Body::default();
    let mut fenced = false;
    for line in value.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_start();
        let fence = trimmed.strip_prefix("```");
        if (!fenced
            && fence.is_some_and(|tag| {
                tag.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-+#.".contains(c))
            }))
            || (fenced && fence.is_some_and(|tag| tag.trim().is_empty()))
        {
            fenced = !fenced;
            continue;
        }
        if !body.text.is_empty() {
            body.push("\r\n", None);
        }
        if fenced {
            body.push(line, Some(Mark::Code));
        } else if let Some(title) = trimmed
            .trim_start_matches('#')
            .strip_prefix(' ')
            .filter(|_| trimmed.starts_with('#'))
        {
            body.push(title, Some(Mark::Emphasis));
        } else if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent = (line.len() - trimmed.len()).min(8);
            body.push(&"        "[..indent], None);
            body.push("•  ", None);
            body.inline(item);
        } else {
            body.inline(line);
        }
    }
    body
}

pub(super) fn apply_styles(editor: HWND, offset: i32, spans: &[Span]) {
    use windows::Win32::UI::Controls::RichEdit::{
        CFE_BOLD, CFM_BACKCOLOR, CFM_BOLD, CFM_COLOR, CFM_FACE, CHARFORMAT2W, CHARFORMATW,
        EM_SETCHARFORMAT, SCF_SELECTION,
    };
    unsafe {
        for (range, mark) in spans {
            let mut style = CHARFORMAT2W {
                Base: CHARFORMATW {
                    cbSize: std::mem::size_of::<CHARFORMAT2W>() as u32,
                    dwMask: CFM_BOLD | CFM_COLOR,
                    crTextColor: super::FG,
                    ..Default::default()
                },
                ..Default::default()
            };
            match mark {
                Mark::Emphasis => style.Base.dwEffects = CFE_BOLD,
                Mark::Code => {
                    style.Base.dwMask |= CFM_FACE | CFM_BACKCOLOR;
                    style.crBackColor = COLORREF(0x282828);
                    for (cell, unit) in style
                        .Base
                        .szFaceName
                        .iter_mut()
                        .zip("Consolas".encode_utf16())
                    {
                        *cell = unit;
                    }
                }
            }
            SendMessageW(
                editor,
                EM_SETSEL,
                WPARAM((offset + range.start) as usize),
                LPARAM((offset + range.end) as isize),
            );
            SendMessageW(
                editor,
                EM_SETCHARFORMAT,
                WPARAM(SCF_SELECTION as usize),
                LPARAM((&style as *const CHARFORMAT2W) as isize),
            );
        }
    }
}

#[cfg(test)]
#[test]
fn formatting_preserves_code_and_uses_rich_edit_indices() {
    let body = format_body(
        "## План\r\n- **Ёж 🧪**\n- Путь `C:\\LEX`\n```rust\n  let value = 3;\n\n  value\n```",
    );
    assert_eq!(
        body.text,
        "План\r\n•  Ёж 🧪\r\n•  Путь C:\\LEX\r\n  let value = 3;\r\n\r\n  value"
    );
    let units: Vec<_> = body
        .text
        .encode_utf16()
        .filter(|&unit| unit != 10)
        .collect();
    let styled: Vec<_> = body
        .spans
        .into_iter()
        .map(|(range, mark)| {
            (
                String::from_utf16_lossy(&units[range.start as usize..range.end as usize]),
                mark,
            )
        })
        .collect();
    assert_eq!(
        styled,
        [
            ("План".into(), Mark::Emphasis),
            ("Ёж 🧪".into(), Mark::Emphasis),
            ("C:\\LEX".into(), Mark::Code),
            ("  let value = 3;".into(), Mark::Code),
            ("  value".into(), Mark::Code),
        ]
    );
}

pub(super) fn draw_avatar(dc: HDC, bounds: RECT, assistant: bool, px: impl Fn(i32) -> i32) {
    if assistant {
        let face = lex_capsule::face::IDLE;
        vector(dc, bounds, None, || {
            let second = face.width / 2. + face.eye_offset - face.eye_width / 2.;
            let first = second - face.eye_offset * 2.;
            let y = (face.height - face.eye_height) / 2.;
            let eye = |x| {
                format!(
                    r#"<rect x="{x}" y="{y}" width="{}" height="{}" rx="{}" fill="white"/>"#,
                    face.eye_width,
                    face.eye_height,
                    face.eye_height / 2.
                )
            };
            let eyes = format!("{}{}", eye(first), eye(second));
            format!(
                r##"<svg width="{w}" height="{h}" viewBox="0 0 {w} {h}" xmlns="http://www.w3.org/2000/svg">
                    <defs>
                        <linearGradient id="surface" x2="0" y2="1">
                            <stop stop-color="#2e2e2e"/><stop offset=".46" stop-color="#101010"/>
                            <stop offset="1" stop-color="#151515"/>
                        </linearGradient>
                        <linearGradient id="rim" x2="0" y2="1">
                            <stop stop-color="#adadad"/><stop offset=".64" stop-color="#464646"/>
                            <stop offset="1" stop-color="#626262"/>
                        </linearGradient>
                        <filter id="glow"><feGaussianBlur stdDeviation="2.5"/></filter>
                    </defs>
                    <rect x="1" y="1" width="{inside_w}" height="{inside_h}" rx="{radius}"
                        fill="url(#surface)" stroke="url(#rim)" stroke-width="1.25"/>
                    <g filter="url(#glow)" opacity=".56">{eyes}</g>{eyes}</svg>"##,
                w = face.width,
                h = face.height,
                inside_w = face.width - 2.,
                inside_h = face.height - 2.,
                radius = (face.height - 2.) / 2.
            )
        });
        return;
    }
    crate::ui_theme::lit_card_surface(dc, bounds, bounds.bottom - bounds.top, true, 8.);
    let mut icon = bounds;
    unsafe {
        let _ = InflateRect(&mut icon, -px(6), -px(6));
    }
    draw_icon(dc, icon, include_str!("../assets/neat/user.svg"), super::FG);
}

pub(super) fn draw_icon(dc: HDC, bounds: RECT, svg: &'static str, ink: COLORREF) {
    vector(dc, bounds, Some((svg, ink)), || svg);
}

fn vector<S: AsRef<str>>(
    target: HDC,
    bounds: RECT,
    mask: Option<(&'static str, COLORREF)>,
    source: impl FnOnce() -> S,
) {
    type Glyphs = HashMap<(&'static str, i32, i32), resvg::tiny_skia::Pixmap>;
    thread_local! {
        static GLYPHS: RefCell<Glyphs> = RefCell::default();
    }
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    if width <= 0 || height <= 0 || !unsafe { RectVisible(target, &bounds) }.as_bool() {
        return;
    }
    GLYPHS.with_borrow_mut(|glyphs| {
        // The dashboard face follows continuous resizing. Retain one large size.
        if mask.is_none() && width > 128 {
            glyphs.retain(|(key, w, h), _| {
                !key.is_empty() || *w <= 128 || (*w, *h) == (width, height)
            });
        }
        let pixmap = glyphs
            .entry((mask.map_or("", |(svg, _)| svg), width, height))
            .or_insert_with(|| {
                let mut pixmap = resvg::tiny_skia::Pixmap::new(width as u32, height as u32)
                    .expect("positive glyph dimensions");
                if let Ok(tree) =
                    resvg::usvg::Tree::from_str(source().as_ref(), &resvg::usvg::Options::default())
                {
                    resvg::render(
                        &tree,
                        resvg::tiny_skia::Transform::from_scale(
                            width as f32 / tree.size().width(),
                            height as f32 / tree.size().height(),
                        ),
                        &mut pixmap.as_mut(),
                    );
                }
                pixmap
            });
        blend_vector(target, bounds, pixmap, mask.map(|(_, ink)| ink));
    });
}

fn blend_vector(
    target: HDC,
    bounds: RECT,
    pixmap: &resvg::tiny_skia::Pixmap,
    ink: Option<COLORREF>,
) {
    let width = pixmap.width() as i32;
    let height = pixmap.height() as i32;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(target, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return;
        };
        let source = CreateCompatibleDC(target);
        if !source.is_invalid() {
            let pixels =
                std::slice::from_raw_parts_mut(bits.cast::<u32>(), (width * height) as usize);
            for (dst, sample) in pixels.iter_mut().zip(pixmap.data().chunks_exact(4)) {
                let alpha = u32::from(sample[3]);
                let color = if let Some(ink) = ink {
                    let channel = |shift: u32| ((ink.0 >> shift) & 255) * alpha / 255;
                    (channel(0) << 16) | (channel(8) << 8) | channel(16)
                } else {
                    (u32::from(sample[0]) << 16)
                        | (u32::from(sample[1]) << 8)
                        | u32::from(sample[2])
                };
                *dst = (alpha << 24) | color;
            }
            let previous = SelectObject(source, bitmap);
            let _ = AlphaBlend(
                target,
                bounds.left,
                bounds.top,
                width,
                height,
                source,
                0,
                0,
                width,
                height,
                BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                },
            );
            let _ = SelectObject(source, previous);
            let _ = DeleteDC(source);
        }
        let _ = DeleteObject(bitmap);
    }
}

pub(super) fn draw_conversation_labels(
    window: HWND,
    dc: HDC,
    pane: RECT,
    day: Option<u64>,
    backdrop: Option<HDC>,
) {
    let Some(day) = day.and_then(|day| conversation_date(day, true)) else {
        return;
    };
    let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
    let px = |dip: i32| (dip * dpi + 48) / 96;
    let center = (pane.left + pane.right) / 2;
    let half = px(if day.chars().count() > 8 { 58 } else { 42 });
    let area = RECT {
        left: center - half,
        right: center + half,
        top: pane.top + px(6),
        bottom: pane.top + px(33),
    };
    // Restore the original background in a soft ring around the floating date.
    if let Some(source) = backdrop {
        for (pad, alpha) in [(11, 23), (9, 43), (7, 70), (5, 110), (3, 165), (1, 215)] {
            let d = px(pad);
            let radius = px(27) + d * 2;
            unsafe {
                let region = CreateRoundRectRgn(
                    area.left - d,
                    area.top - d,
                    area.right + d,
                    area.bottom + d,
                    radius,
                    radius,
                );
                if region.is_invalid() {
                    continue;
                }
                let saved = SaveDC(dc);
                if saved != 0 {
                    let _ = ExtSelectClipRgn(dc, region, RGN_AND);
                    let h = px(DATE_BACKDROP).min(pane.bottom);
                    let _ = AlphaBlend(
                        dc,
                        0,
                        0,
                        pane.right,
                        h,
                        source,
                        0,
                        0,
                        pane.right,
                        h,
                        BLENDFUNCTION {
                            BlendOp: AC_SRC_OVER as u8,
                            BlendFlags: 0,
                            SourceConstantAlpha: alpha,
                            AlphaFormat: 0,
                        },
                    );
                    let _ = RestoreDC(dc, saved);
                }
                let _ = DeleteObject(region);
            }
        }
    }
    crate::ui_theme::lit_card_surface(dc, area, px(28), true, 5.);
    draw_conversation_label(window, dc, area, &day, true);
}

pub(super) fn draw_history_heading(window: HWND, dc: HDC, top: i32) {
    let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
    let px = |dip: i32| (dip * dpi + 48) / 96;
    draw_conversation_label(
        window,
        dc,
        RECT {
            left: px(42),
            top: top + px(71),
            right: px(210),
            bottom: top + px(96),
        },
        "Беседы",
        false,
    );
}

fn draw_conversation_label(window: HWND, dc: HDC, mut area: RECT, text: &str, centered: bool) {
    let mut text: Vec<_> = text.encode_utf16().collect();
    set_label_style(
        window,
        dc,
        lex_capsule::typography::Role::Caption,
        |dc| unsafe {
            let align = if centered { DT_CENTER } else { DT_LEFT };
            let _ = DrawTextW(
                dc,
                &mut text,
                &mut area,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | align,
            );
        },
    );
}

pub(super) fn draw_new_conversation(item: &DRAWITEMSTRUCT, rail: RECT) {
    let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as i32;
    let px = |dip: i32| (dip * dpi + 48) / 96;
    let parent = unsafe { GetParent(item.hwndItem) };
    crate::input_settings::paint_label_background(parent, item.hwndItem, item.hDC, || {
        crate::ui_theme::card_surface(item.hDC, rail, px(43), false);
    });
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let motion = crate::button_motion::visual(item.hwndItem, pressed, disabled);
    let mut r = item.rcItem;
    unsafe {
        let _ = InflateRect(&mut r, -px(2), -px(2));
    }
    crate::ui_theme::lit_card_surface(
        item.hDC,
        r,
        px(40),
        !disabled,
        17. + 10. * motion.hover - 11. * motion.press,
    );
    let center = (r.left + r.right) / 2;
    let middle = (r.top + r.bottom) / 2;
    let plus = center - px(45);
    let mut title = [0_u16; 32];
    let length = unsafe { GetWindowTextW(item.hwndItem, &mut title) }.max(0) as usize;
    let mut title_bounds = RECT {
        left: plus + px(13),
        right: r.right - px(6),
        ..r
    };
    set_label_style(
        item.hwndItem,
        item.hDC,
        lex_capsule::typography::Role::Button,
        |dc| unsafe {
            let pen = SelectObject(dc, GetStockObject(DC_PEN));
            let _ = SetDCPenColor(dc, if disabled { super::MUTED } else { super::FG });
            let _ = Polyline(
                dc,
                &[
                    POINT {
                        x: plus - px(6),
                        y: middle,
                    },
                    POINT {
                        x: plus + px(7),
                        y: middle,
                    },
                ],
            );
            let _ = Polyline(
                dc,
                &[
                    POINT {
                        x: plus,
                        y: middle - px(6),
                    },
                    POINT {
                        x: plus,
                        y: middle + px(7),
                    },
                ],
            );
            let _ = SelectObject(dc, pen);
            let _ = DrawTextW(
                dc,
                &mut title[..length],
                &mut title_bounds,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        },
    );
    super::draw_keyboard_focus(item, px(36), px(2));
}

fn set_label_style(
    window: HWND,
    dc: HDC,
    role: lex_capsule::typography::Role,
    draw: impl FnOnce(HDC),
) {
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        let _ = SelectObject(dc, crate::typography::at(window, role));
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, super::FG);
        draw(dc);
        let _ = RestoreDC(dc, saved);
    }
}

pub(super) struct CopyFeedback {
    spring: lex_capsule::motion::Spring,
    tick: Instant,
    deadline: Instant,
}

impl CopyFeedback {
    const FRAME: u32 = 16;
    const HOLD: u32 = 1800;

    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            spring: lex_capsule::motion::Spring::new(0., 390., 24.),
            tick: now,
            deadline: now,
        }
    }

    pub(super) fn start(&mut self, copied: bool, reduced: bool) -> u32 {
        let now = Instant::now();
        self.tick = now;
        self.deadline = now + Duration::from_millis(u64::from(Self::HOLD));
        self.spring.aim(if copied { 1. } else { 0. });
        self.spring.advance(0., reduced || !copied);
        if self.spring.running() {
            Self::FRAME
        } else {
            Self::HOLD
        }
    }

    pub(super) fn advance(&mut self, reduced: bool) -> Option<u32> {
        let now = Instant::now();
        if now >= self.deadline {
            self.spring.aim(0.);
            self.spring.advance(0., true);
            return None;
        }
        self.spring
            .advance(lex_capsule::motion::elapsed(now, &mut self.tick), reduced);
        let remaining = (self.deadline - now).as_millis().max(1) as u32;
        Some(if self.spring.running() {
            Self::FRAME.min(remaining)
        } else {
            remaining
        })
    }

    pub(super) fn amount(&self) -> f32 {
        self.spring.value.clamp(0., 1.15)
    }
}

pub(super) fn draw_chat_action(item: &DRAWITEMSTRUCT, copy: f32) {
    let id = item.CtlID as usize;
    let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as i32;
    let px = |dip: i32| (dip * dpi + 48) / 96;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let visual = crate::button_motion::visual(item.hwndItem, pressed, disabled);
    let filled = id == SEND && !disabled;
    let dc = item.hDC;
    let mut area = item.rcItem;
    unsafe {
        let _ = InflateRect(&mut area, -px(1), -px(1));
    }
    let confirmation = if id == COPY_REPLY { copy } else { 0. };
    let tint = if filled { 164. } else { -4. } + 12. * visual.hover - 13. * visual.press
        + 8. * confirmation;
    crate::ui_theme::lit_card_surface(
        dc,
        area,
        px(if id == SEND { 24 } else { 28 }),
        !disabled,
        tint,
    );
    let labeled_copy = id == COPY_REPLY && area.right - area.left >= px(99);
    let center = if labeled_copy {
        area.left + px(17)
    } else {
        (area.left + area.right) / 2
    };
    let middle = (area.top + area.bottom) / 2;
    let ink = if filled {
        COLORREF(0x111111)
    } else if disabled {
        super::MUTED
    } else {
        super::FG
    };
    let mut copy_status = [0; 32];
    let caption = if id == COPY_REPLY {
        let len = unsafe { GetWindowTextW(item.hwndItem, &mut copy_status) }.max(0) as usize;
        String::from_utf16_lossy(&copy_status[..len])
    } else {
        String::new()
    };
    let zoom = if caption == "Скопировано" {
        0.72 + 0.28 * confirmation
    } else {
        1.
    };
    let size = (px(if id == SEND { 21 } else { 17 }) as f32 * zoom).round() as i32;
    let icon = RECT {
        left: center - size / 2,
        top: middle - size / 2,
        right: center + (size + 1) / 2,
        bottom: middle + (size + 1) / 2,
    };

    match id {
        SEND => draw_icon(dc, icon, include_str!("../assets/neat/send.svg"), ink),
        STOP_REPLY => draw_icon(dc, icon, include_str!("../assets/neat/stop.svg"), ink),
        COPY_REPLY => {
            if caption == "Буфер недоступен" {
                draw_glyph(dc, icon, "!", ink, item.hwndItem);
            } else {
                let asset = if caption == "Скопировано" {
                    include_str!("../assets/neat/check-circle.svg")
                } else {
                    include_str!("../assets/neat/copy.svg")
                };
                draw_icon(dc, icon, asset, ink);
            }
        }
        COMPOSE_ADD => draw_icon(dc, icon, include_str!("../assets/neat/plus.svg"), ink),
        COMPOSE_COMMAND => draw_icon(dc, icon, super::COMMAND_MARK, ink),
        COMPOSE_MENTION => draw_glyph(dc, icon, "@", ink, item.hwndItem),
        _ => {}
    }
    if labeled_copy {
        let label = match caption.as_str() {
            "Скопировано" => "Скопировано",
            "Буфер недоступен" => "Ошибка",
            _ => "Копировать",
        };
        let mut bounds = RECT {
            left: area.left + px(27),
            right: area.right - px(8),
            ..area
        };
        let mut wide: Vec<_> = label.encode_utf16().collect();
        unsafe {
            let previous = SelectObject(
                dc,
                crate::typography::at(item.hwndItem, lex_capsule::typography::Role::Caption),
            );
            let _ = SetBkMode(dc, TRANSPARENT);
            let _ = SetTextColor(dc, ink);
            let _ = DrawTextW(
                dc,
                &mut wide,
                &mut bounds,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = SelectObject(dc, previous);
        }
    }
    super::draw_keyboard_focus(item, px(12), px(2));
}

fn draw_glyph(dc: HDC, mut bounds: RECT, text: &str, ink: COLORREF, control: HWND) {
    unsafe {
        let previous = SelectObject(
            dc,
            crate::typography::at(control, lex_capsule::typography::Role::Emphasis),
        );
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, ink);
        let mut wide: Vec<_> = text.encode_utf16().collect();
        let _ = DrawTextW(
            dc,
            &mut wide,
            &mut bounds,
            DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
        );
        let _ = SelectObject(dc, previous);
    }
}

pub(super) fn install_input_cue(input: HWND) {
    unsafe {
        let _ = SetWindowSubclass(input, Some(input_cue_proc), SUBCLASS_ID + 1, 0);
    }
}

unsafe extern "system" fn input_cue_proc(
    input: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(input, Some(input_cue_proc), SUBCLASS_ID + 1);
        }
        let result = DefSubclassProc(input, msg, w, l);
        if matches!(msg, WM_PAINT | WM_PRINTCLIENT) && GetWindowTextLengthW(input) == 0 {
            let dc = if msg == WM_PAINT {
                GetDC(input)
            } else {
                HDC(w.0 as isize)
            };
            if dc.0 != 0 {
                let mut bounds = RECT::default();
                let _ = GetClientRect(input, &mut bounds);
                bounds.left += 4;
                let font = HFONT(SendMessageW(input, WM_GETFONT, WPARAM(0), LPARAM(0)).0);
                let old = SelectObject(dc, font);
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, super::MUTED);
                let cue = if GetDlgCtrlID(input) == super::EDIT_DETAIL as i32 {
                    "Введите текст задачи, заметки или номер…"
                } else {
                    "Спроси LEX о чём угодно…"
                };
                let mut text: Vec<_> = cue.encode_utf16().collect();
                let _ = DrawTextW(
                    dc,
                    &mut text,
                    &mut bounds,
                    DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                let _ = SelectObject(dc, old);
                if msg == WM_PAINT {
                    let _ = ReleaseDC(input, dc);
                }
            }
        }
        result
    }
}

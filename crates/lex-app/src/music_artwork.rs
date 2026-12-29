use std::sync::Arc;

use windows::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        CreateRoundRectRgn, DeleteObject, ExtSelectClipRgn, RestoreDC, SaveDC, SetBrushOrgEx,
        SetStretchBltMode, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        HALFTONE, HDC, RGN_AND, SRCCOPY,
    },
};

/// Covers are decoded to a bounded top-down BGRA image by the media worker.
pub(crate) unsafe fn draw(dc: HDC, rect: RECT, artwork: Option<&Arc<[u8]>>, radius: i32) {
    const SIZE: i32 = lex_capsule::MUSIC_ARTWORK_SIDE;
    let Some(pixels) = artwork.filter(|pixels| pixels.len() == (SIZE * SIZE * 4) as usize) else {
        return;
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        let rounded =
            CreateRoundRectRgn(rect.left, rect.top, rect.right, rect.bottom, radius, radius);
        if rounded.is_invalid() {
            let _ = RestoreDC(dc, saved);
            return;
        }
        let _ = ExtSelectClipRgn(dc, rounded, RGN_AND);
        let _ = DeleteObject(rounded);
        let _ = SetStretchBltMode(dc, HALFTONE);
        let _ = SetBrushOrgEx(dc, 0, 0, None);
        StretchDIBits(
            dc,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            0,
            0,
            SIZE,
            SIZE,
            Some(pixels.as_ptr().cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        let _ = RestoreDC(dc, saved);
    }
}

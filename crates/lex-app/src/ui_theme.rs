use windows::Win32::{
    Foundation::{COLORREF, HWND, RECT},
    Graphics::Gdi::*,
};

pub(crate) const BG: COLORREF = COLORREF(0x0b0b0b);
pub(crate) const SURFACE: COLORREF = COLORREF(0x141414);
pub(crate) const HOVER: COLORREF = COLORREF(0x202020);
pub(crate) const PRESSED: COLORREF = COLORREF(0x292929);
pub(crate) const BORDER: COLORREF = COLORREF(0x303030);
pub(crate) const DIVIDER: COLORREF = COLORREF(0x262626);
pub(crate) const TEXT: COLORREF = COLORREF(0xf5f5f5);
pub(crate) const MUTED: COLORREF = COLORREF(0xa8a8a8);
pub(crate) const FOCUS: COLORREF = COLORREF(0xd6d6d6);
pub(crate) const ROW_RADIUS: i32 = 12;
pub(crate) const SPACING: i32 = 8;

/// Compose a small owner-drawn control before updating its visible pixels.
pub(crate) fn buffered_control(target: HDC, area: RECT, draw: impl FnOnce(HDC, RECT)) {
    let width = area.right - area.left;
    let height = area.bottom - area.top;
    if width < 1 || height < 1 {
        return;
    }
    let Some((surface, _)) = WaveBitmap::allocate(target, width, height) else {
        draw(target, area);
        return;
    };
    draw(
        surface.dc,
        RECT {
            right: width,
            bottom: height,
            ..RECT::default()
        },
    );
    unsafe {
        let _ = BitBlt(
            target, area.left, area.top, width, height, surface.dc, 0, 0, SRCCOPY,
        );
    }
}

/// Static graphite material with a localized top-left reflection and a shaded rim.
/// The same surface can be drawn into a translated, clipped native label DC.
pub(crate) fn card_surface(dc: HDC, rect: RECT, diameter: i32, raised: bool) {
    lit_card_surface(dc, rect, diameter, raised, 0.);
}

pub(crate) fn lit_card_surface(dc: HDC, rect: RECT, diameter: i32, raised: bool, light: f32) {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width < 2 || height < 2 || !unsafe { RectVisible(dc, &rect) }.as_bool() {
        return;
    }
    let diameter = diameter.clamp(2, width.min(height));
    let key = CardKey {
        width,
        height,
        diameter,
        raised,
        light: (light / 4.).round().clamp(-4., 55.) as i8,
    };
    CARD_CACHE.with_borrow_mut(|cache| {
        if let Some(index) = cache.entries.iter().position(|(k, _)| *k == key) {
            let Some(entry) = cache.entries.remove(index) else {
                return;
            };
            draw_card(dc, rect, &entry.1);
            cache.entries.push_back(entry);
            return;
        }
        let Some(bitmap) = card_bitmap(dc, key) else {
            unsafe {
                let state = SaveDC(dc);
                if state == 0 {
                    return;
                }
                let _ = SelectObject(dc, GetStockObject(DC_PEN));
                let _ = SelectObject(dc, GetStockObject(DC_BRUSH));
                let _ = SetDCPenColor(dc, BORDER);
                let _ = SetDCBrushColor(dc, SURFACE);
                let _ = RoundRect(
                    dc,
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    diameter,
                    diameter,
                );
                let _ = RestoreDC(dc, state);
            }
            return;
        };
        draw_card(dc, rect, &bitmap);
        cache.pixels += key.pixels();
        cache.entries.push_back((key, bitmap));
        while cache.pixels > 2_400_000 || cache.entries.len() > 64 {
            if let Some((old, _)) = cache.entries.pop_front() {
                cache.pixels -= old.pixels();
            }
        }
    });
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct CardKey {
    width: i32,
    height: i32,
    diameter: i32,
    raised: bool,
    light: i8,
}

impl CardKey {
    fn pixels(self) -> usize {
        self.width as usize * self.height as usize
    }
}

#[derive(Default)]
struct CardCache {
    entries: std::collections::VecDeque<(CardKey, WaveBitmap)>,
    pixels: usize,
}

thread_local! {
    static CARD_CACHE: std::cell::RefCell<CardCache> = std::cell::RefCell::default();
}

fn draw_card(dc: HDC, rect: RECT, bitmap: &WaveBitmap) {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    unsafe {
        let _ = AlphaBlend(
            dc,
            rect.left,
            rect.top,
            width,
            height,
            bitmap.dc,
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
    }
}

fn card_bitmap(target: HDC, key: CardKey) -> Option<WaveBitmap> {
    if key.pixels() > 2_400_000 {
        return None;
    }
    let (bitmap, bits) = WaveBitmap::allocate(target, key.width, key.height)?;
    let data = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u32>(), key.pixels()) };
    let width = key.width as f32;
    let height = key.height as f32;
    let radius = key.diameter as f32 * 0.5;
    let intensity = if key.raised { 1. } else { 0.72 };
    let lighting: Vec<_> = (0..key.width)
        .map(|col| {
            let u = (col as f32 + 0.5) / width;
            let edge_x = (col as f32 + 0.5 - width * 0.5).abs() - (width * 0.5 - radius);
            let reflection = (-((u - 0.23) / 0.15).powi(2)).exp();
            let ambient = (-((u - 0.17) / 0.56).powi(2)).exp();
            (edge_x, reflection, ambient)
        })
        .collect();
    for (row, pixels) in data.chunks_exact_mut(key.width as usize).enumerate() {
        let y = row as f32 + 0.5;
        let v = y / height;
        let edge_y = (y - height * 0.5).abs() - (height * 0.5 - radius);
        let overhead = (-v * 4.2).exp();
        let overhead_rim = (-v * 9.).exp();
        let floor = (v * v) * 3.;
        for (pixel, &(edge_x, reflection, ambient)) in pixels.iter_mut().zip(&lighting) {
            let distance = if edge_x > 0. && edge_y > 0. {
                edge_x.hypot(edge_y)
            } else {
                edge_x.max(edge_y).max(0.)
            };
            let inset = if edge_x > 0. || edge_y > 0. {
                radius - distance
            } else {
                radius - edge_x.max(edge_y)
            };
            let coverage = (inset + 0.5).clamp(0., 1.);
            let rim = (1.1 - inset).clamp(0., 1.);
            let shoulder = (1. - inset.max(0.) / (9. + radius * 0.15)).max(0.).powi(2);
            let shade = 10.
                + floor
                + intensity
                    * (ambient * overhead * 24.
                        + shoulder * overhead_rim * (18. + 37. * reflection));
            let edge = 32. + intensity * overhead_rim * (35. + 116. * reflection);
            let state = f32::from(key.light) * 4.;
            let gray =
                ((shade + (edge - shade) * rim + state).clamp(0., 255.) * coverage).round() as u32;
            *pixel = (((coverage * 255.).round() as u32) << 24) | (gray * 0x010101);
        }
    }
    Some(bitmap)
}

pub(crate) fn paint_workspace_wave(dc: HDC, bounds: RECT, dpi: f32) {
    let inset = (10. * dpi).round() as i32;
    let width = bounds.right - bounds.left - 2 * inset;
    let height = (84. * dpi).round() as i32;
    let band = RECT {
        left: bounds.left + inset,
        top: (bounds.bottom - height).max(bounds.top),
        right: bounds.right - inset,
        bottom: bounds.bottom - 2,
    };
    let height = band.bottom - band.top;
    if width < 32 || height < 16 || !unsafe { RectVisible(dc, &band) }.as_bool() {
        return;
    }

    thread_local! {
        static WAVES: std::cell::RefCell<Vec<(WaveSize, WaveBitmap)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let size = WaveSize {
        width: width.min(300_000 / height),
        height,
        dpi: (96. * dpi).round() as i32,
    };
    WAVES.with_borrow_mut(|cache| {
        let position = cache.iter().position(|(key, _)| *key == size);
        let wave = match position {
            Some(index) => cache.remove(index).1,
            None => {
                let Some(wave) = WaveBitmap::new(dc, size) else {
                    return;
                };
                if cache.len() == 5 {
                    cache.remove(0);
                }
                wave
            }
        };
        unsafe {
            let _ = AlphaBlend(
                dc,
                band.left,
                band.top,
                width,
                height,
                wave.dc,
                0,
                0,
                size.width,
                height,
                BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                },
            );
        }
        cache.push((size, wave));
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WaveSize {
    width: i32,
    height: i32,
    dpi: i32,
}

struct WaveBitmap {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl WaveBitmap {
    fn new(target: HDC, size: WaveSize) -> Option<Self> {
        let WaveSize { width, height, dpi } = size;
        // Bound the cache to 6 MiB, including on unusually large screens.
        let count = (width as usize).checked_mul(height as usize)?;
        if count > 300_000 {
            return None;
        }
        let (wave, bits) = Self::allocate(target, width, height)?;
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), count);
            let scale = dpi as f32 / 96.;
            for col in 0..width {
                let x = (col as f32 + 0.5) / width as f32;
                let taper = (4. * x).min(4. * (1. - x)).clamp(0., 1.);
                let peak = (-((x - 0.69) / 0.23).powi(2)).exp();
                let crest = height as f32 * (0.51 - 0.31 * (8.2 * (x - 0.28)).cos());
                let intensity = (0.16 + 0.84 * peak) * taper;
                for row in 0..height {
                    let offset = (row as f32 + 0.5 - crest) / scale;
                    let core = 0.75 * (-(offset / 0.8).powi(2)).exp();
                    let halo = 0.18 * (-(offset / 4.).powi(2)).exp();
                    let wash = 0.10 * (-((offset - 4.) / 13.).powi(2)).exp();
                    let clip_fade = ((row.min(height - 1 - row) as f32) / (5. * scale)).min(1.);
                    let opacity = ((core + halo + wash) * intensity * clip_fade).min(0.96);
                    let alpha = (opacity * 255.).round() as u32;
                    let gray = (opacity * 249.).round() as u32;
                    pixels[(row * width + col) as usize] = (alpha << 24) | (gray * 0x010101);
                }
            }
            Some(wave)
        }
    }

    fn allocate(target: HDC, width: i32, height: i32) -> Option<(Self, *mut std::ffi::c_void)> {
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
            let dc = CreateCompatibleDC(target);
            if dc.is_invalid() {
                return None;
            }
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let previous = SelectObject(dc, bitmap);
            if previous.is_invalid() {
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
                return None;
            }
            let wave = Self {
                dc,
                bitmap,
                previous,
            };
            Some((wave, bits))
        }
    }
}

impl Drop for WaveBitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Rendering scale for native workspace controls.
pub(crate) fn window_dpi(window: HWND) -> u32 {
    #[cfg(test)]
    if let Some(dpi) = TEST_WINDOW_DPI.get() {
        return dpi;
    }
    unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(window) }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WINDOW_DPI: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

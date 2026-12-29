use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};
use windows::{
    core::w,
    Win32::Graphics::Gdi::{
        AddFontMemResourceEx, CreateFontW, ANTIALIASED_QUALITY, DEFAULT_CHARSET, HFONT,
    },
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Body,
    Button,
    Emphasis,
    Title,
    Heading,
    Caption,
}

pub const FAMILY: &str = "Nunito";
const REGULAR: i32 = 400;
const SEMIBOLD: i32 = 600;
const BOLD: i32 = 700;
const BODY_SIZE: u32 = 14;
const CAPTION_SIZE: u32 = 12;
const STATUS_SIZE: u32 = 11;
const CONTROL_SIZE: u32 = 10;

fn tokens(role: Role) -> (u32, i32) {
    match role {
        Role::Body => (BODY_SIZE, REGULAR),
        Role::Button => (13, SEMIBOLD),
        Role::Emphasis => (BODY_SIZE, SEMIBOLD),
        Role::Title => (24, BOLD),
        Role::Heading => (18, BOLD),
        Role::Caption => (CAPTION_SIZE, REGULAR),
    }
}

pub(crate) fn apply_capsule_tokens(capsule: &crate::design::ProductionCapsule) {
    capsule.set_type_family(FAMILY.into());
    capsule.set_type_regular(REGULAR);
    capsule.set_type_semibold(SEMIBOLD);
    capsule.set_type_bold(BOLD);
    capsule.set_type_body(BODY_SIZE as f32);
    capsule.set_type_caption(CAPTION_SIZE as f32);
    capsule.set_type_status(STATUS_SIZE as f32);
    capsule.set_type_control(CONTROL_SIZE as f32);
}

/// Keep private fonts and cached GDI faces for the lifetime of this process.
pub fn font(role: Role, dpi: u32) -> HFONT {
    static FAMILIES: OnceLock<[bool; 3]> = OnceLock::new();
    static FACES: OnceLock<Mutex<HashMap<(Role, u32), isize>>> = OnceLock::new();
    let available = FAMILIES.get_or_init(|| {
        [
            &include_bytes!("../assets/fonts/Nunito-Regular.ttf")[..],
            &include_bytes!("../assets/fonts/Nunito-SemiBold.ttf")[..],
            &include_bytes!("../assets/fonts/Nunito-Bold.ttf")[..],
        ]
        .map(|data| {
            let count = &mut 0;
            let handle = unsafe {
                AddFontMemResourceEx(data.as_ptr().cast(), data.len() as u32, None, count)
            };
            !handle.is_invalid()
        })
    });
    let mut fonts = FACES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    HFONT(*fonts.entry((role, dpi)).or_insert_with(|| {
        let (size, weight) = tokens(role);
        let available = match weight {
            REGULAR => available[0],
            SEMIBOLD => available[1],
            BOLD => available[2],
            _ => false,
        };
        let family = if !available {
            w!("Segoe UI")
        } else if weight == SEMIBOLD {
            // Nunito SemiBold has its own legacy family name in the Windows name table.
            w!("Nunito SemiBold")
        } else {
            w!("Nunito")
        };
        let height = ((size * dpi + 48) / 96).max(1) as i32;
        unsafe {
            CreateFontW(
                -height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET.0.into(),
                0,
                0,
                ANTIALIASED_QUALITY.0.into(),
                0,
                family,
            )
            .0
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        core::PCWSTR,
        Win32::Graphics::Gdi::{
            CreateCompatibleDC, DeleteDC, GetGlyphIndicesW, GetTextFaceW, GetTextMetricsW,
            SelectObject, GGI_MARK_NONEXISTING_GLYPHS, HDC, TEXTMETRICW,
        },
    };

    #[test]
    fn loads_private_faces_with_cyrillic_and_latin_at_supported_scales() {
        let sample: Vec<_> = "Съешь ещё этих мягких булок — Lex 123"
            .encode_utf16()
            .collect();
        for dpi in [96, 120, 144, 192] {
            for (role, weight, family) in [
                (Role::Body, REGULAR, FAMILY),
                (Role::Button, SEMIBOLD, "Nunito SemiBold"),
                (Role::Title, BOLD, FAMILY),
            ] {
                unsafe {
                    let dc = CreateCompatibleDC(HDC::default());
                    assert_ne!(dc.0, 0);
                    let old = SelectObject(dc, font(role, dpi));
                    let mut name = [0u16; 64];
                    let count = GetTextFaceW(dc, Some(&mut name));
                    assert!(count > 0);
                    let actual = String::from_utf16_lossy(&name)
                        .trim_end_matches('\0')
                        .to_owned();
                    let mut glyphs = vec![0u16; sample.len()];
                    let count = GetGlyphIndicesW(
                        dc,
                        PCWSTR(sample.as_ptr()),
                        sample.len() as i32,
                        glyphs.as_mut_ptr(),
                        GGI_MARK_NONEXISTING_GLYPHS,
                    );
                    let mut metrics = TEXTMETRICW::default();
                    let measured = GetTextMetricsW(dc, &mut metrics);
                    let _ = SelectObject(dc, old);
                    let _ = DeleteDC(dc);
                    assert_eq!(actual, family);
                    assert!(measured.as_bool());
                    assert_eq!(metrics.tmWeight, weight);
                    assert_eq!(count as usize, sample.len());
                    assert!(!glyphs.contains(&u16::MAX));
                }
            }
        }
    }
}

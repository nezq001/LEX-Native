use lex_capsule::typography::{font, Role};
use windows::Win32::{
    Foundation::HWND, Graphics::Gdi::HFONT, UI::WindowsAndMessaging::GetClassNameW,
};

pub(crate) fn at(window: HWND, role: Role) -> HFONT {
    font(role, crate::ui_theme::window_dpi(window).max(96))
}

pub(crate) fn body(window: HWND) -> HFONT {
    at(window, Role::Body)
}

/// Stock controls use the same roles as custom-drawn LEX controls.
pub(crate) fn control(window: HWND) -> HFONT {
    let mut class = [0u16; 32];
    let length = unsafe { GetClassNameW(window, &mut class) }.max(0) as usize;
    let class = String::from_utf16_lossy(&class[..length]);
    if ["EDIT", "LISTBOX", "COMBOBOX", "RICHEDIT50W"]
        .iter()
        .any(|name| class.eq_ignore_ascii_case(name))
    {
        let _ = unsafe {
            windows::Win32::UI::Controls::SetWindowTheme(
                window,
                windows::core::w!("DarkMode_Explorer"),
                windows::core::PCWSTR::null(),
            )
        };
    }
    let role = if class.eq_ignore_ascii_case("BUTTON") {
        Role::Button
    } else {
        Role::Body
    };
    at(window, role)
}

//! UI Automation for controls in the confirmed foreground window.
use crate::{explorer_control::Apartment, screen_capture::Target};
use std::{
    collections::{HashSet, VecDeque},
    io,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::RECT,
    System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
    UI::Accessibility::*,
};

pub(crate) fn names(target: Target) -> io::Result<Vec<String>> {
    let mut seen = HashSet::new();
    collect(target, 8, |element| {
        label(element).filter(|item| seen.insert(item.to_lowercase()))
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NumberedControl {
    pub label: String,
    id: Option<Vec<i32>>,
}

impl NumberedControl {
    fn read(element: &IUIAutomationElement) -> Option<Self> {
        Some(Self {
            label: label(element)?,
            id: crate::selection::element_runtime_id(element),
        })
    }
}

const NUMBERED_LIMIT: usize = 8;

pub(crate) fn numbered_controls(target: Target) -> io::Result<Vec<NumberedControl>> {
    let _dpi = crate::screen_capture::Dpi::per_monitor()?;
    collect(target, NUMBERED_LIMIT, NumberedControl::read)
}

#[derive(Clone, Copy)]
pub(crate) enum NumberedAction {
    Focus,
    Invoke,
}

pub(crate) fn act_on_number(
    target: Target,
    index: usize,
    expected: &NumberedControl,
    action: NumberedAction,
    check_request: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let changed = || io::Error::other("Список элементов изменился. Пронумеруйте элементы снова.");
    if expected.id.is_none() {
        return Err(io::Error::other(
            "Windows не предоставила идентификатор этого элемента.",
        ));
    }
    check_request()?;
    // Keep COM initialized until the element returned by collect has been released.
    let _com = Apartment::init()?;
    let _dpi = crate::screen_capture::Dpi::per_monitor()?;
    let rows = collect(target, NUMBERED_LIMIT, |element| {
        Some((NumberedControl::read(element)?, element.clone()))
    })?;
    let (current, element) = rows.get(index).ok_or_else(changed)?;
    if current != expected
        || rows.iter().filter(|(row, _)| row.id == expected.id).count() != 1
        || NumberedControl::read(element).as_ref() != Some(expected)
        || unsafe { element.CurrentIsOffscreen() }.map_or(true, |value| value.as_bool())
    {
        return Err(changed());
    }
    if let NumberedAction::Invoke = action {
        let invoke: IUIAutomationInvokePattern =
            unsafe { element.GetCurrentPatternAs(UIA_InvokePatternId) }
                .map_err(|_| io::Error::other("Этот элемент не поддерживает нажатие."))?;
        if NumberedControl::read(element).as_ref() != Some(expected)
            || unsafe { element.CurrentIsOffscreen() }.map_or(true, |value| value.as_bool())
        {
            return Err(changed());
        }
        check_request()?;
        return unsafe { invoke.Invoke() }
            .map_err(|_| io::Error::other("Windows не подтвердила нажатие. Проверьте результат."));
    }
    if !unsafe { element.CurrentIsKeyboardFocusable() }.is_ok_and(|value| value.as_bool()) {
        return Err(io::Error::other(
            "Этот элемент не принимает клавиатурный фокус.",
        ));
    }
    check_request()?;
    unsafe { element.SetFocus() }
        .map_err(|_| io::Error::other("Windows не смогла перевести фокус на этот элемент."))?;
    check_request()?;
    if !unsafe { element.CurrentHasKeyboardFocus() }.is_ok_and(|value| value.as_bool()) {
        return Err(io::Error::other("Windows не подтвердила перевод фокуса."));
    }
    Ok(())
}

pub(crate) fn button_bounds(target: Target, name: &str) -> io::Result<Vec<RECT>> {
    let requested = crate::custom_commands::key(name);
    collect(target, 2, |element| unsafe {
        if element.CurrentControlType().ok()? != UIA_ButtonControlTypeId
            || element.CurrentIsPassword().ok()?.as_bool()
        {
            return None;
        }
        let mut actual = crate::custom_commands::key(&element.CurrentName().ok()?.to_string());
        if actual.is_empty() {
            // Only use a complete description for an otherwise unnamed button.
            actual = crate::custom_commands::key(&element.CurrentHelpText().ok()?.to_string());
        }
        (actual == requested)
            .then(|| element.CurrentBoundingRectangle().ok())
            .flatten()
    })
}

fn collect<T>(
    target: Target,
    limit: usize,
    mut read: impl FnMut(&IUIAutomationElement) -> Option<T>,
) -> io::Result<Vec<T>> {
    let _com = Apartment::init()?;
    let handle = target.checked_handle()?;
    let api: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .map_err(io::Error::other)?;
    unsafe {
        api.SetConnectionTimeout(250).map_err(io::Error::other)?;
        api.SetTransactionTimeout(300).map_err(io::Error::other)?;
    }
    let root = unsafe { api.ElementFromHandle(handle) }.map_err(io::Error::other)?;
    let walker = unsafe { api.ControlViewWalker() }.map_err(io::Error::other)?;
    let mut queue = VecDeque::new();
    if let Ok(first) = unsafe { walker.GetFirstChildElement(&root) } {
        queue.push_back(first);
    }
    let mut items = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(450);
    for _ in 0..80 {
        if Instant::now() >= deadline || items.len() >= limit {
            break;
        }
        let Some(element) = queue.pop_front() else {
            break;
        };
        target.check()?;
        if let Ok(sibling) = unsafe { walker.GetNextSiblingElement(&element) } {
            queue.push_front(sibling);
        }
        if unsafe { element.CurrentProcessId() }.ok() != Some(target.process_id() as i32) {
            continue;
        }
        if unsafe { element.CurrentIsOffscreen() }.map_or(true, |value| value.as_bool()) {
            continue;
        }
        if unsafe { element.CurrentControlType() }.ok() == Some(UIA_TitleBarControlTypeId) {
            continue;
        }
        if let Ok(child) = unsafe { walker.GetFirstChildElement(&element) } {
            queue.push_back(child);
        }
        if let Some(item) = read(&element) {
            items.push(item);
        }
    }
    target.check()?;
    Ok(items)
}

fn label(element: &IUIAutomationElement) -> Option<String> {
    unsafe {
        if !element.CurrentIsEnabled().ok()?.as_bool()
            || element.CurrentIsPassword().ok()?.as_bool()
        {
            return None;
        }
        let kind = element.CurrentControlType().ok()?;
        let (_, role) = [
            (UIA_ButtonControlTypeId, "Кнопка"),
            (UIA_CheckBoxControlTypeId, "Флажок"),
            (UIA_ComboBoxControlTypeId, "Список"),
            (UIA_HyperlinkControlTypeId, "Ссылка"),
            (UIA_TabItemControlTypeId, "Вкладка"),
            (UIA_RadioButtonControlTypeId, "Переключатель"),
            (UIA_MenuItemControlTypeId, "Пункт меню"),
        ]
        .into_iter()
        .find(|(candidate, _)| kind == *candidate)?;
        let name = element.CurrentName().ok()?.to_string();
        let name: String = name
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(80)
            .collect();
        let name = name.trim();
        (!name.is_empty()).then(|| format!("{role} «{name}»"))
    }
}

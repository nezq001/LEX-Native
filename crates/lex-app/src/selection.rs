use crate::actions::Target;
use std::io;
use windows::{
    core::BSTR,
    Win32::{
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationTextPattern, IUIAutomationTextRange,
            IUIAutomationValuePattern, TextPatternRangeEndpoint_End as END,
            TextPatternRangeEndpoint_Start as START, TextUnit_Character, UIA_EditControlTypeId,
            UIA_FontWeightAttributeId, UIA_ForegroundColorAttributeId, UIA_IsItalicAttributeId,
            UIA_IsReadOnlyAttributeId, UIA_TextPatternId, UIA_ValuePatternId,
        },
    },
};

const LIMIT: usize = 4000;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Edit {
    Correct,
    Shorten,
    Translate,
    Custom,
}

impl Edit {
    pub fn instruction(self) -> &'static str {
        match self {
            Self::Correct => "Исправь орфографию и пунктуацию, сохрани смысл.",
            Self::Shorten => "Сократи, сохранив главные факты.",
            Self::Translate => "Определи язык выделенного текста. Если текст на русском, переведи на английский. Для любого другого языка переведи на русский. Выведи только перевод на целевом языке. Не повторяй оригинал и не добавляй примечаний.",
            Self::Custom => "",
        }
    }
}

// ValuePattern replacement is limited to fields whose value exactly matches the TextPattern.
const FIELD_LIMIT: i32 = 16_384;

#[derive(PartialEq, Eq)]
struct Editable {
    runtime_id: Vec<i32>,
    before: String,
    after: String,
    rich: bool,
}

enum Range {
    Native((u32, u32)),
    Automation(Option<Editable>),
}

pub(crate) struct Selection {
    target: Target,
    pub text: String,
    range: Range,
}

impl Selection {
    pub fn capture(target: Target) -> io::Result<Self> {
        // TrackPopupMenu can return before Windows restores keyboard focus.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(350);
        while Target::capture() != Some(target) {
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::other("Исходное поле потеряло фокус."));
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let (text, range) = if let Some((text, range)) = target.native_selection(LIMIT)? {
            (text, Range::Native(range))
        } else {
            with_selection(target, |text, editable| {
                Ok((
                    text,
                    Range::Automation(editable.map(|(snapshot, _)| snapshot)),
                ))
            })?
        };
        if text.encode_utf16().count() > LIMIT {
            return Err(io::Error::other("Выделите не более 4000 знаков."));
        }
        if text.trim().is_empty() {
            return Err(io::Error::other("Сначала выделите текст."));
        }
        Ok(Self {
            target,
            text,
            range,
        })
    }

    pub fn replace(self, replacement: &str) -> io::Result<()> {
        match self.range {
            Range::Native(range) => {
                if self.target.native_selection(LIMIT)? != Some((self.text.clone(), range)) {
                    return Err(changed());
                }
                if self.target.native_rich_edit() {
                    if self.text == replacement {
                        return Ok(());
                    }
                    let (prefix, suffix, old, new) = changed_fragment(&self.text, replacement);
                    if old.is_empty()
                        || new.is_empty()
                        || old.contains(['\r', '\n', '\u{fffc}'])
                        || new.contains(['\r', '\n', '\0'])
                    {
                        return Err(io::Error::other(
                            "Для этой правки Rich Edit результат сохранён в «Последнем ответе».",
                        ));
                    }
                    let prefix_utf16 = self
                        .text
                        .chars()
                        .take(prefix)
                        .map(char::len_utf16)
                        .sum::<usize>() as u32;
                    let suffix_utf16 = self
                        .text
                        .chars()
                        .rev()
                        .take(suffix)
                        .map(char::len_utf16)
                        .sum::<usize>() as u32;
                    let patch = (range.0 + prefix_utf16, range.1 - suffix_utf16);
                    self.target.select_native_range(patch.0, patch.1)?;
                    if self.target.native_selection(LIMIT)? != Some((old.clone(), patch)) {
                        return Err(changed());
                    }
                    if old.chars().count() > 1 || new.chars().count() > 1 {
                        let uniform = self.target.uniform_rich_format();
                        if !matches!(uniform, Ok(true)) {
                            let _ = self.target.select_native_range(range.0, range.1);
                            return Err(io::Error::other("Оформление неоднородно или не подтверждено. Результат доступен в «Последнем ответе»."));
                        }
                        if self.target.native_selection(LIMIT)? != Some((old, patch)) {
                            return Err(changed());
                        }
                    }
                    return self.target.type_text(&new);
                }
                self.target.type_text(replacement)
            }
            Range::Automation(Some(original)) => with_selection(self.target, |text, editable| {
                let (current, writer) = editable.ok_or_else(changed)?;
                if original != current
                    || self.text != text
                    || Target::capture() != Some(self.target)
                {
                    return Err(changed());
                }
                match writer {
                    Writer::Plain(value) => {
                        let next = format!("{}{replacement}{}", current.before, current.after);
                        let wide = BSTR::from(next.as_str());
                        unsafe { value.SetValue(&wide) }.map_err(io::Error::other)?;
                        wait_for_value(|| {
                            let applied =
                                unsafe { value.CurrentValue() }.map_err(io::Error::other)?;
                            Ok(applied.as_wide() == wide.as_wide())
                        })
                    }
                    Writer::Rich(pattern, range) => {
                        replace_rich(self.target, &pattern, &range, &current, &text, replacement)
                    }
                }
            }),
            Range::Automation(None) => Err(io::Error::other(
                "Результат доступен в меню «Последний ответ».",
            )),
        }
    }
}

fn changed() -> io::Error {
    io::Error::other("Выделение изменилось. Результат доступен в меню «Последний ответ».")
}

fn with_selection<T>(
    target: Target,
    apply: impl FnOnce(String, Option<(Editable, Writer)>) -> io::Result<T>,
) -> io::Result<T> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(io::Error::other)?;
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _com = Com;
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(io::Error::other)?;
        let control = automation.GetFocusedElement().map_err(io::Error::other)?;
        if control.CurrentProcessId().map_err(io::Error::other)? as u32 != target.process_id()
            || control
                .CurrentIsPassword()
                .map_err(io::Error::other)?
                .as_bool()
        {
            return Err(io::Error::other("Выделение недоступно в этом поле."));
        }
        let pattern: IUIAutomationTextPattern = control
            .GetCurrentPatternAs(UIA_TextPatternId)
            .map_err(|_| io::Error::other("Приложение не предоставляет выделенный текст."))?;
        let ranges = pattern.GetSelection().map_err(io::Error::other)?;
        if ranges.Length().map_err(io::Error::other)? != 1 {
            return Err(io::Error::other("Выделите один фрагмент текста."));
        }
        let range = ranges.GetElement(0).map_err(io::Error::other)?;
        let text = range
            .GetText((LIMIT + 1) as i32)
            .map_err(io::Error::other)?;
        let text = text.to_string();
        let editable = (|| -> Option<_> {
            if !control.CurrentIsEnabled().ok()?.as_bool() {
                return None;
            }
            let plain: Option<IUIAutomationValuePattern> =
                control.GetCurrentPatternAs(UIA_ValuePatternId).ok();
            if plain.as_ref().is_some_and(|value| {
                value
                    .CurrentIsReadOnly()
                    .map_or(true, |status| status.as_bool())
            }) {
                return None;
            }
            let plain =
                plain.filter(|_| control.CurrentControlType().ok() == Some(UIA_EditControlTypeId));
            let before = pattern.DocumentRange().ok()?;
            let after = before.Clone().ok()?;
            before.MoveEndpointByRange(END, &range, START).ok()?;
            after.MoveEndpointByRange(START, &range, END).ok()?;
            let before = before.GetText(FIELD_LIMIT + 1).ok()?.to_string();
            let after = after.GetText(FIELD_LIMIT + 1).ok()?.to_string();
            let complete = format!("{before}{text}{after}");
            if complete.encode_utf16().count() > FIELD_LIMIT as usize {
                return None;
            }
            let writer = if reports_formatting(&range)
                || reports_formatting(&pattern.DocumentRange().ok()?)
            {
                rich_writer(&pattern, &range)?
            } else if let Some(value) = plain {
                let current = value.CurrentValue().ok()?;
                if current
                    .as_wide()
                    .iter()
                    .copied()
                    .eq(complete.encode_utf16())
                {
                    Writer::Plain(value)
                } else {
                    rich_writer(&pattern, &range)?
                }
            } else {
                rich_writer(&pattern, &range)?
            };
            let runtime_id = element_runtime_id(&control);
            Some((
                Editable {
                    rich: matches!(writer, Writer::Rich(..)),
                    runtime_id: runtime_id?,
                    before,
                    after,
                },
                writer,
            ))
        })();
        apply(text, editable)
    }
}

enum Writer {
    Plain(IUIAutomationValuePattern),
    Rich(IUIAutomationTextPattern, IUIAutomationTextRange),
}

fn reports_formatting(range: &IUIAutomationTextRange) -> bool {
    unsafe {
        range
            .GetAttributeValue(UIA_FontWeightAttributeId)
            .ok()
            .and_then(|value| i32::try_from(&value).ok())
            .is_some_and(|weight| weight >= 600)
            || range
                .GetAttributeValue(UIA_IsItalicAttributeId)
                .ok()
                .and_then(|value| bool::try_from(&value).ok())
                .unwrap_or(false)
    }
}

fn rich_writer(
    pattern: &IUIAutomationTextPattern,
    range: &IUIAutomationTextRange,
) -> Option<Writer> {
    unsafe {
        let read_only = range.GetAttributeValue(UIA_IsReadOnlyAttributeId).ok()?;
        if bool::try_from(&read_only).ok()? {
            return None;
        }
        Some(Writer::Rich(pattern.clone(), range.clone()))
    }
}

fn replace_rich(
    target: Target,
    pattern: &IUIAutomationTextPattern,
    range: &IUIAutomationTextRange,
    context: &Editable,
    original: &str,
    replacement: &str,
) -> io::Result<()> {
    if original == replacement {
        return Ok(());
    }
    if original.contains(['\r', '\n', '\u{fffc}']) || replacement.contains(['\r', '\n', '\0']) {
        return Err(io::Error::other(
            "Для этого диапазона результат доступен в «Последнем ответе».",
        ));
    }
    let (prefix, suffix, old_change, new_change) = changed_fragment(original, replacement);
    if old_change.is_empty() || new_change.is_empty() {
        return Err(io::Error::other("Результат доступен в «Последнем ответе»."));
    }
    unsafe {
        let patch = range.Clone().map_err(io::Error::other)?;
        if patch
            .MoveEndpointByUnit(START, TextUnit_Character, prefix as i32)
            .map_err(io::Error::other)?
            != prefix as i32
            || patch
                .MoveEndpointByUnit(END, TextUnit_Character, -(suffix as i32))
                .map_err(io::Error::other)?
                != -(suffix as i32)
            || !patch
                .GetText(LIMIT as i32)
                .map_err(io::Error::other)?
                .as_wide()
                .iter()
                .copied()
                .eq(old_change.encode_utf16())
        {
            return Err(io::Error::other(
                "Редактор не подтвердил границы форматируемого фрагмента.",
            ));
        }
        // A single formatted run can inherit its character style on insertion. Avoid merging mixed runs.
        for attr in [
            UIA_FontWeightAttributeId,
            UIA_IsItalicAttributeId,
            UIA_ForegroundColorAttributeId,
        ] {
            let value = patch.GetAttributeValue(attr).map_err(io::Error::other)?;
            if !matches!(value.as_raw().Anonymous.Anonymous.vt, 3 | 11) {
                return Err(io::Error::other(
                    "В выделении смешано оформление. Результат доступен в «Последнем ответе».",
                ));
            }
        }
        if Target::capture() != Some(target) {
            return Err(changed());
        }
        patch.Select().map_err(io::Error::other)?;
        wait_for_value(|| {
            if Target::capture() != Some(target) {
                return Err(changed());
            }
            let selected = pattern.GetSelection().map_err(io::Error::other)?;
            if selected.Length().map_err(io::Error::other)? != 1 {
                return Ok(false);
            }
            let selected = selected.GetElement(0).map_err(io::Error::other)?;
            Ok(selected
                .CompareEndpoints(START, &patch, START)
                .map_err(io::Error::other)?
                == 0
                && selected
                    .CompareEndpoints(END, &patch, END)
                    .map_err(io::Error::other)?
                    == 0)
        })
        .map_err(|error| {
            io::Error::other(format!("Редактор не подтвердил новое выделение: {error}"))
        })?;
    }
    target.type_unicode(&new_change)?;
    let expected = format!("{}{replacement}{}", context.before, context.after);
    wait_for_value(|| {
        let current = unsafe { pattern.DocumentRange()?.GetText(FIELD_LIMIT + 1) }
            .map_err(io::Error::other)?;
        Ok(current
            .as_wide()
            .iter()
            .copied()
            .eq(expected.encode_utf16()))
    })
}

fn changed_fragment(original: &str, replacement: &str) -> (usize, usize, String, String) {
    let prefix = original
        .chars()
        .zip(replacement.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let old: Vec<_> = original.chars().collect();
    let new: Vec<_> = replacement.chars().collect();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_change: String = old[prefix..old.len() - suffix].iter().collect();
    let new_change: String = new[prefix..new.len() - suffix].iter().collect();
    (prefix, suffix, old_change, new_change)
}

fn wait_for_value(mut applied: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(450);
    loop {
        if applied()? {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::other("Приложение не подтвердило замену."));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub(crate) fn element_runtime_id(
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Option<Vec<i32>> {
    unsafe {
        let ids = element.GetRuntimeId().ok()?;
        let id = runtime_id(ids);
        let _ = windows::Win32::System::Ole::SafeArrayDestroy(ids);
        id
    }
}

fn runtime_id(array: *mut windows::Win32::System::Com::SAFEARRAY) -> Option<Vec<i32>> {
    use windows::Win32::System::Ole::*;
    if array.is_null() {
        return None;
    }
    unsafe {
        let count = SafeArrayGetUBound(array, 1).ok()? - SafeArrayGetLBound(array, 1).ok()? + 1;
        if !(1..=64).contains(&count) {
            return None;
        }
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data).ok()?;
        let result = std::slice::from_raw_parts(data.cast::<i32>(), count as usize).to_vec();
        let _ = SafeArrayUnaccessData(array);
        Some(result)
    }
}

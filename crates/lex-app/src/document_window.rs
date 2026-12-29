//! Scoped close for a confirmed Windows Notepad document tab.
use crate::{explorer_control::Apartment, selection::element_runtime_id, system_control::Window};
use std::{
    io::{self, Read},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::{
    core::{BSTR, VARIANT},
    Win32::{
        Foundation::HWND,
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        UI::Accessibility::*,
    },
};

pub(crate) struct Tab {
    confirmed: Option<Identity>,
    pending: Pending,
}

struct Pending {
    name: String,
    expected: String,
    previous: Vec<Vec<i32>>,
}

struct Identity {
    window: Window,
    id: Vec<i32>,
}

pub(crate) fn is_reference(text: &str) -> bool {
    let text = crate::custom_commands::key(text);
    let text = text.strip_prefix("а ").unwrap_or(&text);
    let text = text.strip_prefix("теперь ").unwrap_or(text);
    matches!(
        text,
        "закрой его" | "закрой ее" | "закрой этот файл" | "закрой этот документ"
    )
}

fn automation() -> windows::core::Result<IUIAutomation2> {
    unsafe {
        let api: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        api.SetConnectionTimeout(300)?;
        api.SetTransactionTimeout(350)?;
        Ok(api)
    }
}

fn elements(
    api: &IUIAutomation2,
    root: &IUIAutomationElement,
    property: UIA_PROPERTY_ID,
    value: VARIANT,
) -> windows::core::Result<IUIAutomationElementArray> {
    unsafe {
        let selector = api.CreatePropertyCondition(property, &value)?;
        root.FindAll(TreeScope_Descendants, &selector)
    }
}

fn tabs(
    api: &IUIAutomation2,
    root: &IUIAutomationElement,
) -> windows::core::Result<Vec<(Vec<i32>, IUIAutomationElement)>> {
    let elements = elements(
        api,
        root,
        UIA_ControlTypePropertyId,
        VARIANT::from(UIA_TabItemControlTypeId.0),
    )?;
    let mut result = Vec::new();
    unsafe {
        for index in 0..elements.Length()? {
            let element = elements.GetElement(index)?;
            if let Some(id) = element_runtime_id(&element) {
                result.push((id, element));
            }
        }
    }
    Ok(result)
}

fn selected(element: &IUIAutomationElement) -> bool {
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .and_then(|pattern| pattern.CurrentIsSelected())
            .is_ok_and(|selected| selected.as_bool())
    }
}

fn plain_text(text: &str) -> String {
    text.trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn contents_match(api: &IUIAutomation2, root: &IUIAutomationElement, expected: &str) -> bool {
    let value = || -> windows::core::Result<String> {
        unsafe {
            let documents = elements(
                api,
                root,
                UIA_ControlTypePropertyId,
                VARIANT::from(UIA_DocumentControlTypeId.0),
            )?;
            if documents.Length()? != 1 {
                return Ok(String::new());
            }
            let pattern = documents
                .GetElement(0)?
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)?;
            Ok(pattern.CurrentValue()?.to_string())
        }
    };
    value().is_ok_and(|text| !text.is_empty() && plain_text(&text) == expected)
}

pub(crate) fn open(
    path: &Path,
    cancelled: &AtomicBool,
    launch: impl FnOnce() -> io::Result<String>,
) -> io::Result<(String, Option<Tab>)> {
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
    {
        return launch().map(|text| (text, None));
    }
    let prepare = || -> Option<_> {
        let mut text = String::new();
        std::fs::File::open(path)
            .ok()?
            .take(262_145)
            .read_to_string(&mut text)
            .ok()?;
        if text.is_empty() || text.len() > 262_144 {
            return None;
        }
        let _com = Apartment::init().ok()?;
        let api = automation().ok()?;
        let mut previous = Vec::new();
        for item in lex_windows::windows()
            .ok()?
            .into_iter()
            .filter(|item| item.process.eq_ignore_ascii_case("notepad"))
        {
            let root = unsafe { api.ElementFromHandle(HWND(item.hwnd as isize)) }.ok()?;
            previous.extend(tabs(&api, &root).ok()?.into_iter().map(|(id, _)| id));
        }
        Some((plain_text(&text), previous))
    };
    let snapshot = if cancelled.load(Ordering::Acquire) {
        None
    } else {
        prepare()
    };
    let result = launch()?;
    let planned = snapshot.and_then(|(expected, previous)| {
        Some(Pending {
            name: path.file_name()?.to_str()?.to_owned(),
            expected,
            previous,
        })
    });
    Ok((
        result,
        planned.map(|pending| Tab {
            confirmed: pending.identify().ok(),
            pending,
        }),
    ))
}

impl Pending {
    fn identify(&self) -> io::Result<Identity> {
        let window = Window::foreground()
            .filter(|w| w.is_notepad())
            .ok_or_else(|| {
                io::Error::other("Перед закрытием оставьте документ в активной вкладке Блокнота.")
            })?;
        let handle = window
            .foreground_handle()
            .ok_or_else(|| io::Error::other("Активное окно изменилось."))?;
        let _com = Apartment::init()?;
        let api = automation().map_err(io::Error::other)?;
        let root = unsafe { api.ElementFromHandle(handle) }.map_err(io::Error::other)?;
        let (id, _) = tabs(&api, &root)
            .map_err(io::Error::other)?
            .into_iter()
            .find(|(id, tab)| {
                !self.previous.contains(id)
                    && selected(tab)
                    && unsafe { tab.CurrentName() }.is_ok_and(|label| {
                        let label = label.to_string();
                        label == self.name
                            || label.strip_prefix(&self.name).is_some_and(|suffix| {
                                suffix.starts_with(". ") || suffix.starts_with(", ")
                            })
                    })
            })
            .ok_or_else(|| {
                io::Error::other("Не найдена новая активная вкладка с именем открытого файла.")
            })?;
        if !contents_match(&api, &root, &self.expected) {
            return Err(io::Error::other(
                "Текст активной вкладки не совпадает с открытым файлом.",
            ));
        }
        Ok(Identity { window, id })
    }
}

impl Tab {
    pub(crate) fn close(self, cancelled: &AtomicBool) -> io::Result<String> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"));
        }
        self.confirmed
            .map_or_else(|| self.pending.identify(), Ok)?
            .close(cancelled)
    }
}

impl Identity {
    pub(crate) fn close(self, cancelled: &AtomicBool) -> io::Result<String> {
        fn missing() -> io::Error {
            io::Error::other("Открытая вкладка не подтверждена. Вернитесь к документу.")
        }
        let handle = self.window.foreground_handle().ok_or_else(missing)?;
        let _com = Apartment::init()?;
        let api = automation().map_err(io::Error::other)?;
        let root = unsafe { api.ElementFromHandle(handle) }.map_err(io::Error::other)?;
        let tab = tabs(&api, &root)
            .map_err(io::Error::other)?
            .into_iter()
            .find(|(id, tab)| *id == self.id && selected(tab))
            .map(|(_, tab)| tab)
            .ok_or_else(missing)?;
        let buttons = elements(
            &api,
            &tab,
            UIA_AutomationIdPropertyId,
            VARIANT::from(BSTR::from("CloseButton")),
        )
        .map_err(io::Error::other)?;
        let invoke = unsafe {
            if buttons.Length().map_err(io::Error::other)? != 1 {
                return Err(missing());
            }
            buttons
                .GetElement(0)
                .and_then(|button| {
                    button.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                })
                .map_err(io::Error::other)?
        };
        if cancelled.load(Ordering::Acquire)
            || self.window.foreground_handle() != Some(handle)
            || !selected(&tab)
        {
            return Err(missing());
        }
        unsafe { invoke.Invoke() }.map_err(io::Error::other)?;
        let deadline = Instant::now() + Duration::from_millis(700);
        loop {
            if !self.window.is_live()
                || tabs(&api, &root).is_ok_and(|tabs| tabs.iter().all(|(id, _)| *id != self.id))
            {
                return Ok("Документ закрыт.".into());
            }
            if Instant::now() >= deadline || cancelled.load(Ordering::Acquire) {
                return Err(io::Error::other(
                    "Закрытие документа не подтверждено. Проверьте окно Блокнота.",
                ));
            }
            std::thread::sleep(Duration::from_millis(35));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_reference, plain_text};

    #[test]
    fn file_close_is_a_document_reference_without_a_global_window_command() {
        assert!(is_reference("Теперь закрой его."));
        assert!(is_reference("А теперь закрой этот документ"));
        assert!(!is_reference("Закрой последнее приложение"));
        assert!(!is_reference("Закрой окно"));
    }

    #[test]
    fn document_identity_agrees_with_notepad_line_endings() {
        assert_eq!(
            plain_text("\u{feff}Один\r\nДва\r\n"),
            plain_text("Один\rДва\r")
        );
        assert_ne!(plain_text("Работа"), plain_text("Заметки"));
    }

    #[test]
    #[ignore = "opens two disposable Notepad tabs in the Windows desktop"]
    fn windows_close_preserves_the_other_same_name_tab() {
        use super::*;
        let profile = crate::test_profile::TestProfile::new();
        let work = profile.path().join("Работа");
        std::fs::create_dir(&work).unwrap();
        let name = format!("Отчёт LEX QA {}.txt", std::process::id());
        let decoy = profile.path().join(&name);
        let report = work.join(&name);
        std::fs::write(&decoy, "LEX test decoy\r\n").unwrap();
        std::fs::write(&report, "LEX test target\r\n").unwrap();
        let cancelled = AtomicBool::new(false);
        let launch = |path: &Path| {
            std::process::Command::new("notepad.exe")
                .arg(path)
                .spawn()?;
            Ok("Отправлено".to_string())
        };
        let (_, decoy) = open(&decoy, &cancelled, || launch(&decoy)).unwrap();
        let decoy = decoy.expect("decoy snapshot");
        std::thread::sleep(Duration::from_millis(1400));
        let expected_decoy = decoy.pending.identify().expect("decoy UIA identity");
        let (_, target) = open(&report, &cancelled, || launch(&report)).unwrap();
        let target = target.expect("report snapshot");
        std::thread::sleep(Duration::from_millis(900));
        let target_before = target.pending.identify().expect("report UIA identity");
        assert_ne!(target_before.id, expected_decoy.id);
        assert_eq!(target.close(&cancelled).unwrap(), "Документ закрыт.");
        std::thread::sleep(Duration::from_millis(250));
        let decoy_after = decoy.pending.identify().expect("decoy still selected");
        assert_eq!(decoy_after.id, expected_decoy.id);
        decoy_after.close(&cancelled).unwrap();
    }
}

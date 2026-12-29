//! Shared feedback channels and notification policy; no window or renderer ownership.
use crate::web_search;
use std::sync::{Arc, Mutex};

type Notice = (&'static str, String);

#[derive(Clone, Default)]
pub(crate) struct Feedback(Arc<Mutex<String>>);
impl Feedback {
    pub(crate) fn set(&self, text: impl Into<String>) {
        if let Ok(mut status) = self.0.lock() {
            *status = text.into();
        }
    }
    pub(crate) fn with_text(&self, read: impl FnOnce(&str)) {
        if let Ok(status) = self.0.lock() {
            read(&status);
        }
    }
}

#[derive(Clone)]
struct Slot<T>(Arc<Mutex<Option<T>>>);
impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }
}
impl<T> Slot<T> {
    fn put(&self, value: T, post: impl FnOnce()) {
        if let Ok(mut pending) = self.0.lock() {
            *pending = Some(value);
            post();
        }
    }
    fn take(&self) -> Option<T> {
        self.0.lock().ok().and_then(|mut value| value.take())
    }
    fn last(&self) -> Option<T>
    where
        T: Clone,
    {
        self.0.lock().ok().and_then(|value| value.clone())
    }
}

#[derive(Clone, Default)]
pub(crate) struct Service {
    card: Slot<Notice>,
    result: Slot<Notice>,
    reminder: Slot<String>,
    answer: Slot<String>,
    web: Slot<web_search::Answer>,
}

pub(crate) enum Delivery {
    Inline { text: String, transient: bool },
    Popup { title: &'static str, body: String },
    Suppressed,
}

impl Service {
    pub(crate) fn card(&self, title: &'static str, body: String, post: impl FnOnce()) {
        self.card.put((title, body), post);
    }
    pub(crate) fn command_result(&self, title: &'static str, body: &str, post: impl FnOnce()) {
        let text = body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect();
        self.result.put((title, text), post);
    }
    pub(crate) fn reminder(&self, body: String, post: impl FnOnce()) {
        self.reminder.put(body, post);
    }
    pub(crate) fn show_web(&self, answer: web_search::Answer, post: impl FnOnce()) {
        self.web.put(answer, post);
    }
    pub(crate) fn show_answer(&self, text: String, notify: bool, post_card: impl FnOnce()) {
        let shown = self
            .web
            .0
            .lock()
            .ok()
            .and_then(|web| web.as_ref().map(|answer| answer.text == text))
            .unwrap_or(false);
        if notify && !shown {
            self.card("Ответ LEX", text.clone(), post_card);
        }
        self.answer.put(text, || {});
    }
    pub(crate) fn last_answer(&self) -> Option<String> {
        self.answer.last()
    }
    pub(crate) fn last_web(&self) -> Option<web_search::Answer> {
        self.web.last()
    }
    pub(crate) fn take_card(&self) -> Option<Notice> {
        self.card.take()
    }
    pub(crate) fn take_result(&self) -> Option<Notice> {
        self.result.take()
    }
    pub(crate) fn take_reminder(&self) -> Option<String> {
        self.reminder.take()
    }
    pub(crate) fn result_delivery(
        (title, body): Notice,
        in_workspace: bool,
        fullscreen: impl FnOnce() -> bool,
    ) -> Delivery {
        if in_workspace {
            Delivery::Inline {
                text: format!("{title} · {body}"),
                transient: true,
            }
        } else if !fullscreen() {
            Delivery::Popup { title, body }
        } else {
            Delivery::Suppressed
        }
    }
    pub(crate) fn reminder_delivery(body: String, workspace_visible: bool) -> Delivery {
        if workspace_visible {
            Delivery::Inline {
                text: format!("Напоминание: {body}"),
                transient: false,
            }
        } else {
            Delivery::Popup {
                title: "Напоминание LEX",
                body,
            }
        }
    }
    pub(crate) fn update_delivery(
        workspace_visible: bool,
        message: impl FnOnce() -> String,
    ) -> Delivery {
        if workspace_visible {
            Delivery::Suppressed
        } else {
            Delivery::Popup {
                title: "Обновление LEX",
                body: message(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_is_shared_and_read_under_the_existing_lock() {
        let feedback = Feedback::default();
        let other = feedback.clone();
        feedback.set("Настройки сохранены");
        other.with_text(|text| assert_eq!(text, "Настройки сохранены"));
        other.set("Микрофон недоступен");
        feedback.with_text(|text| assert_eq!(text, "Микрофон недоступен"));
    }
    #[test]
    fn pending_notices_keep_latest_value_and_are_consumed_once() {
        let service = Service::default();
        let other = service.clone();
        let mut posts = 0;
        service.card("Первое", "первый".into(), || posts += 1);
        service.card("Второе", "второй".into(), || posts += 1);
        service.reminder("напоминание".into(), || posts += 1);
        assert_eq!(posts, 3);
        assert_eq!(other.take_card(), Some(("Второе", "второй".into())));
        assert!(service.take_card().is_none());
        assert_eq!(other.take_reminder().as_deref(), Some("напоминание"));
        assert!(service.take_reminder().is_none());
    }
    #[test]
    fn command_text_is_normalized_and_bounded_by_unicode_characters() {
        let service = Service::default();
        service.command_result(
            "Готово",
            &format!("  {}\n  выполнено", "я".repeat(170)),
            || {},
        );
        let (title, body) = service.take_result().unwrap();
        assert_eq!(title, "Готово");
        assert_eq!(body.chars().count(), 160);
        service.command_result("Готово", "   открыто\n\tдва приложения  ", || {});
        assert_eq!(service.take_result().unwrap().1, "открыто два приложения");
    }
    #[test]
    fn result_routing_prefers_foreground_workspace_and_suppresses_fullscreen() {
        let notice = ("Готово", "Открыт Steam".into());
        assert!(matches!(
            Service::result_delivery(notice.clone(), true, || panic!("unused fullscreen query")),
            Delivery::Inline {
                transient: true,
                ..
            }
        ));
        assert!(matches!(
            Service::result_delivery(notice.clone(), false, || true),
            Delivery::Suppressed
        ));
        assert!(matches!(
            Service::result_delivery(notice, false, || false),
            Delivery::Popup { .. }
        ));
    }
    #[test]
    fn reminders_and_update_notifications_preserve_visibility_rules() {
        assert!(
            matches!(Service::reminder_delivery("встреча".into(), true), Delivery::Inline { text, transient: false } if text == "Напоминание: встреча")
        );
        assert!(matches!(
            Service::reminder_delivery("встреча".into(), false),
            Delivery::Popup {
                title: "Напоминание LEX",
                ..
            }
        ));
        assert!(matches!(
            Service::update_delivery(true, || panic!("unused updater read")),
            Delivery::Suppressed
        ));
        assert!(matches!(
            Service::update_delivery(false, || "Доступна версия".into()),
            Delivery::Popup {
                title: "Обновление LEX",
                ..
            }
        ));
    }
    #[test]
    fn web_reply_does_not_duplicate_card_but_last_answer_is_kept() {
        let service = Service::default();
        let web = crate::web_search::Answer {
            text: "Ответ из сети".into(),
            sources: Vec::new(),
        };
        service.show_web(web, || {});
        service.show_answer("Ответ из сети".into(), true, || {
            panic!("duplicate card")
        });
        assert_eq!(service.last_answer().as_deref(), Some("Ответ из сети"));
        assert!(service.take_card().is_none());
        service.show_answer("Другой ответ".into(), false, || {
            panic!("disabled card")
        });
        assert!(service.take_card().is_none());
        service.show_answer("Ответ без голоса".into(), true, || {});
        assert_eq!(
            service.take_card(),
            Some(("Ответ LEX", "Ответ без голоса".into()))
        );
        assert_eq!(service.last_web().unwrap().text, "Ответ из сети");
    }

    #[test]
    #[ignore = "requires native Windows windows/message loop and visible test notification"]
    fn windows_notification_service_popup_feedback_and_focus() -> std::io::Result<()> {
        use std::{
            cell::Cell,
            io,
            time::{Duration, Instant},
        };
        use windows::{
            core::{w, PCWSTR},
            Win32::{
                Foundation::*, System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*,
            },
        };
        struct OwnedWindow(HWND);
        impl Drop for OwnedWindow {
            fn drop(&mut self) {
                unsafe {
                    if IsWindow(self.0).as_bool() {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
        }
        fn pump(duration: Duration) {
            let end = Instant::now() + duration;
            while Instant::now() < end {
                unsafe {
                    let mut message = MSG::default();
                    while PeekMessageW(&mut message, HWND(0), 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let instance = HINSTANCE(
            unsafe { GetModuleHandleW(None) }
                .map_err(io::Error::other)?
                .0,
        );
        let owner = OwnedWindow(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("LEX QA feedback"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                240,
                120,
                HWND(0),
                HMENU(0),
                instance,
                None,
            )
        });
        if owner.0 .0 == 0 {
            return Err(io::Error::last_os_error());
        }
        let label = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_CHILD,
                0,
                0,
                230,
                24,
                owner.0,
                HMENU(0),
                instance,
                None,
            )
        };
        if label.0 == 0 {
            return Err(io::Error::last_os_error());
        }
        let feedback = Feedback::default();
        feedback.set("Настройки сохранены — проверка LEX");
        feedback.with_text(|text| {
            let text: Vec<_> = text.encode_utf16().chain([0]).collect();
            let _ = unsafe { SetWindowTextW(label, PCWSTR(text.as_ptr())) };
        });
        let mut actual = [0u16; 128];
        let count = unsafe { GetWindowTextW(label, &mut actual) };
        assert_eq!(
            String::from_utf16_lossy(&actual[..count as usize]),
            "Настройки сохранены — проверка LEX"
        );
        let foreground = unsafe { GetForegroundWindow() };
        let notifications = Service::default();
        let mut posted = false;
        notifications.command_result("LEX QA", "Проверка уведомления завершена", || posted = true);
        assert!(posted);
        let notice = notifications.take_result().expect("pending notification");
        let Delivery::Popup { title, body } = Service::result_delivery(notice, false, || false)
        else {
            panic!("popup not routed")
        };
        let slot = Cell::new(HWND::default());
        crate::native_view::notification(owner.0, &slot, title, body);
        let popup = OwnedWindow(slot.get());
        assert!(unsafe { IsWindow(popup.0) }.as_bool());
        pump(Duration::from_millis(450));
        assert!(unsafe { IsWindowVisible(popup.0) }.as_bool());
        assert_eq!(
            unsafe { GetForegroundWindow() },
            foreground,
            "notification stole focus"
        );
        let _ = unsafe { PostMessageW(popup.0, WM_CLOSE, WPARAM(0), LPARAM(0)) };
        pump(Duration::from_millis(600));
        assert!(
            !unsafe { IsWindow(popup.0) }.as_bool(),
            "notification did not close"
        );
        let web_slot = Cell::new(HWND::default());
        let key = |hwnd, code| MSG {
            hwnd,
            message: WM_KEYDOWN,
            wParam: WPARAM(usize::from(code)),
            ..Default::default()
        };
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetFocus, SetActiveWindow, SetFocus, VK_ESCAPE, VK_RETURN, VK_TAB,
        };
        let web = |text: &str| crate::web_search::Answer {
            text: text.into(),
            sources: Vec::new(),
        };
        crate::native_view::web(owner.0, &web_slot, web("Первый веб-ответ"), false);
        let web_window = OwnedWindow(web_slot.get());
        assert!(unsafe { IsWindow(web_window.0) }.as_bool());
        pump(Duration::from_millis(350));
        assert!(unsafe { IsWindowVisible(web_window.0) }.as_bool());
        let style = unsafe { GetWindowLongPtrW(web_window.0, GWL_EXSTYLE) } as u32;
        assert_eq!(style & WS_EX_NOACTIVATE.0, 0);
        crate::native_view::web(owner.0, &web_slot, web("Уточнённый веб-ответ"), false);
        assert_eq!(web_slot.get(), web_window.0, "web reply opened a duplicate");
        assert_eq!(unsafe { GetForegroundWindow() }, foreground);
        assert_eq!(
            unsafe {
                SendMessageW(
                    web_window.0,
                    WM_MOUSEACTIVATE,
                    WPARAM(web_window.0 .0 as usize),
                    LPARAM(0),
                )
            }
            .0,
            MA_ACTIVATE as isize,
        );
        unsafe {
            let _ = SetActiveWindow(web_window.0);
            let _ = SetFocus(web_window.0);
        }
        let body = unsafe { GetFocus() };
        assert_ne!(body, web_window.0);
        assert_eq!(unsafe { GetParent(body) }, web_window.0);
        let tab = key(body, VK_TAB.0);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &tab
        ));
        let close = unsafe { GetFocus() };
        assert_ne!(close, body);
        assert_eq!(unsafe { GetParent(close) }, web_window.0);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(close, VK_TAB.0)
        ));
        let mut expanded = RECT::default();
        unsafe { GetWindowRect(web_window.0, &mut expanded) }.map_err(io::Error::other)?;
        let fold = unsafe { GetFocus() };
        assert_ne!(fold, body);
        assert_ne!(fold, close);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(fold, VK_RETURN.0)
        ));
        pump(Duration::from_millis(400));
        assert!(!unsafe { IsWindowVisible(body) }.as_bool());
        let mut compact = RECT::default();
        unsafe { GetWindowRect(web_window.0, &mut compact) }.map_err(io::Error::other)?;
        let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(web_window.0) }.max(96);
        assert_eq!(
            (compact.left, compact.top, compact.right),
            (expanded.left, expanded.top, expanded.right)
        );
        assert_eq!(
            compact.bottom - compact.top,
            (45. * dpi as f32 / 96.).round() as i32
        );

        assert_eq!(unsafe { GetFocus() }, fold);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(fold, VK_RETURN.0)
        ));
        pump(Duration::from_millis(400));
        assert!(unsafe { IsWindowVisible(body) }.as_bool());
        let mut restored = RECT::default();
        unsafe { GetWindowRect(web_window.0, &mut restored) }.map_err(io::Error::other)?;
        assert_eq!(restored, expanded);

        assert_eq!(unsafe { GetFocus() }, fold);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(fold, VK_TAB.0)
        ));
        let pin = unsafe { GetFocus() };
        assert_ne!(pin, body);
        assert_ne!(pin, close);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(pin, VK_RETURN.0)
        ));
        pump(Duration::from_millis(50));
        use windows::Win32::UI::Controls::BST_CHECKED;
        assert_eq!(
            unsafe { SendMessageW(pin, BM_GETCHECK, WPARAM(0), LPARAM(0)) }.0,
            BST_CHECKED.0 as isize
        );
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(pin, VK_TAB.0)
        ));
        assert_eq!(unsafe { GetFocus() }, body);
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(close, VK_RETURN.0)
        ));
        pump(Duration::from_millis(450));
        assert!(!unsafe { IsWindow(web_window.0) }.as_bool());
        crate::native_view::web(owner.0, &web_slot, web("Ещё один ответ"), false);
        let web_window = OwnedWindow(web_slot.get());
        assert!(crate::native_view::web_key(
            web_window.0,
            HWND::default(),
            &key(web_window.0, VK_ESCAPE.0)
        ));
        pump(Duration::from_millis(450));
        assert!(!unsafe { IsWindow(web_window.0) }.as_bool());

        let page_slot = Cell::new(HWND::default());
        crate::native_view::answer(owner.0, &page_slot, "Веб-ответов пока нет".into());
        let page = OwnedWindow(page_slot.get());
        unsafe {
            let _ = ShowWindow(owner.0, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(page.0, SW_SHOWNOACTIVATE);
        }
        let source = unsafe { FindWindowExW(page.0, None, w!("BUTTON"), None) };
        assert_ne!(source.0, 0);
        assert!(!unsafe { IsWindowVisible(source) }.as_bool());
        let mut searchable = web("Ответ с источником");
        searchable.sources.push(crate::web_search::Source {
            title: "Локальная заглушка источника".into(),
            url: "https://example.invalid/source".into(),
            snippet: String::new(),
        });
        crate::native_view::web(owner.0, &page_slot, searchable, true);
        assert_eq!(page_slot.get(), page.0);
        assert!(unsafe { IsWindowVisible(source) }.as_bool());
        let tabstop = unsafe { GetWindowLongPtrW(source, GWL_STYLE) } as u32;
        assert_ne!(tabstop & WS_TABSTOP.0, 0);
        assert!(crate::native_view::web_key(
            HWND::default(),
            page.0,
            &key(source, VK_RETURN.0)
        ));
        let mut click = MSG::default();
        assert!(
            unsafe { PeekMessageW(&mut click, source, BM_CLICK, BM_CLICK, PM_REMOVE) }.as_bool()
        );
        assert_eq!(click.hwnd, source);

        crate::voice::emit(&serde_json::json!({"event":"notification_service_verified","feedback_label":true,"popup_shown":true,"popup_closed":true,"focus_preserved":true,"web_card_reused":true,"tab":true,"enter":true,"escape":true,"embedded_sources_keyboard":true,"pin_keyboard":true,"fold_keyboard":true}))
            .map_err(|error| io::Error::other(error.to_string()))
    }
}

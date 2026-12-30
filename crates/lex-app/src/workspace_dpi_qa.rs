use super::*;
use crate::{screen_capture, test_profile::TestProfile, ui_theme::TEST_WINDOW_DPI};
use windows::Win32::UI::HiDpi::GetDpiForWindow;

fn pump_for(duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        unsafe {
            let mut message = MSG::default();
            while Instant::now() < deadline
                && PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool()
            {
                if !navigation_key(GetAncestor(message.hwnd, GA_ROOT), &message) {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}

fn capture(window: HWND, path: &Path) {
    if std::env::var_os("LEX_QA_PRINT_CLIENT").is_some() {
        let frame = screen_capture::capture_qa_client(window);
        image::save_buffer(
            path,
            &frame.rgb,
            frame.width,
            frame.height,
            image::ColorType::Rgb8,
        )
        .unwrap();
        return;
    }
    unsafe {
        let mut outer = RECT::default();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        GetWindowRect(window, &mut outer).unwrap();
        GetClientRect(window, &mut client).unwrap();
        assert!(ClientToScreen(window, &mut origin).as_bool());
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        assert!(origin.x + client.right <= GetSystemMetrics(SM_CXSCREEN));
        let mut rgb = Vec::new();
        let mut row = 0;
        while row < client.bottom {
            let y = if row == 0 { outer.top } else { outer.top - row };
            MoveWindow(
                window,
                outer.left,
                y,
                outer.right - outer.left,
                outer.bottom - outer.top,
                true,
            )
            .unwrap();
            pump_for(Duration::from_millis(120));
            assert!(RedrawWindow(
                window,
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW
            )
            .as_bool());
            let _ = GdiFlush();
            std::thread::sleep(Duration::from_millis(35));
            let mut current = POINT::default();
            assert!(ClientToScreen(window, &mut current).as_bool());
            let screen_y = current.y + row;
            let available = screen_h - screen_y - 16;
            let remaining = client.bottom - row;
            // Split a tall window into substantial strips. A tiny final strip at
            // the window edge can legitimately contain only the background.
            let height = if remaining > available {
                available.min((remaining + 1) / 2)
            } else {
                remaining
            };
            assert!(height > 16);
            for x in [current.x + 24, current.x + client.right - 24] {
                for y in [screen_y + 8, screen_y + height - 8] {
                    let hit = WindowFromPoint(POINT { x, y });
                    assert_eq!(GetAncestor(hit, GA_ROOT), window, "capture area occluded");
                }
            }
            rgb.extend(
                screen_capture::capture_qa_strip(current.x, screen_y, client.right, height).rgb,
            );
            row += height;
        }
        MoveWindow(
            window,
            outer.left,
            outer.top,
            outer.right - outer.left,
            outer.bottom - outer.top,
            true,
        )
        .unwrap();
        image::save_buffer(
            path,
            &rgb,
            client.right as u32,
            client.bottom as u32,
            image::ColorType::Rgb8,
        )
        .unwrap();
    }
}

fn capture_navigation(window: HWND, dir: &Path) {
    unsafe {
        let button = GetDlgItem(window, HOME as i32);
        let point = LPARAM(20 | (20 << 16));
        let message = MSG {
            hwnd: button,
            message: WM_LBUTTONDOWN,
            ..Default::default()
        };
        let _ = navigation_key(window, &message);
        SendMessageW(button, WM_MOUSEMOVE, WPARAM(0), point);
        pump_for(Duration::from_millis(750));
        capture(window, &dir.join("hover.png"));
        SendMessageW(button, WM_LBUTTONDOWN, WPARAM(1), point);
        pump_for(Duration::from_millis(750));
        capture(window, &dir.join("held.png"));
        SendMessageW(button, WM_LBUTTONUP, WPARAM(0), point);
        pump_for(Duration::from_millis(350));
        assert_eq!(
            SendMessageW(button, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)).0 & UISF_HIDEFOCUS as isize,
            UISF_HIDEFOCUS as isize
        );
        assert_eq!(FindWindowW(w!("LexNativeSidebarHint"), None).0, 0);
        assert_eq!(FindWindowW(w!("LexNativeSidebarFocus"), None).0, 0);
        capture(window, &dir.join("selected.png"));
    }
}

#[test]
#[ignore = "captures real native workspace windows at test DPI, with a disposable profile"]
fn windows_workspace_render_dpi_matrix() {
    let root = TestProfile::new();
    let output = PathBuf::from(std::env::var_os("LEX_WORKSPACE_DPI_FRAMES").unwrap());
    for dpi in [96, 120, 144, 168, 192] {
        TEST_WINDOW_DPI.set(Some(dpi));
        let dir = output.join(dpi.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let view = View::default();
        {
            let mut snapshot = view.0.lock().unwrap();
            let request = "Ты можешь помочь настроить мой проект?";
            let reply = concat!(
                "Конечно. Начнём с окружения и зависимостей.\r\n",
                "1. Проверим инструменты сборки.\r\n",
                "2. Подключим нужные интеграции.\r\n",
                "3. Проверим ключевые функции."
            );
            let request_block = format!("\r\n\r\nВы\r\n{request}\r\n\r\n");
            let response_start = caption_units(&request_block);
            snapshot.transcript = format!("{request_block}LEX\r\n{reply}");
            snapshot.speaker_marks =
                vec![(2, 4, false), (response_start, response_start + 3, true)];
            snapshot.last_reply = reply.to_owned();
            snapshot.active = Some(0);
            snapshot.titles = [
                "Настройка проекта",
                "Gaming Copilot",
                "Интеграция с Codex",
                "Идеи для интерфейса",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            snapshot.dates = vec![Some(crate::profile::unix_seconds()); snapshot.titles.len()];
        }
        view.dictation_available(true);
        view.voice_ready(true);
        view.home_state(true, Some(crate::performance::Profile::Balanced));
        let slot = Cell::new(HWND::default());
        println!("Creating workspace at {dpi} DPI");
        let window = show(
            HWND::default(),
            &slot,
            view.clone(),
            sender.clone(),
            Updater::new(root.path().into()),
            root.path(),
        );
        assert_ne!(window.0, 0);
        unsafe {
            println!("Sizing workspace at {dpi} DPI");
            let px = |dip| (dip * dpi as i32 + 48) / 96;
            let mut outer = RECT::default();
            let mut client = RECT::default();
            GetWindowRect(window, &mut outer).unwrap();
            GetClientRect(window, &mut client).unwrap();
            SetWindowPos(
                window,
                HWND_TOPMOST,
                12,
                10,
                px(900) + outer.right - outer.left - client.right,
                px(676) + outer.bottom - outer.top - client.bottom,
                SWP_SHOWWINDOW,
            )
            .unwrap();
            println!("Rendering workspace at {dpi} DPI");
            pump_for(Duration::from_millis(450));
            println!(
                "layout dpi {dpi}, physical monitor dpi {}",
                GetDpiForWindow(window)
            );
            let notice = GetDlgItem(window, HEADER_NOTICE as i32);
            let status = GetDlgItem(window, HOME_STATUS as i32);
            assert_eq!(GetDlgItem(window, 411).0, 0);
            assert_eq!(GetDlgItem(window, 412).0, 0);
            let mut notice_rect = RECT::default();
            let mut status_rect = RECT::default();
            let mut text = [0; 40];
            GetWindowRect(notice, &mut notice_rect).unwrap();
            GetWindowRect(status, &mut status_rect).unwrap();
            let len = GetWindowTextW(status, &mut text);
            assert_eq!(
                String::from_utf16_lossy(&text[..len as usize]),
                "Готов к работе"
            );
            assert!(status_rect.right + px(10) <= notice_rect.left);
            assert!(status_rect.bottom - status_rect.top >= px(30));
            capture(window, &dir.join("home.png"));
            SendMessageW(window, WM_COMMAND, WPARAM(CONVERSATION), LPARAM(0));
            // Flush the first RichEdit layout before starting simulated playback.
            pump_for(Duration::from_millis(450));
            assert!(IsWindowVisible(GetDlgItem(window, CHAT_STATUS as i32)).as_bool());
            let phrase = "Проверим окружение и зависимости.";
            let word = "окружение";
            let start = phrase.find(word).unwrap();
            {
                let mut snapshot = view.0.lock().unwrap();
                snapshot.busy = true;
                snapshot.spoken = phrase.to_owned();
                snapshot.spoken_word = Some(start..start + word.len());
                snapshot.revision += 1;
            }
            let panel = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Panel;
            let mark = read_along::label_range(&Some(start..start + word.len()));
            let deadline = Instant::now() + Duration::from_secs(2);
            while (*panel).spoken_mark != mark && Instant::now() < deadline {
                pump_for(Duration::from_millis(25));
            }
            assert_eq!((*panel).spoken_mark, mark);
            let len = GetWindowTextW(status, &mut text);
            assert_eq!(String::from_utf16_lossy(&text[..len as usize]), "В работе");
            capture(window, &dir.join("read-along.png"));
            view.0.lock().unwrap().spoken_word = None;
            pump_for(Duration::from_millis(70));
            assert_eq!((*panel).spoken_mark, None);
            assert_eq!((*panel).spoken_anchor, mark);
            let next = "Новый ответ уже звучит.";
            {
                let mut snapshot = view.0.lock().unwrap();
                snapshot.spoken = next.into();
                snapshot.spoken_word = Some(0.."Новый".len());
                snapshot.revision += 1;
            }
            let panel = panel.cast_mut();
            (*panel).refresh_spoken_word();
            assert_eq!((*panel).spoken_text, next);
            assert_eq!(
                (*panel).spoken_mark,
                read_along::label_range(&Some(0.."Новый".len()))
            );
            {
                let mut snapshot = view.0.lock().unwrap();
                snapshot.busy = false;
                snapshot.spoken.clear();
                snapshot.spoken_word = None;
                snapshot.revision += 1;
            }
            (*panel).refresh_spoken_word();
            assert_eq!((*panel).spoken_mark, None);
            assert_eq!((*panel).spoken_anchor, None);
            assert!(!(*panel).spoken_clock);
            capture_navigation(window, &dir);
            SendMessageW(window, WM_COMMAND, WPARAM(CONVERSATION), LPARAM(0));
            pump_for(Duration::from_millis(320));
            capture(window, &dir.join("conversation.png"));
            SendMessageW(window, WM_COMMAND, WPARAM(TOOLS), LPARAM(0));
            pump_for(Duration::from_millis(320));
            capture(window, &dir.join("tools.png"));
            SendMessageW(window, WM_COMMAND, WPARAM(GAMING), LPARAM(0));
            pump_for(Duration::from_millis(250));
            let summary = GetDlgItem(window, GAME_LATEST as i32);
            let details = GetDlgItem(window, DETAILS as i32);
            assert!(IsWindowVisible(summary).as_bool());
            assert!(!IsWindowVisible(details).as_bool());
            capture(window, &dir.join("gaming.png"));
            SendMessageW(window, WM_COMMAND, WPARAM(GAME_DETAILS), LPARAM(0));
            assert!(!IsWindowVisible(summary).as_bool());
            assert!(IsWindowVisible(details).as_bool());
            SendMessageW(window, WM_COMMAND, WPARAM(GAME_DETAILS), LPARAM(0));
            assert!(IsWindowVisible(summary).as_bool());
            assert!(!IsWindowVisible(details).as_bool());
            assert!(!IsWindowVisible(GetDlgItem(window, DEVELOPER as i32)).as_bool());
            view.1.lock().unwrap().developer_tab = true;
            (*panel).refresh();
            assert!(IsWindowVisible(GetDlgItem(window, DEVELOPER as i32)).as_bool());
            let hub_slot = Cell::new(HWND::default());
            crate::native_view::hub(
                window,
                &hub_slot,
                crate::hub::View::default(),
                root.path().into(),
            );
            SendMessageW(window, SELECT_PAGE, WPARAM(106), LPARAM(hub_slot.get().0));
            pump_for(Duration::from_millis(320));
            capture(window, &dir.join("developer.png"));
            let settings = crate::input_settings::embed(
                window,
                HWND::default(),
                root.path(),
                sender,
                Default::default(),
                true,
                crate::model_packs::Store::new(root.path(), root.path()),
            );
            SendMessageW(window, SELECT_PAGE, WPARAM(109), LPARAM(settings.0));
            pump_for(Duration::from_millis(320));
            let categories = [445, 447, 448, 449, 446];
            for pair in categories.windows(2) {
                let from = GetDlgItem(settings, pair[0]);
                let to = GetDlgItem(settings, pair[1]);
                assert_ne!(from.0, 0);
                assert_ne!(to.0, 0);
                assert_eq!(GetNextDlgTabItem(settings, from, false), to);
                assert_eq!(GetNextDlgTabItem(settings, to, true), from);
            }
            capture(window, &dir.join("settings.png"));
            DestroyWindow(window).unwrap();
        }
    }
    TEST_WINDOW_DPI.set(None);
}

#[test]
#[ignore = "captures native GDI status frames on Windows"]
fn windows_scramble_text_preserves_visible_glyphs() {
    let output = PathBuf::from(std::env::var_os("LEX_SCRAMBLE_FRAMES").unwrap());
    std::fs::create_dir_all(&output).unwrap();
    for dpi in [96, 120, 144, 168, 192] {
        TEST_WINDOW_DPI.set(Some(dpi));
        let width = 156 * dpi as i32 / 96;
        let height = 38 * dpi as i32 / 96;
        let area = RECT {
            right: width,
            bottom: height,
            ..RECT::default()
        };
        let format = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &format, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let previous = SelectObject(dc, bitmap);
            let count = width as usize * height as usize;
            let font = lex_capsule::typography::font(lex_capsule::typography::Role::Button, dpi);
            let mut former: Option<Vec<u8>> = None;
            let mut rises = 0;
            for frame in 0..=12 {
                crate::ui_theme::buffered_control(dc, area, |target, region| {
                    paint_home_status(
                        target,
                        region,
                        HWND::default(),
                        font,
                        HomeStatus::Ready,
                        frame as f32 / 12.,
                    );
                });
                let _ = GdiFlush();
                let pixels = std::slice::from_raw_parts(bits.cast::<[u8; 4]>(), count);
                let light: Vec<_> = pixels
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| {
                        let x = index % width as usize;
                        let y = index / width as usize;
                        x >= width as usize / 3
                            && x < width as usize * 9 / 10
                            && y >= height as usize / 5
                            && y < height as usize * 4 / 5
                    })
                    .map(|(_, pixel)| pixel[1])
                    .collect();
                assert!(light.iter().filter(|&&value| value > 100).count() > 60);
                if let Some(previous) = &former {
                    for (&a, &b) in previous.iter().zip(&light) {
                        // Different antialias rounding can move a channel by one step.
                        assert!(b.saturating_add(1) >= a, "glyph dimmed at {dpi} DPI");
                        rises += usize::from(b > a);
                    }
                }
                former = Some(light);
                let rgb: Vec<_> = pixels.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
                image::save_buffer(
                    output.join(format!("{dpi}-{frame:02}.png")),
                    &rgb,
                    width as u32,
                    height as u32,
                    image::ColorType::Rgb8,
                )
                .unwrap();
            }
            assert!(rises > 0, "no Scramble Text transition at {dpi} DPI");
            let _ = SelectObject(dc, previous);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(dc);
        }
    }
    TEST_WINDOW_DPI.set(None);
}

#[test]
fn workspace_fit_respects_short_work_area_at_175_and_200_percent() {
    let work = RECT {
        left: -1920,
        top: -136,
        right: 0,
        bottom: 896,
    };
    let requested = RECT {
        left: -1600,
        top: 120,
        right: -120,
        bottom: 1460,
    };
    for dpi in [168, 192] {
        let fitted = fit_workspace(requested, work, dpi);
        assert_eq!(fitted.top, work.top);
        assert_eq!(fitted.bottom, work.bottom);
        assert!(fitted.left >= work.left && fitted.right <= work.right);
        assert!(fitted.right - fitted.left >= 710 * dpi / 96);
        assert_eq!(workspace_min_size(dpi, work).cy, 1032);
    }
    assert_eq!(workspace_min_size(96, work).cy, 665);
}

#[test]
#[ignore = "opens an isolated native chat and settings panel"]
fn windows_chat_live_controls() {
    let profile = TestProfile::new();
    let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let view = View::default();
    let mut chat = Workspace::open(profile.path().join("conversations.json"), view.clone());
    let slot = Cell::new(HWND::default());
    let window = show(
        HWND::default(),
        &slot,
        view,
        sender.clone(),
        Updater::new(profile.path().into()),
        profile.path(),
    );
    assert_ne!(window.0, 0);
    chat.begin("Предыдущий вопрос".into(), true);
    assert!(chat.finish("Старый ответ"));
    chat.begin("Проверка".into(), true);
    chat.stream(&"Первая строка.\nВторая строка.\n".repeat(40));
    pump_for(Duration::from_millis(350));
    unsafe {
        let edit = GetDlgItem(window, 305);
        let _ = ShowWindow(window, SW_MINIMIZE);
        assert!(IsIconic(window).as_bool());
        let reopened = show(
            HWND::default(),
            &slot,
            chat.view.clone(),
            sender.clone(),
            Updater::new(profile.path().into()),
            profile.path(),
        );
        assert_eq!(reopened, window);
        assert!(!IsIconic(window).as_bool());
        for _ in 0..2 {
            SendMessageW(
                window,
                WM_COMMAND,
                WPARAM(section_command(Section::Dictation)),
                LPARAM(0),
            );
            assert!(IsWindowVisible(GetDlgItem(window, DICTATION_SETTINGS as i32)).as_bool());
        }
        SendMessageW(window, WM_COMMAND, WPARAM(QUICK_DICTATION), LPARAM(0));
        assert!(!IsWindowVisible(GetDlgItem(window, DICTATION_SETTINGS as i32)).as_bool());
        if let Some(path) = std::env::var_os("LEX_WORKSPACE_DPI_FRAMES") {
            capture(window, &PathBuf::from(path).join("dashboard.png"));
        }
        assert!(!IsWindowVisible(edit).as_bool());
        assert!(!IsWindowVisible(GetDlgItem(window, DEVELOPER as i32)).as_bool());
        assert_eq!(GetWindow(window, GW_OWNER), HWND::default());
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        assert_eq!(
            style & (WS_EX_APPWINDOW | WS_EX_TOOLWINDOW).0,
            WS_EX_APPWINDOW.0
        );
        assert_ne!(
            SendMessageW(window, WM_GETICON, WPARAM(ICON_BIG as usize), LPARAM(0)).0,
            0
        );
        SendMessageW(window, WM_COMMAND, WPARAM(CONVERSATION), LPARAM(0));
        assert!(IsWindowVisible(edit).as_bool());
        let button = GetDlgItem(window, SEND as i32);
        let stop = GetDlgItem(window, STOP_REPLY as i32);
        assert!(IsWindowVisible(stop).as_bool() && IsWindowEnabled(stop).as_bool());
        // A multiline edit does not send EN_CHANGE for WM_SETTEXT.
        SendMessageW(
            edit,
            EM_REPLACESEL,
            WPARAM(1),
            LPARAM(w!("Следующий вопрос").as_ptr() as isize),
        );
        assert!(IsWindowEnabled(button).as_bool());
        let mut key = MSG {
            hwnd: edit,
            message: WM_KEYDOWN,
            wParam: WPARAM(VK_RETURN.0 as usize),
            ..Default::default()
        };
        assert!(navigation_key(window, &key));
        key.lParam = LPARAM(1 << 30);
        assert!(navigation_key(window, &key));
        assert!(
            matches!(rx.try_recv(),Ok(Command::Workspace(Input::Send(t))) if t=="Следующий вопрос")
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(GetWindowTextLengthW(edit), 0);
        assert!(!IsWindowEnabled(button).as_bool());
        let editor = GetDlgItem(window, 304);
        let rect = |hwnd| {
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r).unwrap();
            r
        };
        let input = rect(edit);
        let dpi = crate::ui_theme::window_dpi(editor) as i32;
        let px = |dip| (dip * dpi + 48) / 96;
        let mut viewport = RECT::default();
        SendMessageW(
            editor,
            windows::Win32::UI::Controls::EM_GETRECT,
            WPARAM(0),
            LPARAM((&mut viewport as *mut RECT) as isize),
        );
        assert!(input.top - rect(editor).top - viewport.bottom <= px(16));
        let pane = (*(GetWindowLongPtrW(window, GWLP_USERDATA) as *const Panel)).bounds[0];
        let mut origin = POINT::default();
        assert!(ClientToScreen(window, &mut origin).as_bool());
        assert!(rect(editor).top - origin.y - pane.top <= px(5));
        for direction in [SB_TOP, SB_PAGEDOWN, SB_LINEUP, SB_BOTTOM, SB_PAGEUP] {
            SendMessageW(editor, WM_VSCROLL, WPARAM(direction.0 as usize), LPARAM(0));
            let mut invalid = RECT::default();
            assert!(!GetUpdateRect(editor, Some(&mut invalid), false).as_bool());
            pump_for(Duration::from_millis(40));
            assert!(!IsWindowVisible(GetDlgItem(window, COPY_REPLY as i32)).as_bool());
            assert_eq!(rect(edit), input);
            if let Some(path) = std::env::var_os("LEX_WORKSPACE_DPI_FRAMES") {
                let name = if direction == SB_TOP {
                    "top"
                } else if direction == SB_BOTTOM {
                    "bottom"
                } else {
                    "middle"
                };
                capture(
                    window,
                    &PathBuf::from(path).join(format!("scroll-{name}.png")),
                );
            }
        }
        SendMessageW(stop, BM_CLICK, WPARAM(0), LPARAM(0));
        assert!(matches!(rx.try_recv(), Ok(Command::CancelWorkspace)));
        chat.cancel();
        pump_for(Duration::from_millis(260));
        SendMessageW(editor, WM_VSCROLL, WPARAM(SB_BOTTOM.0 as usize), LPARAM(0));
        pump_for(Duration::from_millis(80));
        let copy = GetDlgItem(window, COPY_REPLY as i32);
        assert!(IsWindowVisible(copy).as_bool());
        assert!(rect(copy).bottom < input.top);
        if let Some(path) = std::env::var_os("LEX_WORKSPACE_DPI_FRAMES") {
            capture(window, &PathBuf::from(path).join("scroll-stopped.png"));
        }
        // Streaming whitespace and the finished Copy footer can look identical.
        let reply = "Слово ".repeat(240);
        let reply = reply.trim_end();
        chat.begin("Ещё вопрос".into(), true);
        chat.stream(&format!("{reply}\n\n"));
        pump_for(Duration::from_millis(260));
        assert!(chat.finish(reply));
        pump_for(Duration::from_millis(260));
        SendMessageW(editor, WM_VSCROLL, WPARAM(SB_BOTTOM.0 as usize), LPARAM(0));
        pump_for(Duration::from_millis(80));
        assert!(IsWindowVisible(copy).as_bool());
        let end = GetWindowTextLengthW(editor);
        SendMessageW(
            editor,
            EM_SETSEL,
            WPARAM(end as usize),
            LPARAM(end as isize),
        );
        assert_eq!(messages::keyboard_message(editor).as_deref(), Some(reply));
        let settings = crate::input_settings::embed(
            window,
            HWND::default(),
            profile.path(),
            sender,
            Default::default(),
            true,
            crate::model_packs::Store::new(profile.path(), profile.path()),
        );
        SendMessageW(window, SELECT_PAGE, WPARAM(109), LPARAM(settings.0));
        SendMessageW(
            settings,
            WM_COMMAND,
            WPARAM(crate::input_settings::DEVELOPER),
            LPARAM(0),
        );
        let toggle = GetDlgItem(settings, 503);
        for enabled in [true, false] {
            assert!(IsWindowVisible(toggle).as_bool());
            SendMessageW(toggle, BM_CLICK, WPARAM(0), LPARAM(0));
            assert!(matches!(rx.try_recv(),Ok(Command::DeveloperTab(value)) if value==enabled));
            chat.set_developer_tab(enabled).unwrap();
            pump_for(Duration::from_millis(240));
            assert_eq!(
                IsWindowVisible(GetDlgItem(window, DEVELOPER as i32)).as_bool(),
                enabled
            );
        }
        SendMessageW(
            settings,
            WM_COMMAND,
            WPARAM(crate::input_settings::INTERFACE),
            LPARAM(0),
        );
        pump_for(Duration::from_millis(250));
        let display = GetDlgItem(settings, 502);
        assert!(IsWindowVisible(display).as_bool());
        assert!(SendMessageW(display, CB_GETCOUNT, WPARAM(0), LPARAM(0)).0 >= 3);
        for index in [1, 2, 0] {
            SendMessageW(display, CB_SETCURSEL, WPARAM(index), LPARAM(0));
            SendMessageW(settings, WM_COMMAND, WPARAM(404), LPARAM(0));
            let Ok(Command::InputSettings(selected)) = rx.try_recv() else {
                panic!("display settings not sent")
            };
            match index {
                0 => assert!(selected.capsule_display.is_empty()),
                1 => assert_eq!(selected.capsule_display, "active"),
                _ => assert!(selected.capsule_display.starts_with(r"\\.\DISPLAY")),
            }
        }
        DestroyWindow(window).unwrap();
    }
}

#[test]
#[ignore = "opens a disposable native workspace in a 1080p-sized work area"]
fn windows_workspace_fits_short_work_area_at_high_dpi() {
    let profile = TestProfile::new();
    let output = std::env::var_os("LEX_WORKSPACE_DPI_FRAMES").map(PathBuf::from);
    if let Some(output) = &output {
        std::fs::create_dir_all(output).unwrap();
    }
    for dpi in [168, 192] {
        TEST_WINDOW_DPI.set(Some(dpi));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let slot = Cell::new(HWND::default());
        let window = show(
            HWND::default(),
            &slot,
            View::default(),
            sender.clone(),
            Updater::new(profile.path().into()),
            profile.path(),
        );
        assert_ne!(window.0, 0);
        unsafe {
            let request = RECT {
                left: 34,
                top: 40,
                right: 1600,
                bottom: 1370,
            };
            SendMessageW(
                window,
                WM_DPICHANGED,
                WPARAM(dpi as usize),
                LPARAM((&request as *const RECT) as isize),
            );
            SetWindowPos(
                window,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            )
            .unwrap();
            pump_for(Duration::from_millis(350));
            let mut outer = RECT::default();
            let mut client = RECT::default();
            GetWindowRect(window, &mut outer).unwrap();
            GetClientRect(window, &mut client).unwrap();
            let work =
                workspace_work_area(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST)).unwrap();
            assert!(outer.left >= work.left && outer.top >= work.top);
            assert!(outer.right <= work.right && outer.bottom <= work.bottom);
            assert!(client.bottom * 96 / (dpi as i32) < COMPACT_CLIENT_HEIGHT);

            let bounds = |child: HWND| {
                let mut rect = RECT::default();
                GetWindowRect(child, &mut rect).unwrap();
                let mut points = [
                    POINT {
                        x: rect.left,
                        y: rect.top,
                    },
                    POINT {
                        x: rect.right,
                        y: rect.bottom,
                    },
                ];
                MapWindowPoints(HWND::default(), window, &mut points);
                RECT {
                    left: points[0].x,
                    top: points[0].y,
                    right: points[1].x,
                    bottom: points[1].y,
                }
            };
            let panel = GetWindowLongPtrW(window, GWLP_USERDATA) as *const Panel;
            let rail = (*panel).rail.frame;
            assert!(rail.top >= 0 && rail.bottom <= client.bottom);
            for &id in tabs(false) {
                let r = bounds(GetDlgItem(window, id as i32));
                assert!(r.top >= rail.top && r.bottom <= client.bottom, "{id} {r:?}");
            }
            for child in [
                (*panel).controls[2],
                (*panel).controls[3],
                (*panel).controls[4],
                (*panel).dictation_controls[0],
                (*panel).dictation_controls[4],
                (*panel).dictation_controls[5],
                (*panel).dictation_controls[6],
                (*panel).dictation_controls[7],
            ] {
                let r = bounds(child);
                assert!(r.top >= 0 && r.bottom <= rail.top, "home control {r:?}");
            }
            assert!(
                bounds((*panel).dictation_controls[5]).bottom
                    <= bounds((*panel).dictation_controls[4]).top
            );
            if let Some(output) = &output {
                capture(window, &output.join(format!("home-{dpi}.png")));
            }
            SendMessageW(window, WM_COMMAND, WPARAM(TOOLS), LPARAM(0));
            pump_for(Duration::from_millis(150));
            for &child in &(&(*panel).details)[1..] {
                assert!(bounds(child).bottom <= rail.top);
            }
            if let Some(output) = &output {
                capture(window, &output.join(format!("tools-{dpi}.png")));
            }
            SendMessageW(window, WM_COMMAND, WPARAM(GAMING), LPARAM(0));
            pump_for(Duration::from_millis(150));
            for &child in &(&(*panel).details)[2..] {
                assert!(bounds(child).bottom <= rail.top);
            }
            if let Some(output) = &output {
                capture(window, &output.join(format!("gaming-{dpi}.png")));
            }
            let settings = crate::input_settings::embed(
                window,
                HWND::default(),
                profile.path(),
                sender,
                Default::default(),
                true,
                crate::model_packs::Store::new(profile.path(), profile.path()),
            );
            SendMessageW(window, SELECT_PAGE, WPARAM(109), LPARAM(settings.0));
            pump_for(Duration::from_millis(180));
            let scrollbar = GetDlgItem(settings, 501);
            let last = GetDlgItem(settings, 425);
            assert!(IsWindowVisible(scrollbar).as_bool());
            let viewport = bounds(settings);
            assert!(bounds(last).bottom > viewport.bottom);
            let _ = SetFocus(last);
            pump_for(Duration::from_millis(180));
            assert_eq!(GetFocus(), last);
            assert!(bounds(last).top >= viewport.top && bounds(last).bottom <= viewport.bottom);
            if let Some(output) = &output {
                capture(window, &output.join(format!("settings-{dpi}.png")));
            }
            DestroyWindow(window).unwrap();
        }
    }
    TEST_WINDOW_DPI.set(None);
}

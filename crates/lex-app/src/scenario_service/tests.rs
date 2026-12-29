use super::*;

#[test]
fn stop_cancels_a_named_file_open_before_dispatch() {
    let mut service = Service::default();
    let target = crate::file_intents::Target {
        name: "Заметка.txt".into(),
        location: crate::file_intents::Location::Workspace,
    };
    let mut run = Run::new(
        String::new(),
        vec![Step::System(system_intents::Action::File(
            crate::file_intents::Action::Open(crate::file_intents::Kind::File, target),
        ))],
        None,
    );
    run.interactive_file = true;
    service.start(run).unwrap();
    assert!(service.awaiting_explorer());
    assert_eq!(service.cancel_explorer(), "Действие Проводника отменено.");
    assert!(!service.busy());
}
use crate::power;
use crate::test_profile::TestProfile;
use std::sync::{atomic::Ordering, Arc};

struct Fixture {
    actions: Actions,
    clipboard: clipboard::Service,
    power: crate::power_service::Service,
    root: TestProfile,
}

impl Fixture {
    fn new() -> Self {
        let root = TestProfile::new();
        let actions = Actions::open(root.path()).unwrap();
        let clipboard = clipboard::Service::open(root.path());
        Self {
            root,
            actions,
            clipboard,
            power: crate::power_service::Service::new(true),
        }
    }
    fn context(&mut self) -> Context<'_> {
        Context {
            actions: &mut self.actions,
            clipboard: &self.clipboard,
            power: &mut self.power,
            profile: self.root.path(),
            clipboard_owner: Default::default(),
        }
    }
}

fn started(service: &mut Service, steps: Vec<Step>) {
    service.start(Run::new("Тест".into(), steps, None)).unwrap();
}

#[tokio::test]
async fn ordered_steps_pause_and_completion_are_not_repeated() {
    let mut fixture = Fixture::new();
    let mut service = Service::default();
    started(
        &mut service,
        vec![
            Step::Speak("первый".into()),
            Step::Wait(Duration::from_secs(2)),
            Step::Speak("последний".into()),
        ],
    );
    let now = Instant::now();
    let queued = service.steps().unwrap();
    assert_eq!(queued.started, 0);
    assert_eq!(
        queued.labels,
        ["Подготовить ответ", "Пауза", "Подготовить ответ"]
    );
    let events = service.advance(&mut fixture.context(), now).await;
    assert!(matches!(&events[..], [Event::Progress(report)] if report.contains("1. первый")));
    assert!(service
        .advance(&mut fixture.context(), now)
        .await
        .is_empty());
    let paused = service.steps().unwrap();
    assert_eq!(paused.started, 2);
    assert_eq!(paused.results, ["первый"]);
    assert_eq!(paused.stage, Stage::Running);
    assert!(service
        .advance(&mut fixture.context(), now + Duration::from_secs(1))
        .await
        .is_empty());
    assert!(service.busy());
    let events = service
        .advance(&mut fixture.context(), now + Duration::from_secs(2))
        .await;
    assert!(
        matches!(&events[..], [Event::Progress(report)] if report.contains("2. Пауза 2.00 с.") && report.contains("3. последний"))
    );
    let events = service
        .advance(&mut fixture.context(), now + Duration::from_secs(2))
        .await;
    assert!(
        matches!(&events[..], [Event::Finished { report, success: true, show_clipboard: false, quiet: false, clarification: false, .. }] if report.contains("выполнено"))
    );
    assert!(!service.busy());
    let completed = service.steps().unwrap();
    assert_eq!(completed.stage, Stage::Done);
    assert_eq!(completed.results.len(), completed.labels.len());
    assert!(service
        .advance(&mut fixture.context(), now)
        .await
        .is_empty());
}

#[tokio::test]
async fn failed_step_stops_before_later_side_effect() {
    let mut fixture = Fixture::new();
    let before = fixture.actions.organizer_text();
    let mut service = Service::default();
    started(
        &mut service,
        vec![Step::Note(String::new()), Step::Note("не выполнять".into())],
    );
    let events = service
        .advance(&mut fixture.context(), Instant::now())
        .await;
    assert!(
        matches!(&events[..], [Event::Finished { report, success: false, .. }] if report.contains("ошибка на шаге 1/2"))
    );
    assert_eq!(fixture.actions.organizer_text(), before);
    assert!(!service.busy());
    let failed = service.steps().unwrap();
    assert_eq!(failed.stage, Stage::Failed);
    assert_eq!(failed.started, 1);
    assert!(failed.results.is_empty());
}

#[test]
fn busy_start_does_not_replace_active_run() {
    let mut service = Service::default();
    let run = Run::new("первый".into(), vec![], None);
    let flag = run.cancelled.clone();
    service.start(run).unwrap();
    assert_eq!(
        service
            .start(Run::new("второй".into(), vec![], None))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(!flag.load(Ordering::Relaxed));
    assert!(service.cancel().unwrap().contains("первый"));
    assert!(flag.load(Ordering::Relaxed));
    assert!(service.cancel().is_none());
}

#[tokio::test]
async fn cancellation_during_pause_prevents_next_step() {
    let mut fixture = Fixture::new();
    let mut service = Service::default();
    started(
        &mut service,
        vec![
            Step::Wait(Duration::from_secs(30)),
            Step::Note("не выполнять".into()),
        ],
    );
    service
        .advance(&mut fixture.context(), Instant::now())
        .await;
    let before = fixture.actions.organizer_text();
    assert!(service.cancel().unwrap().contains("остановлено"));
    let cancelled = service.steps().unwrap();
    assert_eq!(cancelled.stage, Stage::Cancelled);
    assert_eq!(cancelled.started, 1);
    assert!(cancelled.results.is_empty());
    assert!(service
        .advance(
            &mut fixture.context(),
            Instant::now() + Duration::from_secs(60)
        )
        .await
        .is_empty());
    assert_eq!(fixture.actions.organizer_text(), before);
}

#[tokio::test]
async fn confirmed_worker_result_precedes_next_step() {
    let mut fixture = Fixture::new();
    let mut service = Service::default();
    let mut run = Run::new(String::new(), vec![Step::Speak("после".into())], None);
    run.job = Some(tokio::spawn(async {
        Ok(JobResult::Text("подтверждено".into()))
    }));
    service.start(run).unwrap();
    tokio::task::yield_now().await;
    let events = service
        .advance(&mut fixture.context(), Instant::now())
        .await;
    assert!(
        matches!(&events[..], [Event::SystemControl(Ok(result)), Event::Progress(first), Event::Progress(second)] if result == "подтверждено" && first.contains(result) && second.contains("после"))
    );
    assert!(
        matches!(&service.advance(&mut fixture.context(), Instant::now()).await[..], [Event::Finished { report, success:true, .. }] if report == "подтверждено\nпосле")
    );
}

#[tokio::test]
async fn worker_error_is_not_reported_as_success() {
    let mut fixture = Fixture::new();
    let mut service = Service::default();
    let mut run = Run::new(String::new(), vec![Step::Note("не выполнять".into())], None);
    run.job = Some(tokio::spawn(async {
        Err(io::Error::other("ошибка Windows"))
    }));
    service.start(run).unwrap();
    tokio::task::yield_now().await;
    assert!(
        matches!(&service.advance(&mut fixture.context(), Instant::now()).await[..], [Event::SystemControl(Err(error)), Event::Finished { success:false, report, .. }] if error == "ошибка Windows" && report == "Не получилось. ошибка Windows")
    );
}

struct Dropped(Arc<std::sync::atomic::AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn dropping_service_cancels_owned_worker_and_sets_cooperative_flag() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = Dropped(dropped.clone());
    let mut run = Run::new(String::new(), vec![], None);
    let flag = run.cancelled.clone();
    run.job = Some(tokio::spawn(async move {
        let _guard = guard;
        std::future::pending::<io::Result<JobResult>>().await
    }));
    let mut service = Service::default();
    service.start(run).unwrap();
    tokio::task::yield_now().await;
    drop(service);
    tokio::task::yield_now().await;
    assert!(flag.load(Ordering::Relaxed));
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn power_steps_only_schedule_and_cancel_without_dispatching_windows() {
    let mut fixture = Fixture::new();
    let mut service = Service::default();
    started(
        &mut service,
        vec![
            Step::System(system_intents::Action::Power(power::Action::Schedule(
                power::Kind::Sleep,
            ))),
            Step::System(system_intents::Action::Power(power::Action::Cancel)),
        ],
    );
    let now = Instant::now();
    assert!(matches!(
        &service.advance(&mut fixture.context(), now).await[..],
        [Event::PowerRequested(_), Event::Progress(_)]
    ));
    assert!(fixture.power.busy());
    assert!(matches!(
        &service.advance(&mut fixture.context(), now).await[..],
        [
            Event::PowerCancelled,
            Event::PowerRequested(_),
            Event::Progress(_)
        ]
    ));
    assert!(!fixture.power.busy());
}

#[test]
fn invalid_entry_is_rejected_before_a_run_exists() {
    let entry = Entry {
        title: "ошибка".into(),
        phrases: "тест".into(),
        kind: crate::custom_commands::Kind::Scenario,
        content: "неизвестный шаг".into(),
    };
    assert!(Run::from_entry(&entry, None, None).is_err());
}

#[test]
fn context_controls_require_a_complete_explicit_command() {
    assert_eq!(
        ContextCommand::parse("Очисти контекст команд."),
        Some(ContextCommand::Clear)
    );
    assert_eq!(
        ContextCommand::parse("Повтори последнее действие!"),
        Some(ContextCommand::RepeatRead)
    );
    assert_eq!(ContextCommand::parse("как очистить контекст команд"), None);
    assert_eq!(
        ContextCommand::parse("повтори последнюю команду и открой файл"),
        None
    );
}

#[test]
fn repeat_context_is_consumed_expires_and_can_be_cleared() {
    let mut service = Service::default();
    let now = Instant::now();
    service.remember_read("какая громкость", now);
    assert_eq!(service.take_recent_read(now), Some("какая громкость"));
    assert_eq!(service.take_recent_read(now), None);

    service.remember_read("список окон", now);
    assert_eq!(
        service.take_recent_read(now + Duration::from_secs(601)),
        None
    );

    service.remember_read("список окон", now);
    let mut pending = Run::new(String::new(), vec![], None);
    pending.repeat_read = Some("какая громкость");
    service.start(pending).unwrap();
    service.clear_command_context();
    assert_eq!(service.take_recent_read(now), None);
    assert_eq!(service.run.as_ref().unwrap().repeat_read, None);
}

#[tokio::test]
async fn cancelled_windows_step_never_reaches_dispatch() {
    let mut run = Run::new("Отмена".into(), vec![], None);
    run.cancelled.store(true, Ordering::Release);
    run.start_job(|_| panic!("cancelled work reached dispatch"));
    let result = run.job.take().unwrap().await.unwrap();
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
}

#[tokio::test]
async fn cancellation_of_started_blocking_step_warns_and_discards_late_result() {
    let mut fixture = Fixture::new();
    let mut run = Run::new(
        "Отмена".into(),
        vec![Step::Note("не выполнять".into())],
        None,
    );
    let cancelled = run.cancelled.clone();
    let flag = cancelled.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    run.job = Some(tokio::task::spawn_blocking(move || {
        let _ = started_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        let _ = done_tx.send(flag.load(Ordering::Relaxed));
        Ok(JobResult::Text("поздний результат".into()))
    }));
    let mut service = Service::default();
    service.start(run).unwrap();
    started_rx.await.unwrap();
    assert!(service
        .cancel()
        .unwrap()
        .contains("Уже отправленное Windows действие может завершиться"));
    assert!(cancelled.load(Ordering::Relaxed));
    release_tx.send(()).unwrap();
    assert!(done_rx.await.unwrap());
    assert!(service
        .advance(&mut fixture.context(), Instant::now())
        .await
        .is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "launches/closes only the explicitly supplied QA executable, reads system volume; isolated profile"]
async fn responsibility_windows_scenario_native_steps_and_alias_persistence() {
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{CloseHandle, HWND, LPARAM, WPARAM},
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
            UI::WindowsAndMessaging::{
                FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, PostMessageW,
                SetForegroundWindow, WM_CLOSE,
            },
        },
    };
    let executable = std::path::PathBuf::from(
        std::env::var_os("LEX_SCENARIO_TEST_APP").expect("Supply the built QA-only app"),
    );
    assert_eq!(executable.file_name().unwrap(), "LexScenarioFixture.exe");
    let mut fixture = Fixture::new();
    let alias = Entry {
        title: "Стенд Lex".into(),
        phrases: "контрольное приложение".into(),
        kind: crate::custom_commands::Kind::Alias,
        content: executable.to_string_lossy().into_owned(),
    };
    let library = crate::custom_commands::Library {
        entries: vec![alias.clone()],
    };
    fixture.actions.save_custom(library, &[alias]).unwrap();
    let aliases_before = std::fs::read(fixture.root.path().join("custom-commands.json")).unwrap();
    let scenario=Entry {title:"Проверка Windows".into(),phrases:"тест сценария".into(),kind:crate::custom_commands::Kind::Scenario,content:"открой контрольное приложение\nпауза 1\nсверни окно контрольное приложение\nвосстанови окно контрольное приложение\nкакая громкость\nистория буфера\nзаметка Контрольная заметка сценария\nзадача Контрольная задача сценария\nзакрой контрольное приложение".into()};
    let mut service = Service::default();
    service
        .start(Run::from_entry(&scenario, None, None).unwrap())
        .unwrap();
    let title: Vec<u16> = "LEX Scenario QA".encode_utf16().chain([0]).collect();
    struct OwnedWindow(HWND, u32);
    impl Drop for OwnedWindow {
        fn drop(&mut self) {
            unsafe {
                let mut pid = 0;
                GetWindowThreadProcessId(self.0, Some(&mut pid));
                if pid == self.1 && pid != 0 {
                    let _ = PostMessageW(self.0, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    let mut window = None;
    let mut done = None;
    let started = Instant::now();
    while service.busy() {
        for event in service
            .advance(&mut fixture.context(), Instant::now())
            .await
        {
            match event {
                Event::SystemControl(result) => {
                    assert!(result.is_ok(), "{result:?}");
                }
                Event::Finished {
                    report,
                    success,
                    show_clipboard,
                    ..
                } => {
                    assert!(success, "{report}");
                    assert!(show_clipboard);
                    done = Some(report);
                }
                _ => {}
            }
        }
        if window.is_none() {
            let hwnd = unsafe { FindWindowW(None, PCWSTR(title.as_ptr())) };
            if hwnd.0 != 0 {
                let mut pid = 0;
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                }
                window = Some(OwnedWindow(hwnd, pid));
            }
        }
        assert!(started.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let report = done.unwrap();
    assert!(
        report.contains("Окно свёрнуто") && report.contains("Размер окна восстановлен"),
        "{report}"
    );
    assert!(report.contains("Сохранил заметку") && report.contains("Создал задачу"));
    let window = window.expect("QA app never opened a real window");
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, window.1) {
            let exit = WaitForSingleObject(handle, 5000);
            let _ = CloseHandle(handle);
            assert_eq!(exit.0, 0, "QA process did not exit");
        }
    }
    // A second QA process checks the captured active-window path, without aliases.
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut second = OwnedChild(std::process::Command::new(&executable).spawn().unwrap());
    let since = Instant::now();
    let active = loop {
        let hwnd = unsafe { FindWindowW(None, PCWSTR(title.as_ptr())) };
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == second.0.id() {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            if unsafe { GetForegroundWindow() } == hwnd {
                break system_control::Window::foreground().unwrap();
            }
        }
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "QA window did not receive focus"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let context_entry = Entry {
        title: "Контекст окна".into(),
        phrases: "тест контекста".into(),
        kind: crate::custom_commands::Kind::Scenario,
        content: "сверни окно\nвосстанови окно\nзакрой окно".into(),
    };
    service
        .start(Run::from_entry(&context_entry, Some(active), None).unwrap())
        .unwrap();
    let mut context_done = false;
    while service.busy() {
        for event in service
            .advance(&mut fixture.context(), Instant::now())
            .await
        {
            if let Event::Finished {
                report, success, ..
            } = event
            {
                assert!(success, "{report}");
                context_done = true;
            }
        }
        assert!(since.elapsed() < Duration::from_secs(15));
        tokio::task::yield_now().await;
    }
    assert!(context_done);
    let closing = Instant::now();
    while second.0.try_wait().unwrap().is_none() {
        assert!(
            closing.elapsed() < Duration::from_secs(5),
            "Captured QA process did not exit"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        std::fs::read(fixture.root.path().join("custom-commands.json")).unwrap(),
        aliases_before
    );
    drop(fixture.actions);
    let reopened = Actions::open(fixture.root.path()).unwrap();
    assert!(reopened
        .organizer_text()
        .contains("Контрольная заметка сценария"));
    assert!(reopened
        .organizer_text()
        .contains("Контрольная задача сценария"));
    println!("SCENARIO_WINDOWS alias_open_close_confirmed=true window_minimize_restore=true captured_window_context=true volume_read=true clipboard_history=true notes_tasks_persisted=true\n{report}");
}

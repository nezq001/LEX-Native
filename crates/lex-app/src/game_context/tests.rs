use super::*;

#[test]
fn gaming_cards_preference_is_profile_local_and_defaults_to_enabled() {
    let first = crate::test_profile::TestProfile::new();
    let second = crate::test_profile::TestProfile::new();
    assert!(cards_enabled(first.path()));
    save_cards_enabled(first.path(), false).unwrap();
    assert!(!cards_enabled(first.path()));
    assert!(cards_enabled(second.path()));
    save_cards_enabled(first.path(), true).unwrap();
    assert!(cards_enabled(first.path()));
    assert!(!first.path().join("settings.json").exists());
}
async fn wait_selection(service: &mut Service, busy: bool) -> Vec<Event> {
    let now = Instant::now() + DELAY;
    let deadline = Instant::now() + DELAY + Duration::from_secs(1);
    loop {
        let events = service.poll(now.max(Instant::now()), busy);
        if !events.is_empty() {
            return events;
        }
        assert!(
            Instant::now() < deadline,
            "game identity verification timed out"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[test]
fn choose_does_not_inspect_windows_until_deadline_and_fires_once() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.choose(now);
    assert!(service
        .poll_with(now + DELAY - Duration::from_millis(1), false, || panic!(
            "too early"
        ))
        .is_empty());
    assert_eq!(
        service.poll_with(now + DELAY, false, || Some((1, Some(42)))),
        vec![Event::Selected { build_id: Some(42) }]
    );
    assert_eq!(service.resolve_with(2, |_| true), 1);
    assert!(service
        .poll_with(now + DELAY, false, || panic!("duplicate selection"))
        .is_empty());
}

#[test]
fn choose_only_saves_window_even_when_other_requests_are_busy() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.choose(now);
    assert_eq!(
        service.poll_with(now + DELAY, true, || Some((7, Some(42)))),
        vec![Event::Selected { build_id: Some(42) }]
    );
    assert_eq!(service.resolve_with(8, |_| true), 7);
}

#[test]
fn ask_emits_selected_then_question_without_rewriting_it() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.ask(" Где укрытие? ", now);
    assert_eq!(
        service.poll_with(now + DELAY, false, || Some((1, Some(42)))),
        vec![
            Event::Selected { build_id: Some(42) },
            Event::Request {
                target: 1,
                question: " Где укрытие? ".into()
            }
        ]
    );
    service.ask(" \t\n", now);
    assert_eq!(
        service.poll_with(now + DELAY, false, || Some((2, Some(42)))),
        vec![
            Event::Selected { build_id: Some(42) },
            Event::Request {
                target: 2,
                question: "Что передо мной и куда идти?".into()
            }
        ]
    );
}

#[test]
fn busy_question_is_not_queued_for_later_but_selection_is_kept() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.ask("Вопрос", now);
    assert_eq!(
        service.poll_with(now + DELAY, true, || Some((5, Some(42)))),
        vec![Event::Selected { build_id: Some(42) }, Event::Busy]
    );
    assert_eq!(service.resolve_with(6, |_| true), 5);
    assert!(service
        .poll_with(now + DELAY, false, || panic!("busy question retried"))
        .is_empty());
}

#[test]
fn missing_game_reports_failure_once_and_keeps_previous_context() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.choose(now);
    service.poll_with(now + DELAY, false, || Some((1, Some(42))));
    service.ask("Вопрос", now);
    assert_eq!(
        service.poll_with(now + DELAY, false, || None),
        vec![Event::NotActive]
    );
    assert_eq!(service.resolve_with(2, |_| true), 1);
    assert!(service
        .poll_with(now + DELAY, false, || panic!("failed selection retried"))
        .is_empty());
}

#[test]
fn latest_button_request_replaces_pending_deadline_and_question() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.ask("Старый", now);
    service.ask("Новый", now + Duration::from_secs(1));
    assert!(service
        .poll_with(now + DELAY, false, || panic!("old deadline used"))
        .is_empty());
    assert_eq!(
        service.poll_with(now + DELAY + Duration::from_secs(1), false, || Some((
            1,
            Some(42)
        ))),
        vec![
            Event::Selected { build_id: Some(42) },
            Event::Request {
                target: 1,
                question: "Новый".into()
            }
        ]
    );
}

#[test]
fn stop_clears_both_pending_selection_and_saved_target() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    service.choose(now);
    service.poll_with(now + DELAY, false, || Some((1, Some(42))));
    service.ask("Вопрос", now);
    service.stop();
    service.stop();
    assert!(service
        .poll_with(now + DELAY, false, || panic!(
            "stopped session polled a window"
        ))
        .is_empty());
    assert_eq!(
        service.resolve_with(2, |_| panic!("old target survived stop")),
        2
    );
}

#[test]
fn invalid_target_falls_back_and_is_revalidated_on_each_request() {
    let mut service = Service::<u32>::default();
    let now = Instant::now();
    assert_eq!(service.resolve_with(3, |_| panic!("no saved target")), 3);
    service.choose(now);
    service.poll_with(now + DELAY, false, || Some((1, Some(42))));
    assert_eq!(service.resolve_with(2, |_| false), 2);
    assert_eq!(service.resolve_with(2, |_| true), 1);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "opens only explicitly supplied QA window; validates Win32 handles and rejects non-Deadlock processes"]
async fn responsibility_windows_game_context_native_window_guards() {
    use std::process::{Child, Command};
    use windows::{
        core::PCWSTR,
        Win32::UI::WindowsAndMessaging::{
            FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
        },
    };

    struct Fixture(Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    impl Fixture {
        async fn open() -> Self {
            let path = std::path::PathBuf::from(
                std::env::var_os("LEX_SCENARIO_TEST_APP").expect("Supply QA-only executable"),
            );
            assert_eq!(path.file_name().unwrap(), "LexScenarioFixture.exe");
            let fixture = Self(Command::new(path).spawn().unwrap());
            let title: Vec<u16> = "LEX Scenario QA".encode_utf16().chain([0]).collect();
            let started = Instant::now();
            loop {
                let hwnd = unsafe { FindWindowW(None, PCWSTR(title.as_ptr())) };
                let mut pid = 0;
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                }
                if pid == fixture.0.id() {
                    unsafe {
                        let _ = SetForegroundWindow(hwnd);
                    }
                    if unsafe { GetForegroundWindow() } == hwnd {
                        return fixture;
                    }
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "QA helper did not receive focus"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    let mut first = Fixture::open().await;
    let target = Target::foreground().expect("known QA foreground window");
    assert!(!target.is_deadlock());
    assert!(target.check().is_ok());
    let mut service = Service::default();
    let now = Instant::now();
    service.choose(now);
    assert_eq!(
        wait_selection(&mut service, false).await,
        vec![Event::NotActive]
    );
    // Inject a controlled cached target to exercise native revalidation, not the
    // production game classifier. This is not a successful real Deadlock test.
    service.target = Some(target);
    assert_eq!(service.resolve(target), target);
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    assert!(target.check().is_err());
    let _second = Fixture::open().await;
    let fallback = Target::foreground().unwrap();
    assert_ne!(fallback, target);
    assert_eq!(service.resolve(fallback), fallback);
    service.ask("Контрольный вопрос", now);
    assert_eq!(
        wait_selection(&mut service, true).await,
        vec![Event::NotActive]
    );
    service.ask("Не выполнять", now);
    service.stop();
    assert!(service.poll(now + DELAY, false).is_empty());
    assert!(service.target.is_none());
    println!("GAME_CONTEXT_WINDOWS non_game_rejected=true active_target_kept=true closed_target_fallback=true stop_cleared=true real_deadlock_tested=false");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the Steam Deadlock window explicitly launched by QA"]
async fn windows_game_context_live_steam_deadlock() {
    let expected: u32 = std::env::var("LEX_DEADLOCK_TEST_PID")
        .unwrap()
        .parse()
        .unwrap();
    let target = Target::foreground().expect("Deadlock must be foreground");
    assert_eq!(target.process_id(), expected);
    let identity = target.deadlock_identity().expect("Steam Deadlock identity");
    let mut service = Service::default();
    let now = Instant::now();
    service.choose(now);
    assert_eq!(
        wait_selection(&mut service, false).await,
        vec![Event::Selected {
            build_id: identity.build_id
        }]
    );
    let mut elapsed = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        let frame = target
            .capture_game()
            .expect("capture the verified game window without desktop pixels");
        assert_eq!(
            frame.rgb.len(),
            frame.width as usize * frame.height as usize * 3
        );
        assert!(
            frame
                .rgb
                .chunks_exact(3)
                .any(|pixel| pixel != &frame.rgb[..3]),
            "blank capture"
        );
        elapsed.push(start.elapsed().as_micros());
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    elapsed.sort_unstable();
    service.stop();
    assert!(service.target.is_none());
    println!(
        "DEADLOCK_LIVE pid={expected} build_id={:?} capture_us={elapsed:?}",
        identity.build_id
    );
}

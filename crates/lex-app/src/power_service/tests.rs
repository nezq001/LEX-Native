use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

fn safe() -> Service {
    Service::new(true)
}
fn schedule(service: &mut Service, kind: Kind, now: Instant) {
    let result = service.request(Action::Schedule(kind), now).unwrap();
    assert!(!result.cancelled && result.text.contains("15 с."));
}

#[tokio::test]
async fn deadline_waits_for_idle_and_dispatches_once() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Shutdown, now);
    let calls = Arc::new(AtomicUsize::new(0));
    let flag = calls.clone();
    let events = service
        .poll_with(now, false, move |_, _| {
            flag.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async { Ok(()) })
        })
        .await
        .unwrap();
    assert!(
        matches!(&events[..],[Event::Status {text:Some(text),notify:true}] if text.contains("15 с"))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let events = service
        .poll_with(now + power::DELAY, true, |_, _| {
            panic!("busy input must not dispatch")
        })
        .await
        .unwrap();
    assert!(
        matches!(&events[..],[Event::Status {text:Some(text),notify:false}] if text.contains("ожидаю завершения"))
    );
    let events = service
        .poll_with(now + power::DELAY, false, |kind, replay| {
            assert_eq!(kind, Kind::Shutdown);
            assert!(replay);
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async { Ok(()) })
        })
        .await
        .unwrap();
    assert!(matches!(&events[..], [Event::Status { text: None, .. }]));
    assert!(service.busy());
    tokio::task::yield_now().await;
    let events = service
        .poll_with(now + power::DELAY, false, |_, _| {
            panic!("duplicate dispatch")
        })
        .await
        .unwrap();
    assert!(matches!(
        &events[..],
        [Event::WindowsResult {
            result: Ok(()),
            replay: true
        }]
    ));
    assert!(!service.busy());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_at_deadline_wins_and_returns_idle() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Restart, now);
    service
        .poll_with(now, true, |_, _| panic!("not due"))
        .await
        .unwrap();
    let result = service.cancel();
    assert!(result.cancelled);
    assert_eq!(result.text, "Действие питания отменено.");
    let events = service
        .poll_with(now + power::DELAY, false, |_, _| {
            panic!("cancelled request dispatched")
        })
        .await
        .unwrap();
    assert!(matches!(&events[..], [Event::Status { text: None, .. }]));
    assert_eq!(service.cancel().text, "Нечего отменять.");
    assert!(!service.busy());
}

#[tokio::test]
async fn dispatched_request_cannot_be_rescheduled_or_reported_cancelled() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Sleep, now);
    service
        .poll_with(now + power::DELAY, false, |_, _| {
            tokio::spawn(std::future::pending::<io::Result<()>>())
        })
        .await
        .unwrap();
    let result = service.cancel();
    assert!(!result.cancelled);
    assert_eq!(result.text, "Запрос уже передан Windows.");
    assert!(service
        .request(Action::Schedule(Kind::Restart), now)
        .unwrap_err()
        .to_string()
        .contains("Запрос питания уже передан Windows"));
    service.shutdown();
    assert!(!service.busy());
}

#[test]
fn pending_request_is_not_replaced_by_another_kind() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Sleep, now);
    assert!(service
        .request(Action::Schedule(Kind::Restart), now)
        .is_err());
    assert!(service.countdown.status(now).unwrap().starts_with("Сон"));
}

#[tokio::test]
async fn status_is_only_emitted_when_changed() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Hibernate, now);
    assert_eq!(
        service
            .poll_with(now, true, |_, _| panic!("not due"))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(service
        .poll_with(now + Duration::from_millis(10), true, |_, _| panic!(
            "not due"
        ))
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        &service
            .poll_with(now + Duration::from_secs(1), true, |_, _| panic!("not due"))
            .await
            .unwrap()[..],
        [Event::Status {
            text: Some(_),
            notify: false
        }]
    ));
}

#[tokio::test]
async fn native_failure_is_reported_once_and_allows_a_new_request() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Restart, now);
    service
        .poll_with(now + power::DELAY, false, |_, _| {
            tokio::spawn(async { Err(io::Error::other("контрольная ошибка")) })
        })
        .await
        .unwrap();
    tokio::task::yield_now().await;
    let events = service
        .poll_with(now + power::DELAY, false, |_, _| {
            panic!("duplicate dispatch")
        })
        .await
        .unwrap();
    assert!(
        matches!(&events[..],[Event::WindowsResult{result:Err(error),..}] if error.to_string()=="контрольная ошибка")
    );
    assert!(!service.busy());
    schedule(&mut service, Kind::Shutdown, now + power::DELAY);
}

#[tokio::test]
async fn worker_join_error_does_not_leave_a_dispatched_state() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Sleep, now);
    service
        .poll_with(now + power::DELAY, false, |_, _| {
            let task = tokio::spawn(std::future::pending::<io::Result<()>>());
            task.abort();
            task
        })
        .await
        .unwrap();
    tokio::task::yield_now().await;
    assert!(service
        .poll_with(now + power::DELAY, false, |_, _| panic!(
            "duplicate dispatch"
        ))
        .await
        .is_err());
    assert!(!service.busy());
}

struct Dropped(Arc<AtomicUsize>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn dropping_owner_aborts_owned_async_worker() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Sleep, now);
    let dropped = Arc::new(AtomicUsize::new(0));
    let guard = Dropped(dropped.clone());
    service
        .poll_with(now + power::DELAY, false, |_, _| {
            tokio::spawn(async move {
                let _guard = guard;
                std::future::pending::<io::Result<()>>().await
            })
        })
        .await
        .unwrap();
    tokio::task::yield_now().await;
    drop(service);
    tokio::task::yield_now().await;
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_discards_countdown_and_rejects_new_requests() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Shutdown, now);
    service.shutdown();
    service.shutdown();
    assert!(!service.busy());
    assert!(service
        .request(Action::Schedule(Kind::Shutdown), now)
        .is_err());
    assert!(service
        .poll_with(now + power::DELAY, false, |_, _| panic!(
            "closed scheduler dispatched"
        ))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn failed_dispatch_trace_prevents_worker_launch() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Shutdown, now);
    let launches = AtomicUsize::new(0);
    let result = service
        .tick(
            now + power::DELAY,
            false,
            |_, _| Err(io::Error::other("trace write failed")),
            |_, _| {
                launches.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async { Ok(()) })
            },
        )
        .await;
    assert_eq!(result.err().unwrap().to_string(), "trace write failed");
    assert_eq!(launches.load(Ordering::SeqCst), 0);
    assert!(!service.busy());
    assert!(service
        .poll_with(now + power::DELAY, false, |_, _| panic!(
            "failed dispatch retried"
        ))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn dispatch_trace_completes_before_worker_is_created() {
    let mut service = safe();
    let now = Instant::now();
    schedule(&mut service, Kind::Restart, now);
    let phase = AtomicUsize::new(0);
    service
        .tick(
            now + power::DELAY,
            false,
            |kind, replay| {
                assert_eq!(kind, Kind::Restart);
                assert!(replay);
                phase.store(1, Ordering::SeqCst);
                Ok(())
            },
            |_, _| {
                assert_eq!(phase.load(Ordering::SeqCst), 1);
                phase.store(2, Ordering::SeqCst);
                tokio::spawn(async { Ok(()) })
            },
        )
        .await
        .unwrap();
    assert_eq!(phase.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "Windows capability/privilege checks in replay; never invokes sleep, shutdown or restart APIs"]
async fn responsibility_windows_power_scheduler_replay_adapter() {
    for kind in [Kind::Sleep, Kind::Hibernate, Kind::Shutdown, Kind::Restart] {
        let mut service = safe();
        let now = Instant::now();
        schedule(&mut service, kind, now);
        assert!(matches!(
            &service.poll(now, true, |_, _| Ok(())).await.unwrap()[..],
            [Event::Status {
                text: Some(_),
                notify: true
            }]
        ));
        let due = now + power::DELAY;
        assert!(matches!(
            &service.poll(due, true, |_, _| Ok(())).await.unwrap()[..],
            [Event::Status {
                text: Some(_),
                notify: false
            }]
        ));
        assert!(service.cancel().cancelled);
        assert!(matches!(
            &service.poll(due, false, |_, _| Ok(())).await.unwrap()[..],
            [Event::Status { text: None, .. }]
        ));
        assert!(!service.busy());
        schedule(&mut service, kind, due);
        let deadline = due + power::DELAY;
        let mut dispatched = false;
        let events = service
            .poll(deadline, false, |actual, replay| {
                assert_eq!(actual, kind);
                assert!(replay);
                dispatched = true;
                Ok(())
            })
            .await
            .unwrap();
        assert!(events.is_empty());
        assert!(dispatched);
        assert_eq!(service.cancel().text, "Запрос уже передан Windows.");
        let started = Instant::now();
        let mut received = false;
        while service.busy() {
            for event in service
                .poll(deadline, false, |_, _| panic!("duplicate dispatch"))
                .await
                .unwrap()
            {
                if let Event::WindowsResult { result, replay } = event {
                    assert!(replay);
                    println!(
                        "POWER_REPLAY kind={kind:?} ok={} error={}",
                        result.is_ok(),
                        result
                            .as_ref()
                            .err()
                            .map(ToString::to_string)
                            .unwrap_or_default()
                    );
                    received = true;
                }
            }
            assert!(started.elapsed() < Duration::from_secs(5));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(received);
        assert!(service
            .poll(deadline, false, |_, _| panic!("duplicate dispatch"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(service.cancel().text, "Нечего отменять.");
        service.shutdown();
    }
}

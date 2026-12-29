use super::*;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

fn service() -> Service {
    Service::new(perception::Resources {
        assets: "unused".into(),
        runtime: "unused".into(),
        backend: None,
    })
}

fn answer() -> perception::Answer {
    perception::Answer {
        route: "ocr",
        backend: None,
        numbered: None,
        elapsed_ms: 7,
        reply: "Контрольный текст".into(),
    }
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn pending(service: &mut Service, kind: Kind) -> Arc<AtomicBool> {
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Dropped(dropped.clone());
    service
        .begin(kind, None, || async move {
            let _guard = guard;
            std::future::pending::<lex_llm::Result<perception::Answer>>().await
        })
        .unwrap();
    tokio::task::yield_now().await;
    dropped
}

#[test]
fn request_metadata_distinguishes_ocr_and_vision_from_gaming() {
    for (request, gaming, image_model) in [
        (perception::Request::Ocr, false, false),
        (perception::Request::Hud, true, false),
        (perception::Request::Screen("что видно".into()), false, true),
        (perception::Request::Game("где укрытие".into()), true, true),
    ] {
        assert_eq!(
            Kind::of(&request),
            Kind {
                gaming,
                image_model
            }
        );
    }
}

#[tokio::test]
async fn completed_result_is_delivered_once_with_request_kind() {
    let mut service = service();
    let kind = Kind::of(&perception::Request::Hud);
    service
        .begin(kind, None, || async { Ok(answer()) })
        .unwrap();
    tokio::task::yield_now().await;
    assert!(service.busy() && service.gaming());
    let done = service.poll_result().await.unwrap().unwrap();
    assert_eq!(done.kind, kind);
    assert_eq!(done.result.unwrap().reply, "Контрольный текст");
    assert!(!service.busy() && !service.gaming());
    assert!(service.poll_result().await.unwrap().is_none());
}

#[tokio::test]
async fn analysis_error_keeps_message_and_clears_state() {
    let mut service = service();
    service
        .begin(Kind::of(&perception::Request::Ocr), None, || async {
            Err(io::Error::other("window changed").into())
        })
        .unwrap();
    tokio::task::yield_now().await;
    let error = service
        .poll_result()
        .await
        .unwrap()
        .unwrap()
        .result
        .unwrap_err();
    assert_eq!(error.to_string(), "window changed");
    assert!(!service.busy());
}

#[tokio::test]
async fn unfinished_task_is_not_awaited_by_poll() {
    let mut service = service();
    let dropped = pending(
        &mut service,
        Kind::of(&perception::Request::Screen("test".into())),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.poll_result())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert!(!dropped.load(Ordering::SeqCst));
    service.cancel().await;
    assert!(dropped.load(Ordering::SeqCst));
    assert!(!service.busy());
}

#[tokio::test]
async fn busy_start_does_not_prepare_resources_or_lose_request() {
    let mut service = service();
    let kind = Kind::of(&perception::Request::Hud);
    let dropped = pending(&mut service, kind).await;
    let prepared = Arc::new(AtomicBool::new(false));
    let flag = prepared.clone();
    let error = service
        .begin(kind, None, || {
            flag.store(true, Ordering::SeqCst);
            async { Ok(answer()) }
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(!prepared.load(Ordering::SeqCst));
    assert!(!dropped.load(Ordering::SeqCst));
    assert!(service.gaming());
    service.cancel().await;
}

#[tokio::test]
async fn cancelling_completed_task_discards_result_and_allows_reuse() {
    let mut service = service();
    service
        .begin(Kind::of(&perception::Request::Hud), None, || async {
            Ok(answer())
        })
        .unwrap();
    tokio::task::yield_now().await;
    service.cancel().await;
    service.cancel().await;
    assert!(!service.gaming());
    assert!(service.poll_result().await.unwrap().is_none());
    service
        .begin(Kind::of(&perception::Request::Ocr), None, || async {
            Ok(answer())
        })
        .unwrap();
    tokio::task::yield_now().await;
    assert!(!service.poll_result().await.unwrap().unwrap().kind.gaming);
}

#[tokio::test]
async fn dropping_owner_aborts_running_work() {
    let mut service = service();
    let dropped = pending(&mut service, Kind::of(&perception::Request::Ocr)).await;
    drop(service);
    tokio::task::yield_now().await;
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancellation_before_first_poll_releases_prepared_resources() {
    let mut service = service();
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Dropped(dropped.clone());
    service
        .begin(Kind::of(&perception::Request::Ocr), None, || async move {
            let _guard = guard;
            std::future::pending::<lex_llm::Result<perception::Answer>>().await
        })
        .unwrap();
    service.cancel().await;
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn worker_failure_is_reported_without_leaving_busy_state() {
    let mut service = service();
    service
        .begin(Kind::of(&perception::Request::Ocr), None, || async {
            Err(io::Error::other("not returned").into())
        })
        .unwrap();
    // A cancelled worker produces the same JoinError path without panic noise.
    service.job.as_ref().unwrap().task.0.abort();
    tokio::task::yield_now().await;
    assert!(service.poll_result().await.is_err());
    assert!(!service.busy());
}

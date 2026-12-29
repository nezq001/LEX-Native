use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

fn searched(result: io::Result<web_search::Search>) -> Session {
    Session {
        job: Some(Job::Search {
            question: "Столица Франции?".into(),
            task: Task(tokio::spawn(async move { result })),
        }),
    }
}

fn answer() -> web_search::Answer {
    web_search::finish(
        "",
        vec![web_search::Source {
            title: "Источник".into(),
            url: "https://example.com/".into(),
            snippet: "Столица Франции — Париж.".into(),
        }],
    )
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn pending() -> (Session, Arc<AtomicBool>) {
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = dropped.clone();
    let session = Session {
        job: Some(Job::Answer(Task(tokio::spawn(async move {
            let _guard = Dropped(flag);
            std::future::pending::<web_search::Answer>().await
        })))),
    };
    tokio::task::yield_now().await;
    (session, dropped)
}

#[tokio::test]
async fn waits_for_engine_without_losing_finished_search() {
    let mut session = searched(Err(io::Error::other("network unavailable")));
    tokio::task::yield_now().await;
    assert!(session.poll(None).await.unwrap().is_empty());
    assert!(session.busy());
    session.cancel().await;
    assert!(!session.busy());
}

#[tokio::test]
async fn completed_answer_is_delivered_once_with_sources() {
    let mut session = Session {
        job: Some(Job::Answer(Task(tokio::spawn(async { answer() })))),
    };
    tokio::task::yield_now().await;
    let events = session.poll(None).await.unwrap();
    assert!(
        matches!(&events[..], [Event::Answer(value)] if value.sources.len() == 1 && value.text.contains("[1]"))
    );
    assert!(!session.busy());
    assert!(session.poll(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_waits_for_async_task_and_discards_result() {
    let (mut session, dropped) = pending().await;
    session.cancel().await;
    assert!(dropped.load(Ordering::SeqCst));
    assert!(!session.busy());
    assert!(session.poll(None).await.unwrap().is_empty());
    session.cancel().await;
}

#[tokio::test]
async fn drop_aborts_owned_task_instead_of_detaching_it() {
    let (session, dropped) = pending().await;
    drop(session);
    tokio::task::yield_now().await;
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn starting_while_busy_preserves_existing_request() {
    let (mut session, dropped) = pending().await;
    assert_eq!(
        session
            .start(std::path::Path::new("unused"), "новый запрос")
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(session.busy());
    assert!(!dropped.load(Ordering::SeqCst));
    session.cancel().await;
}

#[tokio::test]
async fn worker_failure_is_propagated_and_clears_busy_state() {
    let task = tokio::spawn(std::future::pending::<web_search::Answer>());
    task.abort();
    let mut session = Session {
        job: Some(Job::Answer(Task(task))),
    };
    tokio::task::yield_now().await;
    assert!(session.poll(None).await.is_err());
    assert!(!session.busy());
}

#[test]
fn question_limit_preserves_utf8_characters() {
    assert_eq!(bounded_question(&"я".repeat(351)), "я".repeat(350));
}

#[tokio::test]
async fn cancelled_blocking_search_never_delivers_a_late_result() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let task = tokio::task::spawn_blocking(move || {
        let _ = started_tx.send(());
        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
        let _ = done_tx.send(());
        Err(io::Error::other("late search result"))
    });
    let mut session = Session {
        job: Some(Job::Search {
            question: "test".into(),
            task: Task(task),
        }),
    };
    started_rx.await.unwrap();
    session.cancel().await;
    assert!(!session.busy());
    release_tx.send(()).unwrap();
    done_rx.await.unwrap();
    assert!(session.poll(None).await.unwrap().is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires explicitly supplied Windows runtime and real Qwen; no external search"]
async fn responsibility_windows_web_session_generation_and_failure() {
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };
    let assets =
        PathBuf::from(std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("Set isolated test assets"));
    let engine = Engine::start_with(
        &assets.join("runtime/llama/llama-server.exe"),
        &assets.join("models/llm/Qwen3.5-4B-Q4_K_M.gguf"),
        Backend::Cpu,
        crate::performance::Profile::Eco.engine(),
    )
    .await
    .unwrap();
    let mut session = searched(Ok(web_search::Search {
        provider: "local-test-fixture",
        sources: answer().sources,
    }));
    tokio::task::yield_now().await;
    let first = session.poll(Some(&engine)).await.unwrap();
    assert!(matches!(
        &first[..],
        [
            Event::Sources {
                provider: "local-test-fixture",
                count: 1
            },
            Event::Generating {
                backend: Backend::Cpu,
                ..
            }
        ]
    ));
    let started = Instant::now();
    let mut received = None;
    while session.busy() {
        for event in session.poll(Some(&engine)).await.unwrap() {
            if let Event::Answer(value) = event {
                received = Some(value);
            }
        }
        assert!(started.elapsed() < Duration::from_secs(40));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let result = received.unwrap();
    assert_eq!(result.sources[0].url, "https://example.com/");
    assert!(result.text.contains("[1]") && result.text.contains("Париж"));
    println!(
        "WEB_SESSION_CPU elapsed_ms={} text={} sources={}",
        started.elapsed().as_millis(),
        result.text,
        result.sources.len()
    );
    let mut failed = searched(Err(io::Error::other("controlled offline failure")));
    tokio::task::yield_now().await;
    assert!(
        matches!(&failed.poll(Some(&engine)).await.unwrap()[..], [Event::Failed(error)] if error.to_string() == "controlled offline failure")
    );
    assert!(!failed.busy());
    // Cancel a real generation, then allow the same session to be reused.
    let mut cancelled = searched(Ok(web_search::Search {
        provider: "local-test-fixture",
        sources: answer().sources,
    }));
    tokio::task::yield_now().await;
    cancelled.poll(Some(&engine)).await.unwrap();
    assert!(cancelled.busy());
    cancelled.cancel().await;
    assert!(!cancelled.busy());
    assert!(cancelled.poll(Some(&engine)).await.unwrap().is_empty());
    tokio::task::spawn_blocking(move || drop(engine))
        .await
        .unwrap();
}

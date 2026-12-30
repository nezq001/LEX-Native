use super::*;
use crate::test_profile::TestProfile;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn cold(root: &std::path::Path) -> Service {
    Service {
        config: Config {
            assets: root.into(),
            runtime: root.join("runtime"),
            backend: None,
        },
        engine: None,
        profile: None,
        loading: None,
        unloading: None,
        last_good: None,
        rejected: None,
        failure: None,
        parakeet: None,
        closed: false,
    }
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn pending(service: &mut Service) -> Arc<AtomicBool> {
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = dropped.clone();
    service.profile = Some(Profile::Performance);
    service.loading = Some(Loading(tokio::spawn(async move {
        let _guard = Dropped(flag);
        std::future::pending::<lex_llm::Result<Engine>>().await
    })));
    tokio::task::yield_now().await;
    dropped
}

#[tokio::test(flavor = "current_thread")]
async fn load_is_single_flight_and_waits_for_idle_consumers() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    assert!(!service.ensure(Profile::Eco, false, false));
    assert!(service.ensure(Profile::Eco, true, true)); // A first pending request may load.
    assert!(!service.ensure(Profile::Performance, true, false));
    assert_eq!(service.profile(), Some(Profile::Eco));
    service.shutdown().await;
    assert!(!service.ensure(Profile::Eco, true, false));
    assert!(service.poll().await.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn first_load_failure_is_explicit_and_never_ready() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    service.ensure(Profile::Eco, true, false);
    tokio::task::yield_now().await;
    assert!(
        matches!(service.poll().await, Some(Event::Failed { profile: Some(Profile::Eco), error }) if !error.is_empty())
    );
    assert!(service.engine().is_none());
    assert!(service.poll().await.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_model_failure_is_latched_until_explicit_retry() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    service.ensure(Profile::Eco, true, false);
    tokio::task::yield_now().await;
    assert!(matches!(service.poll().await, Some(Event::Failed { .. })));
    assert!(service.failure().is_some());
    assert!(service.engine().is_none());
    assert!(service.profile().is_none());
    for desired in [Profile::Eco, Profile::Balanced, Profile::Performance] {
        assert!(!service.ensure(desired, true, true));
    }
    service.retry();
    assert!(service.failure().is_none());
    assert!(service.ensure(Profile::Eco, true, true));
    service.shutdown().await;
    assert!(!service.ensure(Profile::Eco, true, false));
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_failure_cancels_inflight_load_and_requires_explicit_retry() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    let dropped = pending(&mut service).await;
    service.unavailable("stream disconnected".into()).await;
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(service.failure(), Some("stream disconnected"));
    assert!(service.profile().is_none());
    assert!(service.engine().is_none());
    assert!(service.poll().await.is_none());
    assert!(!service.ensure(Profile::Eco, true, true));
    service.retry();
    assert!(service.ensure(Profile::Eco, true, true));
    service.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_switch_retries_last_good_without_retry_loop() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    service.last_good = Some(Profile::Eco);
    service.ensure(Profile::Performance, true, false);
    tokio::task::yield_now().await;
    assert!(matches!(
        service.poll().await,
        Some(Event::Retrying {
            failed: Some(Profile::Performance),
            profile: Profile::Eco,
            ..
        })
    ));
    assert_eq!(service.rejected, Some(Profile::Performance));
    assert_eq!(service.profile(), Some(Profile::Eco));
    assert!(!service.ensure(Profile::Performance, true, false));
    // A different explicit profile clears the rejection, preserving prior behavior.
    service.ensure(Profile::Balanced, false, false);
    assert_eq!(service.rejected, None);
    service.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn demand_reloads_evicted_fallback_without_retrying_the_rejected_profile() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    // A failed Performance switch fell back to Eco, then Eco was evicted.
    service.last_good = Some(Profile::Eco);
    service.rejected = Some(Profile::Performance);
    assert!(service.ensure(Profile::Performance, true, true));
    assert_eq!(service.profile(), Some(Profile::Eco));
    assert_eq!(service.rejected, Some(Profile::Performance));
    assert!(!service.ensure(Profile::Performance, true, true));
    service.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_screen_wait_does_not_detach_idle_release() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    let (closed, finished) = watch::channel(());
    let (exit, wait) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        wait.await.unwrap();
        drop(closed);
        (Profile::Eco, 55)
    });
    service.unloading = Some(Unloading { task, finished });
    let observer = service.prepare_vision(true);
    drop(observer);
    assert!(!service.ensure(Profile::Eco, true, true));
    exit.send(()).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(service.poll_idle_release().await, Some((Profile::Eco, 55)));
    assert!(service.ensure(Profile::Eco, true, true));
    service.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn vision_waits_for_cancelled_load_cleanup_and_discards_completion() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    let dropped = pending(&mut service).await;
    let release = service.prepare_vision(true);
    assert_eq!(service.profile(), None);
    assert!(service.loading.is_none());
    release.finish().await.unwrap();
    assert!(dropped.load(Ordering::SeqCst));
    assert!(service.poll().await.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_screen_before_first_poll_does_not_detach_model_load() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    let dropped = pending(&mut service).await;
    drop(service.prepare_vision(true));
    tokio::task::yield_now().await;
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_service_aborts_inflight_load() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    let dropped = pending(&mut service).await;
    drop(service);
    tokio::task::yield_now().await;
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "current_thread")]
async fn ocr_does_not_interrupt_loading_and_shutdown_is_idempotent() {
    let root = TestProfile::new();
    let mut service = cold(root.path());
    let dropped = pending(&mut service).await;
    service.prepare_vision(false).finish().await.unwrap();
    assert!(!dropped.load(Ordering::SeqCst));
    assert!(service.loading.is_some());
    service.shutdown().await;
    service.shutdown().await;
    assert!(dropped.load(Ordering::SeqCst));
    assert!(service.parakeet().is_none());
    assert!(service.engine().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_cuda_failure_and_cpu_policy_are_preserved() {
    let root = TestProfile::new();
    let mut config = cold(root.path()).config;
    config.backend = Some(Backend::Cuda);
    let error = config
        .load(Profile::Performance)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("CUDA llama-server is missing"));
    let error = config.load(Profile::Eco).await.err().unwrap().to_string();
    assert!(error.contains("executable or Qwen GGUF is missing"));
    config.backend = None;
    let error = config
        .load(Profile::Balanced)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("executable or Qwen GGUF is missing"));
}

fn installed(backend: Backend) -> Config {
    let assets = PathBuf::from(
        std::env::var_os("LEX_MODEL_TEST_ASSETS")
            .expect("Set LEX_MODEL_TEST_ASSETS to an isolated installed runtime/model fixture"),
    );
    Config {
        runtime: assets.join("runtime"),
        assets,
        backend: Some(backend),
    }
}

async fn ready(service: &mut Service, profile: Profile) -> u32 {
    assert!(service.ensure(profile, true, false));
    let start = Instant::now();
    loop {
        if let Some(event) = service.poll().await {
            match event {
                Event::Ready {
                    profile: actual, ..
                } => {
                    assert_eq!(actual, profile);
                    let info = service.engine().unwrap().ready();
                    assert_eq!(info.settings.threads, profile.engine().threads);
                    assert_eq!(info.settings.context, profile.engine().context);
                    println!("MODEL_READY profile={profile:?} pid={} backend={:?} layers={} elapsed_ms={}",
                        info.pid, info.backend, info.offloaded_layers, start.elapsed().as_millis());
                    return info.pid;
                }
                Event::Failed { error, .. } | Event::Retrying { error, .. } => {
                    panic!("Real model load failed: {error}")
                }
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(95),
            "Timed out loading real local model"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn alive(pid: u32) -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, WAIT_TIMEOUT},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        let _ = CloseHandle(handle);
        running
    }
}

async fn answer(service: &Service) {
    use lex_llm::Event as Token;
    let engine = service.engine().unwrap();
    let start = Instant::now();
    let mut stream = engine
        .generate("Назови столицу Франции одним словом.", &[], 32)
        .unwrap();
    let mut text = String::new();
    let mut first_ms = None;
    tokio::time::timeout(Duration::from_secs(35), async {
        while let Some(event) = stream.next().await {
            match event {
                Token::Text(part) => {
                    first_ms.get_or_insert_with(|| start.elapsed().as_millis());
                    text.push_str(&part);
                }
                Token::Done { .. } => break,
                Token::Failed(error) => panic!("Real generation failed: {error}"),
            }
        }
    })
    .await
    .expect("Local generation timed out");
    assert!(
        text.to_lowercase().contains("париж"),
        "Unexpected local answer: {text}"
    );
    println!(
        "LOCAL_ANSWER backend={:?} first_text_ms={} text={text}",
        engine.ready().backend,
        first_ms.unwrap()
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "loads real Qwen and Parakeet from explicitly supplied Windows test assets"]
async fn responsibility_windows_models_cpu_lifecycle() {
    let mut service = Service::new(installed(Backend::Cpu));
    let eco = ready(&mut service, Profile::Eco).await;
    assert!(alive(eco));
    answer(&service).await;
    // OCR must retain the current model; pending chat must not change it.
    service.prepare_vision(false).finish().await.unwrap();
    assert_eq!(service.engine().unwrap().ready().pid, eco);
    assert!(!service.ensure(Profile::Performance, true, true));
    let balanced = ready(&mut service, Profile::Balanced).await;
    assert!(!alive(eco));
    assert!(alive(balanced));
    let start = Instant::now();
    loop {
        if let Some(status) = service.parakeet().and_then(Worker::status) {
            println!("PARAKEET_WARM ms={}", status.unwrap());
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(25));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    service.shutdown().await;
    assert!(!alive(balanced));
    assert!(!service.ensure(Profile::Eco, true, false));
    println!("CPU_SWITCH_AND_SHUTDOWN processes_reaped=true");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires real bundled CUDA runtime, Qwen and an available NVIDIA GPU"]
async fn responsibility_windows_models_cuda_release_and_cpu_reload() {
    let mut service = Service::new(installed(Backend::Cuda));
    let cuda = ready(&mut service, Profile::Performance).await;
    let info = service.engine().unwrap().ready();
    assert_eq!(info.backend, Backend::Cuda);
    assert!(info.offloaded_layers > 0);
    answer(&service).await;
    service.prepare_vision(true).finish().await.unwrap();
    assert!(service.engine().is_none());
    assert_eq!(service.profile(), None);
    assert!(!alive(cuda));
    // Same explicit CUDA setting must still respect Eco's CPU policy.
    let cpu = ready(&mut service, Profile::Eco).await;
    assert_eq!(service.engine().unwrap().ready().backend, Backend::Cpu);
    assert_ne!(cuda, cpu);
    service.shutdown().await;
    assert!(!alive(cpu));
    println!("CUDA_RELEASE_AND_CPU_RELOAD processes_reaped=true");
}

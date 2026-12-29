use lex_core::{
    config::{Config, ConfigError, LegacyProfile, PerformanceMode},
    tasks::{SpawnError, TaskOutcome, TaskSupervisor},
};
use std::{fs, future, time::Duration};

#[test]
fn validates_version_and_values() {
    assert_eq!(
        Config::parse(br#"{"schema_version":1}"#).unwrap(),
        Config::default()
    );
    assert!(matches!(
        Config::parse(br#"{"schema_version":2,"future_field":true}"#),
        Err(ConfigError::UnsupportedSchema(2))
    ));
    assert!(matches!(
        Config::parse(br#"{"schema_version":1,"wake_word":" "}"#),
        Err(ConfigError::InvalidWakeWord)
    ));
    assert!(matches!(
        Config::parse(br#"{"schema_version":1,"performance_mode":"economy"}"#),
        Err(ConfigError::InvalidJson { .. })
    ));
    let config = Config::parse(
        r#"{"schema_version":1,"performance_mode":"eco","wake_word":" Лекс "}"#.as_bytes(),
    )
    .unwrap();
    assert_eq!(config.performance_mode, PerformanceMode::Eco);
    assert_eq!(config.wake_word, "Лекс");
}

#[test]
fn reads_legacy_fixture_without_writing() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python-config.json");
    let before = fs::read(&path).unwrap();
    let profile = LegacyProfile::inspect(&path).unwrap();
    assert_eq!(profile.app_version.as_deref(), Some("0.5.2"));
    assert_eq!(profile.ptt_hotkey.as_deref(), Some("Right Ctrl"));
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn cancels_running_work_and_rejects_new_work() {
    let mut tasks = TaskSupervisor::default();
    let (ready, started) = tokio::sync::oneshot::channel();
    tasks
        .spawn("worker", |token| async move {
            ready.send(()).unwrap();
            token.cancelled().await;
            TaskOutcome::Cancelled
        })
        .unwrap();
    started.await.unwrap();
    tasks.cancel_all();
    assert_eq!(
        tasks.spawn("late", |_| async { TaskOutcome::Completed }),
        Err(SpawnError::Closed)
    );
    let report = tasks.shutdown(Duration::from_secs(1)).await;
    assert_eq!((report.cancelled, report.aborted, report.failed), (1, 0, 0));
}

#[tokio::test]
async fn aborts_and_joins_non_cooperative_future_after_grace_period() {
    let mut tasks = TaskSupervisor::default();
    tasks.spawn("pending", |_| future::pending()).unwrap();
    let report = tasks.shutdown(Duration::from_millis(5)).await;
    assert_eq!((report.cancelled, report.aborted, report.failed), (0, 1, 0));
}

#[tokio::test]
async fn bounds_the_number_of_tasks() {
    let mut tasks = TaskSupervisor::default();
    for _ in 0..32 {
        tasks.spawn("pending", |_| future::pending()).unwrap();
    }
    assert_eq!(
        tasks.spawn("overflow", |_| future::pending()),
        Err(SpawnError::AtCapacity)
    );
    assert_eq!(tasks.shutdown(Duration::from_millis(5)).await.aborted, 32);
}

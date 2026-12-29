#![cfg(windows)]

use lex_core::{
    commands::{Application, Call, Catalog, CommandContext, CommandError, Tool},
    journal::{Evidence, Journal, JournalError, State},
};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[test]
fn rejects_unknown_commands_and_untrusted_executable_arguments() {
    for input in [
        r#"{"tool":"shell","arguments":{}}"#,
        r#"{"tool":"windows_list","arguments":{"pid":1}}"#,
        r#"{"tool":"open_app","arguments":{"app_id":"fixture","exe":"cmd.exe"}}"#,
        r#"{"tool":"close_app","arguments":{},"confirm_close":true}"#,
    ] {
        assert!(serde_json::from_str::<Call>(input).is_err(), "{input}");
    }
    let close: Call = serde_json::from_str(r#"{"tool":"close_app","arguments":{}}"#).unwrap();
    assert!(close.descriptor().confirmation_required);
}

#[test]
fn context_expires_and_revalidates_the_catalog_path() {
    let executable = std::env::current_exe().unwrap();
    let catalog = Catalog::new(vec![Application {
        id: "fixture".to_owned(),
        executable,
        args: Vec::new(),
        working_directory: None,
    }])
    .unwrap();
    let (_, resolved) = catalog.resolve("fixture").unwrap();
    let mut context = CommandContext::default();
    let now = Instant::now();
    assert!(matches!(
        context.close_target(None, &catalog, now),
        Err(CommandError::MissingContext)
    ));
    context.remember("fixture".to_owned(), resolved.clone(), now);
    assert_eq!(
        context.close_target(None, &catalog, now).unwrap().1,
        resolved
    );
    assert!(matches!(
        context.close_target(None, &catalog, now + Duration::from_secs(601)),
        Err(CommandError::MissingContext)
    ));
    assert_eq!(
        context
            .close_target(Some("fixture"), &catalog, now + Duration::from_secs(601))
            .unwrap()
            .1,
        resolved
    );
    context.remember(
        "fixture".to_owned(),
        PathBuf::from(r"C:\other\fixture.exe"),
        now,
    );
    assert!(matches!(
        context.close_target(None, &catalog, now),
        Err(CommandError::ChangedTarget)
    ));
    context.clear();
    assert!(matches!(
        context.close_target(None, &catalog, now),
        Err(CommandError::MissingContext)
    ));
}

#[test]
fn rejects_relative_paths_and_command_interpreters() {
    for path in [
        PathBuf::from("fixture.exe"),
        PathBuf::from(r"C:\Windows\System32\cmd.exe"),
    ] {
        let catalog = Catalog::new(vec![Application {
            id: "fixture".to_owned(),
            executable: path,
            args: Vec::new(),
            working_directory: None,
        }])
        .unwrap();
        assert!(matches!(
            catalog.resolve("fixture"),
            Err(CommandError::InvalidExecutable)
        ));
    }
}

#[test]
fn durable_journal_locks_and_recovers_without_replaying_actions() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("lex-native-journal-{}-{stamp}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    {
        let mut journal = Journal::open(&directory).unwrap();
        assert!(Journal::open(&directory).is_err());
        let running = journal
            .begin(Tool::OpenApp, Some("fixture".into()))
            .unwrap();
        journal.start(running, Some("fixture".into())).unwrap();
        journal.begin(Tool::WindowsList, None).unwrap();
        let done = journal.begin(Tool::WindowsList, None).unwrap();
        journal.start(done, None).unwrap();
        journal
            .finish(
                done,
                State::Completed,
                Evidence::Observed,
                "3 visible".into(),
            )
            .unwrap();
        assert!(matches!(
            journal.start(done, None),
            Err(JournalError::Transition)
        ));
    }
    {
        let mut reopened = Journal::open(&directory).unwrap();
        let rows = Journal::history(&directory).unwrap();
        assert_eq!(
            (rows[0].state, rows[0].evidence),
            (State::Failed, Some(Evidence::Unknown))
        );
        assert_eq!(
            (rows[1].state, rows[1].evidence),
            (State::Cancelled, Some(Evidence::NotStarted))
        );
        assert_eq!(
            (rows[2].state, rows[2].evidence),
            (State::Completed, Some(Evidence::Observed))
        );
        assert_eq!(reopened.begin(Tool::WindowsList, None).unwrap(), 4);
    }
    fs::remove_dir_all(directory).unwrap();
}

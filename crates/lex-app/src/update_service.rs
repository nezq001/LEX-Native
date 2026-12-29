//! Shared update lifecycle. Package verification/download/launch stay in updates.
use crate::updates::{self, Update};
use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub(crate) struct Service {
    root: PathBuf,
    state: Arc<Mutex<State>>,
}

struct State {
    busy: bool,
    next: Option<Update>,
    message: String,
}

impl State {
    fn new() -> Self {
        Self {
            busy: false,
            next: None,
            message: format!("LEX Native {}", crate::VERSION),
        }
    }
    fn begin_check(&mut self) -> bool {
        if self.busy {
            return false;
        }
        self.busy = true;
        self.next = None;
        self.message = "Проверка обновлений GitHub…".into();
        true
    }
    fn complete_check(&mut self, result: io::Result<Option<Update>>) -> bool {
        let available = matches!(&result, Ok(Some(_)));
        self.busy = false;
        self.message = match result {
            Ok(Some(update)) => {
                let message = format!("Доступен LEX Native {}.", update.version());
                self.next = Some(update);
                message
            }
            Ok(None) => format!("LEX Native {}. Обновлений нет.", crate::VERSION),
            Err(error) => format!("Проверка обновлений: {error}"),
        };
        available
    }
    fn begin_install(&mut self) -> Option<Update> {
        if self.busy {
            return None;
        }
        let update = self.next.clone()?;
        self.busy = true;
        self.message = "Загрузка и проверка установщика…".into();
        Some(update)
    }
    fn complete_install(&mut self, result: io::Result<()>) {
        self.busy = false;
        self.message = match result {
            Ok(()) => {
                self.next = None;
                "Установщик запущен. Lex перезапустится после обновления.".into()
            }
            Err(error) => format!("Установка обновления: {error}"),
        };
    }
}

impl Service {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            state: Arc::new(Mutex::new(State::new())),
        }
    }
    pub(crate) fn status(&self) -> (String, bool, bool) {
        let state = self.state.lock().expect("update state");
        (
            state.message.clone(),
            !state.busy,
            !state.busy && state.next.is_some(),
        )
    }
    pub(crate) fn refresh(&self, notify: impl FnOnce() + Send + 'static) {
        if !self.state.lock().expect("update state").begin_check() {
            return;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let result = updates::check();
            let available = this
                .state
                .lock()
                .expect("update state")
                .complete_check(result);
            if available {
                notify();
            }
        });
    }
    pub(crate) fn apply(&self) {
        let Some(update) = self.state.lock().expect("update state").begin_install() else {
            return;
        };
        let this = self.clone();
        std::thread::spawn(move || {
            let result = updates::install(&update, &this.root);
            this.state
                .lock()
                .expect("update state")
                .complete_install(result);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_profile::TestProfile;

    #[test]
    fn clones_share_busy_state_and_ignored_operations_do_not_start_work() {
        let profile = TestProfile::new();
        let service = Service::new(profile.path().to_owned());
        let other = service.clone();
        assert_eq!(
            service.status(),
            (format!("LEX Native {}", crate::VERSION), true, false)
        );
        assert!(service.state.lock().unwrap().begin_check());
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = called.clone();
        other.refresh(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        other.apply();
        assert_eq!(
            other.status(),
            ("Проверка обновлений GitHub…".into(), false, false)
        );
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(std::fs::read_dir(profile.path()).unwrap().count(), 0);
    }
    #[test]
    fn available_update_installs_once_and_success_consumes_candidate() {
        let mut state = State::new();
        assert!(state.begin_check());
        assert!(state.complete_check(Ok(Some(crate::updates::fixture_update()))));
        assert!(!state.busy && state.next.is_some());
        assert!(state.message.contains("9.9.9"));
        assert!(state.begin_install().is_some());
        assert!(state.begin_install().is_none());
        assert!(!state.begin_check());
        state.complete_install(Ok(()));
        assert!(!state.busy && state.next.is_none());
        assert!(state.message.starts_with("Установщик запущен."));
    }
    #[test]
    fn new_check_clears_old_candidate_and_reports_offline_error() {
        let mut state = State::new();
        state.complete_check(Ok(Some(crate::updates::fixture_update())));
        assert!(state.begin_check());
        assert!(state.next.is_none());
        assert!(!state.complete_check(Err(std::io::Error::other("offline"))));
        assert_eq!(state.message, "Проверка обновлений: offline");
        assert!(state.begin_install().is_none());
        assert!(state.begin_check());
        assert!(!state.complete_check(Ok(None)));
        assert_eq!(
            state.message,
            format!("LEX Native {}. Обновлений нет.", crate::VERSION)
        );
    }
    #[test]
    fn failed_install_keeps_candidate_for_retry() {
        let mut state = State::new();
        state.complete_check(Ok(Some(crate::updates::fixture_update())));
        assert!(state.begin_install().is_some());
        state.complete_install(Err(std::io::Error::other("download failed")));
        assert!(!state.busy && state.next.is_some());
        assert_eq!(state.message, "Установка обновления: download failed");
        assert!(state.begin_install().is_some());
    }
    #[test]
    fn concurrent_check_admission_has_one_winner() {
        let profile = TestProfile::new();
        let service = Service::new(profile.path().to_owned());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let service = service.clone();
                std::thread::spawn(move || service.state.lock().unwrap().begin_check())
            })
            .collect();
        assert_eq!(
            handles
                .into_iter()
                .map(|handle| usize::from(handle.join().unwrap()))
                .sum::<usize>(),
            1
        );
    }
    #[test]
    fn idle_apply_does_not_create_download_directory() {
        let profile = TestProfile::new();
        let service = Service::new(profile.path().to_owned());
        service.apply();
        assert!(service.status().1 && !service.status().2);
        assert_eq!(std::fs::read_dir(profile.path()).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "requires Windows networking and explicit GitHub release check"]
    fn windows_update_service_github_check() -> io::Result<()> {
        use std::{
            sync::atomic::{AtomicBool, Ordering},
            time::{Duration, Instant},
        };
        let profile = TestProfile::new();
        let service = Service::new(profile.path().to_owned());
        let observer = service.clone();
        let callback = Arc::new(AtomicBool::new(false));
        let flag = callback.clone();
        let reading = service.clone();
        service.refresh(move || {
            // The notification callback must be outside the state mutex.
            let _ = reading.status();
            flag.store(true, Ordering::SeqCst);
        });
        let deadline = Instant::now() + Duration::from_secs(70);
        while !observer.status().1 {
            if Instant::now() >= deadline {
                return Err(io::Error::other("GitHub check did not finish"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let (message, _, available) = observer.status();
        if message.starts_with("Проверка обновлений:") {
            return Err(io::Error::other(message));
        }
        if available {
            while !callback.load(Ordering::SeqCst) {
                if Instant::now() >= deadline {
                    return Err(io::Error::other("update callback did not finish"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            assert!(!callback.load(Ordering::SeqCst));
        }
        assert_eq!(std::fs::read_dir(profile.path())?.count(), 0);
        crate::voice::emit(&serde_json::json!({"event":"update_service_verified","online_check_ok":!message.starts_with("Проверка обновлений:"),
            "message":message,"available":available,"profile_unchanged":true,"installer_not_started":true}))
            .map_err(|error| io::Error::other(error.to_string()))
    }
}

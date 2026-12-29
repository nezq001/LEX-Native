//! Composition root for startup and ordered application shutdown.
//! Kept as a desktop child module so coordinator internals need no wider API.
use super::{InputLoop, Models};
use crate::{
    diagnostics::Service as Trace, dialogue::Chat, hub, input_settings, performance::Policy,
    profile, tray::Tray, voice_input::Replay, workspace,
};
use lex_audio::{tts::Piper, AudioResult};
use lex_core::config::PerformanceMode;
use lex_llm::Backend;
use serde_json::{json, Value};
use std::{env, io, path::PathBuf};

#[derive(Clone)]
pub(super) struct Options {
    pub(super) assets: PathBuf,
    pub(super) runtime: PathBuf,
    pub(super) backend: Option<Backend>,
    pub(super) diagnostics: Option<PathBuf>,
    pub(super) replay: Option<PathBuf>,
    pub(super) replay_ptt: bool,
    pub(super) mode: Option<PerformanceMode>,
    pub(super) profile_dir: PathBuf,
}

impl Options {
    fn parse() -> AudioResult<Self> {
        let exe = env::current_exe()?;
        let adjacent = exe
            .parent()
            .ok_or_else(|| io::Error::other("Не найдена папка LEX Native"))?;
        let workspace = adjacent
            .ancestors()
            .find(|path| path.join("Lex-0.5.2/models/vosk").is_dir());
        let options = Self {
            assets: if adjacent.join("models").is_dir() {
                adjacent.into()
            } else {
                workspace
                    .map(|p| p.join("Lex-0.5.2"))
                    .unwrap_or_else(|| adjacent.into())
            },
            runtime: if adjacent.join("runtime/vosk").is_dir() {
                adjacent.join("runtime")
            } else {
                adjacent.parent().unwrap_or(adjacent).join("audio-runtime")
            },
            backend: None,
            diagnostics: None,
            replay: None,
            replay_ptt: false,
            mode: None,
            profile_dir: profile::default_root()?,
        };
        options.with_args(env::args_os().skip(1))
    }

    fn with_args(
        mut self,
        mut args: impl Iterator<Item = std::ffi::OsString>,
    ) -> AudioResult<Self> {
        while let Some(flag) = args.next() {
            let value = args.next().ok_or_else(|| {
                io::Error::other(format!("Требуется значение для {}", flag.to_string_lossy()))
            })?;
            match flag.to_str() {
                Some("--assets") => self.assets = value.into(),
                Some("--runtime") => self.runtime = value.into(),
                Some("--diagnostics") => self.diagnostics = Some(value.into()),
                Some("--replay") => self.replay = Some(value.into()),
                Some("--replay-ptt") => {
                    self.replay = Some(value.into());
                    self.replay_ptt = true;
                }
                Some("--profile") => self.profile_dir = value.into(),
                Some("--mode") => {
                    self.mode = Some(
                        serde_json::from_value(Value::String(
                            value.to_string_lossy().to_ascii_lowercase(),
                        ))
                        .map_err(|_| {
                            io::Error::other("Режим: Auto, Eco, Balanced или Performance")
                        })?,
                    );
                }
                Some("--backend") => {
                    self.backend = Some(
                        value
                            .to_str()
                            .unwrap_or("")
                            .parse()
                            .map_err(io::Error::other)?,
                    )
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "Неизвестный аргумент: {}",
                        flag.to_string_lossy()
                    ))
                    .into())
                }
            }
        }
        self.profile_dir = std::path::absolute(&self.profile_dir)?;
        Ok(self)
    }
}

trait Shutdown {
    fn stop_game(&mut self);
    fn stop_scenarios(&mut self);
    fn stop_power(&mut self);
    async fn stop_background(&mut self);
    async fn stop_models(&mut self);
}
impl Shutdown for Models {
    fn stop_game(&mut self) {
        self.game.stop();
    }
    fn stop_scenarios(&mut self) {
        self.execution.scenarios().cancel();
    }
    fn stop_power(&mut self) {
        self.power.shutdown();
    }
    async fn stop_background(&mut self) {
        self.execution.cancel_background().await;
    }
    async fn stop_models(&mut self) {
        self.local.shutdown().await;
    }
}

pub(super) struct Service;

fn optional_audio<T>(
    component: &'static str,
    result: AudioResult<T>,
    trace: &mut Trace,
    issues: &mut Vec<&'static str>,
) -> AudioResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            trace.event(json!({"event":"audio_startup_error","component":component,"error":error.to_string()}))?;
            issues.push(component);
            Ok(None)
        }
    }
}
impl Service {
    pub(super) async fn run() -> AudioResult<()> {
        Self::run_options(Options::parse()?).await
    }
    pub(super) fn request_shutdown() -> io::Result<()> {
        crate::actions::shutdown_same_installation()
    }
    async fn shutdown(resources: &mut impl Shutdown) {
        resources.stop_game();
        resources.stop_scenarios();
        resources.stop_power();
        resources.stop_background().await;
        resources.stop_models().await;
    }

    async fn run_options(options: Options) -> AudioResult<()> {
        let mut trace = Trace::open(options.diagnostics.as_deref())?;
        let user = crate::user_profile::Service::open(options.profile_dir.clone())?;
        let settings = user.general();
        crate::cues::silent_replay(options.replay.is_some() && !settings.tts_enabled);
        let mode = options.mode.unwrap_or(settings.performance_mode);
        let agents = hub::View::default();
        let workspace = workspace::View::default();
        let feedback = input_settings::Feedback::default();
        let packs = crate::model_packs::Store::new(user.root(), &options.assets);
        packs.suspend_for_startup();
        let mut tray = match Tray::start(
            mode,
            settings,
            agents.clone(),
            user.root().to_path_buf(),
            workspace.clone(),
            feedback.clone(),
            packs.clone(),
        ) {
            Ok(tray) => tray,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let recovery = packs.clone();
        tokio::task::spawn_blocking(move || recovery.recover()).await?;
        let _agent_server = hub::Server::start(user.root(), agents).await?;
        let mut audio_issues = Vec::new();
        let piper = optional_audio(
            "Piper",
            Piper::open(
                &options.runtime.join("piper/piper.exe"),
                &options.assets.join("models/piper/ru_RU-denis-medium.onnx"),
            ),
            &mut trace,
            &mut audio_issues,
        )?;
        let speech_pack = packs.active_root(crate::model_packs::Pack::Speech);
        let audio = crate::voice_input::Service::new(
            options.assets.clone(),
            options.runtime.clone(),
            speech_pack.as_deref(),
        );
        let mut chat = Chat::new(piper.as_ref());
        chat.set_voice(settings.tts_enabled);
        chat.attach_capsule()?;
        chat.visualizer(settings.audio_visualizer);
        let mut voice = InputLoop::new(audio);
        voice.wake_enabled = settings.wake_enabled;
        let mut policy = Policy::new(mode, trace.start_monitor());
        let replay = options
            .replay
            .as_deref()
            .map(|path| Replay::open(path, options.replay_ptt))
            .transpose()?;
        let mut models = Models::new(
            options,
            user,
            workspace,
            feedback,
            tray.navigation(),
            &packs,
        )?;
        packs.resume_after_startup();
        trace.event(json!({"event":"audio_startup_pending","tts":piper.is_some()}))?;
        if !audio_issues.is_empty() {
            let message = format!(
                "Недоступны: {}. Текстовые команды и доступные функции работают. Для Vosk повторите включение пробуждения в трее. После восстановления файлов Piper перезапустите Lex; настройки сохранены.",
                audio_issues.join(", ")
            );
            models.feedback.set(message.clone());
            tray.notify("LEX · Голосовые компоненты", &message);
        }
        chat.set_context(models.workspace.context());
        trace.event(json!({"event":"settings","version":crate::VERSION,"settings":settings}))?;
        let result = voice
            .run(
                &mut chat,
                &mut tray,
                &mut trace,
                &mut models,
                &mut policy,
                replay,
                piper.is_some(),
            )
            .await;
        Self::shutdown(&mut models).await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn options() -> Options {
        Options {
            assets: "assets".into(),
            runtime: "runtime".into(),
            backend: None,
            diagnostics: None,
            replay: None,
            replay_ptt: false,
            mode: None,
            profile_dir: "lifecycle-test-profile".into(),
        }
    }
    fn args(items: &[&str]) -> std::vec::IntoIter<std::ffi::OsString> {
        items
            .iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    }
    #[test]
    fn startup_arguments_preserve_overrides_and_absolute_profile() {
        let options = options()
            .with_args(args(&[
                "--assets",
                "local-assets",
                "--runtime",
                "local-runtime",
                "--backend",
                "cpu",
                "--mode",
                "eco",
                "--profile",
                "other-profile",
                "--diagnostics",
                "local.jsonl",
                "--replay-ptt",
                "speech.wav",
            ]))
            .unwrap();
        assert_eq!(options.assets, PathBuf::from("local-assets"));
        assert_eq!(options.runtime, PathBuf::from("local-runtime"));
        assert!(matches!(options.backend, Some(Backend::Cpu)));
        assert!(matches!(options.mode, Some(PerformanceMode::Eco)));
        assert!(options.profile_dir.is_absolute());
        assert_eq!(options.diagnostics, Some("local.jsonl".into()));
        assert_eq!(options.replay, Some("speech.wav".into()));
        assert!(options.replay_ptt);
    }
    #[test]
    fn invalid_or_incomplete_startup_arguments_are_rejected() {
        for arguments in [
            vec!["--assets"],
            vec!["--unknown", "value"],
            vec!["--mode", "invalid"],
            vec!["--backend", "invalid"],
        ] {
            assert!(options().with_args(args(&arguments)).is_err());
        }
    }
    #[test]
    fn ordinary_replay_keeps_ptt_disabled_and_defaults_intact() {
        let options = options()
            .with_args(args(&["--replay", "voice.wav"]))
            .unwrap();
        assert!(!options.replay_ptt);
        assert!(options.mode.is_none() && options.backend.is_none());
        assert!(options.diagnostics.is_none());
    }
    struct Recording(Vec<&'static str>);
    impl Shutdown for Recording {
        fn stop_game(&mut self) {
            self.0.push("game");
        }
        fn stop_scenarios(&mut self) {
            self.0.push("scenarios");
        }
        fn stop_power(&mut self) {
            self.0.push("power");
        }
        async fn stop_background(&mut self) {
            self.0.push("background_start");
            tokio::task::yield_now().await;
            self.0.push("background_done");
        }
        async fn stop_models(&mut self) {
            self.0.push("models");
        }
    }
    #[tokio::test]
    async fn shutdown_waits_for_background_before_stopping_models() {
        let mut resources = Recording(Vec::new());
        Service::shutdown(&mut resources).await;
        assert_eq!(
            resources.0,
            [
                "game",
                "scenarios",
                "power",
                "background_start",
                "background_done",
                "models"
            ]
        );
    }

    #[test]
    #[ignore = "requires native Windows tray and no other running LEX instance"]
    fn windows_lifecycle_missing_audio_stays_alive_and_cleans_shutdown() -> AudioResult<()> {
        use windows::{core::w, Win32::UI::WindowsAndMessaging::FindWindowW};
        if unsafe { FindWindowW(w!("LexNativeTrayWindow"), None) }.0 != 0 {
            return Err(io::Error::other("Existing LEX prevents isolated lifecycle check").into());
        }
        let profile = crate::test_profile::TestProfile::new();
        profile::Settings::default().save(profile.path())?;
        let conversations = profile.path().join("conversations.json");
        std::fs::write(&conversations, br#"{"active":null,"chats":[]}"#)?;
        let before_settings = std::fs::read(profile.path().join("settings.json"))?;
        let before_conversations = std::fs::read(&conversations)?;
        let mut options = options();
        options.profile_dir = profile.path().to_owned();
        options.runtime = profile.path().join("missing-runtime");
        options.assets = profile.path().join("missing-assets");
        options.diagnostics = Some(profile.path().join("startup-failure.jsonl"));
        let diagnostics = options.diagnostics.clone().unwrap();
        let watcher = diagnostics.clone();
        let stop = std::thread::spawn(move || {
            use windows::Win32::{
                Foundation::{LPARAM, WPARAM},
                UI::WindowsAndMessaging::{GetWindowThreadProcessId, PostMessageW, WM_COMMAND},
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let text = std::fs::read_to_string(&watcher).unwrap_or_default();
                let window = unsafe { FindWindowW(w!("LexNativeTrayWindow"), None) };
                let mut pid = 0;
                if window.0 != 0 {
                    unsafe {
                        GetWindowThreadProcessId(window, Some(&mut pid));
                    }
                }
                let started = text.contains("audio_startup_status");
                let timed_out = std::time::Instant::now() >= deadline;
                if window.0 != 0 && pid == std::process::id() && (started || timed_out) {
                    unsafe {
                        PostMessageW(window, WM_COMMAND, WPARAM(103), LPARAM(0)).unwrap();
                    }
                    return started;
                }
                if timed_out {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            Service::run_options(options).await.unwrap();
            tokio::task::yield_now().await;
        });
        assert!(
            stop.join().unwrap(),
            "text-only desktop never reached startup"
        );
        let startup = std::fs::read_to_string(diagnostics)?;
        assert!(startup.contains("audio_startup_status"));
        assert!(startup.contains("\"input\":false"));
        assert!(startup.contains("\"tts\":false"));
        assert_eq!(unsafe { FindWindowW(w!("LexNativeTrayWindow"), None) }.0, 0);
        assert!(!profile.path().join("agent-bridge.json").exists());
        assert_eq!(
            std::fs::read(profile.path().join("settings.json"))?,
            before_settings
        );
        assert_eq!(std::fs::read(conversations)?, before_conversations);
        crate::voice::emit(
            &json!({"event":"lifecycle_audio_degradation_verified","tray_closed":true,"agent_descriptor_removed":true,"profile_preserved":true}),
        )
    }
}

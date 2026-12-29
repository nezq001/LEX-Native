//! Request execution lifecycle; routing, presentation and persistent history stay outside.
use crate::{actions::Target, dialogue::Chat, selection::Selection};
use lex_audio::AudioResult;
use lex_llm::Engine;
use std::time::Instant;

pub(crate) struct Request {
    pub selection: Option<Selection>,
    pub writing_target: Option<Target>,
    pub text: String,
    pub since: Instant,
    pub input_tail_ms: u64,
}

pub(crate) enum Start {
    Waiting,
    Started { wait_ms: f64, input_tail_ms: u64 },
    EditFailed(String),
}

pub(crate) struct Service {
    pending: Option<Request>,
    editing: Option<Selection>,
    writing_target: Option<Target>,
    screen: crate::screen_service::Service,
    web: crate::web_session::Session,
    scenarios: crate::scenario_service::Service,
    pub(crate) cursor: crate::cursor::Service,
}

impl Service {
    pub(crate) fn new(screen: crate::screen_service::Service) -> Self {
        Self {
            pending: None,
            editing: None,
            writing_target: None,
            screen,
            web: crate::web_session::Session::default(),
            scenarios: crate::scenario_service::Service::default(),
            cursor: crate::cursor::Service::default(),
        }
    }
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
    // Preserve the existing single-slot replacement policy.
    pub(crate) fn submit(&mut self, request: Request) {
        self.pending = Some(request);
    }
    pub(crate) fn clear_pending(&mut self) {
        self.pending = None;
    }
    /// Discard an unstarted request so recovery cannot execute stale user intent.
    pub(crate) fn reject_pending(&mut self) -> bool {
        if self.pending.take().is_none() {
            return false;
        }
        self.clear_targets();
        true
    }
    pub(crate) fn clear_request(&mut self) {
        self.clear_pending();
        self.clear_targets();
    }
    pub(crate) fn clear_targets(&mut self) {
        self.writing_target = None;
        self.editing = None;
    }
    pub(crate) fn take_editing(&mut self) -> Option<Selection> {
        self.editing.take()
    }
    pub(crate) fn take_writing(&mut self) -> Option<Target> {
        self.writing_target.take()
    }
    pub(crate) fn screen(&mut self) -> &mut crate::screen_service::Service {
        &mut self.screen
    }
    pub(crate) fn web(&mut self) -> &mut crate::web_session::Session {
        &mut self.web
    }
    pub(crate) fn scenarios(&mut self) -> &mut crate::scenario_service::Service {
        &mut self.scenarios
    }

    pub(crate) fn start_ready(
        &mut self,
        engine: Option<&Engine>,
        chat: &mut Chat<'_>,
        max_tokens: Option<u32>,
        voice_enabled: bool,
    ) -> AudioResult<Start> {
        let Some(engine) = engine.filter(|_| self.pending.is_some()) else {
            return Ok(Start::Waiting);
        };
        let request = self.pending.take().expect("pending voice request");
        if request.writing_target.is_some() || request.selection.is_some() {
            chat.set_voice(false);
        }
        let wait_ms = request.since.elapsed().as_secs_f64() * 1000.0;
        if let Some(selection) = request.selection {
            if let Err(error) = chat.start_edit(engine, &request.text, &selection.text) {
                chat.set_voice(voice_enabled);
                return Ok(Start::EditFailed(error.to_string()));
            }
            self.editing = Some(selection);
        } else {
            chat.start(engine, &request.text, max_tokens.expect("active profile"))?;
        }
        self.writing_target = request.writing_target;
        Ok(Start::Started {
            wait_ms,
            input_tail_ms: request.input_tail_ms,
        })
    }

    // Callers retain the existing placement of history/UI/input updates between
    // these explicit cancellation phases. Do not race screen and web teardown.
    pub(crate) async fn cancel_background(&mut self) {
        self.cursor.cancel();
        self.cancel_screen_and_web().await;
    }

    pub(crate) async fn cancel_screen_and_web(&mut self) {
        self.screen.cancel().await;
        self.web.cancel().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lex_capsule::VoiceState;

    fn service() -> Service {
        Service::new(crate::screen_service::Service::new(
            crate::perception::Resources {
                assets: std::path::PathBuf::from("unused-test-assets"),
                runtime: std::path::PathBuf::from("unused-test-runtime"),
                backend: None,
            },
        ))
    }
    fn request(text: &str) -> Request {
        Request {
            selection: None,
            writing_target: None,
            text: text.into(),
            since: Instant::now(),
            input_tail_ms: 123,
        }
    }

    #[test]
    fn queued_request_survives_model_wait_without_starting_chat() {
        let mut service = service();
        let mut chat = Chat::new(None);
        service.submit(request("Тестовый вопрос"));
        assert!(matches!(
            service.start_ready(None, &mut chat, None, true).unwrap(),
            Start::Waiting
        ));
        assert!(service.has_pending());
        assert_eq!(service.pending.as_ref().unwrap().text, "Тестовый вопрос");
        assert_eq!(service.pending.as_ref().unwrap().input_tail_ms, 123);
        assert!(!chat.is_active());
    }

    #[test]
    fn pending_cancellation_prevents_later_dispatch_and_replacement_keeps_latest() {
        let mut service = service();
        service.submit(request("первый"));
        service.submit(request("второй"));
        assert_eq!(service.pending.as_ref().unwrap().text, "второй");
        service.clear_pending();
        assert!(!service.has_pending());
        assert!(matches!(
            service
                .start_ready(None, &mut Chat::new(None), None, true)
                .unwrap(),
            Start::Waiting
        ));
        service.submit(request("новый"));
        assert!(service.has_pending());
    }

    #[test]
    fn unavailable_model_rejects_request_once_and_prevents_delayed_execution() {
        let mut service = service();
        service.submit(request("не выполнять после восстановления"));
        assert!(service.reject_pending());
        assert!(!service.reject_pending());
        assert!(!service.has_pending());
        assert!(matches!(
            service
                .start_ready(None, &mut Chat::new(None), None, true)
                .unwrap(),
            Start::Waiting
        ));
        service.submit(request("новый запрос"));
        assert!(service.has_pending());
    }

    #[tokio::test]
    async fn cancelling_idle_services_and_response_is_idempotent() {
        let mut service = service();
        let mut chat = Chat::new(None);
        for _ in 0..2 {
            service.cancel_background().await;
            assert!(!chat.interrupt(VoiceState::Idle).await.unwrap());
        }
        assert!(!service.screen().busy());
        assert!(!service.web().busy());
        assert!(!service.scenarios().busy());
    }

    #[tokio::test]
    async fn interrupted_reply_never_becomes_a_completed_result() {
        let mut chat = Chat::new(None);
        chat.reply("Отменённый ответ".into()).unwrap();
        chat.interrupt(VoiceState::Listening).await.unwrap();
        assert!(!chat.is_active());
        assert!(chat.take_reply().is_none());
        chat.reply("Новый ответ".into()).unwrap();
        chat.tick().unwrap();
        assert_eq!(chat.take_reply().unwrap().0, "Новый ответ");
    }

    #[test]
    #[ignore = "requires isolated Qwen/Piper assets and Windows output device"]
    fn windows_request_execution_cancel_and_restart() -> AudioResult<()> {
        use std::time::Duration;
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let model = std::fs::read_dir(assets.join("models/llm"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "gguf")
            })
            .ok_or_else(|| std::io::Error::other("Qwen fixture missing"))?;
        let piper = lex_audio::tts::Piper::open(
            &assets.join("runtime/piper/piper.exe"),
            &assets.join("models/piper/ru_RU-denis-medium.onnx"),
        )?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let engine = Engine::start(&assets.join("runtime/llama/llama-server.exe"), &model, lex_llm::Backend::Cpu)
                .await.map_err(|error| std::io::Error::other(error.to_string()))?;
            let mut service = service();
            let mut chat = Chat::new(Some(&piper));
            service.submit(request("Назови двадцать интересных фактов о планетах. Каждый факт — отдельное полное предложение."));
            let Start::Started { input_tail_ms, .. } = service.start_ready(Some(&engine), &mut chat, Some(384), true)? else { panic!("request did not start") };
            assert_eq!(input_tail_ms, 123);
            assert!(!service.has_pending());
            let deadline = Instant::now() + Duration::from_secs(35);
            while chat.first_response().is_none() {
                chat.tick()?;
                assert!(chat.is_active() && Instant::now() < deadline, "no real audio response");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let (_, text_us, audio_us) = chat.first_response().unwrap();
            let generating_at_cancel = chat.generating();
            service.clear_request();
            service.cancel_background().await;
            chat.interrupt(VoiceState::Listening).await?;
            engine.wait_idle(Duration::from_secs(5)).await.map_err(|error| std::io::Error::other(error.to_string()))?;
            assert!(!chat.is_active());
            assert!(chat.take_reply().is_none());
            chat.set_voice(false);
            service.submit(request("Сколько дней в обычной неделе? Ответь кратко."));
            assert!(matches!(service.start_ready(Some(&engine), &mut chat, Some(64), false)?, Start::Started { .. }));
            let deadline = Instant::now() + Duration::from_secs(35);
            while chat.is_active() {
                chat.tick()?;
                assert!(Instant::now() < deadline, "replacement reply timed out");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let reply = chat.take_reply().expect("replacement reply").0;
            assert!(!reply.trim().is_empty());
            let profile = crate::test_profile::TestProfile::new();
            service.web().start(profile.path(), "Википедия Rust язык программирования")?;
            assert!(service.web().busy());
            service.cancel_background().await;
            assert!(!service.web().busy());
            assert!(service.web().poll(Some(&engine)).await?.is_empty());
            service.scenarios().start(crate::scenario_service::Run::new(String::new(), vec![crate::custom_commands::Step::Wait(Duration::from_secs(30))], None))?;
            assert!(service.scenarios().busy());
            assert!(service.scenarios().cancel().is_some());
            assert!(!service.scenarios().busy());
            crate::voice::emit(&serde_json::json!({"event":"execution_verified","first_text_us":text_us,"first_audio_us":audio_us,
                "generation_active_at_cancel":generating_at_cancel,"replacement_reply":reply,"late_reply_absent":true,
                "web_cancelled":true,"scenario_cancelled":true,"backend":"cpu"}))?;
            Ok(())
        })
    }
}

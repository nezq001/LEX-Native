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

// Eco's short reply budget can cut a requested list off mid-item.
fn reply_budget(text: &str, compact: u32) -> u32 {
    let key = crate::custom_commands::key(text);
    let mut words = key.split_whitespace();
    while let Some(word) = words.next() {
        if matches!(word, "подробно" | "подробнее" | "развернуто" | "пошагово")
        {
            return lex_llm::MAX_REPLY_TOKENS;
        }
        // Require output units after ambiguous cues like "в" and "хочу".
        if matches!(word, "в" | "хочу") {
            let mut tail = words.clone();
            let count = tail.next();
            let unit = tail.find(|w| !matches!(*w, "коротких" | "простых" | "кратких"));
            if matches!(
                unit,
                Some("предложениях" | "предложений" | "пунктах" | "пунктов" | "примеров")
            ) && needs_long_reply(count, false)
            {
                return lex_llm::MAX_REPLY_TOKENS;
            }
        }
        let list = matches!(word, "перечисли" | "списком");
        if !list
            && !matches!(
                word,
                "список"
                    | "назови"
                    | "опиши"
                    | "предложи"
                    | "придумай"
                    | "приведи"
                    | "напиши"
                    | "дай"
                    | "подбери"
                    | "составь"
                    | "топ"
            )
        {
            continue;
        }
        let count = words
            .clone()
            .find(|w| !matches!(*w, "мне" | "из" | "пожалуйста"));
        if needs_long_reply(count, list) {
            return lex_llm::MAX_REPLY_TOKENS;
        }
    }
    compact
}

fn needs_long_reply(count: Option<&str>, default: bool) -> bool {
    matches!(
        count,
        Some("четырех" | "пяти" | "шести" | "семи" | "восьми" | "девяти" | "десяти")
    ) || count
        .and_then(crate::system_intents::number)
        .map_or(default, |n| (4..=100).contains(&n))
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
            let budget = reply_budget(&request.text, max_tokens.expect("active profile"));
            chat.start(engine, &request.text, budget)?;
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
    fn longer_requests_get_room_without_changing_short_answers() {
        for compact in [96, 128, 160] {
            for text in [
                "Подробно опиши устройство компьютера",
                "Опиши десять вымышленных планет",
                "Перечисли столицы",
                "Предложи мне 5 идей",
                "Составь список из 10 вымышленных планет",
                "Напиши десять примеров",
                "Назови, пожалуйста, 7 идей",
                "Топ-10 книг",
                "А теперь развёрнуто.",
                "А теперь в семи предложениях.",
                "Объясни в четырёх коротких предложениях, что такое кэш.",
                "Как возникает эхо? Ответь в 6 коротких предложениях.",
                "А теперь дай список из восьми пунктов.",
                "Хочу 8 примеров использования кэша, пронумеруй их.",
            ] {
                assert_eq!(reply_budget(text, compact), 384, "{text}");
            }
            for text in [
                "Объясни кэш в трёх предложениях",
                "А теперь одним предложением",
                "Назови два города",
                "Перечисли два города",
                "Что такое список?",
                "Назови 2026 год по восточному календарю",
                "Что такое Windows 10?",
                "Что случилось в 2024 году?",
                "В семи часах сколько минут?",
                "Хочу 8 ГБ памяти, хватит?",
                "Выбери один из восьми вариантов",
                "Выбери один из восьми примеров",
                "Что значит пять предложений?",
                "Ответь в трёх коротких предложениях.",
                "Сколько будет пять плюс десять?",
                "Без подробностей. Только название.",
            ] {
                assert_eq!(reply_budget(text, compact), compact, "{text}");
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires local Qwen and CPU llama-server, no audio or windows"]
    async fn windows_eco_completes_numbered_list() -> AudioResult<()> {
        use crate::performance::Profile;
        use std::time::Duration;
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let engine = Engine::start_with(
            &assets.join("runtime/llama/llama-server.exe"),
            &assets.join("models/llm/Qwen3.5-4B-Q4_K_M.gguf"),
            lex_llm::Backend::Cpu,
            Profile::Eco.engine(),
        )
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut service = service();
        let mut chat = Chat::new(None);
        service.submit(request("Подробно опиши десять вымышленных планет"));
        assert!(matches!(
            service.start_ready(
                Some(&engine),
                &mut chat,
                Some(Profile::Eco.max_tokens()),
                false
            )?,
            Start::Started { .. }
        ));
        let deadline = Instant::now() + Duration::from_secs(120);
        while chat.is_active() {
            chat.tick()?;
            assert!(Instant::now() < deadline, "list generation timed out");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let text = chat.take_reply().unwrap().0;
        let items: Vec<u8> = text
            .lines()
            .filter_map(|line| {
                let (number, body) = line.trim_start_matches([' ', '*']).split_once(['.', ')'])?;
                if body.split_whitespace().count() < 2 {
                    return None;
                }
                number.parse().ok()
            })
            .collect();
        assert_eq!(items, (1..=10).collect::<Vec<_>>(), "{text}");
        assert!(text.trim_end().ends_with(['.', '!', '?']), "{text}");
        Ok(())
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

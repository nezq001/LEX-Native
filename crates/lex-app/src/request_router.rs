//! Routing policy only: no UI, model lifecycle, network or command execution.
use crate::{
    actions::LocalOutcome, custom_commands::Entry, perception, power, system_intents, web_search,
};
use std::io;

pub(crate) trait Lookup {
    fn custom(&self, text: &str) -> Option<Entry>;
    fn deadlock(&self, text: &str) -> Option<crate::steam::Action>;
}

impl Lookup for crate::actions::Actions {
    fn custom(&self, text: &str) -> Option<Entry> {
        self.custom.command(text).cloned()
    }
    fn deadlock(&self, text: &str) -> Option<crate::steam::Action> {
        self.steam_deadlock_request(text)
    }
}

pub(crate) enum Route {
    CancelPower,
    Section(crate::workspace_navigation::Section),
    UnknownSection,
    Custom(Entry),
    System(io::Result<system_intents::Action>),
    OpenFile(io::Result<crate::file_intents::Action>),
    OpenChain(io::Result<Vec<crate::file_intents::Action>>),
    Explorer(crate::explorer_control::Intent),
    Web(String),
    Screen(perception::Request),
    Cursor(io::Result<crate::cursor::Movement>),
    Deadlock(crate::steam::Action),
    LocalCandidate,
}

pub(crate) enum Resolution {
    Action(LocalOutcome),
    Empty,
    Ai,
}

impl Route {
    pub(crate) fn recover_spoken_hud(self, text: &str, in_selected_game: bool) -> Self {
        if in_selected_game
            && matches!(self, Self::LocalCandidate)
            && text.trim().trim_end_matches(['.', '!', '?']).to_lowercase() == "прочитай ход"
        {
            return Self::Screen(perception::Request::Hud);
        }
        self
    }
}

pub(crate) struct Service;

impl Service {
    pub(crate) fn route(
        &self,
        text: &str,
        commands: &impl Lookup,
        addressed_to_lex: bool,
    ) -> Route {
        if matches!(power::parse(text), Some(power::Action::Cancel)) {
            Route::CancelPower
        } else if let Some(entry) = commands.custom(text) {
            Route::Custom(entry)
        } else if let Some(intent) = crate::explorer_control::parse(text) {
            Route::Explorer(intent)
        } else if let Some(actions) = crate::file_intents::open_chain(text) {
            Route::OpenChain(actions)
        } else if let Some(action) = crate::file_intents::parse_open(text) {
            Route::OpenFile(action)
        } else if let Some(section) =
            crate::workspace_navigation::Section::request(text, addressed_to_lex)
        {
            section.map_or(Route::UnknownSection, Route::Section)
        } else if let Some(action) = system_intents::parse(text) {
            Route::System(action)
        } else if let Some(movement) = crate::cursor::parse(text) {
            Route::Cursor(movement)
        } else if let Some(query) = web_search::query(text) {
            Route::Web(query.into())
        } else if let Some(request) = perception::Request::parse(text) {
            Route::Screen(request)
        } else if let Some(action) = commands.deadlock(text) {
            Route::Deadlock(action)
        } else {
            Route::LocalCandidate
        }
    }

    // The existing local executor also recognizes its commands. Resolve its
    // result without a second parser, retry or treating an execution error as AI.
    pub(crate) fn resolve_local(&self, text: &str, result: Option<LocalOutcome>) -> Resolution {
        if let Some(outcome) = result {
            Resolution::Action(outcome)
        } else if text.is_empty() {
            Resolution::Empty
        } else {
            Resolution::Ai
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn observed_hud_misrecognition_recovers_only_in_selected_game_voice_context() {
        assert!(matches!(
            Route::LocalCandidate.recover_spoken_hud("Прочитай ход.", true),
            Route::Screen(perception::Request::Hud)
        ));
        for (text, in_selected_game) in
            [("Прочитай ход.", false), ("Прочитай следующий ход.", true)]
        {
            assert!(matches!(
                Route::LocalCandidate.recover_spoken_hud(text, in_selected_game),
                Route::LocalCandidate
            ));
        }
        assert!(matches!(
            Route::Web("прочитай ход".into()).recover_spoken_hud("Прочитай ход.", true),
            Route::Web(_)
        ));
    }

    #[derive(Default)]
    struct Catalog {
        custom: bool,
        deadlock: bool,
        visited: RefCell<Vec<&'static str>>,
    }
    impl Lookup for Catalog {
        fn custom(&self, _: &str) -> Option<Entry> {
            self.visited.borrow_mut().push("custom");
            self.custom.then(|| Entry {
                title: "Тест".into(),
                phrases: "тест".into(),
                kind: crate::custom_commands::Kind::Command,
                content: "note: тест".into(),
            })
        }
        fn deadlock(&self, _: &str) -> Option<crate::steam::Action> {
            self.visited.borrow_mut().push("deadlock");
            self.deadlock.then_some(crate::steam::Action::Launch)
        }
    }

    #[test]
    fn cancellation_precedes_custom_and_custom_precedes_other_routes() {
        let router = Service;
        let catalog = Catalog {
            custom: true,
            deadlock: true,
            ..Catalog::default()
        };
        assert!(matches!(
            router.route("отмени выключение", &catalog, false),
            Route::CancelPower
        ));
        assert!(catalog.visited.borrow().is_empty());
        for phrase in [
            "какая громкость",
            "найди в интернете Rust",
            "прочитай экран",
            "открой Deadlock",
        ] {
            assert!(matches!(
                router.route(phrase, &catalog, false),
                Route::Custom(_)
            ));
        }
        assert_eq!(*catalog.visited.borrow(), vec!["custom"; 4]);
    }

    #[test]
    fn explicit_lex_navigation_uses_the_local_route_without_capturing_other_requests() {
        use crate::workspace_navigation::Section;
        let router = Service;
        let catalog = Catalog::default();
        let phrases = [
            ("Перейди на главную в Lex", Section::Home),
            ("Открой раздел Диктовка", Section::Dictation),
            ("Покажи раздел Разговор", Section::Conversation),
            ("Открой историю бесед в Лексе.", Section::History),
            ("Открой раздел Новости", Section::News),
            ("Покажи справку в Lex", Section::Help),
            ("Открой раздел Дела и документы", Section::Organizer),
            ("Открой раздел Gaming Copilot", Section::Gaming),
            ("Открой раздел Developer Hub", Section::Developer),
            ("Открой настройки в Lex", Section::Settings),
            ("Открой настройку Лекса", Section::Settings),
            ("Открой раздел «Веб-источники»", Section::Web),
            ("Открой раздел Команды и сценарии", Section::Commands),
            ("Открой раздел Буфер обмена", Section::Clipboard),
            ("Покажи библиотеку документов в Lex", Section::Documents),
        ];
        for (text, expected) in phrases {
            assert!(
                matches!(router.route(text, &catalog, false), Route::Section(section) if section == expected),
                "{text}"
            );
        }
        assert!(matches!(
            router.route("открой настройки", &catalog, false),
            Route::LocalCandidate
        ));
        assert!(matches!(
            router.route("Открой настройки", &catalog, true),
            Route::Section(Section::Settings)
        ));
        assert!(matches!(
            router.route("Открой настройки Windows", &catalog, true),
            Route::LocalCandidate
        ));
        assert!(matches!(
            router.route("Скажи, где настройки", &catalog, true),
            Route::LocalCandidate
        ));
        for text in [
            "открой Chrome",
            "почему в Lex есть история",
            "покажи график в Lex",
        ] {
            assert!(
                matches!(router.route(text, &catalog, false), Route::LocalCandidate),
                "{text}"
            );
        }
        assert!(matches!(
            router.route("открой раздел архивчик", &catalog, false),
            Route::UnknownSection
        ));
        let custom = Catalog {
            custom: true,
            ..Catalog::default()
        };
        assert!(matches!(
            router.route("открой раздел История", &custom, false),
            Route::Custom(_)
        ));
    }

    #[test]
    fn system_errors_and_empty_search_do_not_fall_back_to_ai() {
        let router = Service;
        let catalog = Catalog::default();
        assert!(matches!(
            router.route("какая громкость", &catalog, false),
            Route::System(Ok(_))
        ));
        assert!(matches!(
            router.route("яркость 101", &catalog, false),
            Route::System(Err(_))
        ));
        assert!(
            matches!(router.route("найди в интернете", &catalog, false), Route::Web(query) if query.is_empty())
        );
        assert_eq!(*catalog.visited.borrow(), ["custom", "custom", "custom"]);
    }

    #[test]
    fn web_then_screen_then_deadlock_keep_original_priority() {
        let router = Service;
        let catalog = Catalog {
            deadlock: true,
            ..Catalog::default()
        };
        assert!(
            matches!(router.route("Найди в интернете: прочитай экран", &catalog, false), Route::Web(query) if query == "прочитай экран")
        );
        assert!(matches!(
            router.route("прочитай экран", &catalog, false),
            Route::Screen(perception::Request::Ocr)
        ));
        assert!(matches!(
            router.route("открой Deadlock", &catalog, false),
            Route::Deadlock(_)
        ));
        assert_eq!(
            *catalog.visited.borrow(),
            ["custom", "custom", "custom", "deadlock"]
        );
    }

    #[test]
    fn local_failure_is_final_and_unknown_or_empty_keeps_original_fallback() {
        let router = Service;
        let catalog = Catalog::default();
        assert!(matches!(
            router.route("Давай поговорим о космосе", &catalog, false),
            Route::LocalCandidate
        ));
        assert!(matches!(
            router.resolve_local("Давай поговорим о космосе", None),
            Resolution::Ai
        ));
        assert!(matches!(router.resolve_local("", None), Resolution::Empty));
        assert!(matches!(router.resolve_local(" ", None), Resolution::Ai));
        assert!(matches!(
            router.resolve_local(
                "открой неизвестное",
                Some(LocalOutcome {
                    answer: "Не найдено".into(),
                    executed: None
                }),
            ),
            Resolution::Action(LocalOutcome { executed: None, .. })
        ));
    }

    #[test]
    #[ignore = "requires native Windows APIs and isolated installed Qwen assets"]
    fn windows_request_router_local_command_and_real_qwen() -> lex_audio::AudioResult<()> {
        let profile = crate::test_profile::TestProfile::new();
        let mut actions = crate::actions::Actions::open(profile.path())
            .map_err(|e| io::Error::other(e.to_string()))?;
        let router = Service;
        let text = "список окон";
        assert!(matches!(
            router.route(text, &actions, false),
            Route::LocalCandidate
        ));
        let result = actions.run_outcome(text, None);
        let Resolution::Action(LocalOutcome {
            answer,
            executed: Some(crate::actions::ExecutedAction::QuickRead("список окон")),
        }) = router.resolve_local(text, result)
        else {
            return Err(io::Error::other("native local command routing failed").into());
        };
        assert!(!answer.is_empty());
        assert!(matches!(
            router.route("какая громкость", &actions, false),
            Route::System(Ok(_))
        ));
        let prompt = "Ответь одним предложением: зачем человеку сон?";
        assert!(matches!(
            router.route(prompt, &actions, false),
            Route::LocalCandidate
        ));
        let result = actions.run_outcome(prompt, None);
        assert!(matches!(
            router.resolve_local(prompt, result),
            Resolution::Ai
        ));
        // Only the caller starts the model, after routing to AI.
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let model = std::fs::read_dir(assets.join("models/llm"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "gguf")
            })
            .ok_or_else(|| io::Error::other("Qwen fixture missing"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let engine = lex_llm::Engine::start(&assets.join("runtime/llama/llama-server.exe"), &model, lex_llm::Backend::Cpu)
                .await.map_err(|e| io::Error::other(e.to_string()))?;
            let mut generation = engine.generate(prompt, &[], 96).map_err(|e| io::Error::other(e.to_string()))?;
            let mut output = String::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
            loop {
                match generation.try_next() {
                    Ok(lex_llm::Event::Text(text)) => output.push_str(&text),
                    Ok(lex_llm::Event::Done { .. }) => break,
                    Ok(lex_llm::Event::Failed(error)) => return Err(io::Error::other(error).into()),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Err(io::Error::other("Qwen disconnected").into()),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                        assert!(std::time::Instant::now() < deadline, "Qwen timed out");
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                }
            }
            assert!(!output.trim().is_empty());
            crate::voice::emit(&serde_json::json!({"event":"routing_verified","local_answer":answer,"qwen_answer":output,"backend":"cpu"}))?;
            Ok(())
        })
    }

    #[test]
    #[ignore = "requires an explicit public web query and Windows internet access"]
    fn windows_request_router_live_web_sources() -> lex_audio::AudioResult<()> {
        let router = Service;
        let catalog = Catalog::default();
        let Route::Web(query) = router.route(
            "найди в интернете Википедия Rust (язык программирования)",
            &catalog,
            false,
        ) else {
            return Err(io::Error::other("web route lost").into());
        };
        let profile = crate::test_profile::TestProfile::new();
        let search = crate::web_search::search(profile.path(), &query)?;
        assert!(!search.sources.is_empty());
        assert!(search
            .sources
            .iter()
            .all(|source| source.url.starts_with("https://") || source.url.starts_with("http://")));
        crate::voice::emit(
            &serde_json::json!({"event":"web_route_verified","provider":search.provider,"sources":search.sources.len()}),
        )
    }
}

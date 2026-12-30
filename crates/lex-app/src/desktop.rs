#[path = "app_lifecycle.rs"]
mod app_lifecycle;
use app_lifecycle::Options;

use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

use lex_audio::{speech::Event, AudioResult};
use lex_capsule::{CapsuleAction, VoiceState};
use serde_json::json;
use tokio::task::JoinHandle;

use crate::{
    actions::{Actions, ExecutedAction, Target},
    clipboard,
    commands_page::Action as CustomAction,
    custom_commands::{Entry, Step},
    diagnostics::Service as Trace,
    dialogue::Chat,
    input_settings, perception,
    performance::{ModelDecision, ModelResidency, Policy, Profile},
    request_execution::Request,
    scenario_service::Run,
    selection::{Edit, Selection},
    system_control, system_intents,
    tray::{self, Command, Status, Tray},
    voice_input::{
        normalize_voice_text, steam_wake_candidate, strip_wake_word, InputSource,
        Output as AcousticOutput, RecognitionRequest, Replay, VoiceMode,
    },
    wake::{append, WakeEvent},
    web_search, workspace,
};

const TICK: Duration = Duration::from_millis(5);
const FOLLOWUP: Duration = Duration::from_secs(7);
const AUTO_INPUT_TAIL: Duration = Duration::from_millis(1580);
const HOLD_LIMIT: Duration = Duration::from_secs(30);

pub use tray::show_error;

#[derive(Default)]
struct InputTargets {
    dictation: Option<Target>,
    screen: Option<perception::Target>,
    window: Option<system_control::Window>,
    expected_directory: Option<std::path::PathBuf>,
}

impl InputTargets {
    fn capture() -> Self {
        Self {
            dictation: Target::capture(),
            screen: perception::Target::foreground(),
            window: system_control::Window::foreground(),
            expected_directory: None,
        }
    }
}

struct Models {
    local: crate::local_models::Service,
    residency: ModelResidency,
    execution: crate::request_execution::Service,
    actions: Actions,
    router: crate::request_router::Service,
    recent_command: Option<String>,
    stop_requested: bool,
    power: crate::power_service::Service,
    clipboard: clipboard::Service,
    clipboard_presenter: crate::clipboard_page::Presenter,
    command_library: crate::command_library::Service,
    clipboard_panel_job: Option<JoinHandle<()>>,
    clipboard_poll: Option<JoinHandle<()>>,
    clipboard_sample: Instant,
    user: crate::user_profile::Service,
    workspace: workspace::Workspace,
    sections: workspace::View,
    navigation: crate::tray::Navigation,
    navigation_pending: usize,
    follow_folder: Option<std::path::PathBuf>,
    documents: crate::document_session::Session,
    game: crate::game_context::Service,
    feedback: input_settings::Feedback,
}

impl Models {
    fn new(
        options: Options,
        mut user: crate::user_profile::Service,
        view: workspace::View,
        feedback: input_settings::Feedback,
        navigation: crate::tray::Navigation,
        packs: &crate::model_packs::Store,
    ) -> AudioResult<Self> {
        let mut actions = Actions::open(user.root())?;
        actions.start_discovery();
        view.palette_apps(actions.registered_apps());
        let clipboard = clipboard::Service::open(user.root());
        let mut clipboard_presenter = crate::clipboard_page::Presenter::new(view.4.clone());
        clipboard_presenter.sync(&clipboard);
        let command_library = crate::command_library::Service::new(&actions, view.3.clone());
        let documents = crate::document_session::Session::new(user.root(), view.2.clone());
        use crate::model_packs::Pack;
        let speech = packs.active_root(Pack::Speech);
        let vision = packs.active_root(Pack::Vision);
        let local = crate::local_models::Service::with_speech(
            crate::local_models::Config {
                assets: packs
                    .active_root(Pack::Intelligence)
                    .unwrap_or_else(|| options.assets.clone()),
                runtime: options.runtime.clone(),
                backend: options.backend,
            },
            &options.assets,
            speech.as_deref(),
        );
        let screen = crate::screen_service::Service::new(perception::Resources {
            assets: vision.clone().unwrap_or_else(|| options.assets.clone()),
            runtime: vision.map_or_else(|| options.runtime.clone(), |root| root.join("runtime")),
            backend: options.backend,
        });
        let workspace =
            workspace::Workspace::open(user.root().join("conversations.json"), view.clone());
        if let Err(error) = user.load_input() {
            feedback.set(format!("Проверьте настройки ввода: {error}"));
        }
        let power = crate::power_service::Service::new(options.replay.is_some());
        Ok(Self {
            local,
            residency: ModelResidency::new(options.replay.is_some()),
            execution: crate::request_execution::Service::new(screen),
            actions,
            router: crate::request_router::Service,
            recent_command: None,
            stop_requested: false,
            power,
            clipboard,
            clipboard_presenter,
            command_library,
            clipboard_panel_job: None,
            clipboard_poll: None,
            clipboard_sample: Instant::now(),
            user,
            workspace,
            sections: view,
            navigation,
            navigation_pending: 0,
            follow_folder: None,
            documents,
            game: crate::game_context::Service::default(),
            feedback,
        })
    }

    async fn update(
        &mut self,
        profile: Profile,
        voice_busy: bool,
        chat: &mut Chat<'_>,
        tray: &Tray,
        trace: &mut Trace,
    ) -> AudioResult<()> {
        if let Some(result) = self.actions.poll_discovery().await {
            match result {
                Ok((count, partial)) => {
                    self.sections.palette_apps(self.actions.registered_apps());
                    trace.event(
                        json!({"event":"apps_discovered","count":count,"partial":partial}),
                    )?;
                }
                Err(error) => {
                    trace
                        .event(json!({"event":"apps_discovery_error","error":error.to_string()}))?;
                }
            }
        }
        self.clipboard_presenter.sync(&self.clipboard);
        self.documents
            .update(self.local.engine(), self.local.failure().is_some())
            .await;
        self.advance_custom(chat, trace, tray).await?;
        if self
            .clipboard_panel_job
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            self.clipboard_panel_job = None;
        }
        if self
            .clipboard_poll
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            self.clipboard_poll = None;
        }
        if Instant::now() >= self.clipboard_sample && self.clipboard_poll.is_none() {
            self.clipboard_sample = Instant::now() + Duration::from_millis(220);
            if self.clipboard.automatic() {
                let clipboard = self.clipboard.clone();
                self.clipboard_poll = Some(tokio::task::spawn_blocking(move || clipboard.poll()));
            }
        }
        let game_busy = self.execution.screen().busy()
            || self.execution.web().busy()
            || self.execution.has_pending()
            || chat.is_active()
            || self.execution.scenarios().busy();
        for event in self.game.poll(Instant::now(), game_busy) {
            use crate::game_context::Event;
            match event {
                Event::Selected { build_id } => {
                    let build = build_id.map_or_else(|| "сборка неизвестна".to_owned(), |id| format!("сборка Steam {id}"));
                    trace.event(json!({"event":"game_window_selected","game":"deadlock","build_id":build_id}))?;
                    self.sections.gaming_session(self.game.selected_pid());
                    self.sections.gaming(format!("Окно Deadlock выбрано · {build}. В игре скажите «Лекс, игровая подсказка» или «Лекс, прочитай HUD»."));
                }
                Event::Busy => self.sections.gaming("Дождитесь окончания текущего запроса и повторите."),
                Event::NotActive => self.sections.gaming("Deadlock не был активным. Нажмите кнопку и переключитесь в игру за три секунды."),
                Event::Request { target, question } => self.start_screen(chat, trace, target, perception::Request::Game(question))?,
            }
        }
        if let Some(completion) = self.execution.screen().poll(&mut self.local).await? {
            let reply = match completion.result {
                Ok(answer) => {
                    trace.event(json!({"event":"screen_result","route":answer.route,"backend":answer.backend,"elapsed_ms":answer.elapsed_ms}))?;
                    answer.reply
                }
                Err(error) => {
                    let message: String = error.to_string().chars().take(240).collect();
                    trace.event(json!({"event":"screen_error","error":message}))?;
                    format!("Анализ экрана: {message}")
                }
            };
            if completion.kind.gaming {
                self.sections.gaming(reply.clone());
                if let Some(target) = completion.gaming_target {
                    tray.gaming_card(target, reply.clone());
                }
            }
            chat.reply(reply)?;
        }
        if let Some((profile, pid)) = self.local.poll_idle_release().await {
            trace.event(json!({"event":"model_idle_released","profile":profile,"pid":pid}))?;
        }
        let screen_busy = self.execution.screen().busy();
        if screen_busy || self.execution.web().busy() {
            self.residency.reset_idle();
        }
        if screen_busy {
            return Ok(());
        }
        if let Some(event) = self.local.poll().await {
            use crate::local_models::Event;
            match event {
                Event::Ready { profile, first } => {
                    let runtime = self.local.engine().expect("loaded model").ready();
                    if first {
                        trace.event(json!({"event":"ready","runtime":runtime}))?;
                    }
                    tray.profile(Some(profile));
                    trace.event(
                        json!({"event":"model_ready","profile":profile,"runtime":runtime}),
                    )?;
                }
                Event::Retrying {
                    failed,
                    profile,
                    error,
                } => {
                    trace.event(json!({"event":"model_error","profile":failed,"error":error}))?;
                    Self::model_switch(profile, tray, trace)?;
                    return Ok(());
                }
                Event::Failed { profile, error } => {
                    trace.event(json!({"event":"model_error","profile":profile,"error":error}))?;
                    self.report_model_unavailable(tray);
                }
            }
        }
        if self.local.failure().is_some() && !chat.is_active() {
            let rejected = self.execution.reject_pending();
            let web = self.execution.web().busy();
            if web {
                self.execution.web().cancel().await;
            }
            if rejected || web {
                if !self.workspace.busy() {
                    chat.set_voice(self.user.general().tts_enabled);
                }
                chat.reply_outcome(
                    "Локальный ИИ недоступен: запрос не выполнен. Команды Windows работают. Для повторной загрузки Qwen выберите режим производительности в трее, затем повторите запрос.".into(),
                    VoiceState::Error,
                )?;
                trace.event(json!({"event":"model_request_rejected","web":web}))?;
            }
        }
        if self.execution.web().busy() && self.local.engine().is_some() {
            self.update_web(chat, tray, trace).await?;
            return Ok(());
        }
        let requested = self.execution.has_pending()
            || self.execution.web().busy()
            || self.documents.needs_model();
        let resident = self.local.engine().and(self.local.profile());
        let busy = voice_busy || chat.is_active() || self.documents.busy();
        match self
            .residency
            .decide(Instant::now(), profile, resident, busy, requested)
        {
            ModelDecision::Load => {
                let may_switch =
                    (!self.documents.busy() || self.documents.needs_model()) && !chat.is_active();
                if self.local.ensure(profile, may_switch, requested) {
                    self.residency.loading_started();
                    Self::model_switch(self.local.profile().unwrap_or(profile), tray, trace)?;
                }
            }
            ModelDecision::Release => {
                if let Some((profile, pid)) = self.local.release_idle() {
                    tray.profile(None);
                    trace
                        .event(json!({"event":"model_idle_release","profile":profile,"pid":pid}))?;
                }
            }
            ModelDecision::Keep => {}
        }
        match self.execution.start_ready(
            self.local.engine(),
            chat,
            self.local.profile().map(|profile| profile.max_tokens()),
            self.user.general().tts_enabled,
        )? {
            crate::request_execution::Start::Waiting => {}
            crate::request_execution::Start::EditFailed(error) => {
                chat.set_visual_state(VoiceState::Idle)?;
                chat.show_outcome(VoiceState::Error, &error);
                return Ok(());
            }
            crate::request_execution::Start::Started {
                wait_ms,
                input_tail_ms,
            } => {
                trace.request_started(wait_ms, input_tail_ms);
                trace
                    .event(json!({"event":"generation_started","profile":self.local.profile()}))?;
            }
        }
        Ok(())
    }

    fn edit_selection(
        &mut self,
        chat: &mut Chat<'_>,
        instruction: String,
        selection: Selection,
    ) -> AudioResult<()> {
        let instruction: String = instruction.chars().take(600).collect();
        self.execution.submit(Request {
            selection: Some(selection),
            writing_target: None,
            text: instruction,
            since: Instant::now(),
            input_tail_ms: 0,
        });
        chat.set_visual_state(VoiceState::Thinking)
    }

    fn model_switch(profile: Profile, tray: &Tray, trace: &mut Trace) -> io::Result<()> {
        trace.event(json!({"event":"model_switch","profile":profile}))?;
        tray.profile(None);
        Ok(())
    }

    fn report_model_unavailable(&self, tray: &Tray) {
        tray.profile(None);
        self.feedback.set("Локальный ИИ недоступен. Команды Windows продолжают работать. Для повторной загрузки выберите режим производительности в трее.");
        tray.notify("LEX · Локальный ИИ", "Qwen недоступна. Команды Windows работают. Для повторной загрузки выберите режим производительности в трее.");
    }

    fn submit(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        source: InputSource,
        text: String,
        input_tail_ms: u64,
        targets: InputTargets,
    ) -> AudioResult<()> {
        self.recent_command = None;
        if !text.is_empty() && source == InputSource::Wake {
            crate::cues::Cue::Accepted.play();
        }
        use crate::request_router::{Resolution, Route};
        let explorer_context = self.explorer_context(targets.window);
        if crate::explorer_control::is_stop(&text, explorer_context) {
            let explorer = self.execution.scenarios().awaiting_explorer()
                || crate::explorer_control::explicit_cancel(&text);
            let other_work = chat.is_active()
                || self.execution.has_pending()
                || self.execution.screen().busy()
                || self.execution.web().busy()
                || self.execution.scenarios().busy()
                || self.execution.cursor.active()
                || self.power.busy();
            if explorer || (explorer_context && !other_work) {
                self.cancel_explorer(chat, trace)?;
            } else {
                self.stop_requested = true;
            }
            return Ok(());
        }
        if self.execution.scenarios().running_explorer() {
            return chat.set_visual_state(VoiceState::Executing);
        }
        if source == InputSource::VoiceSession && crate::explorer_control::is_contextual_back(&text)
        {
            let run = self.execution.scenarios().take_explorer_return();
            trace.event(json!({"event":"explorer_return_requested","confirmed":run.is_some()}))?;
            if let Some(run) = run {
                return self.run_custom(chat, trace, run);
            }
            chat.set_visual_state(VoiceState::Idle)?;
            chat.show_outcome(VoiceState::Error, "Нет подтверждённой папки для возврата.");
            return Ok(());
        }
        if source == InputSource::VoiceSession && crate::document_window::is_reference(&text) {
            if let Some(run) = self.execution.scenarios().take_document(Instant::now()) {
                return self.run_custom(chat, trace, run);
            }
        }
        use crate::scenario_service::ContextCommand;
        let text = match ContextCommand::parse(&text) {
            Some(ContextCommand::Clear) => {
                self.follow_folder = None;
                self.actions.clear_command_context();
                self.execution.scenarios().clear_command_context();
                chat.set_visual_state(VoiceState::Idle)?;
                chat.command_notice(VoiceState::Idle, "Контекст команд очищен.")?;
                trace.event(json!({"event":"command_context_cleared"}))?;
                return Ok(());
            }
            Some(ContextCommand::RepeatRead) => {
                let recent = self
                    .execution
                    .scenarios()
                    .take_recent_read(Instant::now())
                    .filter(|phrase| self.actions.custom.command(phrase).is_none());
                trace.event(json!({"event":"repeat_read","available":recent.is_some()}))?;
                let Some(phrase) = recent else {
                    chat.set_visual_state(VoiceState::Idle)?;
                    chat.command_notice(VoiceState::Error, "Нет недавней команды, которую можно безопасно повторить. Назовите действие.")?;
                    return Ok(());
                };
                phrase.to_owned()
            }
            None => {
                if !text.is_empty() {
                    self.execution.scenarios().forget_read();
                }
                text
            }
        };
        let route = if source == InputSource::ExplorerFollowup {
            let Some(action) = crate::file_intents::parse_open(&text) else {
                return chat.set_visual_state(VoiceState::Idle);
            };
            Route::OpenFile(action)
        } else {
            self.router
                .route(&text, &self.actions, source.addresses_lex())
        };
        let route = match route {
            Route::LocalCandidate
                if source == InputSource::VoiceSession
                    && targets.expected_directory.is_some()
                    && self.actions.website_request(&text).is_none() =>
            {
                crate::file_intents::current_file_name(&text)
                    .filter(|name| !self.actions.has_app(name))
                    .map_or(Route::LocalCandidate, |name| {
                        use crate::file_intents::{Action, Kind, Location, Target};
                        Route::OpenFile(Ok(Action::Open(
                            Kind::File,
                            Target {
                                name,
                                location: Location::Workspace,
                            },
                        )))
                    })
            }
            route => route,
        };
        let selected_game_voice = source.addresses_lex()
            && targets
                .screen
                .is_some_and(|target| self.game.is_selected_foreground(target));
        let route = route.recover_spoken_hud(&text, selected_game_voice);
        if selected_game_voice && !text.is_empty() {
            let route_label = match &route {
                Route::Screen(perception::Request::Hud) => "hud",
                Route::Screen(perception::Request::Game(_)) => "vision",
                Route::Screen(_) => "screen",
                Route::LocalCandidate => "local_candidate",
                _ => "other",
            };
            trace.hud_voice_probe(source.label(), &text, route_label)?;
        }
        match route {
            Route::CancelPower => {
                let result = self.cancel_power(trace)?;
                chat.reply(result)?;
            }
            Route::Custom(entry) => {
                self.start_custom(chat, trace, &entry, targets.window, targets.dictation)?;
                self.recent_command = entry.phrases().next();
            }
            Route::Section(section) => {
                self.actions.clear_command_context();
                chat.set_visual_state(VoiceState::Idle)?;
                if self.navigation.open(section) {
                    self.navigation_pending += 1;
                } else {
                    chat.command_notice(VoiceState::Error, "Окно Lex недоступно.")?;
                }
            }
            Route::UnknownSection => {
                chat.reply(
                    "Не распознал раздел Lex. Например, скажите «Лекс, открой раздел История»."
                        .into(),
                )?;
            }
            Route::Explorer(intent) => match intent {
                crate::explorer_control::Intent::Action(action) => {
                    self.actions.clear_command_context();
                    if self.execution.scenarios().busy() {
                        chat.show_outcome(
                            VoiceState::Error,
                            "Дождитесь завершения текущей команды.",
                        );
                    } else {
                        let run = Run::new(
                            String::new(),
                            vec![Step::System(system_intents::Action::Explorer(action))],
                            targets.window,
                        );
                        self.run_custom(chat, trace, run)?;
                    }
                }
                crate::explorer_control::Intent::Cancel => self.cancel_explorer(chat, trace)?,
            },
            Route::OpenChain(actions) => match actions {
                Ok(actions) => {
                    self.actions.clear_command_context();
                    let steps = actions
                        .into_iter()
                        .map(|action| Step::System(system_intents::Action::File(action)))
                        .collect();
                    let mut run = Run::new("Открытие файлов и папок".into(), steps, targets.window);
                    run.quiet = true;
                    run.interactive_file = true;
                    self.run_custom(chat, trace, run)?;
                }
                Err(error) => {
                    chat.set_visual_state(VoiceState::Idle)?;
                    chat.command_notice(VoiceState::Error, &error.to_string())?;
                }
            },
            Route::OpenFile(action) => match action {
                Ok(action) => {
                    self.execution.scenarios().clear_document();
                    self.actions.clear_command_context();
                    let mut run = Run::new(
                        String::new(),
                        vec![Step::System(system_intents::Action::File(action))],
                        targets.window,
                    );
                    run.quiet = true;
                    run.interactive_file = matches!(
                        source,
                        InputSource::Wake
                            | InputSource::RightAlt
                            | InputSource::Capsule
                            | InputSource::ExplorerFollowup
                            | InputSource::VoiceSession
                    );
                    run.expected_directory = targets.expected_directory;
                    self.run_custom(chat, trace, run)?;
                    self.recent_command = Some(text);
                }
                Err(error) => {
                    chat.set_visual_state(VoiceState::Idle)?;
                    chat.command_notice(VoiceState::Error, &format!("Не получилось. {error}"))?
                }
            },
            Route::System(action) => match action {
                Ok(action) => {
                    let remember = matches!(
                        &action,
                        system_intents::Action::Volume(_)
                            | system_intents::Action::Brightness(_)
                            | system_intents::Action::Mute(_)
                            | system_intents::Action::Window(_, _)
                    );
                    let mut run =
                        Run::new(String::new(), vec![Step::System(action)], targets.window);
                    run.target = targets.dictation;
                    run.repeat_read = crate::voice_input::quick_wake_query(&text);
                    self.run_custom(chat, trace, run)?;
                    if remember {
                        self.recent_command = Some(text);
                    }
                }
                Err(error) => {
                    chat.reply_outcome(format!("Не получилось. {error}"), VoiceState::Error)?
                }
            },
            Route::Web(query) => {
                if query.is_empty() {
                    chat.reply("Скажите, что найти в интернете.".into())?;
                } else {
                    self.start_web(chat, trace, &query)?;
                }
            }
            Route::Cursor(movement) => {
                chat.set_visual_state(VoiceState::Idle)?;
                match movement
                    .and_then(|movement| self.execution.cursor.start(movement, Instant::now()))
                {
                    Ok(()) => trace.event(json!({"event":"cursor_started"}))?,
                    Err(error) => chat.command_notice(VoiceState::Error, &error.to_string())?,
                }
            }
            Route::Screen(request) => {
                let Some(target) = targets.screen else {
                    chat.reply(
                        "Активное окно недоступно. Вернитесь в нужное окно и повторите запрос."
                            .into(),
                    )?;
                    return Ok(());
                };
                let target = if matches!(
                    request,
                    perception::Request::Hud | perception::Request::Game(_)
                ) {
                    self.game.resolve(target)
                } else {
                    target
                };
                self.start_screen(chat, trace, target, request)?;
            }
            Route::Deadlock(action) => {
                self.run_custom(
                    chat,
                    trace,
                    Run::new(String::new(), vec![Step::Deadlock(action)], None),
                )?;
                self.recent_command = Some(text);
            }
            Route::LocalCandidate => {
                let input = if matches!(
                    source,
                    InputSource::Wake
                        | InputSource::RightAlt
                        | InputSource::Capsule
                        | InputSource::VoiceSession
                ) {
                    dictation_text(&text, VoiceMode::Command)
                } else {
                    std::borrow::Cow::Borrowed(text.as_str())
                };
                let result = self.actions.run_outcome(&input, targets.dictation);
                match self.router.resolve_local(&text, result) {
                    Resolution::Action(result) => {
                        if let Some(ExecutedAction::QuickRead(phrase)) = result.executed {
                            self.execution
                                .scenarios()
                                .remember_read(phrase, Instant::now());
                        }
                        if matches!(
                            result.executed,
                            Some(ExecutedAction::QuickRead(_) | ExecutedAction::OpenApplication)
                        ) {
                            self.recent_command = Some(text);
                        }
                        self.sections
                            .organizer(self.actions.organizer_items(), None);
                        trace.event(json!({"event":"local_action","source":source.label()}))?;
                        chat.reply_outcome(
                            result.answer,
                            if result.executed.is_some() {
                                VoiceState::Success
                            } else {
                                VoiceState::Error
                            },
                        )?;
                    }
                    Resolution::Empty => chat.set_visual_state(VoiceState::Idle)?,
                    Resolution::Ai => {
                        self.submit_question(chat, trace, source, text, input_tail_ms)?
                    }
                }
            }
        }
        Ok(())
    }

    fn submit_question(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        source: InputSource,
        text: String,
        input_tail_ms: u64,
    ) -> AudioResult<()> {
        if let Some(answer) = self.actions.app_explanation(&text, chat.has_context()) {
            return chat.reply_to_question(text, answer);
        }
        self.execution.submit(Request {
            selection: None,
            writing_target: None,
            text,
            since: Instant::now(),
            input_tail_ms,
        });
        chat.set_visual_state(VoiceState::Thinking)?;
        trace.event(json!({"event":"request_submitted","source":source.label(),"input_tail_ms":input_tail_ms}))?;
        Ok(())
    }

    fn start_custom(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        entry: &Entry,
        active: Option<system_control::Window>,
        target: Option<Target>,
    ) -> AudioResult<()> {
        match Run::from_entry(entry, active, target) {
            Ok(run) => self.run_custom(chat, trace, run)?,
            Err(error) => {
                chat.reply_outcome(format!("Не получилось: {error}"), VoiceState::Error)?
            }
        }
        Ok(())
    }

    fn run_custom(&mut self, chat: &mut Chat<'_>, trace: &mut Trace, run: Run) -> AudioResult<()> {
        let report = self.execution.scenarios().start(run)?;
        self.sections
            .3
            .scenario_status(report, true, self.execution.scenarios().steps());
        chat.set_visual_state(VoiceState::Executing)?;
        trace.event(json!({"event":"custom_run_started"}))?;
        Ok(())
    }

    async fn advance_custom(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        tray: &Tray,
    ) -> AudioResult<()> {
        use crate::scenario_service::{Context, Event};
        let step_cursor = self.execution.scenarios().step_cursor();
        let events = self
            .execution
            .scenarios()
            .advance(
                &mut Context {
                    actions: &mut self.actions,
                    clipboard: &self.clipboard,
                    power: &mut self.power,
                    profile: self.user.root(),
                    clipboard_owner: tray.clipboard_owner(),
                },
                Instant::now(),
            )
            .await;
        if step_cursor != self.execution.scenarios().step_cursor() {
            self.sections.3.steps(self.execution.scenarios().steps());
        }
        for event in events {
            match event {
                Event::Progress(report) => self.sections.3.status(report, true),
                Event::SystemControl(result) => trace
                    .event(json!({"event":"system_control","ok":result.is_ok(),"result":result}))?,
                Event::PowerRequested(text) => {
                    trace.event(json!({"event":"power_request","result":text}))?
                }
                Event::PowerCancelled => trace.event(json!({"event":"power_cancelled"}))?,
                Event::OrganizerChanged => self
                    .sections
                    .organizer(self.actions.organizer_items(), None),
                Event::Finished {
                    report,
                    success,
                    show_clipboard,
                    quiet,
                    clarification,
                    follow_folder,
                    repeat_read,
                } => {
                    if let Some(phrase) = repeat_read {
                        self.execution
                            .scenarios()
                            .remember_read(phrase, Instant::now());
                    }
                    if show_clipboard {
                        tray.clipboard();
                    }
                    let outcome = if clarification {
                        VoiceState::Idle
                    } else if success {
                        VoiceState::Success
                    } else {
                        VoiceState::Error
                    };
                    self.sections.3.scenario_status(
                        report.clone(),
                        false,
                        self.execution.scenarios().steps(),
                    );
                    trace.event(
                        json!({"event":"custom_run_finished","outcome":outcome.name(),"clarification":clarification}),
                    )?;
                    if quiet {
                        chat.set_visual_state(VoiceState::Idle)?;
                        chat.command_notice(outcome, &report)?;
                        if clarification {
                            tray.show_answer(report, false);
                        }
                        self.follow_folder = follow_folder;
                    } else {
                        chat.reply_outcome(report, outcome)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn cancel_power(&mut self, trace: &mut Trace) -> io::Result<String> {
        let result = self.power.cancel();
        if result.cancelled {
            trace.event(json!({"event":"power_cancelled"}))?;
        }
        Ok(result.text)
    }

    async fn update_power(
        &mut self,
        chat: &Chat<'_>,
        tray: &Tray,
        trace: &mut Trace,
        input_busy: bool,
    ) -> AudioResult<()> {
        use crate::power_service::Event;
        let busy = input_busy
            || chat.is_active()
            || self.execution.scenarios().busy()
            || self.workspace.busy()
            || self.execution.has_pending()
            || self.execution.web().busy()
            || self.execution.screen().busy();
        let events = self
            .power
            .poll(Instant::now(), busy, |kind, replay| {
                trace.event(json!({"event":"power_dispatch","action":kind.label(),"replay":replay}))
            })
            .await?;
        for event in events {
            match event {
                Event::WindowsResult { result, replay } => {
                    trace.event(
                        json!({"event":"power_windows_result","ok":result.is_ok(),"replay":replay}),
                    )?;
                    if let Err(error) = result {
                        let message = format!("Действие питания не выполнено. {error}");
                        tray.show_answer(message.clone(), true);
                        chat.show_visual_result(&message);
                    }
                }
                Event::Status {
                    text: status,
                    notify,
                } => {
                    if notify {
                        if let Some(status) = &status {
                            tray.notify("LEX · Питание", &format!("{status}. Для отмены скажите «отмени питание» или откройте меню трея."));
                        }
                    }
                    if !input_busy && !chat.is_active() {
                        if let Some(status) = &status {
                            chat.show_visual_result(status);
                        }
                    }
                    tray.power_status(status);
                }
            }
        }
        Ok(())
    }

    fn explorer_context(&mut self, target: Option<system_control::Window>) -> bool {
        target
            .and_then(system_control::Window::foreground_handle)
            .is_some_and(crate::explorer_control::is_explorer)
            || self.execution.scenarios().awaiting_explorer()
    }

    fn cancel_explorer(&mut self, chat: &mut Chat<'_>, trace: &mut Trace) -> AudioResult<()> {
        self.follow_folder = None;
        chat.set_visual_state(VoiceState::Idle)?;
        let status = self.execution.scenarios().cancel_explorer();
        self.sections
            .3
            .scenario_status(status, false, self.execution.scenarios().steps());
        chat.show_outcome(VoiceState::Cancelled, status);
        trace.event(json!({"event":"explorer_cancel","status":status}))?;
        Ok(())
    }

    async fn stop_request(&mut self, chat: &mut Chat<'_>, trace: &mut Trace) -> AudioResult<()> {
        self.follow_folder = None;
        self.recent_command = None;
        let workspace_active = self.workspace.busy();
        let cursor_stopped = self.execution.cursor.cancel();
        let pending = self.execution.has_pending()
            || self.execution.screen().busy()
            || self.execution.web().busy()
            || workspace_active
            || chat.is_active();
        self.execution.clear_request();
        let power = self.power.busy().then(|| self.power.cancel());
        let scenario_status = self.execution.scenarios().cancel();
        if let Some(status) = &scenario_status {
            self.sections
                .3
                .scenario_status(status, false, self.execution.scenarios().steps());
        }
        self.workspace.cancel();
        let interrupted = chat.interrupt(VoiceState::Idle).await;
        chat.set_voice(self.user.general().tts_enabled);
        self.execution.cancel_screen_and_web().await;
        interrupted?;
        if cursor_stopped {
            trace.event(json!({"event":"cursor_stopped","reason":"request"}))?;
        }
        if power.as_ref().is_some_and(|result| result.cancelled) {
            trace.event(json!({"event":"power_cancelled"}))?;
        }
        let power_status = power.map(|result| result.text);
        let stopped =
            cursor_stopped || pending || scenario_status.is_some() || power_status.is_some();
        let status = scenario_status.or(power_status).unwrap_or_else(|| {
            if stopped {
                "Остановлено.".into()
            } else {
                "Нет активного запроса.".into()
            }
        });
        if workspace_active {
            self.workspace.publish(&status);
        }
        chat.show_outcome(VoiceState::Cancelled, &status);
        trace.event(json!({"event":"request_stopped","stopped":stopped}))?;
        Ok(())
    }

    fn cancel_custom(&mut self) {
        self.recent_command = None;
        if let Some(status) = self.execution.scenarios().cancel() {
            self.sections.3.scenario_status(
                status.clone(),
                false,
                self.execution.scenarios().steps(),
            );
            if self.workspace.busy() {
                self.workspace.finish(&status);
            }
        }
    }

    fn cancel_workspace_work(&mut self) {
        self.cancel_custom();
        self.workspace.cancel();
    }

    fn start_web(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        question: &str,
    ) -> AudioResult<()> {
        self.execution.web().start(self.user.root(), question)?;
        self.execution.clear_pending();
        trace.event(json!({"event":"web_started"}))?;
        chat.set_visual_state(VoiceState::Thinking)
    }

    async fn update_web(
        &mut self,
        chat: &mut Chat<'_>,
        tray: &Tray,
        trace: &mut Trace,
    ) -> AudioResult<()> {
        use crate::web_session::Event;
        for event in self.execution.web().poll(self.local.engine()).await? {
            match event {
                Event::Sources { provider, count } => {
                    trace
                        .event(json!({"event":"web_sources","provider":provider,"count":count}))?;
                }
                Event::Generating {
                    backend,
                    offloaded_layers,
                } => {
                    trace.event(json!({"event":"web_generation","backend":backend,"offloaded_layers":offloaded_layers}))?;
                }
                Event::Answer(answer) => self.reply_web(chat, tray, trace, answer)?,
                Event::Failed(error) => {
                    trace.event(json!({"event":"web_failed"}))?;
                    chat.reply(error.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn reply_web(
        &self,
        chat: &mut Chat<'_>,
        tray: &Tray,
        trace: &mut Trace,
        answer: web_search::Answer,
    ) -> AudioResult<()> {
        trace.event(json!({"event":"web_result","sources":answer.sources.len()}))?;
        let text = answer.text.clone();
        tray.show_web(answer);
        chat.reply(text)
    }

    fn start_screen(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        target: perception::Target,
        request: perception::Request,
    ) -> AudioResult<()> {
        if matches!(
            request,
            perception::Request::Screen(_) | perception::Request::Game(_)
        ) && self.documents.generating()
        {
            return chat
                .reply("Дождитесь ответа в библиотеке документов и повторите запрос.".into());
        }
        let button = request.diagnosed_button();
        let kind = self
            .execution
            .screen()
            .start(&mut self.local, target, request)?;
        if kind.gaming {
            self.sections.gaming("Анализирую окно Deadlock…");
        }
        self.execution.clear_pending();
        trace.event(
            json!({"event":"screen_started","image_model":kind.image_model,"button":button}),
        )?;
        chat.set_visual_state(VoiceState::Thinking)?;
        Ok(())
    }

    async fn cancel_screen(&mut self) {
        self.execution.screen().cancel().await;
    }

    fn timing(&mut self, chat: &Chat<'_>, trace: &mut Trace) -> io::Result<()> {
        if self.workspace.busy() {
            self.workspace.spoken(chat.spoken_chunk());
            if let Some((turn, text_us, text)) = chat.streamed_response() {
                let now = Instant::now();
                let decision = trace.stream_decision(turn, now);
                if decision.publish {
                    self.workspace.stream(text);
                    trace.stream_published(turn, now);
                }
                if decision.first {
                    trace.first_workspace_text(text_us)?;
                }
            }
        }
        if let Some((turn, text_us, audio_us)) = chat.first_response() {
            trace.first_response(turn, text_us, audio_us, self.local.profile())?;
        }
        Ok(())
    }
}

enum Input {
    Waiting,
    CursorStop,
    Followup(Instant),
    Session(Instant),
    Held {
        deadline: Instant,
        text: String,
        mode: VoiceMode,
        auto: bool,
        silence: Option<Instant>,
    },
}

#[derive(Clone, Copy)]
enum DictationHold {
    Ready,
    Pending(Instant),
    Blocked,
}

impl DictationHold {
    fn pressed(&mut self, now: Instant, down: bool, blocked: bool) -> bool {
        if !down {
            *self = Self::Ready;
        } else if blocked {
            *self = Self::Blocked;
        } else {
            match *self {
                Self::Ready => *self = Self::Pending(now),
                Self::Pending(since) if now.duration_since(since) >= Duration::from_millis(180) => {
                    *self = Self::Blocked;
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

#[cfg(test)]
#[test]
fn right_ctrl_requires_a_solo_hold_and_releases_before_rearming() {
    let now = Instant::now();
    let later = now + Duration::from_millis(180);
    let mut hold = DictationHold::Blocked;
    assert!(!hold.pressed(now, true, false));
    assert!(!hold.pressed(now, false, false));
    assert!(!hold.pressed(now, true, false));
    assert!(!hold.pressed(later, true, true));
    assert!(!hold.pressed(later, true, false));
    assert!(!hold.pressed(later, false, false));
    assert!(!hold.pressed(now, true, false));
    assert!(hold.pressed(later, true, false));
    assert!(!hold.pressed(later, true, false));
}

fn ptt_start_mode(command_pressed: bool, dictation_pressed: bool) -> Option<VoiceMode> {
    match (command_pressed, dictation_pressed) {
        (true, _) => Some(VoiceMode::Command),
        (false, true) => Some(VoiceMode::Dictate),
        (false, false) => None,
    }
}

#[cfg(test)]
#[test]
fn simultaneous_ptt_press_prefers_configured_command() {
    assert_eq!(ptt_start_mode(true, true), Some(VoiceMode::Command));
    assert_eq!(ptt_start_mode(false, true), Some(VoiceMode::Dictate));
    assert_eq!(ptt_start_mode(false, false), None);
}

fn ends_voice_session(text: &str) -> bool {
    let command = strip_wake_word(text).unwrap_or(text);
    matches!(
        crate::custom_commands::key(command).as_str(),
        "заверши голосовую сессию"
            | "заверши сессию"
            | "закончи сессию"
            | "выйди из голосовой сессии"
    )
}

#[cfg(test)]
#[test]
fn voice_session_exit_requires_a_direct_instruction() {
    assert!(ends_voice_session("Лекс, заверши голосовую сессию!"));
    assert!(ends_voice_session("Закончи сессию"));
    assert!(!ends_voice_session("Стоп"));
    assert!(!ends_voice_session(
        "Объясни, как завершить голосовую сессию"
    ));
}

fn is_confirmed_stop(event: &Event) -> bool {
    matches!(event, Event::Final { text, .. }
        if matches!(crate::custom_commands::key(text).as_str(), "стоп" | "лекс стоп"))
}

#[cfg(test)]
#[test]
fn active_response_requires_an_explicit_final_stop() {
    let matched = |text: &str| Event::Final {
        text: text.into(),
        wake_end_ms: None,
        last_active_ms: 0,
        audio_ms: 0,
        finalize_ms: 0,
    };
    for phrase in ["Стоп.", "Лекс, стоп!"] {
        assert!(is_confirmed_stop(&matched(phrase)));
        assert!(!is_confirmed_stop(&Event::Partial {
            text: phrase.into(),
            wake_end_ms: None,
            audio_ms: 0,
        }));
    }
    for phrase in ["Что означает слово стоп?", "стоп в песне", "скажи стоп"]
    {
        assert!(!is_confirmed_stop(&matched(phrase)));
    }
    let legacy: input_settings::Settings = serde_json::from_str(r#"{"hotkey":"F8"}"#).unwrap();
    assert!(!legacy.interrupt_in_headphones);
}
pub async fn run() -> AudioResult<()> {
    app_lifecycle::Service::run().await
}

pub fn request_shutdown() -> io::Result<()> {
    app_lifecycle::Service::request_shutdown()
}

enum VoiceWork {
    Feed,
    StopSpeech(u64),
    Finish {
        text: String,
        mode: VoiceMode,
        auto: bool,
    },
}

struct InputLoop {
    listening_cue: Option<lex_audio::tts::ListeningCue>,
    audio: crate::voice_input::Service,
    pending_voice: Option<VoiceWork>,
    explorer_followup: Option<(system_control::Window, std::path::PathBuf)>,
    finish_requested: bool,
    dictation_paused: bool,
    dictation_manual: bool,
    replay_backlog: VecDeque<([i16; lex_audio::speech::FRAME], Instant)>,
    input: Input,
    paused: bool,
    wake_enabled: bool,
    monitoring_stop: Option<u64>,
    voice_session: bool,
    targets: InputTargets,
    selection: Option<Selection>,
    selection_capture: Option<JoinHandle<(Edit, io::Result<Selection>)>>,
}

impl InputLoop {
    fn new(audio: crate::voice_input::Service) -> Self {
        Self {
            audio,
            listening_cue: None,
            pending_voice: None,
            explorer_followup: None,
            finish_requested: false,
            dictation_paused: false,
            dictation_manual: false,
            replay_backlog: VecDeque::new(),
            input: Input::Waiting,
            paused: false,
            wake_enabled: true,
            monitoring_stop: None,
            voice_session: false,
            targets: InputTargets::default(),
            selection: None,
            selection_capture: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &mut self,
        chat: &mut Chat<'_>,
        tray: &mut Tray,
        trace: &mut Trace,
        models: &mut Models,
        policy: &mut Policy,
        mut replay: Option<Replay>,
        piper_ready: bool,
    ) -> AudioResult<()> {
        // A key that was already held during launch or a pause never starts a recording.
        chat.display(&models.user.input().capsule_display);
        let mut keys = input_settings::parse_hotkey(&models.user.input().hotkey)?;
        let mut previous_key = input_settings::key_down(&keys);
        let mut dictation_hold = if input_settings::dictation_key_down() {
            DictationHold::Blocked
        } else {
            DictationHold::Ready
        };
        let mut previous_status = Status::Starting;
        let mut next_reminder = Instant::now();
        let mut asr_reported = false;
        let mut startup_reported = false;
        let acoustic_changed = self.audio.changed.clone();
        let mut dictation_active = false;
        models.sections.dictation_available(false);
        while !*tray.exit.borrow() {
            // A short key tap can finish before the device has played the cue.
            if self
                .listening_cue
                .as_ref()
                .is_some_and(lex_audio::tts::ListeningCue::finished)
            {
                self.listening_cue = None;
            }
            if !asr_reported {
                if let Some(status) = models.local.parakeet().and_then(|worker| worker.status()) {
                    match status {
                        Ok(ms) => trace.event(json!({"event":"parakeet_warm","ms":ms}))?,
                        Err(error) => {
                            trace.event(json!({"event":"parakeet_warm_error","error":error}))?
                        }
                    }
                    asr_reported = true;
                }
            }
            let mut down = replay.is_none() && input_settings::key_down(&keys);
            match chat.capsule_action() {
                Some(CapsuleAction::Tools) => tray.open_capsule_tools(),
                Some(
                    action @ (CapsuleAction::Command
                    | CapsuleAction::Dictate
                    | CapsuleAction::Write),
                ) if !self.paused && replay.is_none() && self.audio.available() => {
                    chat.mute_output();
                    self.clear_input();
                    self.targets = InputTargets::capture();
                    models.cancel_workspace_work();
                    models.execution.clear_request();
                    models.execution.cancel_background().await;
                    chat.set_voice(models.user.general().tts_enabled);
                    chat.interrupt(VoiceState::Listening).await?;
                    self.input = Input::Held {
                        deadline: Instant::now() + HOLD_LIMIT,
                        text: String::new(),
                        mode: match action {
                            CapsuleAction::Dictate => VoiceMode::Dictate,
                            CapsuleAction::Write => VoiceMode::Write,
                            _ => VoiceMode::Command,
                        },
                        auto: true,
                        silence: None,
                    };
                    if matches!(action, CapsuleAction::Dictate) {
                        models.sections.dictation_transcript("");
                    }
                    trace.event(json!({"event":"capsule_listening"}))?;
                }
                Some(CapsuleAction::Command | CapsuleAction::Dictate | CapsuleAction::Write)
                    if !self.audio.available() =>
                {
                    chat.show_outcome(
                        VoiceState::Error,
                        "Голосовой ввод недоступен. Введите запрос в главном окне Lex.",
                    );
                }
                Some(CapsuleAction::Cancel) => {
                    chat.mute_output();
                    self.clear_input();
                    self.audio.close_microphone();
                    self.audio.cancel_acoustic();
                    previous_key = down;
                    dictation_hold = DictationHold::Blocked;
                    let power = models.cancel_power(trace);
                    models.cancel_workspace_work();
                    models.execution.clear_request();
                    models.execution.cancel_background().await;
                    chat.set_voice(models.user.general().tts_enabled);
                    chat.interrupt(VoiceState::Idle).await?;
                    chat.show_outcome(VoiceState::Cancelled, "Отменено");
                    power?;
                    trace.event(json!({"event":"capsule_cancelled"}))?;
                }
                _ => {}
            }
            while let Ok(command) = tray.commands.try_recv() {
                match command {
                    Command::EditSelection(edit, target) => {
                        if matches!(edit, Edit::Custom) && !self.audio.available() {
                            chat.show_outcome(VoiceState::Error, "Голосовая правка недоступна. Перевод и другие текстовые действия остаются доступны.");
                            continue;
                        }
                        if !self.paused
                            && !chat.is_active()
                            && !models.execution.has_pending()
                            && !models.execution.screen().busy()
                            && !models.execution.web().busy()
                            && !models.execution.scenarios().busy()
                            && !self.audio.busy()
                            && !matches!(self.pending_voice, Some(VoiceWork::Finish { .. }))
                            && self.selection_capture.is_none()
                            && matches!(self.input, Input::Waiting)
                        {
                            self.selection_capture = Some(tokio::task::spawn_blocking(move || {
                                let selection = target
                                    .ok_or_else(|| {
                                        io::Error::other("Выделите фрагмент текста в приложении.")
                                    })
                                    .and_then(Selection::capture);
                                (edit, selection)
                            }));
                            chat.set_visual_state(VoiceState::Thinking)?;
                        }
                    }
                    Command::ReadScreen(target) => {
                        if let Some(target) = target.filter(|_| {
                            !self.paused
                                && !chat.is_active()
                                && !models.execution.has_pending()
                                && !models.execution.screen().busy()
                                && !models.execution.web().busy()
                                && !models.execution.scenarios().busy()
                                && !self.audio.busy()
                                && !matches!(self.pending_voice, Some(VoiceWork::Finish { .. }))
                                && matches!(self.input, Input::Waiting)
                        }) {
                            models.start_screen(chat, trace, target, perception::Request::Ocr)?;
                        }
                    }
                    Command::CancelPower => {
                        let result = models.cancel_power(trace)?;
                        tray.show_answer(result.clone(), true);
                        chat.show_visual_result(&result);
                    }
                    Command::Mode(mode) => {
                        policy.mode = mode;
                        models.residency.mode_changed();
                        models.user.set_mode(mode);
                        models.user.save_general()?;
                        models.local.retry();
                        trace.event(json!({"event":"mode_setting","mode":mode}))?;
                    }
                    Command::NavigationResult(section, result) => {
                        models.navigation_pending = models.navigation_pending.saturating_sub(1);
                        use crate::workspace_navigation::Result as Nav;
                        let (state, text) = match result {
                            Nav::Opened => (
                                VoiceState::Success,
                                format!("Открыт раздел «{}».", section.title()),
                            ),
                            Nav::FocusDenied => (
                                VoiceState::Error,
                                format!(
                                    "Раздел «{}» открыт. Переключитесь в Lex с помощью Alt+Tab.",
                                    section.title()
                                ),
                            ),
                            Nav::Unavailable => (
                                VoiceState::Error,
                                format!("Не удалось открыть раздел «{}».", section.title()),
                            ),
                        };
                        // Windows announces focus through the screen reader. Do not talk over it.
                        chat.show_outcome(state, &text);
                        trace.event(json!({"event":"workspace_navigation","section":section.title(),"result":format!("{result:?}")}))?;
                    }
                    Command::Visualizer(enabled) => {
                        models.user.set_visualizer(enabled);
                        chat.visualizer(enabled);
                        models.user.save_general()?;
                    }
                    Command::GamingCards(enabled) => {
                        if let Err(error) =
                            crate::game_context::save_cards_enabled(models.user.root(), enabled)
                        {
                            tracing::warn!(%error, "could not save the gaming card preference");
                        }
                    }
                    Command::Tts(enabled) => {
                        chat.retry_voice(enabled && !models.workspace.busy());
                        models.user.set_tts(enabled);
                        models.user.save_general()?;
                        tray.speech_setting(enabled);
                        trace.event(json!({"event":"tts_setting","enabled":enabled}))?;
                    }
                    Command::Pause(paused) => {
                        self.paused = paused;
                        models.execution.clear_targets();
                        self.clear_input();
                        self.audio.close_microphone();
                        previous_key = down;
                        dictation_hold = DictationHold::Blocked;
                        if paused {
                            let _ = models.cancel_power(trace)?;
                            models.cancel_workspace_work();
                            chat.set_voice(models.user.general().tts_enabled);
                            models.execution.clear_pending();
                            models.execution.cancel_background().await;
                            chat.interrupt(VoiceState::Idle).await?;
                        }
                        trace.event(json!({"event":"pause","enabled":paused}))?;
                    }
                    Command::Wake(enabled) => {
                        if enabled {
                            self.audio.recover();
                        }

                        self.wake_enabled = enabled;
                        models.user.set_wake(enabled);
                        models.user.save_general()?;
                        self.audio.reset_wake();
                        if !matches!(self.input, Input::Held { .. }) {
                            self.clear_input();
                            if chat.available_for_wake() {
                                chat.set_visual_state(VoiceState::Idle)?;
                            }
                        }
                        trace.event(json!({"event":"wake_setting","enabled":enabled}))?;
                    }
                    Command::PaletteShortcut(shortcut) => {
                        if models.user.palette_conflicts_input(&shortcut) {
                            models
                                .feedback
                                .set("Эта комбинация используется для голосового ввода.");
                        } else {
                            tray.set_palette_shortcut(&shortcut);
                        }
                    }
                    Command::InputSettings(settings) => {
                        if models.user.input_conflicts_palette(&settings) {
                            models
                                .feedback
                                .set("Эта комбинация используется для палитры команд.");
                            continue;
                        }
                        let result = models.user.update_input(settings);
                        match result {
                            Ok(next_keys) => {
                                chat.display(&models.user.input().capsule_display);
                                let was_listening = !matches!(self.input, Input::Waiting);
                                keys = next_keys;
                                down = replay.is_none() && input_settings::key_down(&keys);
                                previous_key = down;
                                dictation_hold = DictationHold::Blocked;
                                self.clear_input();
                                self.audio.reset_device(Instant::now());
                                if was_listening && !chat.is_active() {
                                    chat.set_visual_state(VoiceState::Idle)?;
                                }
                                models.feedback.set("Настройки сохранены.");
                                trace.event(json!({"event":"input_settings","hotkey":models.user.input().hotkey,"microphone":models.user.input().microphone}))?;
                            }
                            Err(error) => models
                                .feedback
                                .set(format!("Не удалось сохранить настройки: {error}")),
                        }
                    }
                    Command::ImportChats(path) => {
                        if models.workspace.busy()
                            || chat.is_active()
                            || models.execution.has_pending()
                        {
                            models
                                .feedback
                                .set("Дождитесь окончания текущего запроса и повторите импорт.");
                        } else {
                            let status = match models.workspace.import(&path) {
                                Ok((added, existing)) => format!(
                                    "Импортировано бесед: {added}. Уже были в архиве: {existing}."
                                ),
                                Err(error) => format!("Импорт не выполнен: {error}"),
                            };
                            models.feedback.set(status);
                        }
                    }
                    Command::CancelWorkspace => {
                        if models.workspace.busy() || models.workspace.has_queue() {
                            chat.mute_output();
                            self.clear_input();
                            self.audio.cancel_acoustic();
                            self.audio.close_microphone();
                            models.cancel_workspace_work();
                            models.execution.clear_request();
                            models.execution.cancel_background().await;
                            chat.interrupt(VoiceState::Idle).await?;
                            chat.show_outcome(VoiceState::Cancelled, "Отменено");
                            chat.set_voice(models.user.general().tts_enabled);
                            trace.event(json!({"event":"workspace_cancelled"}))?;
                        }
                    }
                    Command::DeveloperTab(enabled) => {
                        if let Err(error) = models.workspace.set_developer_tab(enabled) {
                            models
                                .feedback
                                .set(format!("Не удалось сохранить настройку навигации: {error}"));
                        }
                    }
                    Command::Workspace(input) => {
                        match input {
                            workspace::Input::DictationToggle => {
                                if matches!(
                                    self.input,
                                    Input::Held {
                                        mode: VoiceMode::Dictate,
                                        ..
                                    }
                                ) {
                                    self.dictation_paused = !self.dictation_paused;
                                    models.sections.dictation_paused(self.dictation_paused);
                                    trace.event(json!({"event":"workspace_dictation_pause","paused":self.dictation_paused}))?;
                                } else if !self.paused && replay.is_none() && self.audio.available()
                                {
                                    self.clear_input();
                                    models.cancel_workspace_work();
                                    models.execution.clear_request();
                                    models.execution.cancel_background().await;
                                    chat.set_voice(models.user.general().tts_enabled);
                                    chat.interrupt(VoiceState::Listening).await?;
                                    self.input = Input::Held {
                                        deadline: Instant::now() + HOLD_LIMIT,
                                        text: String::new(),
                                        mode: VoiceMode::Dictate,
                                        auto: true,
                                        silence: None,
                                    };
                                    self.dictation_manual = true;
                                    models.sections.dictation_transcript("");
                                    trace.event(json!({"event":"workspace_dictation_started"}))?;
                                } else {
                                    tray.notify("Диктовка LEX", "Микрофон сейчас недоступен");
                                }
                                continue;
                            }
                            workspace::Input::DictationConfirm
                            | workspace::Input::DictationCancel => {
                                if matches!(
                                    self.input,
                                    Input::Held {
                                        mode: VoiceMode::Dictate,
                                        ..
                                    }
                                ) {
                                    if matches!(input, workspace::Input::DictationConfirm) {
                                        self.finish_requested = true;
                                        trace.event(
                                            json!({"event":"workspace_dictation_confirmed"}),
                                        )?;
                                    } else {
                                        self.clear_input();
                                        self.audio.close_microphone();
                                        self.audio.cancel_acoustic();
                                        dictation_hold = DictationHold::Blocked;
                                        models.sections.dictation_transcript("");
                                        chat.interrupt(VoiceState::Idle).await?;
                                        trace.event(
                                            json!({"event":"workspace_dictation_canceled"}),
                                        )?;
                                    }
                                }
                                continue;
                            }
                            workspace::Input::Custom(CustomAction::Stop) => {
                                let _ = models.cancel_power(trace)?;
                                if models.execution.scenarios().busy() {
                                    models.cancel_custom();
                                    chat.set_voice(models.user.general().tts_enabled);
                                    chat.set_visual_state(VoiceState::Idle)?;
                                }
                                continue;
                            }
                            workspace::Input::Custom(CustomAction::Run(revision, index)) => {
                                if !models.sections.3.current(revision) {
                                    continue;
                                }
                                if self.paused
                                    || models.execution.scenarios().busy()
                                    || chat.is_active()
                                    || models.workspace.busy()
                                    || models.execution.has_pending()
                                    || models.execution.screen().busy()
                                    || models.execution.web().busy()
                                    || !matches!(self.input, Input::Waiting)
                                    || self.pending_voice.is_some()
                                    || self.audio.busy()
                                {
                                    models.sections.3.status(
                                        "LEX занят или поставлен на паузу.",
                                        models.execution.scenarios().busy(),
                                    );
                                } else if let Some(entry) =
                                    models.actions.custom.entries.get(index).cloned()
                                {
                                    models.start_custom(chat, trace, &entry, None, None)?;
                                }
                                continue;
                            }
                            workspace::Input::Custom(action) => {
                                let running = models.execution.scenarios().busy();
                                if let Err(error) = models.command_library.edit(
                                    &mut models.actions,
                                    action,
                                    running,
                                ) {
                                    models
                                        .sections
                                        .3
                                        .status(format!("Изменения не сохранены. {error}"), false);
                                }
                                continue;
                            }
                            workspace::Input::Clipboard(action) => {
                                if models
                                    .clipboard_panel_job
                                    .as_ref()
                                    .is_none_or(|job| job.is_finished())
                                {
                                    let service = models.clipboard.clone();
                                    let owner = tray.clipboard_owner();
                                    models.clipboard_panel_job =
                                        Some(tokio::task::spawn_blocking(move || {
                                            if let Err(error) = service.perform(action, None, owner)
                                            {
                                                service.report_error(&error);
                                            }
                                        }));
                                }
                                continue;
                            }
                            workspace::Input::Documents(action) => {
                                models.documents.dispatch(action);
                                continue;
                            }
                            workspace::Input::OrganizerRefresh => {
                                models
                                    .sections
                                    .organizer(models.actions.organizer_items(), None);
                                continue;
                            }
                            workspace::Input::OrganizerAdd(ref text, is_task) => {
                                let result = models.actions.organizer_add(text, is_task);
                                models.sections.organizer(
                                    models.actions.organizer_items(),
                                    result.err().map(|error| error.to_string()),
                                );
                                continue;
                            }
                            workspace::Input::OrganizerComplete(id) => {
                                let result = models.actions.organizer_complete(id);
                                models.sections.organizer(
                                    models.actions.organizer_items(),
                                    result.err().map(|error| error.to_string()),
                                );
                                continue;
                            }
                            workspace::Input::GameChoose => {
                                models.game.choose(Instant::now());
                                models.sections.gaming("Переключитесь в Deadlock…");
                                continue;
                            }
                            workspace::Input::GameAsk(ref question) => {
                                models.game.ask(question, Instant::now());
                                models
                                    .sections
                                    .gaming("Переключитесь в Deadlock для анализа игрового окна…");
                                continue;
                            }
                            workspace::Input::GameStop => {
                                tray.hide_game_card();
                                models.game.stop();
                                if models.execution.screen().gaming() {
                                    models.cancel_screen().await;
                                    chat.set_visual_state(VoiceState::Idle)?;
                                }
                                models.sections.gaming_session(None);
                                models.sections.gaming("Игровой сеанс завершён.");
                                continue;
                            }
                            _ => {}
                        }
                        if let workspace::Input::Send(text) = &input {
                            if crate::explorer_control::is_stop(text, false) {
                                models.submit(
                                    chat,
                                    trace,
                                    InputSource::Workspace,
                                    text.clone(),
                                    0,
                                    InputTargets::default(),
                                )?;
                                continue;
                            }
                            if models.workspace.busy()
                                || models.workspace.has_queue()
                                || self.audio.busy()
                                || matches!(self.pending_voice, Some(VoiceWork::Finish { .. }))
                                || chat.is_active()
                                || models.execution.has_pending()
                            {
                                models.workspace.enqueue(text.clone());
                                trace.event(json!({"event":"workspace_queued"}))?;
                                continue;
                            }
                        }
                        if models.workspace.busy()
                            || models.workspace.has_queue()
                            || chat.is_active()
                            || models.execution.scenarios().busy()
                            || models.execution.has_pending()
                            || models.execution.screen().busy()
                            || models.execution.web().busy()
                        {
                            models.workspace.publish("LEX занят текущим запросом.");
                            continue;
                        }
                        if matches!(input, workspace::Input::Send(_))
                            && (!matches!(self.input, Input::Waiting)
                                || self.pending_voice.is_some())
                        {
                            self.clear_input();
                            self.audio.close_microphone();
                            chat.transcript("");
                        } else if !matches!(self.input, Input::Waiting) {
                            models.workspace.publish("LEX занят текущим запросом.");
                            continue;
                        }
                        match input {
                            workspace::Input::Send(text) => {
                                chat.begin_workspace_reply()?;
                                if let Err(error) = models.submit(
                                    chat,
                                    trace,
                                    InputSource::Workspace,
                                    text.clone(),
                                    0,
                                    InputTargets::default(),
                                ) {
                                    chat.set_voice(models.user.general().tts_enabled);
                                    models.workspace.cancel();
                                    models
                                        .workspace
                                        .publish(&format!("Ошибка запроса: {error}"));
                                } else if chat.is_active()
                                    || models.execution.has_pending()
                                    || models.execution.scenarios().busy()
                                    || models.execution.web().busy()
                                    || models.execution.screen().busy()
                                {
                                    models.workspace.begin(
                                        text,
                                        models.execution.has_pending() || chat.answering_question(),
                                    );
                                } else {
                                    // Navigation and cursor controls do not produce a reply.
                                    chat.set_voice(models.user.general().tts_enabled);
                                }
                            }
                            workspace::Input::New => {
                                if models.workspace.select(None) {
                                    chat.set_context(Vec::new());
                                }
                            }
                            workspace::Input::Select(index) => {
                                if models.workspace.select(Some(index)) {
                                    chat.set_context(models.workspace.context());
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
            if *tray.exit.borrow() {
                break;
            }
            let acoustic = self.audio.acoustic_result();
            match acoustic {
                Ok(Some(AcousticOutput::Ready)) => {
                    models.sections.voice_ready(true);
                    if !startup_reported {
                        startup_reported = true;
                        trace.event(
                            json!({"event":"audio_startup_status","input":true,"tts":piper_ready}),
                        )?;
                    } else {
                        models
                            .feedback
                            .set("Голосовой ввод восстановлен. Повторите команду.");
                        trace.event(json!({"event":"voice_input_recovered","component":"vosk"}))?;
                    }
                }
                Ok(Some(output)) => self.apply_acoustic(output, chat, trace, models).await?,
                Ok(None) => {}
                Err(error) => {
                    if !startup_reported {
                        startup_reported = true;
                        trace.event(json!({"event":"audio_startup_error","component":"Vosk decoders","error":error.to_string()}))?;
                        trace.event(
                            json!({"event":"audio_startup_status","input":false,"tts":piper_ready}),
                        )?;
                    }
                    models.sections.voice_ready(false);
                    self.recover_input(Err(error), chat, tray, trace, models)?;
                }
            }
            let now = Instant::now();
            if let Some(load) =
                trace.sample_load(now, models.local.engine().map(|engine| engine.ready().pid))
            {
                models.sections.gaming_load(load);
                models.sections.gaming_session(models.game.selected_pid());
                policy.update(load);
                trace.event(json!({"event":"load","sample":load,"mode":policy.mode,"target":policy.profile()}))?;
            }
            let dictation_down = replay.is_none() && input_settings::dictation_key_down();
            let dictating_by_key = matches!(
                self.input,
                Input::Held {
                    mode: VoiceMode::Dictate,
                    auto: false,
                    ..
                }
            );
            let dictation_chord = (dictation_down || dictating_by_key)
                && input_settings::dictation_chord_has_other_key();
            let dictation_pressed =
                dictation_hold.pressed(now, dictation_down, self.paused || down || dictation_chord);
            if !self.paused {
                let dictation_expired = dictation_down
                    && dictating_by_key
                    && matches!(self.input, Input::Held { deadline, .. } if now >= deadline);
                if dictating_by_key && (dictation_chord || dictation_expired) {
                    self.clear_input();
                    chat.set_visual_state(VoiceState::Idle)?;
                    if dictation_expired {
                        chat.show_outcome(VoiceState::Error, "Достигнут лимит записи в 30 секунд.");
                    }
                }
                let mode_pressed = ptt_start_mode(down && !previous_key, dictation_pressed);
                if let Some(mode) = mode_pressed.filter(|_| {
                    self.audio.available() && !matches!(self.input, Input::Held { auto: false, .. })
                }) {
                    chat.mute_output();
                    models.execution.clear_targets();
                    models.cancel_workspace_work();
                    chat.set_voice(models.user.general().tts_enabled);
                    self.clear_input();
                    self.targets = InputTargets::capture();
                    models.execution.clear_pending();
                    models.execution.cancel_background().await;
                    chat.interrupt(VoiceState::Listening).await?;
                    self.input = Input::Held {
                        deadline: now + HOLD_LIMIT,
                        text: String::new(),
                        mode,
                        auto: false,
                        silence: None,
                    };
                    if mode == VoiceMode::Dictate {
                        models.sections.dictation_transcript("");
                        trace.event(json!({"event":"ptt_pressed","source":InputSource::DictationHotkey.label()}))?;
                    } else {
                        trace.event(json!({"event":"ptt_pressed"}))?;
                    }
                }
                let need_microphone = replay.is_none()
                    && self.audio.available()
                    && (self.wake_enabled || matches!(self.input, Input::Held { .. }));
                if let Some(error) = self.audio.ensure_microphone(
                    need_microphone,
                    models.user.input().microphone.as_deref(),
                    now,
                ) {
                    if error.report {
                        models.feedback.set(format!("Микрофон: {}", error.message));
                        if error.opening {
                            tray.notify("Микрофон LEX", &error.message);
                        }
                        trace.event(json!({"event":"microphone_error","error":error.message}))?;
                    }
                    if !matches!(self.input, Input::Waiting) {
                        self.clear_input();
                        if !chat.is_active() {
                            chat.set_visual_state(VoiceState::Idle)?;
                        }
                    }
                }
                // Stop admitting audio on key-up even if Vosk still has a frame.
                self.finish_requested |= matches!(self.input, Input::Held { deadline, auto, mode, silence, .. }
                    if (replay.is_none() && !auto && !(if mode == VoiceMode::Dictate { dictation_down } else { down }))
                        || now >= deadline || silence.is_some_and(|at| now >= at));
                if self.finish_requested {
                    if !self.audio.running() {
                        let result = self.finish_hold();
                        self.recover_input(result, chat, tray, trace, models)?;
                    }
                } else if !self.audio.running() {
                    if let Some((frame, captured)) = self.replay_backlog.pop_front() {
                        self.audio.set_frame(frame);
                        let result = self.feed_captured(chat, models, captured);
                        self.recover_input(result, chat, tray, trace, models)?;
                    } else {
                        // Retain partial PCM until key-up, exactly as before.
                        match self.audio.read_microphone(now) {
                            Ok(true) if !self.dictation_paused => {
                                // Signal readiness only after the first live frame arrives.
                                let opening = matches!(
                                    self.input,
                                    Input::Held {
                                        mode: VoiceMode::Command,
                                        auto: false,
                                        ..
                                    }
                                ) && !self.audio.has_recording();
                                let result = self.feed_captured(chat, models, now);
                                if opening && result.is_ok() && self.audio.has_recording() {
                                    self.listening_cue = crate::cues::listening();
                                    let output = if self.listening_cue.is_some() {
                                        "voice"
                                    } else {
                                        "system"
                                    };
                                    trace
                                        .event(json!({"event":"listening_cue","output":output}))?;
                                }
                                self.recover_input(result, chat, tray, trace, models)?;
                            }
                            Ok(_) => {}
                            Err(error) => {
                                self.clear_input();
                                if error.report {
                                    models.feedback.set(format!("Микрофон: {}", error.message));
                                    trace.event(
                                        json!({"event":"microphone_error","error":error.message}),
                                    )?;
                                }
                                if !chat.is_active() {
                                    chat.set_visual_state(VoiceState::Idle)?;
                                }
                            }
                        }
                        if let Some(replay) = &mut replay {
                            let ready = self.audio.available()
                                && (models.local.engine().is_some()
                                    || models.local.failure().is_some())
                                && (!replay.ptt
                                    || models
                                        .local
                                        .parakeet()
                                        .is_none_or(|worker| worker.status().is_some()));
                            if let Some(frame) = replay.frame(now, ready) {
                                if replay.ptt
                                    && self.audio.available()
                                    && matches!(self.input, Input::Waiting)
                                {
                                    self.input = Input::Held {
                                        deadline: now + HOLD_LIMIT,
                                        text: String::new(),
                                        mode: VoiceMode::Command,
                                        auto: false,
                                        silence: None,
                                    };
                                    chat.set_visual_state(VoiceState::Listening)?;
                                    trace.event(json!({"event":"ptt_pressed"}))?;
                                }
                                down = replay.ptt && self.audio.available();
                                if replay.speech_end_remaining == Some(replay.frames.len()) {
                                    trace.event(json!({"event":"replay_speech_end"}))?;
                                }
                                self.audio.set_frame(frame);
                                let result = self.feed_captured(chat, models, now);
                                self.recover_input(result, chat, tray, trace, models)?;
                            } else if replay.ptt
                                && replay.finished
                                && matches!(self.input, Input::Held { .. })
                            {
                                let result = self.finish_hold();
                                self.recover_input(result, chat, tray, trace, models)?;
                            } else if replay.ptt && matches!(self.input, Input::Held { .. }) {
                                down = true;
                            }
                        }
                    }
                } else if replay.as_ref().is_some_and(|r| r.ptt)
                    && matches!(self.input, Input::Held { .. })
                {
                    down = true;
                }
                if matches!(self.input, Input::Followup(deadline) if now >= deadline) {
                    self.clear_input();
                    chat.set_visual_state(VoiceState::Idle)?;
                    trace.event(json!({"event":"wake_timeout"}))?;
                }
                if matches!(self.input, Input::Session(deadline) if now >= deadline) {
                    self.clear_input();
                    models.execution.scenarios().clear_document();
                    chat.transcript("");
                    chat.set_visual_state(VoiceState::Idle)?;
                    trace.event(json!({"event":"voice_session_ended","reason":"timeout"}))?;
                }
            }
            let result = self.complete_recognition(chat, tray, trace, models).await;
            self.recover_input(result, chat, tray, trace, models)?;
            if std::mem::take(&mut models.stop_requested) {
                chat.mute_output();
                self.reset_input();
                self.audio.close_microphone();
                self.audio.cancel_acoustic();
                models.stop_request(chat, trace).await?;
            }
            if self
                .selection_capture
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                let (edit, captured) = self
                    .selection_capture
                    .take()
                    .expect("completed selection capture")
                    .await?;
                match captured {
                    Ok(selection) if matches!(edit, Edit::Custom) => {
                        self.selection = Some(selection);
                        self.input = Input::Held {
                            deadline: Instant::now() + HOLD_LIMIT,
                            mode: VoiceMode::Selection,
                            text: String::new(),
                            auto: true,
                            silence: None,
                        };
                        chat.set_visual_state(VoiceState::Listening)?;
                    }
                    Ok(selection) => {
                        models.edit_selection(chat, edit.instruction().into(), selection)?
                    }
                    Err(error) => {
                        trace.event(
                            json!({"event":"selection_capture_failed","error":error.to_string()}),
                        )?;
                        chat.set_visual_state(VoiceState::Idle)?;
                        chat.show_outcome(VoiceState::Error, &error.to_string());
                    }
                }
            }
            previous_key = down;
            let held_dictation = matches!(
                self.input,
                Input::Held {
                    mode: VoiceMode::Dictate,
                    ..
                }
            );
            if dictation_active != held_dictation {
                dictation_active = held_dictation;
                models.sections.dictation_active(dictation_active);
                if !dictation_active {
                    self.dictation_paused = false;
                    models.sections.dictation_paused(false);
                }
            }
            if let Some(mic) = self.audio.microphone_changed() {
                models.sections.dictation_available(mic.is_some());
                trace.event(json!({"event":"microphone","open":mic.is_some(),"name":mic}))?;
            }
            if now >= next_reminder {
                next_reminder = now + Duration::from_secs(1);
                models
                    .sections
                    .home_state(models.user.general().tts_enabled, models.local.profile());
                if let Some(reminder) = models.actions.reminder()? {
                    tray.reminder(reminder);
                    models
                        .sections
                        .organizer(models.actions.organizer_items(), None);
                    trace.event(json!({"event":"reminder"}))?;
                }
            }
            let generating = chat.generating();
            let mut response_failed = false;
            if let Err(error) = chat.tick() {
                response_failed = true;
                let generation_failed = chat.generation_failed();
                models.execution.clear_request();
                chat.set_voice(models.user.general().tts_enabled);
                chat.interrupt(VoiceState::Error).await?;
                if generation_failed {
                    models.local.unavailable(error.to_string()).await;
                    models.report_model_unavailable(tray);
                }
                trace.event(json!({"event":"response_failed","generation":generation_failed,"error":error.to_string()}))?;
                let message = if generation_failed {
                    "Ответ ИИ прерван. Запрос не завершён. Команды Windows работают; для восстановления Qwen выберите режим производительности в трее.".to_owned()
                } else {
                    format!("Не удалось выдать ответ: {error}")
                };
                if models.workspace.busy() || models.workspace.has_queue() {
                    models.workspace.cancel();
                    models.workspace.publish(&message);
                }
                chat.show_outcome(VoiceState::Error, &message);
                tray.show_answer(message, true);
            }
            if let Some(error) = chat.take_speech_error() {
                trace.event(json!({"event":"tts_failed","error":error}))?;
                chat.show_speech_warning();
                let message = "Озвучивание недоступно; ответ продолжится текстом. После устранения причины выключите и снова включите озвучивание в трее для повтора.";
                models.feedback.set(message);
                tray.notify("LEX · Озвучивание", message);
            }
            if let Some((mut answer, mut outcome, limited)) = chat.take_reply() {
                if limited {
                    // A partial generation must never replace selected text or be pasted.
                    let editing = models.execution.take_editing().is_some();
                    let writing = models.execution.take_writing().is_some();
                    chat.set_voice(models.user.general().tts_enabled);
                    models.recent_command = None;
                    let typed = models.workspace.finish_partial(&answer);
                    if editing || writing {
                        chat.show_outcome(
                            VoiceState::Error,
                            "Текст не вставлен. Достигнут предел длины ответа.",
                        );
                    }
                    tray.show_answer(
                        answer,
                        !typed
                            && !editing
                            && !writing
                            && (!models.user.general().tts_enabled || chat.speech_unavailable()),
                    );
                    trace.event(json!({"event":"reply_length_limit","typed":typed,"editing":editing,"writing":writing}))?;
                } else if let Some(selection) = models.execution.take_editing() {
                    chat.set_voice(models.user.general().tts_enabled);
                    let replacement = answer.trim();
                    let result = if replacement.is_empty() {
                        Err(io::Error::other("Модель вернула пустой результат."))
                    } else {
                        let replacement = replacement.to_owned();
                        tokio::task::spawn_blocking(move || selection.replace(&replacement)).await?
                    };
                    tray.show_answer(answer, false);
                    match result {
                        Ok(()) => {
                            chat.show_outcome(VoiceState::Success, "Выделение заменено");
                            crate::cues::Cue::Complete.play();
                            trace.event(json!({"event":"selection_result","replaced":true}))?;
                        }
                        Err(error) => {
                            chat.show_outcome(VoiceState::Idle, &error.to_string());
                            trace.event(json!({"event":"selection_result","replaced":false,"reason":error.to_string()}))?;
                        }
                    }
                } else {
                    if let Some(target) = models.execution.take_writing() {
                        chat.set_voice(models.user.general().tts_enabled);
                        (answer, outcome) = insertion(Some(target), &answer);
                    }
                    trace.event(json!({"event":"visual_outcome","state":outcome.name()}))?;
                    let recent = models.recent_command.take();
                    if outcome == VoiceState::Success {
                        if let Some(phrase) = recent {
                            if let Err(error) = models.workspace.remember_command(phrase) {
                                trace.event(
                                    json!({"event":"recent_save_error","error":error.to_string()}),
                                )?;
                            }
                        }
                    }
                    let typed = models.workspace.finish(&answer);
                    // An ordinary answer is already shown in full by the transcript card.
                    if !typed && outcome != VoiceState::Idle {
                        chat.show_outcome(outcome, &answer);
                    }
                    if !typed
                        && !models.user.general().tts_enabled
                        && (outcome == VoiceState::Success
                            || (outcome == VoiceState::Idle && !answer.trim().is_empty()))
                    {
                        crate::cues::Cue::Complete.play();
                    }
                    if typed {
                        chat.set_voice(models.user.general().tts_enabled);
                    }
                    match outcome {
                        VoiceState::Success => tray.command_result("Выполнено", &answer),
                        VoiceState::Error => tray.command_result("Ошибка выполнения", &answer),
                        _ => {}
                    }
                    tray.show_answer(
                        answer,
                        !typed
                            && (!models.user.general().tts_enabled || chat.speech_unavailable())
                            && outcome == VoiceState::Idle,
                    );
                }
            }
            if generating && !chat.generating() && !response_failed {
                trace.event(json!({"event":"generation_finished"}))?;
            }
            match models.execution.cursor.poll(Instant::now()) {
                Ok(Some(end)) => {
                    use crate::cursor::End;
                    let reason = match end {
                        End::Complete => "complete",
                        End::Boundary => "boundary",
                        End::ManualInput => "manual_input",
                    };
                    trace.event(json!({"event":"cursor_stopped","reason":reason}))?;
                }
                Err(error) => {
                    trace.event(json!({"event":"cursor_error","error":error.to_string()}))?;
                    chat.show_outcome(VoiceState::Error, &error.to_string());
                }
                Ok(None) => {}
            }
            if matches!(self.input, Input::CursorStop) && !models.execution.cursor.active() {
                self.reset_input();
            }
            if !self.paused
                && self.wake_enabled
                && matches!(self.input, Input::Waiting)
                && models.execution.cursor.active()
                && self.audio.available()
                && !self.audio.busy()
                && chat.available_for_wake()
            {
                self.reset_input();
                self.audio.prepare_followup(false);
                self.input = Input::CursorStop;
                trace.event(json!({"event":"cursor_stop_listening"}))?;
            }
            // Drain tray commands (especially Stop) and finish recognition before advancing the queue.
            if models.workspace.has_queue()
                && !*tray.exit.borrow()
                && tray.commands.is_empty()
                && !chat.is_active()
                && !self.audio.busy()
                && matches!(self.input, Input::Waiting)
                && !matches!(self.pending_voice, Some(VoiceWork::Finish { .. }))
                && self.can_prepare_voice(models)
                && !models.execution.scenarios().busy()
            {
                if let Some(text) = models.workspace.next_question() {
                    self.clear_input();
                    chat.begin_workspace_reply()?;
                    models.recent_command = None;
                    // Never dispatch deferred desktop actions against a potentially different foreground app.
                    let clock = models.actions.can_answer_time(&text);
                    if clock {
                        chat.reply_outcome(crate::actions::local_time(), VoiceState::Success)?;
                    } else {
                        models.submit_question(
                            chat,
                            trace,
                            InputSource::Workspace,
                            text.clone(),
                            0,
                        )?;
                    }
                    models.workspace.begin(text, !clock);
                    trace.event(json!({"event":"workspace_dequeued"}))?;
                }
            }
            models.timing(chat, trace)?;
            let voice_busy = self.audio.busy()
                || self.pending_voice.is_some()
                || !matches!(self.input, Input::Waiting | Input::Session(_));
            models
                .update(policy.profile(), voice_busy, chat, tray, trace)
                .await?;
            if self.wake_enabled
                && !self.paused
                && self.audio.available()
                && matches!(self.input, Input::Waiting)
                && !self.audio.busy()
                && self.can_prepare_voice(models)
                && !models.execution.scenarios().busy()
                && chat.available_for_wake()
                && !models.workspace.busy()
                && !models.workspace.has_queue()
            {
                let scope = models
                    .follow_folder
                    .take()
                    .and_then(|directory| {
                        system_control::Window::foreground()
                            .filter(|window| {
                                window
                                    .foreground_handle()
                                    .is_some_and(crate::explorer_control::is_explorer)
                            })
                            .map(|window| (window, directory))
                    })
                    .or_else(|| {
                        self.explorer_followup.take().filter(|(window, _)| {
                            self.voice_session && window.foreground_handle().is_some()
                        })
                    });
                if scope.is_some() || self.voice_session {
                    // Discard any pending wake frame before admitting a follow-up utterance.
                    let discarded_wake = self.audio.running();
                    self.reset_input();
                    self.audio.prepare_followup(false);
                    if let Some((window, _)) = &scope {
                        self.targets.window = Some(*window);
                        trace.event(json!({"event":"explorer_followup_listening","discarded_wake":discarded_wake}))?;
                    }
                    self.explorer_followup = scope;
                    let now = Instant::now();
                    if self.voice_session {
                        let seconds = models.user.input().voice_session_seconds();
                        self.input = Input::Session(now + Duration::from_secs(u64::from(seconds)));
                        trace.event(
                            json!({"event":"voice_session_listening","timeout_seconds":seconds}),
                        )?;
                    } else {
                        self.input = Input::Followup(now + Duration::from_secs(8));
                    }
                }
            }
            models
                .update_power(
                    chat,
                    tray,
                    trace,
                    !matches!(self.input, Input::Waiting)
                        || self.audio.busy()
                        || matches!(
                            chat.visual_state(),
                            VoiceState::Wake | VoiceState::Listening
                        ),
                )
                .await?;
            if replay.as_ref().is_some_and(|replay| replay.finished)
                && !self.audio.busy()
                && self.pending_voice.is_none()
                && !self.audio.running()
                && !chat.is_active()
                && !models.execution.scenarios().busy()
                && !models.power.busy()
                && !models.execution.cursor.active()
                && models.navigation_pending == 0
                && !models.execution.has_pending()
                && !models.execution.screen().busy()
                && !models.execution.web().busy()
                && matches!(self.input, Input::Waiting | Input::Session(_))
            {
                trace
                    .event(json!({"event":"replay_complete","responses":trace.measured_turn()}))?;
                break;
            }
            let status = if self.paused {
                Status::Paused
            } else {
                match chat.visual_state() {
                    VoiceState::Idle if models.local.loading() => Status::Starting,
                    VoiceState::Idle => Status::Ready,
                    VoiceState::Listening => Status::Listening,
                    VoiceState::Wake => Status::Listening,
                    VoiceState::Recognizing | VoiceState::Thinking | VoiceState::Executing => {
                        Status::Thinking
                    }
                    VoiceState::Success | VoiceState::Error | VoiceState::Cancelled => {
                        Status::Ready
                    }
                    VoiceState::Speaking => Status::Speaking,
                }
            };
            if status != previous_status {
                tray.status(status);
                trace.event(json!({"event":"state","value":status as usize}))?;
                previous_status = status;
            }
            tokio::select! {
                _ = tray.exit.changed() => {},
                _ = acoustic_changed.notified() => {},
                _ = tokio::time::sleep(TICK) => {},
            }
        }
        self.clear_input();
        self.audio.close_microphone();
        self.audio.close_acoustic();
        chat.interrupt(VoiceState::Idle).await?;
        trace.event(json!({"event":"exited"}))?;
        Ok(())
    }

    fn recover_input(
        &mut self,
        result: AudioResult<()>,
        chat: &mut Chat<'_>,
        tray: &Tray,
        trace: &mut Trace,
        models: &mut Models,
    ) -> AudioResult<()> {
        let Err(error) = result else {
            return Ok(());
        };
        let Some(failure) = self.audio.take_error() else {
            return Err(error);
        };
        self.clear_input();
        self.audio.set_frame([0; lex_audio::speech::FRAME]);
        chat.transcript("");
        chat.set_input_level(&[0; lex_audio::speech::FRAME]);
        let message = "Распознавание речи недоступно. Текстовые команды работают. Для повторной попытки выключите и включите пробуждение в трее.";
        if !chat.is_active() {
            chat.set_visual_state(VoiceState::Idle)?;
            chat.show_outcome(VoiceState::Error, message);
        }
        models.feedback.set(message);
        tray.notify("LEX · Распознавание речи", message);
        trace.event(json!({"event":"voice_input_failed","component":"vosk","error":failure}))?;
        Ok(())
    }

    fn clear_input(&mut self) {
        self.voice_session = false;
        self.reset_input();
    }

    fn reset_input(&mut self) {
        self.listening_cue = None;
        self.pending_voice = None;
        self.explorer_followup = None;
        self.finish_requested = false;
        self.dictation_paused = false;
        self.dictation_manual = false;
        self.replay_backlog.clear();
        self.input = Input::Waiting;
        self.monitoring_stop = None;
        self.selection = None;
        if let Some(capture) = self.selection_capture.take() {
            capture.abort();
        }
        self.audio.reset_utterance();
        self.targets = InputTargets::default();
    }

    fn finish_hold(&mut self) -> AudioResult<()> {
        self.finish_requested = false;
        let Input::Held {
            text, mode, auto, ..
        } = std::mem::replace(&mut self.input, Input::Waiting)
        else {
            return Ok(());
        };
        let operation = self.audio.finish_operation();
        self.audio.request(operation)?;
        self.pending_voice = Some(VoiceWork::Finish { text, mode, auto });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_voice(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        models: &mut Models,
        mut text: String,
        part: String,
        mode: VoiceMode,
        auto: bool,
    ) -> AudioResult<()> {
        append(&mut text, &part);
        let source = match (auto, mode) {
            (true, _) => InputSource::Capsule,
            (false, VoiceMode::Dictate) => InputSource::DictationHotkey,
            (false, _) => InputSource::RightAlt,
        };
        trace.event(
            json!({"event":"ptt_released","has_speech":!text.is_empty(),"source":source.label()}),
        )?;
        let pcm = self.audio.take_recording();
        // A complete Vosk time query needs no second transcription or model load.
        if mode == VoiceMode::Command && models.actions.can_answer_spoken_time(&text) {
            if auto {
                crate::cues::Cue::Accepted.play();
            }
            return self.submit_recognition(chat, trace, models, mode, source, text, 0);
        }
        if mode == VoiceMode::Command
            && models.explorer_context(self.targets.window)
            && crate::explorer_control::is_stop(&text, true)
        {
            return self.submit_recognition(chat, trace, models, mode, source, "стоп".into(), 0);
        }
        if self.start_recognition(
            chat,
            trace,
            models,
            lex_audio::asr::Engine::Parakeet,
            pcm,
            &text,
            source,
            0,
            false,
            false,
            None,
            mode,
        )? {
            return Ok(());
        }
        self.submit_recognition(chat, trace, models, mode, source, text, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_recognition(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        models: &Models,
        engine: lex_audio::asr::Engine,
        pcm: Vec<i16>,
        fallback: &str,
        source: InputSource,
        tail: u64,
        wake_check: bool,
        confirmed_wake: bool,
        command_offset: Option<usize>,
        mode: VoiceMode,
    ) -> AudioResult<bool> {
        let Some(started) = self.audio.start(
            RecognitionRequest {
                engine,
                pcm,
                fallback,
                source,
                tail,
                wake_check,
                confirmed_wake,
                command_offset,
                explorer_followup: source == InputSource::VoiceSession
                    && self.targets.expected_directory.is_some(),
                mode,
            },
            models.local.parakeet().cloned(),
            models.actions.custom.command_matcher(
                mode == VoiceMode::Command
                    && matches!(source, InputSource::RightAlt | InputSource::Capsule),
            ),
            |text| models.actions.whisper_app_prompt(text),
        )?
        else {
            return Ok(false);
        };
        trace.event(
            json!({"event":"asr_started","engine":started.engine,"source":source.label(),"warmed":started.warmed,"vad_tail_ms":tail,
                "speech_tail_ms":started.speech_tail_ms}),
        )?;
        chat.set_visual_state(VoiceState::Recognizing)?;
        Ok(true)
    }

    async fn complete_recognition(
        &mut self,
        chat: &mut Chat<'_>,
        tray: &Tray,
        trace: &mut Trace,
        models: &mut Models,
    ) -> AudioResult<()> {
        let Some(mut completion) = self.audio.poll().await else {
            return Ok(());
        };
        completion.check_app_request(&models.actions);
        let active = completion.metadata;
        if let Some(rejection) = completion.rejection {
            trace.event(json!({
                "event": "asr_rejected",
                "source": active.source.label(),
                "reason": rejection.label(),
            }))?;
            // An explicit rejection must not start the empty-result listening window.
            if active.wake_check || active.source == InputSource::Wake {
                return self.reject_wake(chat);
            }
            if matches!(active.source, InputSource::RightAlt | InputSource::Capsule) {
                self.clear_input();
                chat.transcript("");
                let message = "Не удалось точно распознать команду. Повторите действие и название приложения.";
                if !chat.is_active() {
                    chat.set_visual_state(VoiceState::Idle)?;
                    chat.show_outcome(VoiceState::Error, message);
                }
                models.feedback.set(message);
                return Ok(());
            }
        }
        let result = completion.result;
        let text = match result {
            Ok((text, fast)) if active.wake_check => {
                if fast {
                    trace.event(json!({"event":"asr_short_confirmed"}))?;
                }
                let command = strip_wake_word(&text).or_else(|| {
                    steam_wake_candidate(&text)
                        .filter(|command| models.actions.custom.command(command).is_none())
                        .filter(|command| models.actions.steam_deadlock_request(command).is_some())
                });
                let Some(command) = command else {
                    if text.is_empty() {
                        self.audio.set_wake_prefix(active.wake_prefix);
                        return self.resume_wake(chat, trace, true);
                    }
                    trace.event(json!({"event":"wake_rejected_by_whisper"}))?;
                    if self.audio.backlog_has_voice() || !active.wake_prefix.is_empty() {
                        self.audio.set_wake_prefix(active.wake_prefix);
                        return self.resume_wake(chat, trace, true);
                    }
                    return self.reject_wake(chat);
                };
                normalize_voice_text(command, active.mode)
            }
            Ok((text, fast)) => {
                if fast {
                    let event = if active.source == InputSource::RightAlt {
                        "asr_windows_recovered"
                    } else {
                        "asr_short_confirmed"
                    };
                    trace.event(json!({"event":event}))?;
                }
                normalize_voice_text(&text, active.mode)
            }
            Err(error) => {
                trace.event(json!({"event":"asr_error","engine":active.engine,"source":active.source.label(),"error":error}))?;
                self.clear_input();
                chat.transcript("");
                chat.set_input_level(&[0; lex_audio::speech::FRAME]);
                let message = format!("Не удалось распознать речь ({}). Повторите фразу или введите команду в главном окне Lex.", active.engine);
                if !chat.is_active() {
                    chat.set_visual_state(VoiceState::Idle)?;
                    chat.show_outcome(VoiceState::Error, &message);
                }
                models.feedback.set(&message);
                tray.notify("LEX · Распознавание речи", &message);
                return Ok(());
            }
        };
        trace.event(
            json!({"event":"asr_finished","source":active.source.label(),"has_speech":!text.is_empty()}),
        )?;
        if active.wake_check && text.is_empty() {
            return self.resume_wake(chat, trace, false);
        }
        if active.wake_check {
            self.audio.clear_backlog();
        }
        self.submit_recognition(
            chat,
            trace,
            models,
            active.mode,
            active.source,
            text,
            active.tail,
        )
    }

    fn reject_wake(&mut self, chat: &mut Chat<'_>) -> AudioResult<()> {
        self.targets = InputTargets::default();
        self.audio.clear_backlog();
        chat.set_visual_state(VoiceState::Idle)
    }

    fn resume_wake(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        provisional: bool,
    ) -> AudioResult<()> {
        let signal_wake = self.audio.ready_for_wake_command(provisional);
        let backlog = self.audio.take_backlog();
        trace.event(json!({"event":"wake_followup","buffered_frames":backlog.len(),"provisional":provisional}))?;
        self.audio.prepare_followup(provisional);
        self.input = Input::Followup(Instant::now() + FOLLOWUP);
        chat.set_visual_state(VoiceState::Listening)?;
        self.replay_backlog = backlog;
        if signal_wake {
            crate::cues::Cue::Wake.play();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_recognition(
        &mut self,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        models: &mut Models,
        mode: VoiceMode,
        source: InputSource,
        mut text: String,
        tail: u64,
    ) -> AudioResult<()> {
        if mode == VoiceMode::Command && source.addresses_lex() {
            if self.voice_session && ends_voice_session(&text) {
                self.clear_input();
                models.execution.scenarios().clear_document();
                models.follow_folder = None;
                chat.transcript("");
                chat.set_visual_state(VoiceState::Idle)?;
                chat.show_visual_result("Голосовая сессия завершена.");
                trace.event(json!({"event":"voice_session_ended","reason":"voice"}))?;
                return Ok(());
            }
            if source == InputSource::VoiceSession {
                if let Some(command) = strip_wake_word(&text) {
                    self.targets.expected_directory = None;
                    self.explorer_followup = None;
                    text = normalize_voice_text(command, mode);
                }
                if text.trim().is_empty() {
                    chat.set_visual_state(VoiceState::Idle)?;
                    if self.targets.expected_directory.is_some() {
                        chat.show_outcome(
                            VoiceState::Error,
                            "Не удалось распознать команду. Повторите её.",
                        );
                    }
                    return Ok(());
                }
            } else if !text.trim().is_empty()
                && !self.voice_session
                && models.user.input().voice_session_seconds() > 0
            {
                self.voice_session = true;
                trace.event(json!({"event":"voice_session_started"}))?;
            }
        }
        let shown = dictation_text(&text, mode);
        if mode == VoiceMode::Dictate {
            models.sections.dictation_transcript(&shown);
        }
        if !text.trim().is_empty() {
            let corrected = chat.final_transcript(&shown);
            trace.event(json!({"event":"transcript_final","characters":shown.chars().count(),"corrected":corrected}))?;
        }
        let targets = std::mem::take(&mut self.targets);
        if mode == VoiceMode::Command && source == InputSource::ExplorerFollowup {
            let explicit = strip_wake_word(&text);
            if explicit.is_none()
                && !crate::explorer_control::is_stop(&text, true)
                && (!targets
                    .window
                    .and_then(system_control::Window::foreground_handle)
                    .is_some_and(crate::explorer_control::is_explorer)
                    || crate::file_intents::parse_open(&text).is_none())
            {
                return chat.set_visual_state(VoiceState::Idle);
            }
            if let Some(command) = explicit.filter(|command| !command.is_empty()) {
                let mut targets = targets;
                targets.expected_directory = None;
                self.targets = targets;
                return self.submit_recognition(
                    chat,
                    trace,
                    models,
                    mode,
                    InputSource::Wake,
                    normalize_voice_text(command, mode),
                    tail,
                );
            }
        }
        if mode == VoiceMode::Command {
            return models.submit(chat, trace, source, text, tail, targets);
        }
        if text.trim().is_empty() {
            chat.set_visual_state(VoiceState::Idle)?;
            chat.show_outcome(VoiceState::Error, "Речь не распознана");
        } else if mode == VoiceMode::Selection {
            if let Some(selection) = self.selection.take() {
                models.edit_selection(chat, text, selection)?;
            }
        } else if let (VoiceMode::Write, Some(target)) = (mode, targets.dictation) {
            models.execution.submit(Request {
                selection: None,
                writing_target: Some(target),
                text: format!("Подготовь текст по запросу ниже. Верни только готовый текст для вставки, без вступления или комментариев. Запрос: {text}"),
                since: Instant::now(),
                input_tail_ms: tail,
            });
            chat.set_visual_state(VoiceState::Thinking)?;
        } else {
            let (status, outcome) = insertion(targets.dictation, &shown);
            chat.set_visual_state(VoiceState::Idle)?;
            chat.show_outcome(outcome, &status);
            trace.event(json!({"event":"dictation_result","ok":outcome == VoiceState::Success}))?;
            if outcome == VoiceState::Success {
                crate::cues::Cue::Complete.play();
            }
        }
        Ok(())
    }

    fn can_prepare_voice(&self, models: &mut Models) -> bool {
        !models.execution.has_pending()
            && self.selection_capture.is_none()
            && (!models.execution.scenarios().busy()
                || models.execution.scenarios().running_explorer())
            && !models.execution.screen().busy()
            && !models.execution.web().busy()
    }

    fn stop_turn(&self, chat: &Chat<'_>, models: &mut Models) -> Option<u64> {
        if matches!(self.input, Input::Waiting)
            && self.wake_enabled
            && self.audio.available()
            && !self.audio.busy()
            && self.can_prepare_voice(models)
        {
            chat.stop_turn(models.user.input().interrupt_in_headphones)
        } else {
            None
        }
    }
    fn feed_captured(
        &mut self,
        chat: &mut Chat<'_>,
        models: &mut Models,
        captured: Instant,
    ) -> AudioResult<()> {
        if !self.audio.available() {
            return Ok(());
        }
        let listen_for_stop = self.stop_turn(chat, models);
        if self.monitoring_stop != listen_for_stop {
            // A partial utterance from one mode must not authorize input in the other.
            self.audio.reset_utterance();
            self.monitoring_stop = listen_for_stop;
        }
        self.audio.note_frame(captured);
        if let Some(turn) = listen_for_stop {
            // Wake detection requires the name and cannot hear a standalone STOP.
            self.audio.request(self.audio.frame_operation(false))?;
            self.pending_voice = Some(VoiceWork::StopSpeech(turn));
            return Ok(());
        }
        if self.audio.checking_wake() {
            self.audio.buffer_wake(captured);
            return Ok(());
        }
        if matches!(
            chat.visual_state(),
            VoiceState::Wake | VoiceState::Listening
        ) {
            let level = chat.set_input_level(self.audio.frame());
            if matches!(
                self.input,
                Input::Held {
                    mode: VoiceMode::Dictate,
                    ..
                }
            ) {
                models.sections.dictation_level(level);
            }
        }
        let wake = match self.input {
            Input::Held { .. } => {
                self.audio.record_frame();
                false
            }
            Input::CursorStop | Input::Followup(_) | Input::Session(_) => {
                self.audio.record_followup_frame();
                false
            }
            Input::Waiting
                if !self.audio.busy()
                    && self.wake_enabled
                    && self.can_prepare_voice(models)
                    && chat.available_for_wake() =>
            {
                true
            }
            Input::Waiting => return Ok(()),
        };
        let operation = if matches!(
            self.input,
            Input::Held {
                mode: VoiceMode::Dictate,
                ..
            }
        ) {
            self.audio.dictation_frame_operation()
        } else {
            self.audio.frame_operation(wake)
        };
        self.audio.request(operation)?;
        self.pending_voice = Some(VoiceWork::Feed);
        Ok(())
    }

    async fn apply_acoustic(
        &mut self,
        output: AcousticOutput,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        models: &mut Models,
    ) -> AudioResult<()> {
        match (self.pending_voice.take(), output) {
            (Some(VoiceWork::Finish { text, mode, auto }), AcousticOutput::Finished(part)) => {
                self.finish_voice(chat, trace, models, text, part, mode, auto)
            }
            (Some(VoiceWork::StopSpeech(turn)), AcousticOutput::Speech(events, _))
                if self.stop_turn(chat, models) == Some(turn)
                    && events.iter().any(is_confirmed_stop) =>
            {
                let qpc = Trace::qpc();
                chat.mute_output();
                let mute_requested_qpc = Trace::qpc();
                self.reset_input();
                let recorded = trace.event(json!({"event":"voice_stop_recognized","turn":turn,
                    "qpc":qpc,"mute_requested_qpc":mute_requested_qpc,
                    "generating":chat.generating(),"playing":chat.playing()}));
                models.stop_request(chat, trace).await?;
                recorded.map_err(Into::into)
            }
            (Some(VoiceWork::Feed), AcousticOutput::Speech(events, audio_ms)) => {
                self.apply_speech(events, audio_ms, chat, trace, models)
            }
            (Some(VoiceWork::Feed), AcousticOutput::Wake(event, processing_ms))
                if matches!(self.input, Input::Waiting)
                    && chat.available_for_wake()
                    && self.wake_enabled
                    && self.can_prepare_voice(models) =>
            {
                self.apply_wake(event, processing_ms, chat, trace, models)
            }
            (Some(VoiceWork::Feed), AcousticOutput::Wake(..)) => {
                self.reset_input();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn apply_speech(
        &mut self,
        events: Vec<Event>,
        audio_ms: u64,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        models: &mut Models,
    ) -> AudioResult<()> {
        let in_session = matches!(self.input, Input::Session(_));
        match &mut self.input {
            Input::Held {
                text,
                mode,
                auto,
                silence,
                ..
            } => {
                for event in events {
                    match event {
                        Event::Partial { text: part, .. } => {
                            show_partial(chat, trace, &models.sections, text, &part, *mode)?
                        }
                        Event::Final { text: part, .. } => {
                            append(text, &part);
                            show_partial(chat, trace, &models.sections, text, "", *mode)?;
                            if *auto {
                                if *mode == VoiceMode::Dictate {
                                    self.finish_requested |=
                                        !self.dictation_paused && !self.dictation_manual;
                                } else if *mode != VoiceMode::Dictate {
                                    *silence = Some(Instant::now() + AUTO_INPUT_TAIL);
                                }
                            }
                        }
                        Event::SpeechStart { .. } if *auto => *silence = None,
                        _ => {}
                    }
                }
            }
            Input::CursorStop => {
                if models.execution.cursor.active()
                    && events.iter().any(|event| {
                        matches!(event,
                        Event::Final { text, .. } if crate::cursor::is_stop(text))
                    })
                {
                    self.reset_input();
                    models.stop_requested = true;
                    trace.event(json!({"event":"cursor_stop_recognized"}))?;
                }
            }
            Input::Followup(deadline) | Input::Session(deadline) => {
                for event in events {
                    match event {
                        Event::SpeechStart { onset_ms, .. } => {
                            self.targets = InputTargets::capture();
                            if in_session {
                                chat.set_visual_state(VoiceState::Listening)?;
                            }
                            *deadline = Instant::now() + Duration::from_secs(16);
                            let keep =
                                audio_ms.saturating_sub(onset_ms.saturating_sub(160)) as usize * 16;
                            self.audio.trim_recording(keep);
                        }
                        Event::Partial { text, .. } => show_partial(
                            chat,
                            trace,
                            &models.sections,
                            "",
                            &text,
                            VoiceMode::Command,
                        )?,
                        Event::Final {
                            text,
                            audio_ms,
                            last_active_ms,
                            ..
                        } => {
                            let pcm = self.audio.take_recording();
                            let mut targets = std::mem::take(&mut self.targets);
                            let scope = self.explorer_followup.take();
                            if let Some((window, directory)) = scope.as_ref() {
                                if Some(*window) == targets.window
                                    && window.foreground_handle().is_some()
                                {
                                    targets.expected_directory = Some(directory.clone());
                                } else if !in_session {
                                    trace.event(json!({"event":"explorer_followup_rejected","reason":"window_changed"}))?;
                                    self.clear_input();
                                    return chat.set_visual_state(VoiceState::Idle);
                                }
                            }
                            let source = if in_session {
                                InputSource::VoiceSession
                            } else if scope.is_some() {
                                InputSource::ExplorerFollowup
                            } else {
                                InputSource::Wake
                            };
                            let markers = self.audio.markers();
                            let wake_prefix = self.audio.take_wake_prefix();
                            self.reset_input();
                            if in_session && targets.expected_directory.is_some() {
                                self.explorer_followup = scope;
                            }
                            self.audio.restore_markers(markers);
                            self.audio.set_wake_prefix(wake_prefix);
                            self.targets = targets;
                            let tail = audio_ms.saturating_sub(last_active_ms);
                            let engine = if source == InputSource::ExplorerFollowup
                                && models
                                    .local
                                    .parakeet()
                                    .is_some_and(|worker| matches!(worker.status(), Some(Ok(_))))
                            {
                                lex_audio::asr::Engine::Parakeet
                            } else {
                                lex_audio::asr::Engine::Whisper
                            };
                            if self.start_recognition(
                                chat,
                                trace,
                                models,
                                engine,
                                pcm,
                                &text,
                                source,
                                tail,
                                false,
                                false,
                                None,
                                VoiceMode::Command,
                            )? {
                                return Ok(());
                            }
                            if self.audio.take_provisional() {
                                self.targets = InputTargets::default();
                                return chat.set_visual_state(VoiceState::Idle);
                            }
                            return self.submit_recognition(
                                chat,
                                trace,
                                models,
                                VoiceMode::Command,
                                source,
                                text,
                                tail,
                            );
                        }
                    }
                }
            }
            Input::Waiting => {}
        }
        Ok(())
    }

    fn apply_wake(
        &mut self,
        event: Option<WakeEvent>,
        processing_ms: f64,
        chat: &mut Chat<'_>,
        trace: &mut Trace,
        models: &mut Models,
    ) -> AudioResult<()> {
        match event {
            Some(WakeEvent::Preview { partial }) => {
                self.targets = InputTargets::capture();
                chat.set_visual_state(VoiceState::Wake)?;
                show_partial(
                    chat,
                    trace,
                    &models.sections,
                    "",
                    &partial,
                    VoiceMode::Command,
                )?;
            }
            Some(WakeEvent::Partial { text }) => {
                show_partial(chat, trace, &models.sections, "", &text, VoiceMode::Command)?;
            }
            Some(WakeEvent::Rejected) => {
                self.targets = InputTargets::default();
                chat.set_visual_state(VoiceState::Idle)?;
            }
            Some(WakeEvent::Matched {
                text,
                vad_tail_ms,
                command_reused,
                preview_only,
                command_offset,
                pcm,
            }) => {
                trace.event(
                            json!({"event":"wake_matched","same_utterance":!text.is_empty(),
                                "command_reused":command_reused,"preview_only":preview_only,"frame_processing_ms":processing_ms,
                                "audio_ms":pcm.len() / 16,"command_offset_ms":command_offset.map(|offset| offset / 16)}),
                        )?;
                if self.targets.screen.is_none() && self.targets.window.is_none() {
                    self.targets = InputTargets::capture();
                }
                let confirmed_command = !preview_only && command_offset.is_some();
                if confirmed_command
                    && command_reused
                    && models.actions.can_answer_spoken_time(&text)
                {
                    return self.submit_recognition(
                        chat,
                        trace,
                        models,
                        VoiceMode::Command,
                        InputSource::Wake,
                        text,
                        vad_tail_ms,
                    );
                }
                if confirmed_command && models.actions.custom.command(&text).is_none() {
                    if let Some(command) = crate::cursor::confirmed_wake_command(&text) {
                        if models.actions.custom.command(&command).is_none() {
                            trace.event(json!({"event":"cursor_command_acoustic"}))?;
                            return self.submit_recognition(
                                chat,
                                trace,
                                models,
                                VoiceMode::Command,
                                InputSource::Wake,
                                command,
                                vad_tail_ms,
                            );
                        }
                    }
                }
                if !preview_only
                    && command_reused
                    && crate::scenario_service::ContextCommand::parse(&text).is_some()
                {
                    trace.event(json!({"event":"command_context_acoustic"}))?;
                    return self.submit_recognition(
                        chat,
                        trace,
                        models,
                        VoiceMode::Command,
                        InputSource::Wake,
                        text,
                        vad_tail_ms,
                    );
                }
                if !preview_only
                    && models.explorer_context(self.targets.window)
                    && crate::explorer_control::is_stop(&text, true)
                {
                    return self.submit_recognition(
                        chat,
                        trace,
                        models,
                        VoiceMode::Command,
                        InputSource::Wake,
                        "стоп".into(),
                        vad_tail_ms,
                    );
                }
                // A joined command gets Accepted only after the name is verified.
                if self.start_recognition(
                    chat,
                    trace,
                    models,
                    lex_audio::asr::Engine::Whisper,
                    pcm,
                    &text,
                    InputSource::Wake,
                    vad_tail_ms,
                    true,
                    !preview_only,
                    command_offset,
                    VoiceMode::Command,
                )? {
                    return Ok(());
                }
                if preview_only {
                    return chat.set_visual_state(VoiceState::Idle);
                }
                if text.is_empty() {
                    return self.resume_wake(chat, trace, false);
                } else {
                    self.submit_recognition(
                        chat,
                        trace,
                        models,
                        VoiceMode::Command,
                        InputSource::Wake,
                        text,
                        vad_tail_ms,
                    )?;
                }
            }
            None => {}
        }
        Ok(())
    }
}

fn insertion(target: Option<Target>, text: &str) -> (String, VoiceState) {
    match target
        .ok_or_else(|| io::Error::other("Выберите поле ввода и повторите."))
        .and_then(|target| target.type_text(text))
    {
        Ok(()) => ("Текст отправлен в поле ввода".into(), VoiceState::Success),
        Err(error) => (error.to_string(), VoiceState::Error),
    }
}

fn dictation_text(text: &str, mode: VoiceMode) -> std::borrow::Cow<'_, str> {
    use crate::spoken_numbers::for_dictation;

    if mode == VoiceMode::Dictate {
        return for_dictation(text).into();
    }
    if mode == VoiceMode::Command {
        let spoken = strip_wake_word(text).unwrap_or(text).trim_start();
        if let Some((verb, body)) = spoken.split_once(' ') {
            if crate::actions::is_dictation_verb(&verb.to_lowercase()) {
                let prefix = &text[..text.len() - body.len()];
                return format!("{prefix}{}", for_dictation(body)).into();
            }
        }
    }
    text.into()
}

#[cfg(test)]
#[test]
fn spoken_punctuation_separates_numbers_outside_commands() {
    let mode = VoiceMode::Dictate;
    let heard = normalize_voice_text(" Двадцать, пять. ", mode);
    assert_eq!(dictation_text(&heard, mode), "20, 5.");
    for mode in [VoiceMode::Dictate, VoiceMode::Write, VoiceMode::Selection] {
        assert_eq!(normalize_voice_text(" Привет, мир! ", mode), "Привет, мир!");
        assert_eq!(
            normalize_voice_text("Важно: позвонить", mode),
            "Важно: позвонить"
        );
    }
    let mode = VoiceMode::Command;
    let command = normalize_voice_text("Продиктуй, двадцать, пять.", mode);
    assert_eq!(dictation_text(&command, mode), "Продиктуй 20, 5.");
}

#[cfg(test)]
#[test]
fn dictation_formats_numbers_in_mode_and_explicit_voice_command() {
    let text = "Архив две тысячи двадцать шесть";
    assert_eq!(dictation_text(text, VoiceMode::Dictate), "Архив 2026");
    assert_eq!(dictation_text(text, VoiceMode::Command), text);
    assert_eq!(dictation_text(text, VoiceMode::Write), text);
    assert_eq!(
        dictation_text("Продиктуй двадцать две папки", VoiceMode::Command),
        "Продиктуй 22 папки"
    );
    assert_eq!(
        dictation_text("Лекс, напиши двадцать две папки", VoiceMode::Command),
        "Лекс, напиши 22 папки"
    );
}

#[cfg(test)]
#[test]
#[ignore = "requires an isolated foreground Windows text field"]
fn windows_dictation_inserts_numbers_into_focused_field() {
    let pid: u32 = std::env::var("LEX_DICTATION_QA_PID")
        .unwrap()
        .parse()
        .unwrap();
    let target = Target::capture().expect("focus the isolated test field");
    assert_eq!(target.process_id(), pid);

    let text = dictation_text("Архив две тысячи двадцать шесть. ", VoiceMode::Dictate);
    assert!(matches!(
        insertion(Some(target), &text).1,
        VoiceState::Success
    ));

    let profile = crate::test_profile::TestProfile::new();
    let mut actions = Actions::open(profile.path()).unwrap();
    let command = dictation_text("Продиктуй двадцать две папки", VoiceMode::Command);
    assert_eq!(
        actions.run(&command, Some(target)).as_deref(),
        Some("Текст введён.")
    );
}

fn show_partial(
    chat: &Chat<'_>,
    trace: &mut Trace,
    workspace: &workspace::View,
    committed: &str,
    partial: &str,
    mode: VoiceMode,
) -> AudioResult<()> {
    let mut text = committed.to_owned();
    append(&mut text, partial);
    let text = dictation_text(&text, mode);
    if mode == VoiceMode::Dictate {
        workspace.dictation_transcript(&text);
    }
    if !text.is_empty() && chat.transcript(&text) {
        trace.event(json!({"event":"transcript_partial","characters":text.chars().count()}))?;
    }
    Ok(())
}

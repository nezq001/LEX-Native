//! Sequential user-scenario execution, independent of UI, tray and conversations.
use crate::{
    actions::{Actions, Target},
    clipboard,
    custom_commands::{Entry, Step},
    explorer_control, system_control, system_intents,
};
use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;

enum JobResult {
    Text(String),
    DocumentClosed(String, Option<explorer_control::ReturnPoint>),
    Explorer(explorer_control::Outcome),
    Steam(crate::steam::Outcome),
}

pub(crate) struct Run {
    title: String,
    active: Option<crate::system_control::Window>,
    pub target: Option<crate::actions::Target>,
    pub quiet: bool,
    pub repeat_read: Option<&'static str>,
    pub interactive_file: bool,
    pub expected_directory: Option<std::path::PathBuf>,
    wait_for_directory: bool,
    explorer: bool,
    show_clipboard: bool,
    job: Option<tokio::task::JoinHandle<io::Result<JobResult>>>,
    cancelled: Arc<AtomicBool>,
    remaining: std::vec::IntoIter<Step>,
    results: Vec<String>,
    resume: Instant,
    pause: Option<Duration>,
    count: usize,
    step_labels: Vec<&'static str>,
    started_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Running,
    Done,
    Failed,
    Cancelled,
    Clarification,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Steps {
    pub title: String,
    pub labels: Vec<&'static str>,
    pub results: Vec<String>,
    pub started: usize,
    pub stage: Stage,
    started_at: Instant,
    finished_at: Option<Instant>,
}

impl Steps {
    pub(crate) fn elapsed_seconds(&self) -> u64 {
        self.finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started_at)
            .as_secs()
    }
}

fn step_label(step: &Step) -> &'static str {
    match step {
        Step::Deadlock(_) => "Действие Deadlock",
        Step::Open(_) => "Открыть приложение",
        Step::Close(_) => "Закрыть приложение",
        Step::Site(_) => "Открыть сайт",
        Step::Note(_) => "Добавить заметку",
        Step::Task(_) => "Добавить задачу",
        Step::Speak(_) => "Подготовить ответ",
        Step::Wait(_) => "Пауза",
        Step::System(system_intents::Action::Power(_)) => "Управление питанием",
        Step::System(system_intents::Action::Clipboard(_)) => "Буфер обмена",
        Step::System(system_intents::Action::Explorer(_)) => "Действие в Проводнике",
        Step::System(system_intents::Action::File(_)) => "Файлы и папки",
        Step::System(_) => "Системное действие",
    }
}

impl Run {
    pub fn from_entry(
        entry: &Entry,
        active: Option<system_control::Window>,
        target: Option<Target>,
    ) -> io::Result<Self> {
        let mut run = Self::new(entry.title.clone(), entry.steps()?, active);
        run.target = target;
        Ok(run)
    }

    pub(crate) fn return_to_explorer(point: explorer_control::ReturnPoint) -> Self {
        let mut run = Self::new(String::new(), Vec::new(), None);
        run.quiet = true;
        run.start_job(move |cancelled| point.go_back(cancelled).map(JobResult::Explorer));
        run
    }

    fn close_document(
        tab: Option<crate::document_window::Tab>,
        return_point: Option<explorer_control::ReturnPoint>,
    ) -> Self {
        let mut run = Self::new(String::new(), Vec::new(), None);
        run.quiet = true;
        run.start_job(move |cancelled| {
            tab.ok_or_else(|| {
                io::Error::other("Не удалось подтвердить вкладку открытого документа.")
            })?
            .close(cancelled)
            .map(|text| JobResult::DocumentClosed(text, return_point))
        });
        run
    }

    pub fn new(
        title: String,
        steps: Vec<Step>,
        active: Option<crate::system_control::Window>,
    ) -> Self {
        let explorer = matches!(
            steps.as_slice(),
            [Step::System(system_intents::Action::Explorer(_))]
        );
        let step_labels = if title.is_empty() {
            Vec::new()
        } else {
            steps.iter().map(step_label).collect()
        };
        Self {
            title,
            active,
            target: None,
            quiet: explorer,
            repeat_read: None,
            interactive_file: false,
            expected_directory: None,
            wait_for_directory: false,
            explorer,
            show_clipboard: false,
            job: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            count: steps.len(),
            step_labels,
            started_at: Instant::now(),
            remaining: steps.into_iter(),
            results: Vec::new(),
            resume: Instant::now(),
            pause: None,
        }
    }

    fn start_job(
        &mut self,
        perform: impl FnOnce(&AtomicBool) -> io::Result<JobResult> + Send + 'static,
    ) {
        let cancelled = self.cancelled.clone();
        self.job = Some(tokio::task::spawn_blocking(move || {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Отменено"));
            }
            perform(&cancelled)
        }));
    }

    fn explorer_work(&self) -> bool {
        self.explorer || self.interactive_file
    }

    fn step_snapshot(&self, stage: Stage) -> Option<Steps> {
        (!self.step_labels.is_empty()).then(|| Steps {
            title: self.title.clone(),
            labels: self.step_labels.clone(),
            results: self.results.clone(),
            started: self.count - self.remaining.len(),
            stage,
            started_at: self.started_at,
            finished_at: (stage != Stage::Running).then(Instant::now),
        })
    }

    fn progress_report(&self) -> String {
        self.report(&format!(
            "завершено шагов {}/{}",
            self.results.len(),
            self.count
        ))
    }

    fn report(&self, completion: &str) -> String {
        let mut result = format!("{} — {completion}", self.title);
        for (i, line) in self.results.iter().enumerate() {
            result.push_str(&format!("\n{}. {line}", i + 1));
        }
        result
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(job) = &self.job {
            job.abort();
        }
    }
}

pub(crate) struct Context<'a> {
    pub actions: &'a mut Actions,
    pub clipboard: &'a clipboard::Service,
    pub power: &'a mut crate::power_service::Service,
    pub profile: &'a Path,
    pub clipboard_owner: HWND,
}

pub(crate) enum Event {
    Progress(String),
    SystemControl(Result<String, String>),
    PowerRequested(String),
    PowerCancelled,
    OrganizerChanged,
    Finished {
        report: String,
        success: bool,
        show_clipboard: bool,
        quiet: bool,
        clarification: bool,
        follow_folder: Option<std::path::PathBuf>,
        repeat_read: Option<&'static str>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ContextCommand {
    Clear,
    RepeatRead,
}

impl ContextCommand {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match crate::custom_commands::key(text).as_str() {
            "забудь контекст команд"
            | "очисти контекст команд"
            | "очистить контекст команд"
            | "сбрось контекст команд"
            | "сбросить контекст команд"
            | "очисти контекст"
            | "сбрось контекст" => Some(Self::Clear),
            "повтори последнюю команду"
            | "повтори последнее действие"
            | "повтори команду"
            | "выполни еще раз" => Some(Self::RepeatRead),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Service {
    run: Option<Run>,
    last_steps: Option<Steps>,
    explorer_selection: Option<ExplorerSelection>,
    last_read: Option<(&'static str, Instant)>,
    last_document: Option<DocumentContext>,
    explorer_return: Option<explorer_control::ReturnPoint>,
}

struct DocumentContext {
    tab: Option<crate::document_window::Tab>,
    return_point: Option<explorer_control::ReturnPoint>,
    opened_at: Instant,
}

struct ExplorerSelection {
    window: system_control::Window,
    awaiting: bool,
}

impl Service {
    pub fn busy(&self) -> bool {
        self.run.is_some()
    }

    pub(crate) fn take_document(&mut self, now: Instant) -> Option<Run> {
        self.last_document
            .take()
            .filter(|doc| now.saturating_duration_since(doc.opened_at) <= Duration::from_secs(60))
            .map(|doc| Run::close_document(doc.tab, doc.return_point))
    }

    pub(crate) fn take_explorer_return(&mut self) -> Option<Run> {
        self.explorer_return.take().map(Run::return_to_explorer)
    }

    pub(crate) fn clear_document(&mut self) {
        self.last_document = None;
        self.explorer_return = None;
    }

    pub(crate) fn clear_command_context(&mut self) {
        self.clear_document();
        self.explorer_selection = None;
        self.forget_read();
    }

    pub(crate) fn remember_read(&mut self, phrase: &'static str, now: Instant) {
        self.last_read = Some((phrase, now));
    }

    pub(crate) fn forget_read(&mut self) {
        self.last_read = None;
        if let Some(run) = &mut self.run {
            run.repeat_read = None;
        }
    }

    pub(crate) fn take_recent_read(&mut self, now: Instant) -> Option<&'static str> {
        self.last_read.take().and_then(|(phrase, recorded)| {
            (now.saturating_duration_since(recorded) <= Duration::from_secs(600)).then_some(phrase)
        })
    }

    pub(crate) fn running_explorer(&self) -> bool {
        self.run.as_ref().is_some_and(Run::explorer_work)
    }

    pub(crate) fn awaiting_explorer(&self) -> bool {
        self.running_explorer()
            || self
                .explorer_selection
                .as_ref()
                .is_some_and(|selection| selection.awaiting)
    }

    pub(crate) fn cancel_explorer(&mut self) -> &'static str {
        let awaiting_name = self
            .explorer_selection
            .as_mut()
            .is_some_and(|selection| std::mem::replace(&mut selection.awaiting, false));
        if self.running_explorer() {
            let run = self.run.take().expect("running explorer");
            let dispatched = run.job.is_some();
            self.remember_steps(&run, Stage::Cancelled);
            if dispatched {
                "Отмена запрошена. Уже переданное действие Проводника может завершиться."
            } else {
                "Действие Проводника отменено."
            }
        } else if awaiting_name {
            "Выбор папки отменён."
        } else {
            "Нет действия Проводника для отмены."
        }
    }

    pub fn start(&mut self, mut run: Run) -> io::Result<String> {
        if self.busy() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "scenario already active",
            ));
        }
        let report = run.report("выполняется");
        self.last_steps = None;
        run.started_at = Instant::now();
        self.run = Some(run);
        Ok(report)
    }

    pub fn cancel(&mut self) -> Option<String> {
        self.run.take().map(|run| {
            self.remember_steps(&run, Stage::Cancelled);
            run.report(if run.job.is_some() {
                "остановлено. Уже отправленное Windows действие может завершиться."
            } else {
                "остановлено"
            })
        })
    }

    pub(crate) fn step_cursor(&self) -> Option<(usize, usize)> {
        self.run
            .as_ref()
            .filter(|run| !run.step_labels.is_empty())
            .map(|run| (run.count - run.remaining.len(), run.results.len()))
    }

    pub(crate) fn steps(&self) -> Option<Steps> {
        match &self.run {
            Some(run) => run.step_snapshot(Stage::Running),
            None => self.last_steps.clone(),
        }
    }

    fn remember_steps(&mut self, run: &Run, stage: Stage) {
        if let Some(steps) = run.step_snapshot(stage) {
            self.last_steps = Some(steps);
        }
    }

    pub async fn advance(&mut self, context: &mut Context<'_>, now: Instant) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(run) = self.run.as_mut() else {
            return events;
        };
        if now < run.resume {
            return events;
        }
        if let Some(duration) = run.pause.take() {
            run.results
                .push(format!("Пауза {:.2} с.", duration.as_secs_f64()));
        }
        if run.job.as_ref().is_some_and(|job| !job.is_finished()) {
            return events;
        }
        let mut success = true;
        let mut clarification = false;
        let mut follow_folder = None;
        let finished = if let Some(job) = run.job.take() {
            let result = job
                .await
                .map_err(io::Error::other)
                .and_then(|result| result);
            let result = result.map(|outcome| match outcome {
                JobResult::Text(text) => text,
                JobResult::DocumentClosed(text, point) => {
                    self.explorer_return = point;
                    text
                }
                JobResult::Explorer(outcome) => match outcome {
                    explorer_control::Outcome::Done(text) => text,
                    explorer_control::Outcome::OpenedFile(text, tab, return_point) => {
                        self.last_document = Some(DocumentContext {
                            tab,
                            return_point,
                            opened_at: now,
                        });
                        text
                    }
                    explorer_control::Outcome::Opened(text, directory) => {
                        if run.interactive_file && run.remaining.len() > 0 {
                            run.expected_directory = Some(directory);
                            run.wait_for_directory = true;
                        } else {
                            follow_folder = Some(directory);
                        }
                        text
                    }
                    explorer_control::Outcome::Selected(text) => {
                        if self
                            .explorer_selection
                            .as_ref()
                            .is_some_and(|selection| Some(selection.window) == run.active)
                        {
                            self.explorer_selection = None;
                        }
                        text
                    }
                    explorer_control::Outcome::Clarify(window, text) => {
                        self.explorer_selection = Some(ExplorerSelection {
                            window,
                            awaiting: true,
                        });
                        clarification = true;
                        text
                    }
                },
                JobResult::Steam(outcome) => context.actions.steam_finished(outcome),
            });
            events.push(Event::SystemControl(
                result.as_ref().cloned().map_err(|error| error.to_string()),
            ));
            match result {
                Ok(result) if clarification => Some(result),
                Ok(result) => {
                    run.results.push(result);
                    events.push(Event::Progress(run.progress_report()));
                    None
                }
                Err(error) => {
                    success = false;
                    Some(if run.quiet && error.kind() == io::ErrorKind::NotFound {
                        error.to_string()
                    } else if run.title.is_empty() {
                        format!("Не получилось. {error}")
                    } else {
                        run.report(&format!(
                            "ошибка на шаге {}/{}. {error}",
                            run.results.len() + 1,
                            run.count
                        ))
                    })
                }
            }
        } else {
            None
        };
        let report = if let Some(error) = finished {
            error
        } else {
            match run.remaining.next() {
                Some(Step::Deadlock(action)) => {
                    context.actions.steam_start(&action);
                    run.start_job(move |cancelled| {
                        crate::steam::perform(action, cancelled).map(JobResult::Steam)
                    });
                    return events;
                }
                Some(Step::Wait(duration)) => {
                    run.resume = now + duration;
                    run.pause = Some(duration);
                    return events;
                }
                Some(Step::Speak(text)) => {
                    run.results.push(text);
                    events.push(Event::Progress(run.progress_report()));
                    return events;
                }
                Some(Step::System(system_intents::Action::Power(action))) => {
                    let result = context.power.request(action, now);
                    match result {
                        Ok(result) => {
                            if result.cancelled {
                                events.push(Event::PowerCancelled);
                            }
                            let text = result.text;
                            events.push(Event::PowerRequested(text.clone()));
                            run.results.push(text);
                            events.push(Event::Progress(run.progress_report()));
                            return events;
                        }
                        Err(error) => {
                            success = false;
                            if run.title.is_empty() {
                                format!("Не получилось. {error}")
                            } else {
                                run.report(&format!(
                                    "ошибка на шаге {}/{}. {error}",
                                    run.results.len() + 1,
                                    run.count
                                ))
                            }
                        }
                    }
                }
                Some(Step::System(system_intents::Action::Clipboard(action))) => {
                    run.show_clipboard |=
                        matches!(action, clipboard::Action::Read | clipboard::Action::History);
                    let clipboard = (*context.clipboard).clone();
                    let target = run.target;
                    let owner = context.clipboard_owner;
                    run.start_job(move |_| {
                        let result = clipboard.perform(action, target, owner);
                        if let Err(error) = &result {
                            clipboard.report_error(error);
                        }
                        result.map(JobResult::Text)
                    });
                    return events;
                }
                Some(Step::System(system_intents::Action::Explorer(action))) => {
                    if matches!(action, explorer_control::Action::SelectFolder(_)) {
                        if let Some(window) = run.active {
                            // Keep stale selection locked until Explorer confirms a new choice.
                            self.explorer_selection = Some(ExplorerSelection {
                                window,
                                awaiting: true,
                            });
                        }
                    }
                    let awaiting_name = self
                        .explorer_selection
                        .as_ref()
                        .is_some_and(|selection| Some(selection.window) == run.active);
                    let active = run.active;
                    run.start_job(move |cancelled| {
                        explorer_control::perform(action, active, awaiting_name, cancelled)
                            .map(JobResult::Explorer)
                    });
                    return events;
                }
                Some(Step::System(system_intents::Action::File(
                    crate::file_intents::Action::Open(kind, target),
                ))) if run.interactive_file => {
                    let expected = run.expected_directory.take();
                    let active = run.active;
                    let profile = context.profile.to_path_buf();
                    let in_chain = run.wait_for_directory;
                    let final_step = run.remaining.len() == 0;
                    run.wait_for_directory = false;
                    run.start_job(move |cancelled| {
                        let active = match (in_chain, expected.as_deref()) {
                            (true, Some(directory)) => {
                                Some(explorer_control::wait_for_directory(directory, cancelled)?)
                            }
                            _ => active,
                        };
                        let outcome = crate::file_control::open_interactive(
                            kind,
                            target,
                            &profile,
                            active,
                            expected.as_deref(),
                            cancelled,
                        )?;
                        use explorer_control::Outcome;
                        let outcome = match outcome {
                            Outcome::Opened(text, directory) if final_step => {
                                match explorer_control::wait_for_directory(&directory, cancelled) {
                                    Ok(_) => Outcome::Opened(text, directory),
                                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                                        Outcome::Done(text)
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            other => other,
                        };
                        Ok(JobResult::Explorer(outcome))
                    });
                    return events;
                }
                Some(Step::System(action)) => {
                    let alias = match &action {
                        system_intents::Action::Window(_, Some(name)) => {
                            context.actions.system_alias(name)
                        }
                        _ => None,
                    };
                    let active = run.active;
                    let profile = context.profile.to_path_buf();
                    run.start_job(move |_| {
                        system_control::perform(action, active, alias, &profile)
                            .map(JobResult::Text)
                    });
                    return events;
                }
                Some(step) => match context.actions.custom_step(step) {
                    Ok(result) => {
                        run.results.push(result);
                        events.push(Event::OrganizerChanged);
                        events.push(Event::Progress(run.progress_report()));
                        return events;
                    }
                    Err(error) => {
                        success = false;
                        run.report(&format!(
                            "ошибка на шаге {}/{}. {error}",
                            run.results.len() + 1,
                            run.count
                        ))
                    }
                },
                None if run.title.is_empty() => run.results.join("\n"),
                None => run.report("выполнено"),
            }
        };
        let show_clipboard = run.show_clipboard;
        let quiet = run.quiet;
        let repeat_read = run.repeat_read.filter(|_| success && !clarification);
        let run = self.run.take().expect("finishing run");
        self.remember_steps(
            &run,
            if clarification {
                Stage::Clarification
            } else if success {
                Stage::Done
            } else {
                Stage::Failed
            },
        );
        events.push(Event::Finished {
            report,
            success,
            show_clipboard,
            quiet,
            clarification,
            follow_folder,
            repeat_read,
        });
        events
    }
}

#[cfg(test)]
mod tests;

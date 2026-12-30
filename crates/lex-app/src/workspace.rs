use crate::ui_theme::paint_workspace_wave;
#[path = "workspace_brand.rs"]
mod brand;
#[path = "workspace_media.rs"]
mod media;
#[path = "workspace_messages.rs"]
mod messages;
#[path = "workspace_organizer.rs"]
mod organizer;
#[path = "workspace_read_along.rs"]
mod read_along;
use crate::{
    button_motion, palette, popup_motion, profile,
    tray::{Command, UPDATE_READY},
    update_service::Service as Updater,
    workspace_navigation::Section,
};
use brand::{header_left, paint_brand};
use lex_capsule::motion::{elapsed, Spring, Tween, FAST};
use lex_llm::Message;
use std::{
    cell::Cell,
    collections::VecDeque,
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{
                DRAWITEMSTRUCT, EM_REPLACESEL, EM_SCROLLCARET, EM_SETLIMITTEXT, EM_SETSEL,
                ODS_DISABLED, ODS_FOCUS, ODS_SELECTED,
            },
            Input::KeyboardAndMouse::{
                EnableWindow, GetFocus, GetKeyState, IsWindowEnabled, SetFocus, VK_DOWN, VK_END,
                VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
};

const SEND: usize = 301;
const STOP_REPLY: usize = 439;
const COPY_REPLY: usize = 307;
const COPY_RESET_TIMER: usize = 8;
const NEW: usize = 302;
const PICK: usize = 303;
const COMPOSE_ADD: usize = 433;
const COMPOSE_COMMAND: usize = 434;
const COMMAND_MARK: &str = r#"<svg width="24" height="24" xmlns="http://www.w3.org/2000/svg"><path d="m8 20 8-16" stroke="black" stroke-width="1.75" stroke-linecap="round"/></svg>"#;
const COMPOSE_MENTION: usize = 435;
const DATE_APPLY: usize = 375;
const DATE_CLEAR: usize = 376;
const MUSIC_TOGGLE: usize = 379;
const MUSIC_PREVIOUS: usize = 382;
const MUSIC_NEXT: usize = 383;
const MUSIC_FAVORITE: usize = 413;
const MUSIC_SHUFFLE: usize = 551;
const MUSIC_REPEAT: usize = 552;
const MUSIC_METER: usize = 553;
const MUSIC_SEEK: usize = 555;
const DICTATION_TITLE: usize = 392;
const DICTATION_STATE: usize = 394;
const DICTATION_CONFIRM: usize = 414;
const DICTATION_CANCEL: usize = 415;
const MUSIC_TIMER: usize = 9;
const MENTION_TIMER: usize = 10;
const GOO_TIMER: usize = 11;
const HOME_STATUS_TIMER: usize = 12;
const DICTATION_LIVE_TIMER: usize = 13;
const DICTATION_COPY_TIMER: usize = 14;
const READ_ALONG_TIMER: usize = 15;
const CHAT_STATUS: usize = 306;
const GOO_TOGGLE: usize = 381;
const GOO_CLOSE: u32 = WM_APP + 26;
const HOME_STATUS: usize = 331;
const MENTION_LIST: usize = 380;
const MENTION_UPDATE: u32 = WM_APP + 24;
const MENTION_KEY: u32 = WM_APP + 25;
const NAV: [usize; 5] = [106, 109, 107, CUSTOM_COMMANDS, CLIPBOARD];
pub(crate) const SELECT_PAGE: u32 = WM_APP + 12;
pub(crate) const FOCUS_SECTION: u32 = WM_APP + 22;
pub(crate) const INLINE_NOTICE: u32 = WM_APP + 13;
const RESULT_EXPIRY: usize = 2;
const PALETTE_TIMER: usize = 3;
const INDICATOR_TIMER: usize = 5;
const DEVELOPER: usize = 106;
const SETTINGS: usize = 109;

fn tabs(developer: bool) -> &'static [usize] {
    if developer {
        &[HOME, CONVERSATION, TOOLS, GAMING, DEVELOPER, SETTINGS]
    } else {
        &[HOME, CONVERSATION, TOOLS, GAMING, SETTINGS]
    }
}

pub(crate) fn developer_visible(root: &Path) -> bool {
    profile::read(&root.join("developer-tab.json")).unwrap_or_default()
}
fn tools_body_left(client_width: i32) -> i32 {
    (client_width * 23 / 100).clamp(218, 288) + 20
}

fn tools_action_extra(client_width: i32) -> i32 {
    if client_width >= 860 {
        18
    } else {
        0
    }
}

fn organizer_list_height(rows: usize, available: i32) -> i32 {
    let row = organizer::ROW_HEIGHT;
    let needed = rows.max(1).saturating_mul(row as usize).saturating_add(2);
    needed.min(available.max(row) as usize) as i32
}

const NAV_HEIGHT: i32 = 50;
const NAV_RESERVE: i32 = 86;
const WORKSPACE_MIN_WIDTH: i32 = 710;
const WORKSPACE_MIN_HEIGHT: i32 = 665;
const COMPACT_CLIENT_HEIGHT: i32 = 610;

fn workspace_min_size(dpi: i32, work: RECT) -> SIZE {
    SIZE {
        cx: (WORKSPACE_MIN_WIDTH * dpi / 96).min((work.right - work.left).max(1)),
        cy: (WORKSPACE_MIN_HEIGHT * dpi / 96).min((work.bottom - work.top).max(1)),
    }
}

fn fit_workspace(bounds: RECT, work: RECT, dpi: i32) -> RECT {
    let min = workspace_min_size(dpi, work);
    let width = (bounds.right - bounds.left).clamp(min.cx, (work.right - work.left).max(1));
    let height = (bounds.bottom - bounds.top).clamp(min.cy, (work.bottom - work.top).max(1));
    let left = bounds
        .left
        .clamp(work.left, (work.right - width).max(work.left));
    let top = bounds
        .top
        .clamp(work.top, (work.bottom - height).max(work.top));
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn workspace_work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() }.then_some(info.rcWork)
}

fn fit_workspace_window(window: HWND, bounds: RECT, dpi: i32) {
    unsafe {
        let monitor = MonitorFromRect(&bounds, MONITOR_DEFAULTTONEAREST);
        let target =
            workspace_work_area(monitor).map_or(bounds, |work| fit_workspace(bounds, work, dpi));
        let _ = SetWindowPos(
            window,
            None,
            target.left,
            target.top,
            target.right - target.left,
            target.bottom - target.top,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}
pub(crate) const OPEN_PALETTE: u32 = WM_APP + 15;
const RAIL_NAVIGATE: u32 = WM_APP + 18;
const POSITION_REPLY_ACTIONS: u32 = WM_APP + 28;
const COMPOSER_REFLOW: u32 = WM_APP + 29;
pub(crate) const POWER_NOTICE: u32 = WM_APP + 14;

const HOME: usize = 320;
pub(crate) const CONVERSATION: usize = 322;
const OPEN_DICTATION: usize = 343;
const HISTORY: usize = 323;
const NEWS: usize = 324;
pub(crate) const HELP: usize = 325;
const ALL_HISTORY: usize = 326;
pub(crate) const CAPSULE_OPTIONS: usize = 342;
const WORK_MODES: usize = 327;
const ORGANIZER: usize = 328;
const GAMING: usize = 329;
pub(crate) const DOCUMENTS: usize = 359;
pub(crate) const CUSTOM_COMMANDS: usize = 360;
pub(crate) const CLIPBOARD: usize = 361;
pub(crate) const PALETTE: usize = 362;
const PALETTE_FIND: usize = 363;
const PALETTE_RESULTS: usize = 364;
const PALETTE_RUN: usize = 365;
const PALETTE_CLOSE: usize = 366;
const PALETTE_SEARCH_DIAMETER: i32 = 34;
const DETAILS: usize = 354;
const EDIT_DETAIL: usize = 355;
const FIRST_ACTION: usize = 356;
const SECOND_ACTION: usize = 357;
const THIRD_ACTION: usize = 358;
pub(crate) const UPDATES: usize = 388;
const CHECK_UPDATE: usize = 315;
const DICTATION_METER: usize = 389;
const DICTATION_COPY: usize = 390;
const DICTATION_SETTINGS: usize = 391;
const APPLY_UPDATE: usize = 316;
const TOOLS: usize = 368;
const TOOL_LIBRARY_CARD: usize = 436;
const ORGANIZER_DONE_ICON: usize = 438;
const GAME_PROCESS: usize = 385;
const GAME_CPU: usize = 386;
const GAME_GPU: usize = 387;
const GAME_RAM: usize = 490;
const GAME_VRAM: usize = 491;
const GAME_TEMP: usize = 492;
const GAME_FPS: usize = 493;
const GAME_LATEST: usize = 494;
const GAME_DETAILS: usize = 495;
const TOOLS_TOP_INSET: i32 = 24;
const QUICK_DICTATION: usize = 372;
const HEADER_NOTICE: usize = 410;
const HEADER_PROFILE: usize = 344;

use crate::ui_theme::{
    BG, BORDER, FOCUS, HOVER, MUTED, PRESSED, ROW_RADIUS, SPACING, SURFACE as FIELD, TEXT as FG,
};

#[derive(Debug)]
pub(crate) enum Input {
    Send(String),
    New,
    Select(usize),
    DictationToggle,
    DictationConfirm,
    DictationCancel,
    OrganizerRefresh,
    OrganizerAdd(String, bool),
    OrganizerComplete(u64),
    GameChoose,
    GameStop,
    GameAsk(String),
    Documents(crate::documents_page::Action),
    Custom(crate::commands_page::Action),
    Clipboard(crate::clipboard::Action),
}

#[derive(Clone, Default)]
pub(crate) struct View(
    Arc<Mutex<Snapshot>>,
    Arc<Mutex<Sections>>,
    pub crate::documents_page::View,
    pub crate::commands_page::View,
    pub crate::clipboard_page::View,
);

#[derive(Default)]
struct Sections {
    tts_enabled: Option<bool>,
    model: Option<crate::performance::Profile>,
    developer_tab: bool,
    organizer: organizer::Snapshot,
    gaming: String,
    gaming_load: crate::performance::Load,
    game_pid: Option<u32>,
    dictation_level: f32,
    dictation_available: Option<bool>,
    voice_ready: Option<bool>,
    dictation_active: bool,
    dictation_text: String,
    dictation_paused: bool,
    palette_apps: Vec<String>,
    palette_recent: Vec<String>,
    palette_revision: u64,
}

impl View {
    pub(crate) fn developer_tab(&self) -> bool {
        self.1.lock().is_ok_and(|s| s.developer_tab)
    }

    pub(crate) fn home_state(&self, tts: bool, model: Option<crate::performance::Profile>) {
        if let Ok(mut s) = self.1.lock() {
            s.tts_enabled = Some(tts);
            s.model = model;
        }
    }

    pub(crate) fn palette_apps(&self, apps: Vec<String>) {
        if let Ok(mut sections) = self.1.lock() {
            sections.palette_apps = apps;
            sections.palette_revision = sections.palette_revision.wrapping_add(1);
        }
    }

    pub(crate) fn organizer(&self, items: &[crate::actions::Item], notice: Option<String>) {
        if let Ok(mut sections) = self.1.lock() {
            if sections.organizer.items != items {
                sections.organizer.items = items.to_vec();
            }
            sections.organizer.notice = notice;
        }
    }

    fn organizer_notice(&self, message: String) {
        if let Ok(mut sections) = self.1.lock() {
            sections.organizer.notice = Some(message);
        }
    }

    pub(crate) fn voice_ready(&self, ready: bool) {
        if let Ok(mut sections) = self.1.lock() {
            sections.voice_ready = Some(ready);
        }
    }

    pub(crate) fn dictation_level(&self, level: f32) {
        if let Ok(mut sections) = self.1.lock() {
            sections.dictation_level = if level.is_finite() {
                level.clamp(0., 1.)
            } else {
                0.
            };
        }
    }

    pub(crate) fn dictation_available(&self, available: bool) {
        if let Ok(mut sections) = self.1.lock() {
            sections.dictation_available = Some(available);
        }
    }

    pub(crate) fn dictation_paused(&self, paused: bool) {
        if let Ok(mut sections) = self.1.lock() {
            sections.dictation_paused = paused;
            if paused {
                sections.dictation_level = 0.;
            }
        }
    }

    pub(crate) fn dictation_active(&self, active: bool) {
        if let Ok(mut sections) = self.1.lock() {
            sections.dictation_active = active;
            if !active {
                sections.dictation_level = 0.;
            }
        }
    }

    pub(crate) fn dictation_transcript(&self, text: &str) {
        if let Ok(mut sections) = self.1.lock() {
            sections.dictation_text.clear();
            sections.dictation_text.push_str(text);
        }
    }

    pub(crate) fn gaming_load(&self, load: crate::performance::Load) {
        if let Ok(mut sections) = self.1.lock() {
            sections.gaming_load = load;
        }
    }

    pub(crate) fn gaming_session(&self, pid: Option<u32>) {
        if let Ok(mut sections) = self.1.lock() {
            sections.game_pid = pid;
        }
    }

    pub(crate) fn gaming(&self, text: impl Into<String>) {
        if let Ok(mut sections) = self.1.lock() {
            sections.gaming = text.into();
        }
    }
}

#[derive(Clone, Default)]
struct Snapshot {
    revision: u64,
    active: Option<usize>,
    titles: Vec<String>,
    dates: Vec<Option<u64>>,
    transcript: String,
    speaker_marks: Vec<(i32, i32, bool)>,
    transcript_styles: Vec<messages::Span>,
    last_reply: String,
    draft: String,
    status: String,
    spoken: String,
    spoken_word: Option<Range<usize>>,
    queued: usize,
    busy: bool,
}

impl Snapshot {
    // The waiting indicator belongs to the view, never to history or a cancelled draft.
    fn displayed_draft(&self) -> &str {
        if self.busy && self.draft.is_empty() && self.speaker_marks.last().is_some_and(|row| !row.2)
        {
            "Думаю…"
        } else {
            &self.draft
        }
    }
}

pub(crate) struct Workspace {
    queued: VecDeque<String>,
    history: crate::dialogue_context::Service,
    path: PathBuf,
    view: View,
    recent: Vec<String>,
}

impl Workspace {
    pub(crate) fn open(path: PathBuf, view: View) -> Self {
        let mut recent = profile::read::<Vec<String>>(&path.with_file_name("recent-commands.json"))
            .unwrap_or_default();
        recent.retain(|phrase| !phrase.is_empty() && phrase.len() <= 256);
        recent.truncate(20);
        if let Ok(mut sections) = view.1.lock() {
            sections.developer_tab = path.parent().is_some_and(developer_visible);
            sections.palette_recent.clone_from(&recent);
            sections.palette_revision = sections.palette_revision.wrapping_add(1);
        }
        let workspace = Self {
            queued: VecDeque::new(),
            history: crate::dialogue_context::Service::open(path.clone()),
            path,
            view,
            recent,
        };
        workspace.publish("");
        workspace
    }

    pub(crate) fn busy(&self) -> bool {
        self.history.busy()
    }

    pub(crate) fn enqueue(&mut self, text: String) {
        self.queued.push_back(text);
        if let Ok(mut view) = self.view.0.lock() {
            view.queued = self.queued.len();
            view.busy = true;
            view.revision = view.revision.wrapping_add(1);
        }
    }

    pub(crate) fn has_queue(&self) -> bool {
        !self.queued.is_empty()
    }

    pub(crate) fn next_question(&mut self) -> Option<String> {
        if self.busy() {
            return None;
        }
        self.queued.pop_front()
    }

    pub(crate) fn set_developer_tab(&self, enabled: bool) -> io::Result<()> {
        profile::write(&self.path.with_file_name("developer-tab.json"), &enabled)?;
        if let Ok(mut sections) = self.view.1.lock() {
            sections.developer_tab = enabled;
            sections.palette_revision = sections.palette_revision.wrapping_add(1);
        }
        Ok(())
    }

    pub(crate) fn remember_command(&mut self, phrase: String) -> io::Result<()> {
        if phrase.len() > 256 || self.recent.first() == Some(&phrase) {
            return Ok(());
        }
        let key = crate::custom_commands::key(&phrase);
        self.recent
            .retain(|old| crate::custom_commands::key(old) != key);
        self.recent.insert(0, phrase);
        self.recent.truncate(20);
        if let Ok(mut sections) = self.view.1.lock() {
            sections.palette_recent.clone_from(&self.recent);
            sections.palette_revision = sections.palette_revision.wrapping_add(1);
        }
        profile::write(
            &self.path.with_file_name("recent-commands.json"),
            &self.recent,
        )
    }

    pub(crate) fn begin(&mut self, request: String, dialogue: bool) {
        self.history.begin(request, dialogue);
        self.publish("Обрабатываю запрос…");
    }

    pub(crate) fn stream(&self, answer: &str) {
        if self.busy() {
            if let Ok(mut view) = self.view.0.lock() {
                let draft = crlf(answer);
                if view.draft != draft {
                    view.draft = draft;
                    view.status = "LEX отвечает…".into();
                    view.revision = view.revision.wrapping_add(1);
                }
            }
        }
    }

    pub(crate) fn spoken(&self, chunk: Option<crate::tts_service::Spoken<'_>>) {
        if let Ok(mut view) = self.view.0.lock() {
            let text = chunk.as_ref().map_or("", |chunk| chunk.text);
            if view.spoken != text {
                text.clone_into(&mut view.spoken);
                view.revision = view.revision.wrapping_add(1);
            }
            view.spoken_word = chunk.and_then(|chunk| chunk.word);
        }
    }

    pub(crate) fn finish(&mut self, answer: &str) -> bool {
        match self.history.finish(answer) {
            Ok(None) => return false,
            Ok(Some(crate::dialogue_context::Finish::Stored)) => self.publish(""),
            Ok(Some(crate::dialogue_context::Finish::Full)) => {
                self.publish(&format!("Архив заполнен. Последний ответ: {answer}"))
            }
            Err(error) => self.publish(&format!(
                "Не удалось сохранить беседу: {error}. Ответ: {answer}"
            )),
        }
        true
    }
    // Show the fragment after a restart, outside the model's completed turns.
    pub(crate) fn finish_partial(&mut self, answer: &str) -> bool {
        let Some(request) = self.history.pending_request() else {
            return false;
        };
        self.history.begin(request.to_owned(), false);
        self.finish(answer)
    }
    pub(crate) fn cancel(&mut self) {
        let queued = !self.queued.is_empty();
        self.queued.clear();
        if self.history.pending_request().is_some() {
            let draft = self
                .view
                .0
                .lock()
                .ok()
                .map(|view| view.draft.clone())
                .unwrap_or_default();
            if !draft.trim().is_empty() {
                let suffix = "…\nЗапрос был остановлен";
                let prefix: String = draft
                    .trim_end()
                    .trim_end_matches(['.', '…'])
                    .chars()
                    .take(12_000 - suffix.chars().count())
                    .collect();
                self.finish_partial(&format!("{prefix}{suffix}"));
                return;
            }
        }
        if self.history.cancel() || queued {
            self.publish("Запрос прерван.");
        }
    }
    pub(crate) fn import(&mut self, source: &Path) -> io::Result<(usize, usize)> {
        let result = self.history.import(source)?;
        if result.0 > 0 {
            self.publish("");
        }
        Ok(result)
    }
    pub(crate) fn select(&mut self, index: Option<usize>) -> bool {
        match self.history.select(index) {
            Ok(true) => {
                self.publish("");
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.publish(&format!("Не удалось открыть беседу: {error}"));
                false
            }
        }
    }
    pub(crate) fn context(&self) -> Vec<Message> {
        self.history.context()
    }

    pub(crate) fn publish(&self, status: &str) {
        if let Ok(mut view) = self.view.0.lock() {
            let archive = self.history.archive();
            let mut transcript = String::new();
            let mut speaker_marks = Vec::new();
            let mut transcript_styles = Vec::new();
            let mut offset = 0;
            let mut append =
                |label: &str, body: String, lex: bool, spans: Vec<messages::Span>| {
                    // Scroll the space above the first message underneath the pinned date.
                    transcript.push_str("\r\n\r\n");
                    offset += 2;
                    let label_len = caption_units(label);
                    speaker_marks.push((offset, offset + label_len, lex));
                    let body_start = offset + label_len + 1;
                    transcript_styles.extend(spans.into_iter().map(|(range, mark)| {
                        (range.start + body_start..range.end + body_start, mark)
                    }));
                    offset = body_start + caption_units(&body);
                    transcript.push_str(label);
                    transcript.push_str("\r\n");
                    transcript.push_str(&body);
                };
            if let Some(chat) = archive.active.and_then(|index| archive.chats.get(index)) {
                for turn in &chat.turns {
                    append("Вы", crlf(&turn.request), false, Vec::new());
                    let body = messages::format_body(&turn.answer);
                    let mut answer = body.text;
                    for source in &turn.sources {
                        answer.push_str(&format!(
                            "\r\n{} — {}",
                            crlf(&source.title),
                            crlf(&source.url)
                        ));
                    }
                    append("LEX", answer, true, body.spans);
                }
            }
            if let Some(request) = self.history.pending_request() {
                append("Вы", crlf(request), false, Vec::new());
            }
            *view = Snapshot {
                revision: view.revision.wrapping_add(1),
                active: archive.active,
                titles: archive
                    .chats
                    .iter()
                    .map(|chat| chat.title.clone())
                    .collect(),
                dates: archive
                    .chats
                    .iter()
                    .map(|chat| chat.last_activity_at())
                    .collect(),
                transcript,
                speaker_marks,
                transcript_styles,
                last_reply: archive
                    .active
                    .and_then(|index| archive.chats.get(index))
                    .and_then(|chat| chat.turns.last())
                    .map(|turn| turn.answer.clone())
                    .unwrap_or_default(),
                draft: String::new(),
                spoken: String::new(),
                spoken_word: None,
                status: if status.is_empty() {
                    self.history.error().unwrap_or_default().to_owned()
                } else {
                    status.into()
                },
                busy: self.busy() || self.has_queue(),
                queued: self.queued.len(),
            };
        }
    }
}

fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

#[cfg(test)]
mod history_presenter_tests {
    use super::*;

    #[test]
    fn developer_nav_is_opt_in_and_profile_local() {
        let p = crate::test_profile::TestProfile::new();
        let file = p.path().join("conversations.json");
        let w = Workspace::open(file.clone(), View::default());
        assert!(!developer_visible(p.path()));
        assert_eq!(tabs(false), [HOME, CONVERSATION, TOOLS, GAMING, SETTINGS]);
        w.set_developer_tab(true).unwrap();
        let v = View::default();
        let restored = Workspace::open(file, v.clone());
        assert!(v.1.lock().unwrap().developer_tab);
        assert_eq!(&tabs(true)[3..], &[GAMING, DEVELOPER, SETTINGS]);
        restored.set_developer_tab(false).unwrap();
        assert!(!developer_visible(p.path()));
    }

    #[test]
    fn cancelled_stream_survives_reload_but_does_not_enter_model_context() {
        let profile = crate::test_profile::TestProfile::new();
        let path = profile.path().join("conversations.json");
        let view = View::default();
        let mut chat = Workspace::open(path.clone(), view.clone());
        chat.begin("Ожидание".into(), true);
        assert_eq!(view.0.lock().unwrap().displayed_draft(), "Думаю…");
        chat.cancel();
        assert!(view.0.lock().unwrap().displayed_draft().is_empty());
        assert!(!view.0.lock().unwrap().transcript.contains("Думаю…"));
        chat.begin("Планеты".into(), true);
        chat.stream("Одна\nДве ");
        assert_eq!(view.0.lock().unwrap().displayed_draft(), "Одна\r\nДве ");
        chat.enqueue("Пропустить".into());
        chat.cancel();
        assert!(!chat.finish("Опоздавший ответ"));
        assert!(chat.next_question().is_none());
        let partial = "Одна\r\nДве…\r\nЗапрос был остановлен";
        assert!(view.0.lock().unwrap().transcript.contains(partial));
        chat.begin("Время".into(), false);
        assert!(chat.finish("Сейчас 12:00."));
        let restored = Workspace::open(path, view.clone());
        assert!(restored.context().is_empty());
        let snapshot = view.0.lock().unwrap();
        assert!(snapshot.transcript.contains(partial));
        assert!(snapshot.transcript.contains("Сейчас 12:00."));
    }

    #[test]
    fn limited_answer_keeps_the_queue_but_stays_out_of_context() {
        let profile = crate::test_profile::TestProfile::new();
        let path = profile.path().join("conversations.json");
        let view = View::default();
        let mut chat = Workspace::open(path.clone(), view.clone());
        chat.begin("Длинный вопрос".into(), true);
        chat.enqueue("Дальше".into());
        assert!(chat.finish_partial("Фрагмент…\nДостигнут предел длины ответа."));
        assert_eq!(chat.next_question().as_deref(), Some("Дальше"));
        assert!(!chat.finish_partial("Лишний ответ"));
        let restored = Workspace::open(path, view.clone());
        assert!(restored.context().is_empty());
        let snapshot = view.0.lock().unwrap();
        assert!(snapshot
            .transcript
            .contains("Фрагмент…\r\nДостигнут предел длины ответа."));
        assert!(!snapshot.transcript.contains("Запрос был остановлен"));
    }

    #[test]
    fn questions_wait_for_completion_and_cancel_clears_the_queue() {
        let profile = crate::test_profile::TestProfile::new();
        let view = View::default();
        let mut chat = Workspace::open(profile.path().join("conversations.json"), view.clone());
        chat.begin("Первый".into(), true);
        chat.stream("Начало");
        chat.enqueue("Второй".into());
        chat.enqueue("Третий".into());
        assert!(chat.next_question().is_none());
        assert!(view.0.lock().unwrap().draft.contains("Начало"));
        assert!(chat.finish("Целый ответ"));
        assert_eq!(chat.next_question().as_deref(), Some("Второй"));
        chat.begin("Второй".into(), true);
        assert_eq!(view.0.lock().unwrap().queued, 1);
        chat.cancel();
        assert!(chat.next_question().is_none());
        assert_eq!(view.0.lock().unwrap().queued, 0);
    }

    #[test]
    fn dialogue_context_presenter_keeps_stream_cancel_and_selection_feedback() {
        let profile = crate::test_profile::TestProfile::new();
        let path = profile.path().join("conversations.json");
        let view = View::default();
        let mut workspace = Workspace::open(path.clone(), view.clone());
        workspace.begin("Вопрос\nпродолжение".into(), true);
        workspace.stream("Промежуточный ответ");
        assert!(view.0.lock().unwrap().draft.contains("Промежуточный ответ"));
        assert!(!workspace.select(None));
        assert!(workspace.finish("Ответ\nпродолжение"));
        {
            let snapshot = view.0.lock().unwrap();
            assert!(snapshot.transcript.contains("Вопрос\r\nпродолжение"));
            assert!(snapshot.transcript.contains("Ответ\r\nпродолжение"));
            assert!(snapshot.draft.is_empty());
            assert!(!snapshot.busy);
        }
        workspace.begin("Отменённый запрос".into(), true);
        workspace.cancel();
        assert_eq!(view.0.lock().unwrap().status, "Запрос прерван.");
        assert!(!workspace.finish("Поздний ответ"));
        assert!(workspace.select(None));
        assert!(view.0.lock().unwrap().transcript.is_empty());
        assert!(workspace.select(Some(0)));
        let restored = Workspace::open(path, View::default());
        assert_eq!(restored.context().len(), 2);
    }
}

struct Panel {
    view: View,
    sender: UnboundedSender<Command>,
    controls: [HWND; 7],
    compose_tools: [HWND; 4],
    palette_controls: [HWND; 3],
    palette_items: Vec<palette::Item>,
    palette_rows: Vec<usize>,
    palette_previous: Page,
    palette_focus: HWND,
    palette_foreground: HWND,
    palette_motion: Tween,
    palette_origin: Option<RECT>,
    palette_search: RECT,
    palette_exit: Option<PaletteExit>,
    palette_revision: u64,
    sidebar: [HWND; 18],
    rail: BottomNav,
    power_notice: Option<String>,
    recent_notices: std::collections::VecDeque<String>,
    home: [HWND; 6],
    status_active: bool,
    spoken_clock: bool,
    spoken_mark: Option<Range<usize>>,
    spoken_anchor: Option<Range<usize>>,
    spoken_text: String,
    home_status: HomeStatus,
    dictation_open: bool,
    indicators: (
        Option<bool>,
        Option<bool>,
        Option<crate::performance::Profile>,
    ),
    home_status_motion: Tween,
    goo: GooMenu,
    date_controls: [HWND; 7],
    date_pickers: bool,
    date_range: (Option<u64>, Option<u64>),
    visible_chats: Vec<usize>,
    music_controls: [HWND; 10],
    music_meter_peak: Option<u8>,
    music: Option<lex_capsule::Music>,
    music_notice: Option<(&'static str, Instant)>,
    music_animate: bool,
    music_layout: Tween,
    music_switch: Spring,
    music_switch_tick: Instant,
    music_bounds: RECT,
    mention: HWND,
    mention_rows: Vec<palette::Item>,
    mention_input: Vec<u16>,
    mention_start: usize,
    mention_height: Spring,
    mention_tick: Instant,
    page: Page,
    bounds: [RECT; 2],
    child: HWND,
    notice: String,
    result_notice: Option<String>,
    details: [HWND; 5],
    organizer_list: HWND,
    organizer_rows: Vec<organizer::Row>,
    displayed_organizer: Option<organizer::Snapshot>,
    game_controls: [HWND; 8],
    game_details_button: HWND,
    game_details_open: bool,
    dictation_controls: [HWND; 8],
    dictation_level: f32,
    dictation_active: bool,
    dictation_paused: bool,
    dictation_status: &'static str,
    dictation_meter_timer: bool,
    dictation_text: String,
    game_sample_at: Option<Instant>,
    displayed_details: String,
    documents_tab: HWND,
    section_id: usize,
    pending_navigation_focus: Option<usize>,
    owner: HWND,
    background: HBRUSH,
    field: HBRUSH,
    updater: Updater,
    update_message: String,
    revision: u64,
    titles: Vec<String>,
    chat_dates: Vec<Option<u64>>,
    conversation_day: Option<u64>,
    transcript: String,
    transcript_styles: Vec<messages::Span>,
    displayed_chat: Option<usize>,
    transcript_footer: bool,
    composer_extra: i32,
    copy_feedback: messages::CopyFeedback,
    rich_transcript: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Conversation,
    History,
    News,
    Notices,
    Help,
    Updates,
    Section,
    Organizer,
    Tools,
    Gaming,
    Palette,
}

impl Page {
    fn navigation_id(self, section_id: usize) -> usize {
        match self {
            Self::Home => HOME,
            Self::Conversation => CONVERSATION,
            Self::History => HISTORY,
            Self::News => NEWS,
            Self::Notices => HEADER_NOTICE,
            Self::Help => HELP,
            Self::Updates => UPDATES,
            Self::Organizer => ORGANIZER,
            Self::Tools => TOOLS,
            Self::Gaming => GAMING,
            Self::Section if section_id == DOCUMENTS => ORGANIZER,
            Self::Section => section_id,
            Self::Palette => PALETTE_FIND,
        }
    }
}

struct GooMenu {
    button: HWND,
    open: bool,
    branches: [Spring; 5],
    changed_at: Instant,
    tick: Instant,
}

impl GooMenu {
    fn new(button: HWND) -> Self {
        Self {
            button,
            open: false,
            branches: std::array::from_fn(|_| Spring::new(0., 300., 23.)),
            changed_at: Instant::now(),
            tick: Instant::now(),
        }
    }

    fn advance(&mut self, reduced: bool) -> bool {
        let now = Instant::now();
        let dt = elapsed(now, &mut self.tick);
        let delay = Duration::from_millis(if self.open { 45 } else { 20 });
        let target = if self.open { 1. } else { 0. };
        let mut pending = false;
        for (index, spring) in self.branches.iter_mut().enumerate() {
            let order = if self.open { index } else { 4 - index };
            if reduced || now.duration_since(self.changed_at) >= delay * order as u32 {
                spring.aim(target);
            } else {
                pending = true;
            }
            spring.advance(dt, reduced);
        }
        pending || self.branches.iter().any(Spring::running)
    }
}

struct BottomNav {
    developer: bool,
    pop: Spring,
    pill_x: Spring,
    pill_width: Spring,
    selected: usize,
    tick: Instant,
    frame: RECT,
    pill: RECT,
}

impl BottomNav {
    fn new() -> Self {
        Self {
            developer: false,
            pop: Spring::new(1., 520., 14.),
            pill_x: Spring::new(0., 340., 28.),
            pill_width: Spring::new(0., 340., 28.),
            selected: 0,
            tick: Instant::now(),
            frame: RECT::default(),
            pill: RECT::default(),
        }
    }

    fn layout(&mut self, window: HWND, id: usize, animate: bool) {
        unsafe {
            let mut client = RECT::default();
            if GetClientRect(window, &mut client).is_err() {
                return;
            }
            let dpi = crate::ui_theme::window_dpi(window).max(96) as f32 / 96.;
            let px = |value: f32| (value * dpi).round() as i32;
            let ids = tabs(self.developer);
            let index = ids
                .iter()
                .position(|&candidate| candidate == id)
                .unwrap_or(0);
            let reduced = popup_motion::reduced_motion();
            if self.selected != index {
                self.selected = index;
                if !reduced {
                    self.pop.kick(-8.);
                }
            }
            let dt = elapsed(Instant::now(), &mut self.tick);
            self.pop.advance(dt, reduced);
            let client_width = client.right as f32 / dpi;
            let span = (client_width * (1040. / 1536.))
                .clamp(700., 1040.)
                .min(client_width - 20.);
            let left = (client_width - span) * 0.5;
            let width = (span - 16.) / ids.len() as f32;
            let top = client.bottom - px(78.);
            let old_frame = self.frame;
            self.frame = RECT {
                left: px(left),
                top,
                right: px(left + span),
                bottom: top + px(64.),
            };
            let mut x = 8.;
            let _ = ShowWindow(
                GetDlgItem(window, DEVELOPER as i32),
                if self.developer { SW_SHOWNA } else { SW_HIDE },
            );
            for (index, &id) in ids.iter().enumerate() {
                if index == self.selected {
                    self.pill_x.aim(x);
                    self.pill_width.aim(width);
                }
                if self.frame != old_frame {
                    let button = GetDlgItem(window, id as i32);
                    let next_left = px(left + x);
                    let _ = SetWindowPos(
                        button,
                        None,
                        next_left,
                        top + px(7.),
                        px(left + x + width) - next_left,
                        px(NAV_HEIGHT as f32),
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                x += width;
            }
            self.pill_x.advance(dt, reduced || old_frame != self.frame);
            self.pill_width
                .advance(dt, reduced || old_frame != self.frame);
            let x = left + self.pill_x.value.clamp(3., (span - 8.).max(3.));
            let right = (x + self.pill_width.value).min(left + span - 3.);
            let old_pill = self.pill;
            self.pill = RECT {
                left: px(x),
                top: top + px(7.),
                right: px(right),
                bottom: top + px((7 + NAV_HEIGHT) as f32),
            };
            let mut dirty = RECT::default();
            if self.frame != old_frame {
                let _ = UnionRect(&mut dirty, &old_frame, &self.frame);
            } else {
                let _ = UnionRect(&mut dirty, &old_pill, &self.pill);
            }
            // Paint child backgrounds and glyphs in the same invalidation. The
            // native button windows keep their geometry during a transition.
            let _ = RedrawWindow(window, Some(&dirty), None, RDW_INVALIDATE | RDW_ALLCHILDREN);
            let running = self.pop.running() || self.pill_x.running() || self.pill_width.running();
            if !running {
                let _ = KillTimer(window, INDICATOR_TIMER);
            } else if animate {
                let _ = SetTimer(window, INDICATOR_TIMER, 16, None);
            }
        }
    }
}

pub(crate) fn draw_sidebar_icon(dc: HDC, id: usize, rect: RECT, dpi: i32, color: COLORREF) {
    use std::{cell::RefCell, collections::HashMap};

    let svg = match id {
        HOME => include_str!("../assets/neat/home.svg"),
        HEADER_PROFILE => include_str!("../assets/neat/user.svg"),
        HEADER_NOTICE => include_str!("../assets/neat/notification.svg"),
        411 | DICTATION_TITLE => include_str!("../assets/neat/microphone.svg"),
        CONVERSATION => include_str!("../assets/neat/message-circle.svg"),
        TOOLS => include_str!("../assets/neat/grid.svg"),
        ORGANIZER => include_str!("../assets/neat/folder.svg"),
        DOCUMENTS => include_str!("../assets/neat/layers.svg"),
        CLIPBOARD => include_str!("../assets/neat/clipboard.svg"),
        FIRST_ACTION => include_str!("../assets/neat/plus-circle.svg"),
        SECOND_ACTION => include_str!("../assets/neat/file-text.svg"),
        THIRD_ACTION => include_str!("../assets/neat/checkbox.svg"),
        ORGANIZER_DONE_ICON => include_str!("../assets/neat/check-circle.svg"),
        CUSTOM_COMMANDS => include_str!("../assets/neat/code.svg"),
        107 => include_str!("../assets/neat/globe.svg"),
        GAMING => include_str!("../assets/neat/target.svg"),
        106 => include_str!("../assets/neat/code.svg"),
        109 => include_str!("../assets/neat/settings.svg"),
        CHECK_UPDATE => include_str!("../assets/neat/refresh.svg"),
        APPLY_UPDATE => include_str!("../assets/neat/download.svg"),
        crate::tray::POWER_CANCEL => include_str!("../assets/neat/close.svg"),
        _ => return,
    };
    type Masks = HashMap<(usize, i32), resvg::tiny_skia::Pixmap>;
    thread_local! {
        static MASKS: RefCell<Masks> = RefCell::default();
    }
    let size = ((22 * dpi + 48) / 96).clamp(16, 128);
    let x = (rect.left + rect.right - size) / 2;
    let y = (rect.top + rect.bottom - size) / 2;
    MASKS.with_borrow_mut(|masks| {
        let mask = masks.entry((id, size)).or_insert_with(|| {
            let mut mask = resvg::tiny_skia::Pixmap::new(size as u32, size as u32).unwrap();
            if let Ok(tree) = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()) {
                let scale = size as f32 / 24.;
                resvg::render(
                    &tree,
                    resvg::tiny_skia::Transform::from_scale(scale, scale),
                    &mut mask.as_mut(),
                );
            }
            mask
        });
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                return;
            };
            let source = CreateCompatibleDC(dc);
            if !source.is_invalid() {
                let pixels =
                    std::slice::from_raw_parts_mut(bits.cast::<u32>(), (size * size) as usize);
                for (pixel, sample) in pixels.iter_mut().zip(mask.data().chunks_exact(4)) {
                    let alpha = u32::from(sample[3]);
                    let channel = |shift: u32| ((color.0 >> shift) & 255) * alpha / 255;
                    *pixel = (alpha << 24) | (channel(0) << 16) | (channel(8) << 8) | channel(16);
                }
                let previous = SelectObject(source, bitmap);
                let _ = AlphaBlend(
                    dc,
                    x,
                    y,
                    size,
                    size,
                    source,
                    0,
                    0,
                    size,
                    size,
                    BLENDFUNCTION {
                        BlendOp: AC_SRC_OVER as u8,
                        BlendFlags: 0,
                        SourceConstantAlpha: 255,
                        AlphaFormat: AC_SRC_ALPHA as u8,
                    },
                );
                let _ = SelectObject(source, previous);
                let _ = DeleteDC(source);
            }
            let _ = DeleteObject(bitmap);
        }
    });
}

#[derive(Clone, Copy)]
enum PaletteExit {
    Back,
    Conversation,
    Navigate(usize),
}

pub(crate) fn show(
    owner: HWND,
    slot: &Cell<HWND>,
    view: View,
    sender: UnboundedSender<Command>,
    updater: Updater,
    _root: &Path,
) -> HWND {
    unsafe {
        if IsWindow(slot.get()).as_bool() {
            if IsIconic(slot.get()).as_bool() {
                let _ = ShowWindow(slot.get(), SW_RESTORE);
            } else if !IsWindowVisible(slot.get()).as_bool() {
                let _ = ShowWindow(slot.get(), SW_SHOW);
            }
            let _ = SetForegroundWindow(slot.get());
            return slot.get();
        }
        let Ok(module) = GetModuleHandleW(None) else {
            return HWND::default();
        };
        let instance = HINSTANCE(module.0);
        let class = w!("LexNativeWorkspace");
        RegisterClassW(&WNDCLASSW {
            lpszClassName: class,
            hInstance: instance,
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(6),
            ..Default::default()
        });
        let window = CreateWindowExW(
            WS_EX_APPWINDOW,
            class,
            w!("LEX Native"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1060,
            680,
            // The hidden tray receives commands but must not own the main window.
            HWND::default(),
            None,
            instance,
            None,
        );
        if window.0 == 0 {
            return HWND::default();
        }
        let mut bounds = RECT::default();
        if GetWindowRect(window, &mut bounds).is_ok() {
            fit_workspace_window(
                window,
                bounds,
                crate::ui_theme::window_dpi(window).max(96) as i32,
            );
        }
        dark_title_bar(window);
        brand::unify_caption(window);
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let rich_transcript = *RICH_EDIT_AVAILABLE.get_or_init(|| {
            windows::Win32::System::LibraryLoader::LoadLibraryExW(
                w!("Msftedit.dll"),
                None,
                windows::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .is_ok()
        });
        let controls = [
            (
                w!("LISTBOX"),
                w!("Беседы"),
                WINDOW_STYLE(
                    (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS)
                        as u32,
                ) | WS_VSCROLL
                    | WS_TABSTOP,
                PICK,
            ),
            (w!("BUTTON"), w!("Новая беседа"), button, NEW),
            (
                if rich_transcript {
                    w!("RICHEDIT50W")
                } else {
                    w!("EDIT")
                },
                w!(""),
                WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32)
                    | WS_VSCROLL
                    | WS_TABSTOP
                    | WS_CLIPSIBLINGS,
                304,
            ),
            (
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL) as u32) | WS_TABSTOP,
                305,
            ),
            (w!("BUTTON"), w!("Отправить"), button, SEND),
            (
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(windows::Win32::System::SystemServices::SS_OWNERDRAW.0),
                CHAT_STATUS,
            ),
            (w!("BUTTON"), w!("Копировать ответ"), button, COPY_REPLY),
        ];
        let create = |(class, label, flags, id)| {
            let control = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                label,
                WS_CHILD | WS_VISIBLE | flags,
                0,
                0,
                0,
                0,
                window,
                HMENU(id as isize),
                instance,
                None,
            );
            SendMessageW(
                control,
                WM_SETFONT,
                WPARAM(crate::typography::control(control).0 as usize),
                LPARAM(1),
            );
            control
        };
        let controls = controls.map(create);
        let compose_tools = [
            (w!("BUTTON"), w!("Новая беседа"), button, COMPOSE_ADD),
            (w!("BUTTON"), w!("Палитра команд"), button, COMPOSE_COMMAND),
            (
                w!("BUTTON"),
                w!("Вставить упоминание"),
                button,
                COMPOSE_MENTION,
            ),
            (
                w!("BUTTON"),
                w!("Остановить ответ и очистить очередь"),
                button | WS_DISABLED,
                STOP_REPLY,
            ),
        ]
        .map(create);
        let palette_controls = [
            (
                w!("EDIT"),
                w!(""),
                WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                PALETTE_FIND,
            ),
            (
                w!("LISTBOX"),
                w!(""),
                WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
                PALETTE_RESULTS,
            ),
            (w!("BUTTON"), w!("Выполнить"), button, PALETTE_RUN),
        ]
        .map(create);
        let sidebar = [
            (w!("STATIC"), w!("LEX"), WINDOW_STYLE(0), 310),
            (w!("STATIC"), w!("Главная"), WINDOW_STYLE(0), 311),
            (w!("BUTTON"), w!("Developer"), button, NAV[0]),
            (w!("BUTTON"), w!("Настройки"), button, NAV[1]),
            (w!("BUTTON"), w!("Веб-источники"), button, NAV[2]),
            (
                w!("BUTTON"),
                w!("Проверить обновления"),
                button,
                CHECK_UPDATE,
            ),
            (
                w!("BUTTON"),
                w!("Установить обновление"),
                button,
                APPLY_UPDATE,
            ),
            (w!("STATIC"), w!(""), WINDOW_STYLE(0), 317),
            (w!("BUTTON"), w!("Главная"), button, HOME),
            (w!("BUTTON"), w!("Разговор"), button, CONVERSATION),
            (w!("BUTTON"), w!("История"), button, HISTORY),
            (w!("BUTTON"), w!("Новости"), button, NEWS),
            (w!("BUTTON"), w!("Справка"), button, HELP),
            (w!("BUTTON"), w!("Дела и документы"), button, ORGANIZER),
            (w!("BUTTON"), w!("Gaming"), button, GAMING),
            (
                w!("BUTTON"),
                w!("Команды и сценарии"),
                button,
                CUSTOM_COMMANDS,
            ),
            (w!("BUTTON"), w!("Буфер обмена"), button, CLIPBOARD),
            (
                w!("BUTTON"),
                w!("Отменить питание"),
                button,
                crate::tray::POWER_CANCEL,
            ),
        ]
        .map(create);
        let _ = create((w!("BUTTON"), w!("Уведомления"), button, HEADER_NOTICE));
        let _ = create((
            w!("BUTTON"),
            w!("Настройки профиля"),
            button,
            HEADER_PROFILE,
        ));
        let tools_button = create((w!("BUTTON"), w!("Инструменты"), button, TOOLS));
        let home = [
            (
                w!("STATIC"),
                w!("Скажите «Лекс» — и начнём"),
                WINDOW_STYLE(0x4000),
                330,
            ),
            (
                w!("STATIC"),
                w!("Подготовка"),
                WINDOW_STYLE(0x000d),
                HOME_STATUS,
            ),
            (
                w!("BUTTON"),
                w!("Настроить капсулу"),
                button,
                CAPSULE_OPTIONS,
            ),
            (w!("BUTTON"), w!("Режимы работы"), button, WORK_MODES),
            (w!("BUTTON"), w!("Вся история →"), button, ALL_HISTORY),
            (w!("BUTTON"), w!("Диктовка"), button, QUICK_DICTATION),
        ]
        .map(create);
        use windows::Win32::UI::Controls::{
            InitCommonControlsEx, DATETIMEPICK_CLASSW, DTS_SHOWNONE, ICC_DATE_CLASSES,
            INITCOMMONCONTROLSEX,
        };
        let use_calendar = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_DATE_CLASSES,
        })
        .as_bool();
        let date_edit = |id| {
            create((
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP,
                id,
            ))
        };
        let mut date_labels = [HWND::default(); 2];
        let mut date_entries = if use_calendar {
            [(373, w!("С:")), (374, w!("По:"))].map(|(id, caption)| {
                date_labels[id - 373] = create((w!("STATIC"), caption, WINDOW_STYLE(0), id + 185));
                create((
                    DATETIMEPICK_CLASSW,
                    w!(""),
                    WINDOW_STYLE(DTS_SHOWNONE) | WS_TABSTOP,
                    id,
                ))
            })
        } else {
            [HWND::default(); 2]
        };
        let date_pickers = date_entries
            .iter()
            .chain(&date_labels)
            .all(|control| control.0 != 0);
        if !date_pickers {
            for control in date_entries
                .into_iter()
                .chain(date_labels)
                .filter(|control| control.0 != 0)
            {
                let _ = DestroyWindow(control);
            }
            date_labels = [HWND::default(); 2];
            date_entries = [373, 374].map(date_edit);
        }
        let date_commands = [
            (w!("BUTTON"), w!("Применить"), button, DATE_APPLY),
            (w!("BUTTON"), w!("Сбросить"), button, DATE_CLEAR),
            (w!("STATIC"), w!(""), WINDOW_STYLE(0), 377),
        ]
        .map(create);
        let date_controls = [
            date_entries[0],
            date_entries[1],
            date_commands[0],
            date_commands[1],
            date_commands[2],
            date_labels[0],
            date_labels[1],
        ];
        for (edit, cue) in date_controls[..2]
            .iter()
            .zip([w!("С ГГГГ-ММ-ДД"), w!("По ГГГГ-ММ-ДД")])
        {
            if date_pickers {
                messages::configure_date_picker(*edit);
            } else {
                SendMessageW(*edit, EM_SETLIMITTEXT, WPARAM(10), LPARAM(0));
                SendMessageW(*edit, 0x1501, WPARAM(1), LPARAM(cue.as_ptr() as isize));
                // EM_SETCUEBANNER
            }
        }
        let music_controls = [
            (w!("STATIC"), w!(""), WINDOW_STYLE(0x4080), 378),
            (w!("STATIC"), w!(""), WINDOW_STYLE(0x4080), 384),
            (
                w!("BUTTON"),
                w!("Предыдущая композиция"),
                button,
                MUSIC_PREVIOUS,
            ),
            (w!("BUTTON"), w!("Воспроизвести"), button, MUSIC_TOGGLE),
            (w!("BUTTON"), w!("Следующая композиция"), button, MUSIC_NEXT),
            (
                w!("BUTTON"),
                w!("Избранное недоступно для медиасессии Windows"),
                button,
                MUSIC_FAVORITE,
            ),
            (w!("BUTTON"), w!("Перемешивание"), button, MUSIC_SHUFFLE),
            (w!("BUTTON"), w!("Повтор"), button, MUSIC_REPEAT),
            (
                w!("STATIC"),
                w!("Индикатор сигнала плеера"),
                WINDOW_STYLE(0x000d),
                MUSIC_METER,
            ),
            (
                w!("BUTTON"),
                w!("Перемотка: стрелки влево и вправо"),
                button,
                MUSIC_SEEK,
            ),
        ]
        .map(create);
        media::attach_seek(music_controls[9]);
        for control in music_controls {
            let _ = ShowWindow(control, SW_HIDE);
        }
        let mention = create((
            w!("LISTBOX"),
            w!(""),
            WINDOW_STYLE(
                (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32,
            ),
            MENTION_LIST,
        ));
        if mention.0 == 0 {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        let _ = ShowWindow(mention, SW_HIDE);
        let _ =
            windows::Win32::UI::Controls::SetWindowTheme(mention, w!("DarkMode_Explorer"), None);
        let goo_button = create((w!("BUTTON"), w!("Категория  ▾"), button, GOO_TOGGLE));
        if goo_button.0 == 0 {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        let _ = ShowWindow(goo_button, SW_HIDE);
        let dictation_controls = [
            (
                w!("STATIC"),
                w!("Диктовка"),
                WINDOW_STYLE(0x000d),
                DICTATION_TITLE,
            ),
            (
                w!("STATIC"),
                w!("Уровень микрофона"),
                WINDOW_STYLE(0x000d),
                DICTATION_METER,
            ),
            (
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32)
                    | WS_VSCROLL
                    | WS_TABSTOP,
                393,
            ),
            (w!("BUTTON"), w!("Копировать"), button, DICTATION_COPY),
            (
                w!("BUTTON"),
                w!("Начать диктовку"),
                button,
                DICTATION_SETTINGS,
            ),
            (
                w!("STATIC"),
                w!("Проверка микрофона"),
                WINDOW_STYLE(0x000d),
                DICTATION_STATE,
            ),
            (
                w!("BUTTON"),
                w!("Завершить диктовку"),
                button,
                DICTATION_CONFIRM,
            ),
            (
                w!("BUTTON"),
                w!("Отменить диктовку"),
                button,
                DICTATION_CANCEL,
            ),
        ]
        .map(create);
        for control in dictation_controls {
            let _ = ShowWindow(control, SW_HIDE);
        }
        let game_controls = [
            (w!("Deadlock · Сеанс не запущен"), GAME_PROCESS),
            (w!("CPU"), GAME_CPU),
            (w!("GPU"), GAME_GPU),
            (w!("RAM"), GAME_RAM),
            (w!("VRAM"), GAME_VRAM),
            (w!("Температура"), GAME_TEMP),
            (w!("FPS"), GAME_FPS),
            (w!(""), GAME_LATEST),
        ]
        .map(|(label, id)| create((w!("STATIC"), label, WINDOW_STYLE(0x000d), id)));
        let game_details_button = create((w!("BUTTON"), w!("Подробности"), button, GAME_DETAILS));
        let _ = ShowWindow(game_details_button, SW_HIDE);
        for control in game_controls {
            let _ = ShowWindow(control, SW_HIDE);
        }
        let details = [
            (
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32) | WS_VSCROLL,
                DETAILS,
            ),
            (
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP,
                EDIT_DETAIL,
            ),
            (w!("BUTTON"), w!(""), button, FIRST_ACTION),
            (w!("BUTTON"), w!(""), button, SECOND_ACTION),
            (w!("BUTTON"), w!(""), button, THIRD_ACTION),
        ]
        .map(create);
        messages::install_input_cue(details[1]);
        let organizer_list = create((
            w!("LISTBOX"),
            w!("Задачи, заметки и напоминания"),
            WINDOW_STYLE((LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32)
                | WS_TABSTOP
                | WS_VSCROLL,
            organizer::CONTROL,
        ));
        if organizer_list.0 != 0 {
            organizer::install(organizer_list);
        }
        let _ = create((
            w!("BUTTON"),
            w!("Открыть библиотеку"),
            button,
            TOOL_LIBRARY_CARD,
        ));
        let documents_tab = create((w!("BUTTON"), w!("Библиотека документов"), button, DOCUMENTS));
        let track_font = crate::typography::at(window, lex_capsule::typography::Role::Heading);
        let _ = SendMessageW(
            music_controls[0],
            WM_SETFONT,
            WPARAM(track_font.0 as usize),
            LPARAM(0),
        );
        let heading = brand::title_font(window);
        if heading.0 != 0 {
            for control in &sidebar[..2] {
                SendMessageW(*control, WM_SETFONT, WPARAM(heading.0 as usize), LPARAM(1));
            }
        }
        if controls
            .iter()
            .chain(&palette_controls)
            .chain(&date_controls[..5])
            .chain(&music_controls)
            .chain(&game_controls)
            .chain([&game_details_button])
            .chain(&dictation_controls)
            .any(|control| control.0 == 0)
        {
            let _ = DestroyWindow(window);
            return HWND::default();
        }
        for control in controls
            .into_iter()
            .chain(palette_controls)
            .chain(details)
            .chain(date_controls[..2].iter().copied())
            .chain([dictation_controls[2], organizer_list])
        {
            let _ = windows::Win32::UI::Controls::SetWindowTheme(
                control,
                w!("DarkMode_Explorer"),
                None,
            );
        }
        if rich_transcript {
            use windows::Win32::UI::Controls::RichEdit::{EM_EXLIMITTEXT, EM_SETBKGNDCOLOR};
            let _ = SendMessageW(controls[2], EM_EXLIMITTEXT, WPARAM(0), LPARAM(2_000_000));
            let _ = SendMessageW(
                controls[2],
                EM_SETBKGNDCOLOR,
                WPARAM(0),
                LPARAM(FIELD.0 as isize),
            );
            set_transcript_style(controls[2], false, FG, false);
            messages::install(controls[2]);
        }
        messages::install_input_cue(controls[3]);
        SendMessageW(controls[3], EM_SETLIMITTEXT, WPARAM(1200), LPARAM(0));
        SendMessageW(palette_controls[0], EM_SETLIMITTEXT, WPARAM(128), LPARAM(0));
        SendMessageW(
            palette_controls[0],
            windows::Win32::UI::Controls::EM_SETCUEBANNER,
            WPARAM(1),
            LPARAM(w!("Найти команду…").as_ptr() as isize),
        );
        let mut after = HWND_TOP;
        for control in [
            sidebar[8],
            sidebar[9],
            tools_button,
            sidebar[14],
            sidebar[2],
            sidebar[3],
            sidebar[5],
            sidebar[6],
            sidebar[17],
        ] {
            let _ = SetWindowPos(
                control,
                after,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            after = control;
        }
        let mut panel = Box::new(Panel {
            view,
            sender,
            controls,
            compose_tools,
            palette_controls,
            palette_items: Vec::new(),
            palette_rows: Vec::new(),
            palette_previous: Page::Home,
            palette_focus: HWND::default(),
            palette_foreground: HWND::default(),
            palette_motion: Tween::new(Instant::now()),
            palette_origin: None,
            palette_search: RECT::default(),
            palette_exit: None,
            palette_revision: u64::MAX,
            sidebar,
            rail: BottomNav::new(),
            power_notice: None,
            recent_notices: Default::default(),
            home,
            status_active: false,
            spoken_clock: false,
            spoken_mark: None,
            spoken_anchor: None,
            spoken_text: String::new(),
            home_status: HomeStatus::Starting,
            dictation_open: false,
            indicators: (None, None, None),
            home_status_motion: Tween::new(Instant::now()),
            goo: GooMenu::new(goo_button),
            date_controls,
            date_pickers,
            date_range: (None, None),
            visible_chats: Vec::new(),
            music_controls,
            music: None,
            music_notice: None,
            music_animate: false,
            music_meter_peak: None,
            music_layout: Tween::new(Instant::now()),
            music_switch: Spring::new(0., 1150., 61.),
            music_switch_tick: Instant::now(),
            music_bounds: RECT::default(),
            mention,
            mention_rows: Vec::new(),
            mention_input: Vec::new(),
            mention_start: 0,
            mention_height: Spring::new(0., 260., 24.),
            mention_tick: Instant::now(),
            page: Page::Home,
            bounds: [RECT::default(); 2],
            child: HWND::default(),
            notice: String::new(),
            result_notice: None,
            details,
            organizer_list,
            organizer_rows: Vec::new(),
            displayed_organizer: None,
            game_controls,
            game_details_button,
            game_details_open: false,
            dictation_controls,
            dictation_level: 0.,
            dictation_active: false,
            dictation_paused: false,
            dictation_status: "",
            dictation_meter_timer: false,
            dictation_text: String::new(),
            game_sample_at: None,
            displayed_details: String::new(),
            documents_tab,
            section_id: 0,
            pending_navigation_focus: None,
            owner,
            background: CreateSolidBrush(BG),
            field: CreateSolidBrush(FIELD),
            updater,
            update_message: String::new(),
            revision: u64::MAX,
            titles: Vec::new(),
            chat_dates: Vec::new(),
            conversation_day: None,
            transcript: String::new(),
            transcript_styles: Vec::new(),
            displayed_chat: None,
            transcript_footer: false,
            composer_extra: 0,
            copy_feedback: messages::CopyFeedback::new(),
            rich_transcript,
        });
        panel.rail.developer = panel.view.developer_tab();
        panel.refresh_updates();
        panel.set_page(window, Page::Home);
        panel.refresh();
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(panel) as isize);
        SetTimer(window, 1, 120, None);
        slot.set(window);
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(home[2]);
        window
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn palette_search_frame(origin: Option<RECT>, target: RECT, progress: f32) -> RECT {
    let origin = origin.unwrap_or(RECT {
        right: target.left + target.bottom - target.top,
        ..target
    });
    let progress = progress.clamp(0., 1.);
    let coordinate =
        |from: i32, to: i32| (from as f32 + (to - from) as f32 * progress).round() as i32;
    RECT {
        left: coordinate(origin.left, target.left),
        top: coordinate(origin.top, target.top),
        right: coordinate(origin.right, target.right),
        bottom: coordinate(origin.bottom, target.bottom),
    }
}

#[cfg(test)]
#[test]
fn palette_morph_keeps_the_source_button_and_reaches_the_search_field() {
    let origin = RECT {
        left: 96,
        top: 624,
        right: 126,
        bottom: 654,
    };
    let target = RECT {
        left: 24,
        top: 108,
        right: 1176,
        bottom: 142,
    };
    assert_eq!(palette_search_frame(Some(origin), target, 0.), origin);
    assert_eq!(palette_search_frame(Some(origin), target, 1.), target);
    let middle = palette_search_frame(Some(origin), target, 0.5);
    assert!(middle.left > target.left && middle.left < origin.left);
    assert!(middle.top > target.top && middle.top < origin.top);
    assert!(middle.right > origin.right && middle.right < target.right);
    assert_eq!(
        palette_search_frame(None, target, 0.).right,
        target.left + 34
    );
}

impl Panel {
    fn sidebar_destination(&self, window: HWND, focused: HWND, key: u16) -> Option<HWND> {
        let id = unsafe { GetDlgCtrlID(focused) } as usize;
        let ids = tabs(self.rail.developer);
        let current = ids.iter().position(|&candidate| candidate == id)?;
        let last = ids.len() - 1;
        let next = match key {
            key if key == VK_UP.0 || key == VK_LEFT.0 => current.saturating_sub(1),
            key if key == VK_DOWN.0 || key == VK_RIGHT.0 => (current + 1).min(last),
            key if key == VK_HOME.0 => 0,
            key if key == VK_END.0 => last,
            _ => return None,
        };
        Some(unsafe { GetDlgItem(window, ids[next] as i32) })
    }

    fn open_palette(&mut self, window: HWND, foreground: HWND) {
        let opening = self.page != Page::Palette;
        if opening {
            self.palette_revision = u64::MAX;
            self.palette_previous = self.page;
            self.palette_foreground = foreground;
            unsafe {
                let button = self.compose_tools[1];
                self.palette_origin = if IsWindowVisible(button).as_bool() {
                    let mut rect = RECT::default();
                    GetClientRect(button, &mut rect).ok().map(|_| {
                        let mut corners = [
                            POINT {
                                x: rect.left,
                                y: rect.top,
                            },
                            POINT {
                                x: rect.right,
                                y: rect.bottom,
                            },
                        ];
                        MapWindowPoints(button, window, &mut corners);
                        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
                        RECT {
                            left: corners[0].x * 96 / dpi,
                            top: corners[0].y * 96 / dpi,
                            right: corners[1].x * 96 / dpi,
                            bottom: corners[1].y * 96 / dpi,
                        }
                    })
                } else {
                    None
                };
                self.palette_focus = GetFocus();
                let _ = SetWindowTextW(self.palette_controls[0], w!(""));
            }
            self.retarget_palette(window, true);
            self.set_page(window, Page::Palette);
        } else if matches!(self.palette_exit, Some(PaletteExit::Back)) {
            self.palette_exit = None;
            self.retarget_palette(window, true);
            self.place_palette(window);
        } else if self.palette_exit.is_some() {
            return;
        }
        self.refresh_palette();
        unsafe {
            let _ = SetFocus(self.palette_controls[0]);
        }
    }

    fn retarget_palette(&mut self, window: HWND, open: bool) {
        let duration = if popup_motion::reduced_motion()
            || unsafe { SetTimer(window, PALETTE_TIMER, 16, None) } == 0
        {
            Duration::ZERO
        } else {
            lex_capsule::motion::NORMAL
        };
        self.palette_motion.retarget(open, Instant::now(), duration);
    }

    fn close_palette(&mut self, window: HWND, destination: PaletteExit) {
        if self.palette_exit.is_none() {
            self.palette_exit = Some(destination);
            self.retarget_palette(window, false);
            self.palette_frame(window);
        }
    }

    fn palette_frame(&mut self, window: HWND) {
        if self.palette_motion.running(Instant::now()) {
            self.place_palette(window);
            return;
        }
        unsafe {
            let _ = KillTimer(window, PALETTE_TIMER);
        }
        match self.palette_exit.take() {
            None => self.place_palette(window),
            Some(PaletteExit::Back) => {
                let previous = self.palette_previous;
                if previous == Page::Section {
                    self.select_section(window, self.section_id, self.child);
                } else {
                    self.set_page(window, previous);
                }
                unsafe {
                    if GetForegroundWindow() == window {
                        let focus = self.palette_focus;
                        let focus = if IsChild(window, focus).as_bool()
                            && IsWindowVisible(focus).as_bool()
                            && IsWindowEnabled(focus).as_bool()
                        {
                            focus
                        } else if matches!(previous, Page::Conversation | Page::History) {
                            self.controls[3]
                        } else {
                            window
                        };
                        let _ = SetFocus(focus);
                        let previous_window = self.palette_foreground;
                        if previous_window != window
                            && previous_window != self.owner
                            && IsWindowVisible(previous_window).as_bool()
                            && !IsIconic(previous_window).as_bool()
                        {
                            let _ = SetForegroundWindow(previous_window);
                        }
                    }
                }
            }
            Some(PaletteExit::Conversation) => {
                self.set_page(window, Page::Conversation);
                if unsafe { GetForegroundWindow() == window } {
                    unsafe {
                        let _ = SetFocus(self.controls[3]);
                    }
                }
            }
            Some(PaletteExit::Navigate(id)) => {
                let target = if NAV.contains(&id) || id == DOCUMENTS {
                    self.owner
                } else {
                    window
                };
                unsafe {
                    let _ = PostMessageW(target, WM_COMMAND, WPARAM(id), LPARAM(0));
                }
            }
        }
    }

    fn refresh_palette(&mut self) {
        if self.page != Page::Palette {
            return;
        }
        let (apps, recent) = {
            let Ok(sections) = self.view.1.lock() else {
                return;
            };
            if sections.palette_revision == self.palette_revision {
                return;
            }
            self.palette_revision = sections.palette_revision;
            (
                sections.palette_apps.clone(),
                sections.palette_recent.clone(),
            )
        };
        let mut pages = vec![
            ("Настройки", SETTINGS),
            ("История бесед", HISTORY),
            ("Дела и документы", ORGANIZER),
            ("Библиотека документов", DOCUMENTS),
            ("Команды и сценарии", CUSTOM_COMMANDS),
            ("Справка", HELP),
        ];
        if self.rail.developer {
            pages.push(("Developer Hub", DEVELOPER));
        }
        self.palette_items = palette::index(&apps, &self.view.3.palette_entries(), &pages, &recent);
        self.filter_palette();
    }

    fn filter_palette(&mut self) {
        let [find, results, run] = self.palette_controls;
        let mut query = [0; 129];
        unsafe {
            let len = GetWindowTextW(find, &mut query).max(0) as usize;
            self.palette_rows = palette::search(
                &self.palette_items,
                &String::from_utf16_lossy(&query[..len]),
            );
            SendMessageW(results, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            SendMessageW(results, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for &index in &self.palette_rows {
                let text = wide(&self.palette_items[index].label);
                SendMessageW(
                    results,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(text.as_ptr() as isize),
                );
            }
            if self.palette_rows.is_empty() {
                SendMessageW(
                    results,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w!("Ничего не найдено").as_ptr() as isize),
                );
            } else {
                SendMessageW(results, LB_SETCURSEL, WPARAM(0), LPARAM(0));
            }
            SendMessageW(results, WM_SETREDRAW, WPARAM(1), LPARAM(0));
            let _ = InvalidateRect(results, None, true);
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                run,
                !self.palette_rows.is_empty(),
            );
        }
    }

    fn run_palette(&mut self, window: HWND) {
        if self.palette_exit.is_some() {
            return;
        }
        let row =
            unsafe { SendMessageW(self.palette_controls[1], LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
        let Some(&index) = self.palette_rows.get(row as usize) else {
            return;
        };
        match self.palette_items[index].action.clone() {
            palette::Action::Send(phrase) => {
                if self
                    .sender
                    .send(Command::Workspace(Input::Send(phrase)))
                    .is_ok()
                {
                    self.close_palette(window, PaletteExit::Conversation);
                }
            }
            palette::Action::Page(id) => self.close_palette(window, PaletteExit::Navigate(id)),
        }
    }

    fn select_section(&mut self, window: HWND, id: usize, child: HWND) {
        unsafe {
            if self.page == Page::Section && self.section_id == id && self.child == child {
                self.restore_page_focus(window);
                return;
            }
            if self.child.0 != 0 && self.child != child {
                let _ = ShowWindow(self.child, SW_HIDE);
            }
            self.child = child;
            self.section_id = id;
            self.set_page(window, Page::Section);
            if child.0 != 0 {
                let style = GetWindowLongPtrW(child, GWL_EXSTYLE);
                if style & WS_EX_CONTROLPARENT.0 as isize == 0 {
                    SetWindowLongPtrW(child, GWL_EXSTYLE, style | WS_EX_CONTROLPARENT.0 as isize);
                }
                let _ = ShowWindow(child, SW_SHOW);
            }
            self.restore_page_focus(window);
        }
    }

    fn set_page(&mut self, window: HWND, page: Page) {
        if page != Page::Palette && self.page == Page::Palette {
            self.palette_exit = None;
            self.palette_motion
                .retarget(false, Instant::now(), Duration::ZERO);
            unsafe {
                let _ = KillTimer(window, PALETTE_TIMER);
            }
        }
        if page != Page::Section && self.child.0 != 0 {
            unsafe {
                let _ = ShowWindow(self.child, SW_HIDE);
            }
            if page != Page::Palette {
                self.child = HWND::default();
            }
        }
        if self.page != page {
            self.hide_mention(window);
        }
        if self.goo.open || self.goo.branches.iter().any(Spring::running) {
            self.goo.open = false;
            self.goo.advance(true);
            unsafe {
                let _ = KillTimer(window, GOO_TIMER);
                let _ = EnableWindow(self.documents_tab, true);
            }
        }
        self.page = page;
        self.dictation_status = "";
        let (title, detail) = match page {
            Page::Home => ("", ""),
            Page::Section => (match self.section_id {
                106 => "Developer Hub",
                109 => "Настройки",
                107 => "Веб-источники",
                DOCUMENTS => "Библиотека документов",
                CUSTOM_COMMANDS => "Команды и сценарии",
                CLIPBOARD => "Буфер обмена",
                _ => "Последний ответ",
            }, match self.section_id {
                106 => "Интеграции, окружения и инструменты для разработки",
                109 => "Персонализация, голос, модели и другие параметры",
                _ => "",
            }),
            Page::Organizer => ("Инструменты", "Работа с командами, источниками и документами"),
            Page::Tools => ("Инструменты", "Работа с командами, источниками и документами"),
            Page::Gaming => ("Gaming", "Игровой помощник LEX"),
            Page::Palette => ("Палитра команд", "Поиск по командам Lex · ↑ ↓ выбрать · Enter выполнить · Esc закрыть"),
            Page::Conversation => ("Разговор", "Локальный диалог с сохранением контекста"),
            Page::History => ("История", "Выберите беседу или задайте период по местному времени"),
            Page::Updates => ("Обновления", "Версия LEX Native и доступные обновления"),
            Page::Notices => ("Уведомления", "Последние события этого сеанса LEX"),
            Page::News => ("Новости Lex", "LEX Native 0.9.75: ожидание Vosk вынесено из цикла команд. При задержке распознавания текстовый ввод и отмена остаются доступны."),
            Page::Help => ("Справка", "Ctrl+Shift+F10 — кнопки капсулы. Tab или стрелки — выбор, Enter или пробел — действие, Esc — выход.\r\n\r\nЧтобы открыть раздел голосом, скажите «Лекс, открой раздел История» или «Лекс, открой настройки в Lex».\r\n\r\nКлавиша голосового ввода и выбор микрофона находятся в настройках."),
        };
        unsafe {
            let _ = SetWindowTextW(self.sidebar[1], PCWSTR(wide(title).as_ptr()));
            let _ = SetWindowTextW(self.home[0], PCWSTR(wide(detail).as_ptr()));
            if page == Page::Notices {
                self.show_notices();
            } else if page == Page::Updates {
                let caption = self.power_notice.as_deref().unwrap_or(&self.update_message);
                let _ = SetWindowTextW(self.sidebar[7], PCWSTR(wide(caption).as_ptr()));
            }
            let chat = matches!(page, Page::Conversation | Page::History);
            let _ = ShowWindow(
                self.sidebar[1],
                if page == Page::Home {
                    SW_HIDE
                } else {
                    SW_SHOWNA
                },
            );
            for control in self.compose_tools {
                let _ = ShowWindow(control, if chat { SW_SHOWNA } else { SW_HIDE });
            }
            for handle in self.controls {
                let _ = ShowWindow(handle, if chat { SW_SHOW } else { SW_HIDE });
            }
            for handle in self.date_controls {
                let _ = ShowWindow(
                    handle,
                    if page == Page::History {
                        SW_SHOW
                    } else {
                        SW_HIDE
                    },
                );
            }
            self.refresh_music(window);
            if page == Page::History || self.date_range != (None, None) {
                self.revision = u64::MAX;
                self.refresh();
            }
            for handle in self.palette_controls {
                let _ = ShowWindow(
                    handle,
                    if page == Page::Palette {
                        SW_SHOW
                    } else {
                        SW_HIDE
                    },
                );
            }
            for (index, handle) in self.home.iter().enumerate() {
                let show = match index {
                    0 => {
                        page != Page::Home
                            && (page != Page::Section
                                || matches!(self.section_id, DEVELOPER | SETTINGS))
                    }
                    1 => matches!(
                        page,
                        Page::Home | Page::Section | Page::Organizer | Page::Tools | Page::Gaming
                    ),
                    _ => page == Page::Home,
                };
                let _ = ShowWindow(*handle, if show { SW_SHOW } else { SW_HIDE });
            }
            let library = GetDlgItem(window, TOOL_LIBRARY_CARD as i32);
            let _ = ShowWindow(
                library,
                if matches!(page, Page::Organizer | Page::Tools) {
                    SW_SHOWNA
                } else {
                    SW_HIDE
                },
            );
            let organizer = matches!(page, Page::Organizer | Page::Tools);
            let gaming = page == Page::Gaming;
            if self.page != Page::Gaming {
                self.game_details_open = false;
            }
            let _ = ShowWindow(
                self.game_details_button,
                if gaming { SW_SHOWNA } else { SW_HIDE },
            );
            let details = organizer || gaming;
            for (index, item) in self.details.into_iter().enumerate() {
                let show = details
                    && (index != 1 || page != Page::Gaming)
                    && (index != 0
                        || if gaming {
                            self.game_details_open
                        } else {
                            self.organizer_list.0 == 0
                        });
                let _ = ShowWindow(item, if show { SW_SHOW } else { SW_HIDE });
            }
            let _ = ShowWindow(
                self.organizer_list,
                if organizer { SW_SHOWNA } else { SW_HIDE },
            );
            for (index, control) in self.game_controls.into_iter().enumerate() {
                let _ = ShowWindow(
                    control,
                    if gaming && (index != 7 || !self.game_details_open) {
                        SW_SHOWNA
                    } else {
                        SW_HIDE
                    },
                );
            }
            if page != Page::Home {
                for control in self.dictation_controls {
                    let _ = ShowWindow(control, SW_HIDE);
                }
            }
            if page == Page::Home {
                self.refresh_dictation();
            } else if self.dictation_meter_timer {
                let _ = KillTimer(window, DICTATION_LIVE_TIMER);
                self.dictation_meter_timer = false;
            }
            self.game_sample_at = None;
            if details {
                let labels = if matches!(page, Page::Organizer | Page::Tools) {
                    [
                        w!("Добавить задачу"),
                        w!("Добавить заметку"),
                        w!("Завершить задачу"),
                    ]
                } else {
                    [
                        w!("Выбрать окно через 3 с"),
                        w!("Завершить сеанс"),
                        w!("Подсказка через 3 с"),
                    ]
                };
                for (button, label) in self.details[2..].iter().zip(labels) {
                    let _ = SetWindowTextW(*button, label);
                }
                let _ = SetWindowTextW(self.details[1], w!(""));
                self.displayed_details.clear();
                if matches!(page, Page::Organizer | Page::Tools) {
                    if self.organizer_list.0 == 0 {
                        self.displayed_organizer = None;
                    }
                    let _ = self
                        .sender
                        .send(Command::Workspace(Input::OrganizerRefresh));
                }
                self.refresh_details();
            }
            for (id, show) in [
                (HISTORY, page == Page::Conversation),
                (NEWS, page == Page::Notices),
                (HELP, false),
            ] {
                let _ = ShowWindow(
                    GetDlgItem(window, id as i32),
                    if show { SW_SHOW } else { SW_HIDE },
                );
            }
            let tools = self.tools_section();
            let _ = SetWindowTextW(self.goo.button, self.tool_category());
            let _ = ShowWindow(self.goo.button, if tools { SW_SHOWNA } else { SW_HIDE });
            for control in self.goo_tools() {
                let _ = ShowWindow(control, SW_HIDE);
            }
            self.resize(window);
            let _ = PostMessageW(window, COMPOSER_REFLOW, WPARAM(0), LPARAM(0));

            for button in self.sidebar {
                if is_navigation_button(GetDlgCtrlID(button) as usize) {
                    let _ = InvalidateRect(button, None, false);
                }
            }
            let _ = InvalidateRect(window, None, true);
        }
        if !matches!(page, Page::Palette | Page::Section) {
            self.restore_page_focus(window);
        }
    }

    fn position_reply_actions(&self, window: HWND) {
        if !matches!(self.page, Page::Conversation | Page::History) {
            return;
        }
        unsafe {
            let editor = self.controls[2];
            let button = self.controls[6];
            let start = self.view.0.lock().ok().and_then(|view| {
                if view.busy || view.last_reply.is_empty() {
                    return None;
                }
                view.speaker_marks
                    .iter()
                    .rev()
                    .find(|(_, _, assistant)| *assistant)
                    .map(|&(start, _, _)| start)
            });
            let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
            let px = |dip: i32| (dip * dpi + 48) / 96;
            let mut origin = [POINT::default()];
            MapWindowPoints(editor, window, &mut origin);
            let position = start.and_then(|start| {
                if !self.rich_transcript {
                    return Some(POINT {
                        x: self.bounds[0].left + px(17),
                        y: self.bounds[0].bottom - px(35),
                    });
                }
                let bounds = messages::reply_bounds(editor, start)?;
                let y = origin[0].y + bounds.bottom + px(3);
                (y + px(33) <= self.bounds[0].bottom).then_some(POINT {
                    x: origin[0].x + bounds.left + px(12),
                    y,
                })
            });
            let Some(position) = position else {
                let _ = ShowWindow(button, SW_HIDE);
                return;
            };
            let _ = SetWindowPos(
                button,
                HWND_TOP,
                position.x,
                position.y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
    }

    fn restore_page_focus(&self, window: HWND) {
        unsafe {
            let focus = GetFocus();
            if GetForegroundWindow() != window
                || IsChild(window, focus).as_bool() && IsWindowVisible(focus).as_bool()
            {
                return;
            }
            let id = self.active_sidebar_id();
            let destination = GetDlgItem(window, id as i32);
            let _ = SetFocus(if IsWindowVisible(destination).as_bool() {
                destination
            } else {
                window
            });
        }
    }

    fn active_sidebar_id(&self) -> usize {
        let page = if self.page == Page::Palette {
            self.palette_previous
        } else {
            self.page
        };
        match page {
            Page::History => CONVERSATION,
            Page::News | Page::Notices => HOME,
            Page::Help | Page::Updates => 109,
            Page::Organizer => TOOLS,
            Page::Section if !matches!(self.section_id, 106 | 109) => TOOLS,
            _ => page.navigation_id(self.section_id),
        }
    }

    fn place_palette(&mut self, window: HWND) {
        let mut client = RECT::default();
        unsafe {
            if GetClientRect(window, &mut client).is_err() {
                return;
            }
            let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
            let px = |value| value * dpi / 96;
            let right = (client.right * 96 / dpi).max(690) - 24;
            let bottom = client.bottom * 96 / dpi - NAV_RESERVE;
            let left = 24;
            let progress = self.palette_motion.sample(Instant::now());
            let remaining = 1. - progress;
            let offset = (14. * remaining).round() as i32;
            let search = palette_search_frame(
                self.palette_origin,
                RECT {
                    left,
                    top: 108,
                    right,
                    bottom: 142,
                },
                progress,
            );
            let previous_search = self.palette_search;
            self.palette_search = RECT {
                left: px(search.left),
                top: px(search.top),
                right: px(search.right),
                bottom: px(search.bottom),
            };
            let search_width = search.right - search.left;
            let text_left = 34.min((search_width - 1).max(0));
            let text_right = 12.min((search_width - text_left - 1).max(0));
            let results_top = search.bottom + 10;
            let reveal = ((progress - 0.65) / 0.35).clamp(0., 1.);
            let results_height =
                (((bottom - 73 - results_top).max(0) as f32 * reveal).round() as i32).max(1);
            for (child, x, y, width, height) in [
                (
                    self.sidebar[1],
                    header_left(right, false),
                    23,
                    right - header_left(right, false),
                    42,
                ),
                (
                    self.home[0],
                    header_left(right, false),
                    67,
                    right - header_left(right, false),
                    26,
                ),
                (
                    self.palette_controls[0],
                    search.left + text_left,
                    search.top + (search.bottom - search.top - 22) / 2,
                    (search_width - text_left - text_right).max(1),
                    22,
                ),
                (
                    self.palette_controls[1],
                    search.left,
                    results_top,
                    search.right - search.left,
                    results_height,
                ),
                (self.palette_controls[2], right - 140, bottom - 60, 140, 34),
            ] {
                let y = if self.palette_controls.contains(&child) {
                    y
                } else {
                    y + offset
                };
                let _ = MoveWindow(child, px(x), px(y), px(width), px(height), true);
            }
            for control in &self.palette_controls[1..] {
                let _ = ShowWindow(*control, if reveal > 0. { SW_SHOWNA } else { SW_HIDE });
            }
            let _ = InvalidateRect(window, Some(&previous_search), false);
            let _ = InvalidateRect(window, Some(&self.palette_search), false);
        }
    }

    fn resize(&mut self, window: HWND) {
        let selected_nav = self.active_sidebar_id();
        let mut client = RECT::default();
        unsafe {
            if GetClientRect(window, &mut client).is_err() {
                return;
            }
            let scale = crate::ui_theme::window_dpi(window).max(96);
            let px = |x: i32| ((i64::from(x) * i64::from(scale)) / 96) as i32;
            let mut positions = Vec::with_capacity(32);
            let mut place = |handle, x, y, width: i32, height: i32| {
                positions.push((handle, px(x), px(y), px(width.max(1)), px(height.max(1))));
            };
            let right = (client.right * 96 / scale as i32).max(690);
            let height = client.bottom * 96 / scale as i32;
            let compact = height < COMPACT_CLIENT_HEIGHT;
            let home = self.page == Page::Home;

            let tools_inset = if compact { 0 } else { TOOLS_TOP_INSET };
            let bottom = height - NAV_RESERVE;
            let shell_left = 24;
            let left = if self.tools_section() {
                tools_body_left(right)
            } else {
                shell_left
            };
            let right_edge = right - 24;
            let width = right_edge - left;
            if self.page != Page::Tools {
                place(self.documents_tab, right_edge - 222, 27, 222, 33);
            }
            let gaming = self.page == Page::Gaming;
            if gaming {
                let split = left + width * 53 / 100;
                let card_left = left + 17;
                let span = split - left - 34;
                let card = (span - 16) / 3;
                let suggestion_left = split + 26;
                let suggestion_width = right_edge - suggestion_left - 18;
                let card_top = if compact { 134 } else { 145 };
                let row_top = if compact { 180 } else { 203 };
                let row_step = if compact { 53 } else { 67 };
                let card_height = if compact { 46 } else { 59 };
                let action_top = if compact { 293 } else { 342 };
                let secondary = if compact { 334 } else { 387 };
                place(
                    self.game_controls[0],
                    card_left,
                    card_top,
                    span,
                    42 + i32::from(!compact) * 5,
                );
                for (index, control) in self.game_controls[1..7].iter().enumerate() {
                    let x = card_left + (card + 8) * (index as i32 % 3);
                    let y = row_top + row_step * (index as i32 / 3);
                    place(*control, x, y, card, card_height);
                }
                place(
                    self.game_details_button,
                    suggestion_left,
                    145,
                    suggestion_width.min(164),
                    35,
                );
                place(
                    self.game_controls[7],
                    suggestion_left,
                    191,
                    suggestion_width,
                    95,
                );
                place(
                    self.details[0],
                    suggestion_left,
                    192,
                    suggestion_width,
                    (bottom - 231).clamp(96, 255),
                );
                let action_width = (span - 8) / 2;
                place(self.details[2], card_left, action_top, span, 37);
                place(self.details[3], card_left, secondary, action_width, 37);
                place(
                    self.details[4],
                    card_left + action_width + 8,
                    secondary,
                    action_width,
                    37,
                );
            } else {
                let action_extra = if compact {
                    0
                } else {
                    tools_action_extra(right)
                };
                place(
                    if self.organizer_list.0 == 0 {
                        self.details[0]
                    } else {
                        self.organizer_list
                    },
                    left + 27,
                    316 + tools_inset + action_extra,
                    width - 54,
                    organizer_list_height(
                        self.organizer_rows.len(),
                        bottom
                            - if compact {
                                332
                            } else {
                                383 + tools_inset + action_extra
                            },
                    ),
                );
                place(
                    self.details[1],
                    left + 24,
                    164 + tools_inset,
                    width - 48,
                    25,
                );
                let action = (width - 3 * SPACING - 48) / 4;
                for (index, control) in self.details[2..]
                    .iter()
                    .copied()
                    .chain([GetDlgItem(window, TOOL_LIBRARY_CARD as i32)])
                    .enumerate()
                {
                    place(
                        control,
                        left + 24 + index as i32 * (action + SPACING),
                        206 + tools_inset,
                        action,
                        72 + action_extra,
                    );
                }
            }
            if self.child.0 != 0 {
                let offset = if matches!(self.section_id, 106 | 109) {
                    tools_inset
                } else {
                    0
                };
                place(self.child, left, 88 + offset, width, bottom - 108 - offset);
            }
            let conversation = self.page == Page::Conversation;
            let history = self.page == Page::History;
            let chat_left = if conversation {
                left + (right * 21 / 100).clamp(165, 275) + 14
            } else if history {
                left + (right * 23 / 100).clamp(165, 300) + 14
            } else {
                left
            };
            let chat_right = right_edge;
            let chat_width = chat_right - chat_left;
            let composer_bottom = bottom - if conversation { 16 } else { 12 };
            let extra = self.composer_extra;
            let composer_height = 87 + extra;
            let composer = composer_bottom - composer_height;
            let session_bottom = composer - if conversation { 0 } else { 14 };
            let pick_top = if history {
                141
            } else if conversation {
                105
            } else {
                97
            };
            let log_top = pick_top;
            let list_top = pick_top + if conversation { 100 } else { 55 };
            let editor_top = log_top
                + if conversation && self.rich_transcript {
                    2
                } else if conversation {
                    36
                } else {
                    10
                };
            let editor_bottom = session_bottom - if conversation { 0 } else { 7 };
            let composer_inset = 12;
            let composer_left = chat_left + composer_inset;
            let composer_right = chat_right - composer_inset;
            let composer_width = composer_right - composer_left;
            let chat_positions = [
                (
                    left + 8,
                    list_top,
                    chat_left - left - 30,
                    composer_bottom - list_top - 11,
                ),
                (
                    left + 8,
                    pick_top + 10,
                    chat_left - left - 30,
                    if conversation { 43 } else { 36 },
                ),
                (
                    chat_left + 14,
                    editor_top,
                    chat_width - 28,
                    editor_bottom - editor_top,
                ),
                (
                    composer_left + 15,
                    composer + 9,
                    composer_width - 29,
                    37 + extra,
                ),
                (composer_right - 63, composer + 45 + extra, 49, 33),
                (
                    composer_left + 153,
                    composer + 57 + extra,
                    (composer_width - 224).max(0),
                    17,
                ),
                (
                    chat_left + 25,
                    session_bottom - 40,
                    if conversation { 136 } else { 36 },
                    if conversation { 33 } else { 29 },
                ),
            ];
            for (i, control) in self.compose_tools.iter().enumerate() {
                place(
                    *control,
                    composer_left + 12 + 34 * i as i32,
                    composer + 48 + extra,
                    29,
                    29,
                );
            }
            for (handle, (x, y, w, h)) in self.controls.into_iter().zip(chat_positions) {
                place(handle, x, y, w, h);
            }
            let title_left = header_left(right, home);
            let header_top = 23;
            let notice_size = 36;
            let status_width = if home && right >= 920 { 156 } else { 144 };
            let notice_right = right_edge - if home { notice_size + 10 } else { 0 };
            let profile = GetDlgItem(window, HEADER_PROFILE as i32);
            let _ = ShowWindow(profile, if home { SW_SHOWNA } else { SW_HIDE });
            place(
                profile,
                right_edge - notice_size,
                header_top + 6,
                notice_size,
                notice_size,
            );
            let status_right = notice_right - notice_size - 12;
            place(
                self.sidebar[1],
                title_left,
                header_top,
                status_right - status_width - title_left - 12,
                42,
            );
            place(
                GetDlgItem(window, HEADER_NOTICE as i32),
                notice_right - notice_size,
                header_top + 6,
                notice_size,
                notice_size,
            );
            place(self.sidebar[10], right_edge - 260, 34, 130, 31);
            place(self.sidebar[11], left, 105, 144, 32);
            place(self.sidebar[5], left, 109, 180, 32);
            place(self.sidebar[6], left + 192, 109, 184, 32);
            place(
                self.sidebar[7],
                left,
                157,
                width,
                if self.page == Page::Notices {
                    bottom - 170
                } else {
                    56
                },
            );
            let _ = ShowWindow(self.sidebar[0], SW_HIDE);
            for index in [5, 6, 7] {
                let _ = ShowWindow(
                    self.sidebar[index],
                    if self.page == Page::Updates || index == 7 && self.page == Page::Notices {
                        SW_SHOW
                    } else {
                        SW_HIDE
                    },
                );
            }
            place(self.sidebar[17], right_edge - 162, 65, 162, 27);
            let _ = ShowWindow(
                self.sidebar[17],
                if self.power_notice.is_some() {
                    SW_SHOW
                } else {
                    SW_HIDE
                },
            );
            place(
                self.home[0],
                title_left,
                header_top + 44,
                right_edge - title_left - 8,
                if matches!(self.page, Page::Help | Page::News) {
                    126
                } else {
                    26
                },
            );
            place(
                self.home[1],
                status_right - status_width,
                header_top + 8,
                status_width,
                32,
            );
            let gap = 14;
            let top = if compact { 84 } else { 100 };
            let music_height = if home {
                ((bottom - top - gap) * 45 / 100).max(136)
            } else {
                56
            };
            let music_top = bottom - music_height;
            let music_width = if home {
                (width - gap) * 56 / 100
            } else {
                width.min(426)
            };
            let music_left = if home { left } else { right_edge - music_width };
            let narrow_metadata = music_width < 280;
            let title_font = crate::typography::at(
                window,
                if narrow_metadata {
                    lex_capsule::typography::Role::Emphasis
                } else {
                    lex_capsule::typography::Role::Heading
                },
            );
            if SendMessageW(self.music_controls[0], WM_GETFONT, WPARAM(0), LPARAM(0)).0
                != title_font.0
            {
                SendMessageW(
                    self.music_controls[0],
                    WM_SETFONT,
                    WPARAM(title_font.0 as usize),
                    LPARAM(1),
                );
            }
            for (index, (x, y, width, height)) in media::control_layout(music_width, music_height)
                .into_iter()
                .enumerate()
            {
                place(
                    self.music_controls[index],
                    music_left + x,
                    music_top + y,
                    width,
                    height,
                );
            }
            self.music_bounds = RECT {
                left: px(music_left),
                top: px(music_top),
                right: px(music_left + music_width),
                bottom: px(music_top + music_height),
            };
            let date_positions = if self.date_pickers {
                [(24, 137), (200, 137), (348, 95), (451, 82), (543, 96)]
            } else {
                [(0, 125), (132, 125), (264, 100), (371, 84), (463, 152)]
            };
            for (index, (x, width)) in date_positions.into_iter().enumerate() {
                place(self.date_controls[index], left + x, 102, width, 29);
            }
            if self.date_pickers {
                place(self.date_controls[5], left, 108, 21, 21);
                place(self.date_controls[6], left + 169, 108, 28, 21);
            }
            self.bounds[0] = RECT {
                left: px(chat_left),
                right: px(chat_right),
                top: px(log_top - 2),
                bottom: px(session_bottom),
            };
            self.bounds[1] = RECT {
                left: px(composer_left),
                right: px(composer_right),
                top: px(composer),
                bottom: px(composer_bottom),
            };
            SendMessageW(
                self.controls[0],
                LB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(px(if conversation { 46 } else { 38 }) as isize),
            );
            if home {
                let hero_right = left + (width - gap) * 2 / 3;
                let hero_bottom = music_top - gap;
                let activity_left = left + music_width + gap;
                let column = right_edge - activity_left;
                self.bounds[0] = RECT {
                    left: px(left),
                    top: px(top),
                    right: px(hero_right),
                    bottom: px(hero_bottom),
                };
                self.bounds[1] = RECT {
                    left: px(activity_left),
                    top: px(music_top),
                    right: px(right_edge),
                    bottom: px(bottom),
                };
                let inset = (width / 36).clamp(18, 40);
                let button = ((hero_right - left - 2 * inset - 10) / 2)
                    .min((width * 16 / 100).clamp(152, 230));
                let button_height = (height / 18).clamp(34, 52);
                for index in 0..2 {
                    place(
                        self.home[2 + index],
                        left + inset + index as i32 * (button + 10),
                        hero_bottom - inset - button_height,
                        button,
                        button_height,
                    );
                }
                place(self.home[4], right_edge - 133, music_top + 12, 118, 32);
                place(
                    self.home[5],
                    hero_right + gap + 14,
                    hero_bottom - 48,
                    right_edge - hero_right - gap - 28,
                    34,
                );
                let _ = ShowWindow(
                    self.home[4],
                    if self.dictation_open {
                        SW_HIDE
                    } else {
                        SW_SHOWNA
                    },
                );
                let _ = SetWindowTextW(
                    self.home[5],
                    if self.dictation_open {
                        w!("К активности")
                    } else {
                        w!("Диктовка")
                    },
                );
                let y = music_top;
                let actions_y = bottom - if compact { 42 } else { 56 };
                let action_width = ((column - 48) / 3).max(1);
                let available = (actions_y - y - 41).max(30);
                let meter_height = if compact {
                    (available / 3).clamp(14, 22)
                } else {
                    (available / 2).clamp(20, 64)
                };
                let header_inset = if compact { 6 } else { 13 };
                let meter_inset = if compact { 32 } else { 43 };
                let caption_height = if compact { 18 } else { 22 };
                let transcript_inset = if compact { 18 } else { 24 };
                let transcript_y = y + meter_inset + 1 + meter_height;
                let transcript_height =
                    (actions_y - transcript_y - transcript_inset - if compact { 2 } else { 7 })
                        .max(1);
                let button_height = if compact { 32 } else { 40 };
                for (i, offset, row_y, row_w, row_h) in [
                    (
                        0,
                        13,
                        y + header_inset,
                        column - 26,
                        if compact { 26 } else { 34 },
                    ),
                    (1, 15, y + meter_inset, column - 30, meter_height),
                    (
                        2,
                        14,
                        transcript_y + transcript_inset,
                        column - 65,
                        transcript_height,
                    ),
                    (
                        3,
                        column - 50,
                        transcript_y + transcript_inset,
                        36,
                        transcript_height.min(25),
                    ),
                    (4, 14, actions_y, action_width, button_height),
                    (5, 17, transcript_y, column - 34, caption_height),
                    (6, 24 + action_width, actions_y, action_width, button_height),
                    (
                        7,
                        34 + 2 * action_width,
                        actions_y,
                        action_width,
                        button_height,
                    ),
                ] {
                    place(
                        self.dictation_controls[i],
                        activity_left + offset,
                        row_y,
                        row_w,
                        row_h,
                    );
                    let empty = self.dictation_text.trim().is_empty();
                    let show = self.dictation_open
                        && match i {
                            2 | 3 => !empty && transcript_height >= if compact { 18 } else { 23 },
                            _ => true,
                        };
                    let _ = ShowWindow(
                        self.dictation_controls[i],
                        if show { SW_SHOWNA } else { SW_HIDE },
                    );
                }
            }
            position_controls(&positions);
            self.position_reply_actions(window);
            if home && !self.dictation_text.trim().is_empty() {
                sync_detail_scrollbar(self.dictation_controls[2]);
            }
            if matches!(self.page, Page::Organizer | Page::Tools | Page::Gaming) {
                if self.page == Page::Gaming || self.organizer_list.0 == 0 {
                    sync_detail_scrollbar(self.details[0]);
                } else {
                    SendMessageW(
                        self.organizer_list,
                        LB_SETITEMHEIGHT,
                        WPARAM(0),
                        LPARAM(px(organizer::ROW_HEIGHT) as isize),
                    );
                }
            }
            if self.tools_section() {
                self.position_goo(window);
            }
            if !self.mention_rows.is_empty() {
                self.position_mention(window);
            }
            if self.page == Page::Palette {
                self.place_palette(window);
            }
            self.rail.layout(window, selected_nav, true);
            let _ = InvalidateRect(window, None, true);
            if home {
                // Native labels preserve old pixels on resize. Repaint the
                // affected controls without disturbing the parent's wave.
                for index in [0, 1, 5] {
                    let _ = InvalidateRect(self.dictation_controls[index], None, false);
                }
            }
        }
    }

    fn tools_section(&self) -> bool {
        matches!(self.page, Page::Tools | Page::Organizer)
            || self.page == Page::Section
                && matches!(
                    self.section_id,
                    107 | DOCUMENTS | CUSTOM_COMMANDS | CLIPBOARD
                )
    }

    fn tool_category(&self) -> PCWSTR {
        match self.page {
            Page::Organizer | Page::Tools => w!("Дела и документы  ▾"),
            Page::Section => match self.section_id {
                107 => w!("Веб-источники  ▾"),
                DOCUMENTS => w!("Библиотека документов  ▾"),
                CUSTOM_COMMANDS => w!("Команды и сценарии  ▾"),
                CLIPBOARD => w!("Буфер обмена  ▾"),
                _ => w!("Категория  ▾"),
            },
            _ => w!("Категория  ▾"),
        }
    }

    fn goo_tools(&self) -> [HWND; 5] {
        [
            self.sidebar[13],
            self.documents_tab,
            self.sidebar[15],
            self.sidebar[16],
            self.sidebar[4],
        ]
    }

    fn toggle_goo(&mut self, window: HWND, open: bool) {
        if !self.tools_section() || self.goo.open == open {
            return;
        }
        self.goo.open = open;
        self.goo.changed_at = Instant::now();
        self.goo.tick = self.goo.changed_at;
        let (stiffness, damping) = if open { (300., 23.) } else { (400., 34.) };
        for spring in &mut self.goo.branches {
            spring.tune(stiffness, damping);
        }
        unsafe {
            if !open && self.goo_tools().contains(&GetFocus()) {
                let _ = SetFocus(self.goo.button);
            }
            let reduced =
                popup_motion::reduced_motion() || SetTimer(window, GOO_TIMER, 16, None) == 0;
            self.goo.advance(reduced);
        }
        self.position_goo(window);
    }

    fn position_goo(&self, window: HWND) {
        unsafe {
            let mut bounds = RECT::default();
            if GetClientRect(window, &mut bounds).is_err() {
                return;
            }
            let dpi = crate::ui_theme::window_dpi(window).max(96) as f32 / 96.;
            let px = |v: f32| (v * dpi).round() as i32;
            let full_rail = bounds.right >= px(860.);
            let body_left = tools_body_left((bounds.right as f32 / dpi) as i32);
            let inset = if bounds.bottom < px(COMPACT_CLIENT_HEIGHT as f32) {
                0.
            } else {
                TOOLS_TOP_INSET as f32
            };
            let _ = ShowWindow(self.goo.button, if full_rail { SW_HIDE } else { SW_SHOWNA });
            let _ = SetWindowPos(
                self.goo.button,
                HWND_TOP,
                px(24.),
                px(105. + inset),
                px((body_left - 44) as f32),
                px(37.),
                SWP_NOACTIVATE,
            );
            let mut positions = [(HWND::default(), 0, 0, 0, 0); 5];
            for (index, (control, spring)) in self
                .goo_tools()
                .into_iter()
                .zip(&self.goo.branches)
                .enumerate()
            {
                let progress = spring.value.clamp(0., 1.10);
                let shown = full_rail || progress > 0.12;
                let enabled = full_rail || self.goo.open && progress >= 0.84;
                if IsWindowEnabled(control).as_bool() != enabled {
                    let _ = EnableWindow(control, enabled);
                }
                if shown != IsWindowVisible(control).as_bool() {
                    let _ = ShowWindow(control, if shown { SW_SHOWNA } else { SW_HIDE });
                }
                let y = if full_rail {
                    120. + index as f32 * 54.
                } else {
                    151. + index as f32 * 42. + (1. - progress) * 6.
                };
                positions[index] = (
                    control,
                    px(31.),
                    px(y + inset),
                    px((body_left - 56) as f32),
                    px(if full_rail { 44. } else { 34. }),
                );
            }
            position_controls(&positions);
        }
    }

    fn chat_surface(&self, lower_inset: i32) -> RECT {
        RECT {
            bottom: self.bounds[1].bottom + lower_inset,
            ..self.bounds[0]
        }
    }

    fn chat_rail(&self, scale: f32) -> RECT {
        let px = |dip: f32| (dip * scale).round() as i32;
        RECT {
            left: px(24.),
            top: self.bounds[0].top,
            right: self.bounds[0].left - px(14.),
            bottom: self.bounds[1].bottom + px(11.),
        }
    }

    fn paint_background(&self, window: HWND, dc: HDC) {
        unsafe {
            let pen = CreatePen(PS_SOLID, 1, BORDER);
            let old_pen = SelectObject(dc, pen);
            let old_fill = SelectObject(dc, self.field);
            let scale = crate::ui_theme::window_dpi(window).max(96) as f32 / 96.;
            let px = |x: f32| (x * scale).round() as i32;
            let mut client = RECT::default();
            let _ = GetClientRect(window, &mut client);
            let compact = client.bottom < px(COMPACT_CLIENT_HEIGHT as f32);
            let tools_inset = if compact { 0. } else { TOOLS_TOP_INSET as f32 };
            let r = self.rail.frame;
            let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, px(64.), px(64.));
            paint_nav_pill(dc, self.rail.pill, px(50.));
            paint_brand(window, dc, scale, self.page == Page::Home);
            if self.page == Page::Palette {
                crate::ui_theme::card_surface(
                    dc,
                    self.palette_search,
                    px(PALETTE_SEARCH_DIAMETER as f32),
                    true,
                );
                let search = self.palette_search;
                let center = search.left + px(17.).min((search.right - search.left) / 2);
                let middle = (search.top + search.bottom) / 2;
                messages::draw_icon(
                    dc,
                    RECT {
                        left: center - px(8.),
                        top: middle - px(8.),
                        right: center + px(9.),
                        bottom: middle + px(9.),
                    },
                    COMMAND_MARK,
                    FG,
                );
            }
            if matches!(self.page, Page::Conversation | Page::History) {
                crate::ui_theme::card_surface(
                    dc,
                    self.chat_surface(px(11.)),
                    px(if self.page == Page::Conversation {
                        50.
                    } else {
                        26.
                    }),
                    false,
                );
                paint_workspace_wave(dc, self.bounds[0], scale);
                if self.page == Page::Conversation && !self.rich_transcript {
                    messages::draw_conversation_labels(
                        window,
                        dc,
                        self.bounds[0],
                        self.conversation_day,
                        None,
                    );
                }
                crate::ui_theme::card_surface(
                    dc,
                    self.bounds[1],
                    px(if self.page == Page::Conversation {
                        43.
                    } else {
                        29.
                    }),
                    true,
                );
            }
            let tools_left = tools_body_left((client.right as f32 / scale) as i32) as f32;
            let panel_bottom = self.rail.frame.top - px(14.);
            let panel = |left, top, right, bottom, surface| {
                let rect = RECT {
                    left,
                    top,
                    right,
                    bottom,
                };
                if surface {
                    crate::ui_theme::card_surface(dc, rect, px(26.), false);
                } else {
                    let _ = RoundRect(dc, left, top, right, bottom, px(24.), px(24.));
                }
            };
            if self.tools_section() {
                panel(
                    px(16.),
                    px(99. + tools_inset),
                    px(tools_left - 15.),
                    panel_bottom,
                    true,
                );
                panel(
                    px(tools_left - 8.),
                    px(87. + tools_inset),
                    client.right - px(14.),
                    panel_bottom,
                    true,
                );
            }
            if matches!(self.page, Page::Tools | Page::Organizer) {
                for (left, right) in [
                    (px(16.), px(tools_left - 15.)),
                    (px(tools_left - 8.), client.right - px(14.)),
                ] {
                    paint_workspace_wave(
                        dc,
                        RECT {
                            left,
                            right,
                            top: panel_bottom - px(50.),
                            bottom: panel_bottom,
                        },
                        scale,
                    );
                }
            }
            if self.page == Page::Gaming {
                let split = px(24.) + (client.right - px(48.)) * 53 / 100;
                panel(px(24.), px(94.), split, panel_bottom, true);
                panel(
                    split + px(8.),
                    px(94.),
                    client.right - px(24.),
                    panel_bottom,
                    true,
                );
                let old = SelectObject(
                    dc,
                    crate::typography::at(window, lex_capsule::typography::Role::Heading),
                );
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, FG);
                for (caption, left) in [
                    ("Статус и ресурсы", px(42.)),
                    ("Игровые подсказки", split + px(26.)),
                ] {
                    let mut title = RECT {
                        left,
                        top: px(105.),
                        right: client.right - px(40.),
                        bottom: px(137.),
                    };
                    let mut text: Vec<_> = caption.encode_utf16().collect();
                    let _ = DrawTextW(dc, &mut text, &mut title, DT_SINGLELINE | DT_VCENTER);
                }
                let _ = SelectObject(
                    dc,
                    crate::typography::at(window, lex_capsule::typography::Role::Caption),
                );
                let _ = SetTextColor(dc, MUTED);
                let mut source = RECT {
                    left: px(42.),
                    top: if compact {
                        panel_bottom - px(28.)
                    } else {
                        px(436.)
                    },
                    right: split - px(14.),
                    bottom: if compact {
                        panel_bottom - px(4.)
                    } else {
                        px(460.)
                    },
                };
                let mut scope: Vec<_> = "Загрузка системы · GPU без модели LEX"
                    .encode_utf16()
                    .collect();
                let _ = DrawTextW(
                    dc,
                    &mut scope,
                    &mut source,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                let _ = SelectObject(dc, old);
            }
            if matches!(self.page, Page::Tools | Page::Organizer) {
                let badge = RECT {
                    left: px(tools_left + 20.),
                    right: px(tools_left + 67.),
                    top: px(103. + tools_inset),
                    bottom: px(150. + tools_inset),
                };
                crate::ui_theme::card_surface(dc, badge, px(24.), true);
                draw_sidebar_icon(dc, ORGANIZER, badge, (96. * scale).round() as i32, FG);
                let label = |title: &str, left: f32, top: f32, color, role| {
                    let old = SelectObject(dc, crate::typography::at(window, role));
                    let _ = SetBkMode(dc, TRANSPARENT);
                    let _ = SetTextColor(dc, color);
                    let mut rect = RECT {
                        left: px(left),
                        top: px(top),
                        right: client.right - px(32.),
                        bottom: px(top + 29.),
                    };
                    let mut raw: Vec<_> = title.encode_utf16().collect();
                    let _ = DrawTextW(
                        dc,
                        &mut raw,
                        &mut rect,
                        DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
                    );
                    let _ = SelectObject(dc, old);
                };
                use lex_capsule::typography::Role;
                label(
                    "Дела и документы",
                    tools_left + 82.,
                    100. + tools_inset,
                    FG,
                    Role::Heading,
                );
                label(
                    "Задачи, заметки и рабочие материалы",
                    tools_left + 82.,
                    127. + tools_inset,
                    MUTED,
                    Role::Body,
                );
                let action_extra = if compact {
                    0.
                } else {
                    tools_action_extra((client.right as f32 / scale) as i32) as f32
                };
                let right = client.right - px(38.);
                let field = RECT {
                    left: px(tools_left + 17.),
                    right,
                    top: px(157. + tools_inset),
                    bottom: px(197. + tools_inset),
                };
                crate::ui_theme::card_surface(dc, field, px(21.), false);
                let list = if self.organizer_list.0 == 0 {
                    self.details[0]
                } else {
                    self.organizer_list
                };
                let mut list_bounds = RECT::default();
                let _ = GetWindowRect(list, &mut list_bounds);
                let mut list_end = [POINT {
                    x: list_bounds.right,
                    y: list_bounds.bottom,
                }];
                MapWindowPoints(HWND::default(), window, &mut list_end);
                crate::ui_theme::card_surface(
                    dc,
                    RECT {
                        left: field.left,
                        right,
                        top: px(288. + tools_inset + action_extra),
                        bottom: (list_end[0].y + px(8.)).clamp(
                            px(346. + tools_inset + action_extra),
                            (panel_bottom - px(16.)).max(px(346. + tools_inset + action_extra)),
                        ),
                    },
                    px(28.),
                    false,
                );
                label(
                    "Задачи, заметки и напоминания",
                    tools_left + 24.,
                    284. + tools_inset + action_extra,
                    FG,
                    Role::Emphasis,
                );
            }
            if matches!(self.page, Page::Conversation | Page::History) {
                let card = self.bounds[0];
                crate::ui_theme::card_surface(
                    dc,
                    self.chat_rail(scale),
                    px(if self.page == Page::Conversation {
                        43.
                    } else {
                        26.
                    }),
                    false,
                );
                if self.page == Page::Conversation {
                    messages::draw_history_heading(window, dc, card.top);
                }
            }
            if self.page == Page::Home {
                self.draw_dashboard(window, dc, scale);
            }
            if self.page == Page::Home
                && (client.right >= px(690.) || self.music_layout.sample(Instant::now()) >= 0.97)
            {
                let _ = SelectObject(dc, self.field);
                let _ = SelectObject(dc, pen);
                let r = self.music_bounds;
                crate::ui_theme::card_surface(dc, r, px(47.), true);
                if self.music.is_none() {
                    let font =
                        crate::typography::at(window, lex_capsule::typography::Role::Heading);
                    let old = SelectObject(dc, font);
                    let _ = SetBkMode(dc, TRANSPARENT);
                    let mut area = RECT {
                        left: r.left + px(18.),
                        top: r.top + px(20.),
                        right: r.right - px(12.),
                        bottom: r.bottom - px(12.),
                    };
                    for (text, color) in [("Музыка", FG), ("Нет активного плеера", MUTED)]
                    {
                        let mut label: Vec<_> = text.encode_utf16().collect();
                        let _ = SetTextColor(dc, color);
                        let _ = DrawTextW(
                            dc,
                            &mut label,
                            &mut area,
                            DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                        );
                        let _ = SelectObject(
                            dc,
                            crate::typography::at(window, lex_capsule::typography::Role::Body),
                        );
                        area.top += px(29.);
                    }
                    let _ = SelectObject(dc, old);
                }
                if let Some(music) = &self.music {
                    media::draw_track(window, dc, r, music, scale);
                }
            }
            let _ = SelectObject(dc, old_pen);
            let _ = SelectObject(dc, old_fill);
            let _ = DeleteObject(pen);
        }
    }

    fn refresh(&mut self) {
        let developer = self.view.developer_tab();
        if self.rail.developer != developer {
            self.rail.developer = developer;
            let window = unsafe { GetParent(self.controls[2]) };
            self.rail.frame = RECT::default();
            self.rail.layout(window, self.active_sidebar_id(), true);
            unsafe {
                let _ = InvalidateRect(window, None, true);
            }
        }
        let Ok(view) = self.view.0.lock() else { return };
        let reading = view.busy && !view.spoken.is_empty();
        let label = self.controls[5];
        unsafe {
            let window = GetParent(label);
            let timer_wanted =
                reading && IsWindowVisible(label).as_bool() && !IsIconic(window).as_bool();
            if timer_wanted != self.spoken_clock {
                self.spoken_clock = if timer_wanted {
                    SetTimer(window, READ_ALONG_TIMER, 24, None) != 0
                } else {
                    let _ = KillTimer(window, READ_ALONG_TIMER);
                    false
                };
            }
        }
        if self.revision == view.revision {
            return;
        }
        self.revision = view.revision;
        let has_reply = !view.last_reply.is_empty();
        unsafe {
            let _ = EnableWindow(self.controls[6], has_reply);
            let _ = PostMessageW(
                GetParent(self.controls[6]),
                POSITION_REPLY_ACTIONS,
                WPARAM(0),
                LPARAM(0),
            );
        }
        unsafe {
            let range = if self.page == Page::History {
                self.date_range
            } else {
                (None, None)
            };
            let rows: Vec<_> = view
                .titles
                .iter()
                .enumerate()
                .filter_map(|(index, _)| {
                    if range == (None, None)
                        || view
                            .dates
                            .get(index)
                            .copied()
                            .flatten()
                            .is_some_and(|date| messages::local_date_in_range(date, range))
                    {
                        Some(index)
                    } else {
                        None
                    }
                })
                .collect();
            if self.page == Page::Home
                && (self.chat_dates != view.dates || self.titles != view.titles)
            {
                let _ = InvalidateRect(GetParent(self.controls[0]), Some(&self.bounds[1]), false);
            }
            if self.chat_dates != view.dates {
                self.chat_dates.clone_from(&view.dates);
                let _ = InvalidateRect(self.controls[0], None, false);
            }
            let conversation_day = view
                .active
                .and_then(|index| view.dates.get(index).copied().flatten());
            if self.conversation_day != conversation_day {
                self.conversation_day = conversation_day;
                let _ = InvalidateRect(self.controls[2], None, false);
                let _ = InvalidateRect(GetParent(self.controls[0]), None, false);
            }
            if self.titles != view.titles || self.visible_chats != rows {
                SendMessageW(self.controls[0], LB_RESETCONTENT, WPARAM(0), LPARAM(0));
                for &index in &rows {
                    SendMessageW(
                        self.controls[0],
                        LB_ADDSTRING,
                        WPARAM(0),
                        LPARAM(wide(&view.titles[index]).as_ptr() as isize),
                    );
                }
                self.titles.clone_from(&view.titles);
                self.visible_chats = rows;
            }
            let row = view
                .active
                .and_then(|active| self.visible_chats.iter().position(|&index| index == active));
            SendMessageW(
                self.controls[0],
                LB_SETCURSEL,
                WPARAM(row.unwrap_or(usize::MAX)),
                LPARAM(0),
            );
            let draft = view.displayed_draft();
            // Let the space for Copy scroll with the last reply. The next turn
            // reuses these two paragraph breaks, outside the message itself.
            let footer = self.rich_transcript && has_reply && !view.busy && draft.is_empty();
            let transcript = if footer {
                std::borrow::Cow::Owned(format!("{}\r\n\r\n", view.transcript))
            } else if draft.is_empty() {
                std::borrow::Cow::Borrowed(view.transcript.as_str())
            } else {
                std::borrow::Cow::Owned(format!("{}\r\n\r\nLEX\r\n{}", view.transcript, draft))
            };
            if self.transcript != transcript.as_ref()
                || self.transcript_footer != footer
                || self.transcript_styles != view.transcript_styles
            {
                let editor = self.controls[2];
                let saved = (self.displayed_chat == view.active && self.rich_transcript)
                    .then(|| messages::preserved_view(editor))
                    .flatten();
                self.displayed_chat = view.active;
                let visible = IsWindowVisible(editor).as_bool();
                if visible {
                    SendMessageW(editor, WM_SETREDRAW, WPARAM(0), LPARAM(0));
                }
                let old_len = if self.rich_transcript {
                    caption_units(&self.transcript)
                } else {
                    GetWindowTextLengthW(editor)
                };
                let delta = transcript.strip_prefix(&self.transcript);
                let text_start = if delta.is_some() { old_len } else { 0 };
                if let Some(delta) = delta {
                    let _ = SendMessageW(
                        editor,
                        EM_SETSEL,
                        WPARAM(old_len as usize),
                        LPARAM(old_len as isize),
                    );
                    if self.rich_transcript {
                        set_transcript_style(editor, true, FG, false);
                    }
                    let _ = SendMessageW(
                        editor,
                        EM_REPLACESEL,
                        WPARAM(0),
                        LPARAM(wide(delta).as_ptr() as isize),
                    );
                } else {
                    let _ = SetWindowTextW(editor, PCWSTR(wide(&transcript).as_ptr()));
                    if self.rich_transcript {
                        SendMessageW(editor, EM_SETSEL, WPARAM(0), LPARAM(-1));
                        set_transcript_style(editor, true, FG, false);
                    }
                }
                if self.rich_transcript {
                    for (index, &(start, end, lex)) in view.speaker_marks.iter().enumerate() {
                        if start >= text_start {
                            let next = view
                                .speaker_marks
                                .get(index + 1)
                                .map_or_else(|| caption_units(&view.transcript), |next| next.0 - 2);
                            set_message_indent(editor, start, next, lex);

                            let _ = SendMessageW(
                                editor,
                                EM_SETSEL,
                                WPARAM(start as usize),
                                LPARAM(end as isize),
                            );
                            set_transcript_style(editor, true, if lex { FG } else { MUTED }, true);
                        }
                    }
                    if !draft.is_empty() {
                        let at = caption_units(&view.transcript) + 2;
                        if at >= text_start {
                            set_message_indent(editor, at, caption_units(&transcript), true);
                            let _ = SendMessageW(
                                editor,
                                EM_SETSEL,
                                WPARAM(at as usize),
                                LPARAM((at + 3) as isize),
                            );
                            set_transcript_style(editor, true, FG, true);
                        }
                    }
                }
                let end = if self.rich_transcript {
                    caption_units(&transcript)
                } else {
                    GetWindowTextLengthW(editor)
                };
                if self.rich_transcript {
                    let styles_changed = self.transcript_styles != view.transcript_styles;
                    if styles_changed {
                        self.transcript_styles.clone_from(&view.transcript_styles);
                    }
                    let first = if styles_changed {
                        0
                    } else {
                        view.transcript_styles
                            .partition_point(|(range, _)| range.end <= text_start)
                    };
                    messages::apply_styles(editor, 0, &view.transcript_styles[first..]);
                }
                if let Some(saved) = saved {
                    messages::restore_view(editor, saved, end);
                } else {
                    SendMessageW(
                        editor,
                        EM_SETSEL,
                        WPARAM(end as usize),
                        LPARAM(end as isize),
                    );
                    SendMessageW(editor, EM_SCROLLCARET, WPARAM(0), LPARAM(0));
                }
                if self.rich_transcript {
                    messages::update(
                        editor,
                        &view.speaker_marks,
                        (!draft.is_empty()).then(|| caption_units(&view.transcript) + 2),
                        if footer { end - 2 } else { end },
                        (visible && !view.draft.is_empty() && !popup_motion::reduced_motion())
                            .then_some((draft, text_start)),
                    );
                    let window = GetParent(editor);
                    let _ = PostMessageW(window, POSITION_REPLY_ACTIONS, WPARAM(0), LPARAM(0));
                }
                if visible {
                    SendMessageW(editor, WM_SETREDRAW, WPARAM(1), LPARAM(0));
                    let _ = InvalidateRect(editor, None, false);
                }
                self.transcript = transcript.into_owned();
                self.transcript_footer = footer;
            }
            let spoken;
            let queued;
            let status = if reading {
                spoken = format!(
                    "{}{}",
                    read_along::PREFIX,
                    view.spoken.replace(['\r', '\n', '\t'], " ")
                );
                &spoken
            } else if view.queued > 0 {
                queued = format!("В очереди: {}", view.queued);
                &queued
            } else if view.busy {
                &view.status
            } else if let Some(result) = &self.result_notice {
                result
            } else if view.status.is_empty() {
                &self.notice
            } else {
                &view.status
            };
            self.spoken_mark = reading
                .then(|| read_along::label_range(&view.spoken_word))
                .flatten();
            if self.spoken_text != view.spoken || !reading {
                self.spoken_anchor = None;
                self.spoken_text.clone_from(&view.spoken);
            }
            if self.spoken_mark.is_some() {
                self.spoken_anchor.clone_from(&self.spoken_mark);
            }
            let _ = SetWindowTextW(self.controls[5], PCWSTR(wide(status).as_ptr()));
            if self.status_active != view.busy {
                self.status_active = view.busy;
                let _ = EnableWindow(self.compose_tools[3], view.busy);
            }
            for index in [0, 1] {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                    self.controls[index],
                    !view.busy,
                );
            }
            self.sync_send_button();
        }
    }

    fn refresh_spoken_word(&mut self) {
        let Ok(view) = self.view.0.lock() else { return };
        // Apply a replacement or STOP with its caption on this tick. A streaming
        // transcript revision alone does not invalidate the displayed phrase.
        if !view.busy || self.spoken_text != view.spoken {
            drop(view);
            self.refresh();
            return;
        }
        let mark = read_along::label_range(&view.spoken_word);
        if self.spoken_mark != mark {
            self.spoken_mark = mark;
            if self.spoken_mark.is_some() {
                self.spoken_anchor.clone_from(&self.spoken_mark);
            }
            unsafe {
                let _ = InvalidateRect(self.controls[5], None, false);
            }
        }
    }

    fn sync_send_button(&self) {
        let enabled = unsafe { GetWindowTextLengthW(self.controls[3]) } > 0;
        if unsafe { IsWindowEnabled(self.controls[4]).as_bool() } != enabled {
            unsafe {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                    self.controls[4],
                    enabled,
                );
            }
        }
    }

    fn reflow_composer(&mut self, window: HWND) {
        let input = self.controls[3];
        if !unsafe { IsWindowVisible(input).as_bool() } {
            return;
        }
        use windows::Win32::UI::Controls::EM_GETLINECOUNT;
        let lines = unsafe { SendMessageW(input, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 };
        let extra = (lines.clamp(2, 4) as i32 - 2) * 23;
        if self.composer_extra != extra {
            self.composer_extra = extra;
            self.resize(window);
            let _ = unsafe { InvalidateRect(window, None, false) };
        }
    }

    fn history_context(&self, packed: LPARAM) -> Option<(POINT, usize, String)> {
        let list = self.controls[0];
        let (point, keyboard) = messages::menu_point(list, packed);
        let row = unsafe {
            if keyboard {
                SendMessageW(list, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0
            } else {
                let mut client = point;
                if !ScreenToClient(list, &mut client).as_bool() {
                    return None;
                }
                let position = (client.x as u16 as isize) | ((client.y as u16 as isize) << 16);
                let hit = SendMessageW(list, LB_ITEMFROMPOINT, WPARAM(0), LPARAM(position)).0;
                if hit >> 16 != 0 {
                    return None;
                }
                hit
            }
        };
        let index = *self.visible_chats.get(usize::try_from(row).ok()?)?;
        Some((point, index, self.titles.get(index)?.clone()))
    }

    fn refresh_mention(&mut self, window: HWND) {
        if !matches!(self.page, Page::Conversation | Page::History) {
            return;
        }
        let mut input = [0u16; 1201];
        let len = unsafe { GetWindowTextW(self.controls[3], &mut input) }.max(0) as usize;
        let input = &input[..len];
        if self.mention_input == input {
            return;
        }
        self.mention_input.clear();
        self.mention_input.extend_from_slice(input);
        let Some(start) = input.iter().rposition(|&unit| unit == b'@' as u16) else {
            return self.hide_mention(window);
        };
        if start != 0 && ![9u16, 10, 13, 32].contains(&input[start - 1]) {
            return self.hide_mention(window);
        }
        let query = String::from_utf16_lossy(&input[start + 1..]);
        if query.chars().count() > 48 || query.contains([char::from(13), char::from(10)]) {
            return self.hide_mention(window);
        }
        let apps = self
            .view
            .1
            .lock()
            .map(|sections| sections.palette_apps.clone())
            .unwrap_or_default();
        let mut candidates = palette::index(
            &apps,
            &self.view.3.palette_entries(),
            &[
                ("Инструменты", TOOLS),
                ("Библиотека документов", DOCUMENTS),
                ("Команды и сценарии", CUSTOM_COMMANDS),
            ],
            &[],
        );
        if query.trim().is_empty() {
            candidates.sort_by_key(|item| match &item.action {
                palette::Action::Page(_) => 0,
                palette::Action::Send(_) if item.label.starts_with("Приложения") => 1,
                _ => 2,
            });
        }
        let mut selected = palette::search(&candidates, &query);
        selected.truncate(6);
        if selected.is_empty() {
            return self.hide_mention(window);
        }
        self.mention_rows.clear();
        self.mention_start = start;
        unsafe {
            SendMessageW(self.mention, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            SendMessageW(self.mention, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            let mut items: Vec<_> = candidates.into_iter().map(Some).collect();
            for index in selected {
                let item = items[index].take().expect("unique search result");
                let label = wide(&item.label);
                SendMessageW(
                    self.mention,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(label.as_ptr() as isize),
                );
                self.mention_rows.push(item);
            }
            SendMessageW(self.mention, LB_SETCURSEL, WPARAM(0), LPARAM(0));
            SendMessageW(self.mention, WM_SETREDRAW, WPARAM(1), LPARAM(0));

            let _ = ShowWindow(self.mention, SW_SHOWNA);
            let _ = InvalidateRect(self.mention, None, false);
            let height = 7. + self.mention_rows.len() as f32 * 23.;
            self.mention_height.aim(height);
            let tick =
                !popup_motion::reduced_motion() && SetTimer(window, MENTION_TIMER, 16, None) != 0;
            self.mention_tick = Instant::now();
            self.mention_height.advance(0., !tick);
            self.position_mention(window);
        }
    }

    fn hide_mention(&mut self, window: HWND) {
        if self.mention_rows.is_empty() {
            return;
        }
        self.mention_rows.clear();
        self.mention_height.aim(0.);
        self.mention_height.advance(0., true);
        unsafe {
            let _ = ShowWindow(self.mention, SW_HIDE);

            let _ = KillTimer(window, MENTION_TIMER);
        }
    }

    fn position_mention(&self, window: HWND) {
        unsafe {
            let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
            let px = |v: i32| (v * dpi + 48) / 96;
            let height = px(self.mention_height.value.round() as i32).max(1);
            SendMessageW(
                self.mention,
                LB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(px(23) as isize),
            );
            let _ = SetWindowPos(
                self.mention,
                HWND_TOP,
                self.bounds[1].left,
                self.bounds[1].top - height - px(6),
                px(404),
                height,
                SWP_NOACTIVATE,
            );
        }
    }

    fn mention_key(&mut self, window: HWND, key: u16) {
        if self.mention_rows.is_empty() {
            return;
        }
        if key == VK_ESCAPE.0 {
            return self.hide_mention(window);
        }
        let row = unsafe { SendMessageW(self.mention, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
        if key == VK_UP.0 || key == VK_DOWN.0 {
            let last = self.mention_rows.len().saturating_sub(1) as isize;
            let next = (row + if key == VK_DOWN.0 { 1 } else { -1 }).clamp(0, last);
            unsafe {
                SendMessageW(self.mention, LB_SETCURSEL, WPARAM(next as usize), LPARAM(0));
            }
            return;
        }
        let Some(item) = usize::try_from(row)
            .ok()
            .and_then(|index| self.mention_rows.get(index))
        else {
            return;
        };
        let action = item.action.clone();
        let mut draft = self.mention_input[..self.mention_start].to_vec();
        self.hide_mention(window);
        if let palette::Action::Send(phrase) = &action {
            draft.extend(phrase.encode_utf16());
        }
        let end = draft.len();
        draft.push(0);
        unsafe {
            let edit = self.controls[3];
            let _ = SetWindowTextW(edit, PCWSTR(draft.as_ptr()));
            let _ = SetFocus(edit);
            SendMessageW(edit, EM_SETSEL, WPARAM(end), LPARAM(end as isize));
            if let palette::Action::Page(id) = action {
                let target = if NAV.contains(&id) || id == DOCUMENTS {
                    self.owner
                } else {
                    window
                };
                let _ = PostMessageW(target, WM_COMMAND, WPARAM(id), LPARAM(0));
            }
        }
    }

    fn apply_date_range(&mut self, clear: bool) {
        unsafe {
            if clear {
                for edit in &self.date_controls[..2] {
                    if self.date_pickers {
                        messages::clear_date_picker(*edit);
                    } else {
                        let _ = SetWindowTextW(*edit, w!(""));
                    }
                }
            }
            let read = |handle| {
                if self.date_pickers {
                    return messages::read_date_picker(handle);
                }
                let mut buffer = [0u16; 11];
                let n = GetWindowTextW(handle, &mut buffer).max(0) as usize;
                parse_date(&String::from_utf16_lossy(&buffer[..n]))
            };
            let (Ok(start), Ok(end)) = (read(self.date_controls[0]), read(self.date_controls[1]))
            else {
                let _ = SetWindowTextW(self.date_controls[4], w!("Формат ГГГГ-ММ-ДД"));
                return;
            };
            if matches!((start, end), (Some(start), Some(end)) if start > end) {
                let _ = SetWindowTextW(self.date_controls[4], w!("Проверьте даты"));
                return;
            }
            self.date_range = (start, end.map(|day| day + 86_400));
            self.revision = u64::MAX;
            self.refresh();
            let caption = if clear {
                String::new()
            } else {
                format!("Бесед: {}", self.visible_chats.len())
            };
            let _ = SetWindowTextW(self.date_controls[4], PCWSTR(wide(&caption).as_ptr()));
        }
    }

    fn refresh_music(&mut self, window: HWND) {
        let next = if self.page == Page::Home {
            lex_capsule::current_music()
        } else {
            None
        };
        let available = next.is_some();
        let now = Instant::now();
        let visible = unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() };
        let meter_active = visible && next.as_ref().is_some_and(|track| track.playing);
        let reduced = popup_motion::reduced_motion() || !visible;
        lex_capsule::set_music_meter_visible(meter_active);
        let peak = next
            .as_ref()
            .filter(|_| meter_active)
            .and_then(|track| lex_capsule::music_meter_peak(&track.source));
        if self.music_meter_peak != peak {
            self.music_meter_peak = peak;
            unsafe {
                let _ = InvalidateRect(self.music_controls[8], None, false);
            }
        }
        let mut notice_changed = false;
        if let Some(message) = lex_capsule::take_music_notice() {
            self.remember_notice(message);
            self.music_notice = Some((message, now + Duration::from_secs(3)));
            notice_changed = true;
        } else if self.music_notice.is_some_and(|(_, until)| now >= until) {
            self.music_notice = None;
            notice_changed = true;
        }
        let changed = self.music != next;
        let toggled = self.music.is_some() != available;
        let playback_changed = self.music.as_ref().is_some_and(|music| music.playing)
            != next.as_ref().is_some_and(|music| music.playing);
        if playback_changed {
            let playing = next.as_ref().is_some_and(|music| music.playing);
            self.music_switch_tick = now;
            self.music_switch.aim(if playing { 1. } else { 0. });
            self.music_switch.advance(0., reduced || toggled);
        }
        if toggled {
            self.music_layout.retarget(
                available,
                now,
                if reduced || self.page != Page::Home {
                    Duration::ZERO
                } else {
                    FAST
                },
            );
        }
        if changed || notice_changed {
            self.music = next;
            unsafe {
                if let Some(music) = &self.music {
                    let title = if music.title.trim().is_empty() {
                        "Медиасессия Windows"
                    } else {
                        music.title.trim()
                    };
                    let _ = SetWindowTextW(self.music_controls[0], PCWSTR(wide(title).as_ptr()));
                    let _ = SetWindowTextW(
                        self.music_controls[1],
                        PCWSTR(
                            wide(
                                self.music_notice
                                    .map_or(music.artist.as_str(), |(message, _)| message),
                            )
                            .as_ptr(),
                        ),
                    );
                    let _ = SetWindowTextW(
                        self.music_controls[3],
                        if music.playing {
                            w!("Пауза")
                        } else {
                            w!("Играть")
                        },
                    );
                    let _ = SetWindowTextW(
                        self.music_controls[6],
                        match music.shuffle {
                            Some(true) => w!("Перемешивание включено"),
                            Some(false) => w!("Перемешивание выключено"),
                            None => w!("Перемешивание недоступно"),
                        },
                    );
                    let _ = SetWindowTextW(
                        self.music_controls[7],
                        match music.repeat {
                            Some(lex_capsule::MusicRepeat::Off) => w!("Повтор выключен"),
                            Some(lex_capsule::MusicRepeat::Track) => w!("Повтор композиции"),
                            Some(lex_capsule::MusicRepeat::Queue) => w!("Повтор очереди"),
                            None => w!("Повтор недоступен"),
                        },
                    );
                    for (index, enabled) in [
                        (2, music.can_previous),
                        (3, music.can_toggle),
                        (4, music.can_next),
                        (5, false),
                        (6, music.shuffle.is_some()),
                        (7, music.repeat.is_some()),
                        (9, music.can_seek),
                    ] {
                        let _ = EnableWindow(self.music_controls[index], enabled);
                    }
                }
                let _ = InvalidateRect(window, Some(&self.music_bounds), false);
                for control in &self.music_controls[2..] {
                    let _ = InvalidateRect(*control, None, false);
                }
            }
        }
        let animate = meter_active;
        self.music_switch
            .advance(elapsed(now, &mut self.music_switch_tick), reduced);
        let run = animate || self.music_layout.running(now) || self.music_switch.running();
        unsafe {
            if (animate != self.music_animate || toggled || playback_changed) && run {
                let _ = SetTimer(
                    window,
                    MUSIC_TIMER,
                    if self.music_layout.running(now) || self.music_switch.running() {
                        16
                    } else if reduced {
                        125
                    } else {
                        50
                    },
                    None,
                );
            } else if !run {
                let _ = KillTimer(window, MUSIC_TIMER);
            }
        }
        self.music_animate = animate;
        if toggled && !self.music_layout.running(now) {
            self.resize(window);
        }
        let show = available && self.music_layout.sample(now) >= 0.97;
        for control in self.music_controls {
            unsafe {
                if IsWindowVisible(control).as_bool() != show {
                    let _ = ShowWindow(control, if show { SW_SHOWNA } else { SW_HIDE });
                }
            }
        }
    }

    fn refresh_home_status(&mut self, window: HWND) {
        let Ok(sections) = self.view.1.lock() else {
            return;
        };
        let status = match (
            self.status_active,
            sections.dictation_active,
            sections.voice_ready,
        ) {
            (true, _, _) => HomeStatus::Busy,
            (_, true, _) if !sections.dictation_paused => HomeStatus::Listening,
            (_, _, Some(true)) => HomeStatus::Ready,
            (_, _, Some(false)) => HomeStatus::TextOnly,
            _ => HomeStatus::Starting,
        };
        let indicators = (
            sections.dictation_available,
            sections.tts_enabled,
            sections.model,
        );
        if self.indicators != indicators || self.home_status != status {
            self.indicators = indicators;
            if self.page == Page::Home {
                unsafe {
                    let _ = InvalidateRect(window, None, false);
                }
            }
        }
        if self.home_status == status {
            return;
        }
        self.home_status = status;
        unsafe {
            let _ = SetWindowTextW(self.home[1], PCWSTR(wide(status.label()).as_ptr()));
            let now = Instant::now();
            self.home_status_motion = Tween::new(now);
            let animate = !popup_motion::reduced_motion()
                && IsWindowVisible(self.home[1]).as_bool()
                && !IsIconic(window).as_bool()
                && SetTimer(window, HOME_STATUS_TIMER, 16, None) != 0;
            self.home_status_motion.retarget(
                true,
                now,
                if animate {
                    Duration::from_millis(160)
                } else {
                    Duration::ZERO
                },
            );
            let _ = InvalidateRect(self.home[1], None, false);
        }
    }

    fn refresh_dictation(&mut self) {
        if self.page != Page::Home {
            return;
        }
        let Ok(sections) = self.view.1.lock() else {
            return;
        };
        if sections.dictation_active && !self.dictation_active && !self.dictation_open {
            self.dictation_open = true;
            drop(sections);
            self.resize(unsafe { GetParent(self.home[5]) });
            return;
        }
        let state = match (sections.dictation_available, sections.dictation_active) {
            (Some(false), _) => "Микрофон неактивен",
            (_, true) if sections.dictation_paused => "Пауза",
            (_, true) => "Слушаю…",
            (Some(true), false) => "Микрофон готов",
            (None, false) => "Проверка микрофона",
        };
        unsafe {
            let parent = GetParent(self.dictation_controls[1]);
            let live = sections.dictation_active
                && !sections.dictation_paused
                && !popup_motion::reduced_motion()
                && IsWindowVisible(self.dictation_controls[1]).as_bool()
                && IsWindowVisible(parent).as_bool()
                && !IsIconic(parent).as_bool();
            if live != self.dictation_meter_timer {
                self.dictation_meter_timer =
                    live && SetTimer(parent, DICTATION_LIVE_TIMER, 33, None) != 0;
                if !self.dictation_meter_timer {
                    let _ = KillTimer(parent, DICTATION_LIVE_TIMER);
                }
            }
            if state != self.dictation_status {
                self.dictation_status = state;
                let _ = SetWindowTextW(self.dictation_controls[5], PCWSTR(wide(state).as_ptr()));
                let _ = InvalidateRect(self.dictation_controls[5], None, false);
            }
            if self.dictation_active != sections.dictation_active
                || self.dictation_paused != sections.dictation_paused
            {
                let name = if sections.dictation_paused {
                    w!("Продолжить диктовку")
                } else if sections.dictation_active {
                    w!("Приостановить диктовку")
                } else {
                    w!("Начать диктовку")
                };
                let _ = SetWindowTextW(self.dictation_controls[4], name);
                for index in [0, 1, 4] {
                    let _ = InvalidateRect(self.dictation_controls[index], None, false);
                }
            }
            self.dictation_paused = sections.dictation_paused;
            for index in [6, 7] {
                let control = self.dictation_controls[index];
                if IsWindowEnabled(control).as_bool() != sections.dictation_active {
                    let _ = EnableWindow(control, sections.dictation_active);
                }
            }
            let text_changed = self.dictation_text != sections.dictation_text;
            if text_changed {
                self.dictation_text.clone_from(&sections.dictation_text);
                let _ = SetWindowTextW(
                    self.dictation_controls[2],
                    PCWSTR(wide(&crlf(&self.dictation_text)).as_ptr()),
                );
            }
            let copy = !self.dictation_text.trim().is_empty();
            if IsWindowEnabled(self.dictation_controls[3]).as_bool() != copy {
                let _ = EnableWindow(self.dictation_controls[3], copy);
            }
            let mut transcript = RECT::default();
            let _ = GetClientRect(self.dictation_controls[2], &mut transcript);
            let show_transcript = self.dictation_open
                && copy
                && transcript.bottom >= (23 * crate::ui_theme::window_dpi(parent) as i32 / 96);
            for control in [self.dictation_controls[2], self.dictation_controls[3]] {
                let show = show_transcript;
                if IsWindowVisible(control).as_bool() != show {
                    let _ = ShowWindow(control, if show { SW_SHOWNA } else { SW_HIDE });
                }
            }
            if copy && text_changed {
                sync_detail_scrollbar(self.dictation_controls[2]);
            }
            if (self.dictation_level - sections.dictation_level).abs() > 0.01
                || self.dictation_active != sections.dictation_active
            {
                self.dictation_level = if sections.dictation_paused || !sections.dictation_active {
                    0.
                } else if popup_motion::reduced_motion() {
                    sections.dictation_level
                } else {
                    self.dictation_level + 0.38 * (sections.dictation_level - self.dictation_level)
                };
                self.dictation_active = sections.dictation_active;
                let _ = InvalidateRect(self.dictation_controls[1], None, false);
            }
        }
    }

    fn refresh_details(&mut self) {
        let Ok(sections) = self.view.1.lock() else {
            return;
        };
        if self.page == Page::Gaming
            && self
                .game_sample_at
                .is_none_or(|instant| instant.elapsed() >= Duration::from_secs(2))
        {
            self.game_sample_at = Some(Instant::now());
            let availability = |value: Option<f64>| {
                value.map_or_else(|| "—".to_owned(), |value| format!("{value:.0}%"))
            };
            use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
            let mut info = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            let used = unsafe { GlobalMemoryStatusEx(&mut info) }.ok().map(|()| {
                info.ullTotalPhys.saturating_sub(info.ullAvailPhys) as f64 / 1_073_741_824.
            });
            let ram = used.map_or_else(|| "—".into(), |value| format!("{value:.1} ГиБ"));
            let session = sections.game_pid.map_or_else(
                || "Deadlock · Сеанс не запущен".into(),
                |pid| format!("Deadlock · Сеанс активен\nПроцесс {pid}"),
            );
            let metrics = [
                session,
                format!("CPU\n{}", availability(sections.gaming_load.cpu)),
                format!("GPU\n{}", availability(sections.gaming_load.gpu)),
                format!("RAM\n{ram}"),
                format!(
                    "VRAM\n{}",
                    sections.gaming_load.dedicated_gpu_bytes.map_or_else(
                        || "—".into(),
                        |bytes| format!("{:.1} ГиБ", bytes as f64 / 1_073_741_824.),
                    ),
                ),
                "Температура\n—".into(),
                "FPS\n—".into(),
            ];
            unsafe {
                let can_end = sections.game_pid.is_some();
                if IsWindowEnabled(self.details[3]).as_bool() != can_end {
                    let _ = EnableWindow(self.details[3], can_end);
                }
                for (control, text) in self.game_controls.into_iter().zip(&metrics) {
                    let mut current = [0u16; 100];
                    let count = GetWindowTextW(control, &mut current).max(0) as usize;
                    let value = wide(text);
                    if current[..count] != value[..value.len() - 1] {
                        let _ = SetWindowTextW(control, PCWSTR(value.as_ptr()));
                        let _ = InvalidateRect(control, None, false);
                    }
                }
            }
        }
        if matches!(self.page, Page::Organizer | Page::Tools) {
            if self.displayed_organizer.as_ref() != Some(&sections.organizer) {
                let selected_id = organizer::selected(self.organizer_list, &self.organizer_rows)
                    .and_then(organizer::Row::id);
                let previous_count = self.organizer_rows.len();
                self.organizer_rows = organizer::Row::from_snapshot(&sections.organizer);
                self.displayed_organizer = Some(sections.organizer.clone());
                drop(sections);
                self.refresh_organizer_list(selected_id);
                if previous_count != self.organizer_rows.len() {
                    let parent = unsafe { GetParent(self.details[0]) };
                    if parent.0 != 0 {
                        self.resize(parent);
                    }
                }
            }
            return;
        }
        if self.page != Page::Gaming {
            return;
        }
        let text = if sections.gaming.is_empty() {
            "Выберите окно Deadlock для подсказок по игре. Голосовые команды: «игровая подсказка», «прочитай HUD»."
        } else {
            sections.gaming.as_str()
        };
        if self.displayed_details != text {
            self.displayed_details = text.to_owned();
            unsafe {
                let _ = SetWindowTextW(self.details[0], PCWSTR(wide(&crlf(text)).as_ptr()));
                let _ = SetWindowTextW(self.game_controls[7], PCWSTR(wide(text).as_ptr()));
                let _ = InvalidateRect(self.game_controls[7], None, false);
                if self.game_details_open {
                    sync_detail_scrollbar(self.details[0]);
                }
            }
        }
    }

    fn refresh_organizer_list(&self, selected_id: Option<u64>) {
        if self.organizer_list.0 == 0 {
            let text = self
                .organizer_rows
                .iter()
                .map(organizer::Row::accessible_text)
                .collect::<Vec<_>>()
                .join("\r\n");
            unsafe {
                let _ = SetWindowTextW(self.details[0], PCWSTR(wide(&text).as_ptr()));
                sync_detail_scrollbar(self.details[0]);
            }
        } else {
            organizer::populate(self.organizer_list, &self.organizer_rows, selected_id);
        }
    }

    fn remember_notice(&mut self, text: &str) {
        if !text.trim().is_empty() && self.recent_notices.front().is_none_or(|last| last != text) {
            self.recent_notices.push_front(text.to_owned());
            self.recent_notices.truncate(8);
        }
        if self.page == Page::Notices {
            self.show_notices();
        }
    }

    fn show_notices(&self) {
        let content = if self.recent_notices.is_empty() {
            "Новых уведомлений нет".to_owned()
        } else {
            self.recent_notices
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\r\n\r\n")
        };
        unsafe {
            let _ = SetWindowTextW(self.sidebar[7], PCWSTR(wide(&content).as_ptr()));
        }
    }

    fn refresh_updates(&mut self) {
        let (text, check, install) = self.updater.status();
        if text != self.update_message {
            unsafe {
                if self.power_notice.is_none() && self.page != Page::Notices {
                    let _ = SetWindowTextW(self.sidebar[7], PCWSTR(wide(&text).as_ptr()));
                }
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                    self.sidebar[5],
                    check,
                );
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                    self.sidebar[6],
                    install,
                );
            }
            self.update_message = text;
        }
    }

    fn command(&mut self, window: HWND, param: usize) {
        let clicked = param & 0xffff;
        if param >> 16 == 0
            && self.goo.open
            && matches!(
                clicked,
                ORGANIZER | DOCUMENTS | CUSTOM_COMMANDS | CLIPBOARD | 107
            )
        {
            self.toggle_goo(window, false);
            if (matches!(self.page, Page::Organizer | Page::Tools) && clicked == ORGANIZER)
                || (self.page == Page::Section && self.section_id == clicked)
            {
                return;
            }
        }
        match (param & 0xffff, param >> 16) {
            (HEADER_PROFILE, 0) => {
                unsafe {
                    let _ = PostMessageW(self.owner, WM_COMMAND, WPARAM(SETTINGS), LPARAM(0));
                }
                return;
            }
            (HEADER_NOTICE, 0) => return self.set_page(window, Page::Notices),
            (GAME_DETAILS, 0) if self.page == Page::Gaming => {
                self.game_details_open = !self.game_details_open;
                unsafe {
                    let _ = SetWindowTextW(
                        self.game_details_button,
                        if self.game_details_open {
                            w!("Скрыть подробности")
                        } else {
                            w!("Подробности")
                        },
                    );
                    let _ = ShowWindow(
                        self.details[0],
                        if self.game_details_open {
                            SW_SHOWNA
                        } else {
                            SW_HIDE
                        },
                    );
                    let _ = ShowWindow(
                        self.game_controls[7],
                        if self.game_details_open {
                            SW_HIDE
                        } else {
                            SW_SHOWNA
                        },
                    );
                    if self.game_details_open {
                        sync_detail_scrollbar(self.details[0]);
                    }
                    let _ = InvalidateRect(window, None, false);
                }
                return;
            }
            (DICTATION_SETTINGS | DICTATION_CONFIRM | DICTATION_CANCEL, 0) => {
                let action = match clicked {
                    DICTATION_SETTINGS => Input::DictationToggle,
                    DICTATION_CONFIRM => Input::DictationConfirm,
                    _ => Input::DictationCancel,
                };
                let _ = self.sender.send(Command::Workspace(action));
                return;
            }
            (MUSIC_SHUFFLE | MUSIC_REPEAT, 0) => {
                if clicked == MUSIC_SHUFFLE {
                    let _ = lex_capsule::shuffle_music();
                } else {
                    let _ = lex_capsule::repeat_music();
                }
                return;
            }
            (UPDATES, 0) => return self.set_page(window, Page::Updates),
            (DICTATION_COPY, 0) => {
                if !self.dictation_text.trim().is_empty()
                    && crate::clipboard::put(&self.dictation_text, window).is_ok()
                {
                    unsafe {
                        let _ = SetWindowTextW(self.dictation_controls[3], w!("Скопировано"));
                        let _ = SetTimer(window, DICTATION_COPY_TIMER, 1700, None);
                    }
                }
                return;
            }
            (GOO_TOGGLE, 0) => return self.toggle_goo(window, !self.goo.open),
            (DATE_APPLY, 0) => return self.apply_date_range(false),
            (DATE_CLEAR, 0) => return self.apply_date_range(true),
            (MUSIC_PREVIOUS, 0) => {
                let _ = lex_capsule::previous_music();
                return;
            }
            (MUSIC_NEXT, 0) => {
                let _ = lex_capsule::next_music();
                return;
            }
            (MUSIC_TOGGLE, 0) => {
                let _ = lex_capsule::toggle_music();
                return;
            }
            (PALETTE, 0) => return self.open_palette(window, window),
            (PALETTE_CLOSE, 0) if self.page == Page::Palette => {
                return self.close_palette(window, PaletteExit::Back);
            }
            (305, n) if n == EN_CHANGE as usize => {
                self.sync_send_button();
                unsafe {
                    let _ = PostMessageW(window, MENTION_UPDATE, WPARAM(0), LPARAM(0));
                    let _ = PostMessageW(window, COMPOSER_REFLOW, WPARAM(0), LPARAM(0));
                }
                return;
            }
            (MENTION_LIST, code) if code == LBN_DBLCLK as usize => {
                return self.mention_key(window, VK_RETURN.0)
            }
            (PALETTE_FIND, n) if n == EN_CHANGE as usize && self.page == Page::Palette => {
                return self.filter_palette()
            }
            (PALETTE_RUN, 0) if self.page == Page::Palette => return self.run_palette(window),
            (PALETTE_RESULTS, n) if n == LBN_DBLCLK as usize && self.page == Page::Palette => {
                return self.run_palette(window)
            }
            _ => {}
        }
        if param >> 16 == 0 {
            match param & 0xffff {
                HOME | ALL_HISTORY | CONVERSATION | HISTORY | NEWS | HELP | ORGANIZER | TOOLS
                | GAMING => {
                    let page = match param & 0xffff {
                        HOME => Page::Home,
                        ALL_HISTORY => Page::History,
                        CONVERSATION => Page::Conversation,
                        HISTORY => Page::History,
                        NEWS => Page::News,
                        ORGANIZER => Page::Organizer,
                        TOOLS => Page::Tools,
                        GAMING => Page::Gaming,
                        _ => Page::Help,
                    };
                    self.set_page(window, page);
                    if page == Page::Conversation {
                        unsafe {
                            let _ = SetFocus(self.controls[3]);
                        }
                    }
                    return;
                }
                WORK_MODES => {
                    unsafe {
                        let _ = PostMessageW(
                            self.owner,
                            crate::tray::SETTINGS_OPTIONS,
                            WPARAM(0),
                            LPARAM(self.home[3].0),
                        );
                    }
                    return;
                }
                OPEN_DICTATION => {
                    self.dictation_open = true;
                    self.set_page(window, Page::Home);
                    return;
                }
                QUICK_DICTATION => {
                    self.dictation_open = !self.dictation_open;
                    self.resize(window);
                    unsafe {
                        let _ = InvalidateRect(window, None, true);
                    }
                    return;
                }
                FIRST_ACTION | SECOND_ACTION | THIRD_ACTION => {
                    let id = param & 0xffff;
                    let mut data = [0u16; 1024];
                    let n = unsafe { GetWindowTextW(self.details[1], &mut data) }.max(0) as usize;
                    let text = String::from_utf16_lossy(&data[..n]).trim().to_owned();
                    let input = if matches!(self.page, Page::Organizer | Page::Tools) {
                        if id == THIRD_ACTION {
                            let number = if text.is_empty() {
                                organizer::selected(self.organizer_list, &self.organizer_rows)
                                    .and_then(organizer::Row::open_task_id)
                            } else {
                                text.trim_start_matches('#').parse().ok()
                            };
                            let Some(number) = number else {
                                self.view.organizer_notice(
                                    "Выберите задачу или укажите её номер, например #3.".into(),
                                );
                                return;
                            };
                            Input::OrganizerComplete(number)
                        } else {
                            if text.is_empty() {
                                return;
                            }
                            Input::OrganizerAdd(text, id == FIRST_ACTION)
                        }
                    } else if self.page == Page::Gaming {
                        match id {
                            FIRST_ACTION => Input::GameChoose,
                            SECOND_ACTION => Input::GameStop,
                            _ => Input::GameAsk(text),
                        }
                    } else {
                        return;
                    };
                    let _ = self.sender.send(Command::Workspace(input));
                    return;
                }
                DOCUMENTS | TOOL_LIBRARY_CARD => {
                    let _ = unsafe {
                        PostMessageW(self.owner, WM_COMMAND, WPARAM(DOCUMENTS), LPARAM(0))
                    };
                    return;
                }
                CHECK_UPDATE => {
                    let owner = self.owner;
                    self.updater.refresh(move || {
                        let _ = unsafe { PostMessageW(owner, UPDATE_READY, WPARAM(0), LPARAM(0)) };
                    });
                    return;
                }
                APPLY_UPDATE => {
                    self.updater.apply();
                    return;
                }
                crate::tray::POWER_CANCEL => {
                    let _ = self.sender.send(Command::CancelPower);
                    return;
                }
                id if NAV.contains(&id) || id == CAPSULE_OPTIONS => {
                    let _ = unsafe { PostMessageW(self.owner, WM_COMMAND, WPARAM(id), LPARAM(0)) };
                    return;
                }
                _ => {}
            }
        }
        let event = param >> 16;
        let action = match (param & 0xffff, event) {
            (COPY_REPLY, 0) => {
                let answer = self
                    .view
                    .0
                    .lock()
                    .map(|view| view.last_reply.clone())
                    .unwrap_or_default();
                if answer.is_empty() {
                    return;
                }
                unsafe {
                    let copied = crate::clipboard::put(&answer, window).is_ok();
                    let label = if copied {
                        w!("Скопировано")
                    } else {
                        w!("Буфер недоступен")
                    };
                    let interval = self
                        .copy_feedback
                        .start(copied, popup_motion::reduced_motion());
                    let _ = SetWindowTextW(self.controls[6], label);
                    let _ = SetTimer(window, COPY_RESET_TIMER, interval, None);
                    let _ = InvalidateRect(self.controls[6], None, false);
                }
                return;
            }
            (COMPOSE_COMMAND, 0) => return self.open_palette(window, window),
            (COMPOSE_MENTION, 0) => {
                unsafe {
                    let input = self.controls[3];
                    let units = GetWindowTextLengthW(input).max(0) as usize;
                    let _ = SetFocus(input);
                    SendMessageW(input, EM_SETSEL, WPARAM(units), LPARAM(units as isize));
                    let insert = if units == 0 { w!("@") } else { w!(" @") };
                    SendMessageW(
                        input,
                        EM_REPLACESEL,
                        WPARAM(1),
                        LPARAM(insert.as_ptr() as isize),
                    );
                }
                return;
            }
            (NEW | COMPOSE_ADD, 0) => Input::New,
            (PICK, code) if code == LBN_SELCHANGE as usize => {
                let index =
                    unsafe { SendMessageW(self.controls[0], LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
                if index < 0 {
                    return;
                }
                let Some(&chat) = self.visible_chats.get(index as usize) else {
                    return;
                };
                Input::Select(chat)
            }
            (STOP_REPLY, 0) => {
                let _ = self.sender.send(Command::CancelWorkspace);
                return;
            }
            (SEND, 0) => {
                let mut buffer = [0u16; 1201];
                let len = unsafe { GetWindowTextW(self.controls[3], &mut buffer) }.max(0) as usize;
                let text = String::from_utf16_lossy(&buffer[..len]).trim().to_owned();
                if text.is_empty() {
                    return;
                }
                Input::Send(text)
            }
            _ => return,
        };
        let clear = matches!(action, Input::Send(_));
        if self.sender.send(Command::Workspace(action)).is_ok() && clear {
            unsafe {
                let _ = SetWindowTextW(self.controls[3], w!(""));
                self.sync_send_button();
                let _ = PostMessageW(window, MENTION_UPDATE, WPARAM(0), LPARAM(0));
                let _ = PostMessageW(window, COMPOSER_REFLOW, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub(crate) fn palette_key(window: HWND, message: &MSG) -> bool {
    if window.0 == 0 || message.message != WM_KEYDOWN {
        return false;
    }
    unsafe {
        if GetParent(message.hwnd) != window || !IsWindowVisible(message.hwnd).as_bool() {
            return false;
        }
        let id = GetDlgCtrlID(message.hwnd) as usize;
        if !matches!(id, PALETTE_FIND | PALETTE_RESULTS | PALETTE_RUN) {
            return false;
        }
        let command = match message.wParam.0 {
            0x0d => PALETTE_RUN,
            0x1b => PALETTE_CLOSE,
            0x26 | 0x28 if id != PALETTE_RESULTS => {
                let results = GetDlgItem(window, PALETTE_RESULTS as i32);
                if results.0 == 0 {
                    return false;
                }
                let row = SendMessageW(results, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                let count = SendMessageW(results, LB_GETCOUNT, WPARAM(0), LPARAM(0)).0;
                if row >= 0 && count > 0 {
                    let next =
                        (row + if message.wParam.0 == 0x26 { -1 } else { 1 }).clamp(0, count - 1);
                    SendMessageW(results, LB_SETCURSEL, WPARAM(next as usize), LPARAM(0));
                }
                return true;
            }
            0x09 => {
                let controls = [PALETTE_FIND, PALETTE_RESULTS, PALETTE_RUN];
                let current = id - PALETTE_FIND;
                let step = if GetKeyState(i32::from(VK_SHIFT.0)) < 0 {
                    2
                } else {
                    1
                };
                for index in 1..3 {
                    let next = controls[(current + step * index) % controls.len()];
                    let control = GetDlgItem(window, next as i32);
                    if control.0 != 0
                        && IsWindowVisible(control).as_bool()
                        && IsWindowEnabled(control).as_bool()
                    {
                        let _ = SetFocus(control);
                        break;
                    }
                }
                return true;
            }
            _ => return false,
        };
        // Ignore key repeat so holding Enter cannot submit more than one action.
        if message.lParam.0 & (1 << 30) == 0 {
            let _ = PostMessageW(window, WM_COMMAND, WPARAM(command), LPARAM(0));
        }
    }
    true
}

pub(crate) fn navigation_key(window: HWND, message: &MSG) -> bool {
    if window.0 == 0
        || !matches!(
            message.message,
            WM_KEYDOWN | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_NCLBUTTONDOWN
        )
    {
        return false;
    }
    unsafe {
        if message.hwnd != window && !IsChild(window, message.hwnd).as_bool() {
            return false;
        }
        if matches!(
            message.message,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_NCLBUTTONDOWN
        ) {
            SendMessageW(
                window,
                WM_CHANGEUISTATE,
                WPARAM(UIS_SET as usize | ((UISF_HIDEFOCUS as usize) << 16)),
                LPARAM(0),
            );
            return false;
        }
        let control_id = GetDlgCtrlID(message.hwnd) as usize;
        let mention = GetDlgItem(window, MENTION_LIST as i32);
        if matches!(control_id, 305 | MENTION_LIST)
            && IsWindowVisible(mention).as_bool()
            && [VK_UP, VK_DOWN, VK_RETURN, VK_ESCAPE]
                .iter()
                .any(|key| usize::from(key.0) == message.wParam.0)
        {
            if message.wParam.0 != usize::from(VK_RETURN.0) || message.lParam.0 & (1 << 30) == 0 {
                let _ = PostMessageW(window, MENTION_KEY, message.wParam, LPARAM(0));
            }
            return true;
        }
        if message.wParam.0 == usize::from(VK_ESCAPE.0)
            && SendMessageW(window, GOO_CLOSE, WPARAM(0), LPARAM(0)).0 != 0
        {
            return true;
        }
        if message.wParam.0 == usize::from(VK_TAB.0) {
            show_keyboard_focus(window);
            if IsDialogMessageW(window, message).as_bool() {
                return true;
            }
        }
        if [VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_HOME, VK_END]
            .iter()
            .any(|key| usize::from(key.0) == message.wParam.0)
            && GetParent(message.hwnd) == window
            && SendMessageW(window, RAIL_NAVIGATE, message.wParam, LPARAM(0)).0 != 0
        {
            return true;
        }
        if message.wParam.0 == usize::from(VK_RETURN.0) && GetParent(message.hwnd) == window {
            let id = GetDlgCtrlID(message.hwnd) as usize;
            if id == 305 && GetKeyState(i32::from(VK_SHIFT.0)) >= 0 {
                let send = GetDlgItem(window, SEND as i32);
                if message.lParam.0 & (1 << 30) == 0 && IsWindowEnabled(send).as_bool() {
                    SendMessageW(send, BM_CLICK, WPARAM(0), LPARAM(0));
                }
                return true;
            }
            if is_navigation_button(id)
                || matches!(
                    id,
                    DOCUMENTS
                        | TOOL_LIBRARY_CARD
                        | DATE_APPLY
                        | DATE_CLEAR
                        | MUSIC_TOGGLE
                        | MUSIC_PREVIOUS
                        | MUSIC_NEXT
                        | SEND
                        | STOP_REPLY
                        | GOO_TOGGLE
                        | DICTATION_COPY
                        | COPY_REPLY
                        | DICTATION_SETTINGS
                        | DICTATION_CONFIRM
                        | DICTATION_CANCEL
                        | MUSIC_SHUFFLE
                        | MUSIC_REPEAT
                        | HEADER_NOTICE
                        | HEADER_PROFILE
                        | ALL_HISTORY
                        | QUICK_DICTATION
                        | CAPSULE_OPTIONS
                        | WORK_MODES
                        | GAME_DETAILS
                )
            {
                if message.lParam.0 & (1 << 30) == 0 {
                    SendMessageW(message.hwnd, BM_CLICK, WPARAM(0), LPARAM(0));
                }
                return true;
            }
        }
    }
    false
}

pub(crate) fn section_command(section: Section) -> usize {
    match section {
        Section::Home => HOME,
        Section::Dictation => OPEN_DICTATION,
        Section::Conversation => CONVERSATION,
        Section::History => HISTORY,
        Section::News => NEWS,
        Section::Help => HELP,
        Section::Organizer => ORGANIZER,
        Section::Gaming => GAMING,
        Section::Commands => CUSTOM_COMMANDS,
        Section::Clipboard => CLIPBOARD,
        Section::Documents => DOCUMENTS,
        Section::Developer | Section::Settings | Section::Web => {
            unreachable!("tray-owned navigation")
        }
    }
}

fn is_navigation_button(id: usize) -> bool {
    (HOME..=HELP).contains(&id) || NAV.contains(&id) || matches!(id, ORGANIZER | TOOLS | GAMING)
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let panel = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut Panel;
    if !panel.is_null() {
        match msg {
            POWER_NOTICE if l.0 != 0 => unsafe {
                let power = &*(l.0 as *const Option<String>);
                let panel = &mut *panel;
                panel.power_notice.clone_from(power);
                if let Some(message) = power {
                    panel.remember_notice(message);
                }
                let label = power.as_deref().unwrap_or(&panel.update_message);
                if panel.page != Page::Notices {
                    let _ = SetWindowTextW(panel.sidebar[7], PCWSTR(wide(label).as_ptr()));
                }
                panel.resize(window);
                return LRESULT(0);
            },
            INLINE_NOTICE if l.0 != 0 => unsafe {
                let text = &*(l.0 as *const String);
                (*panel).remember_notice(text);
                if w.0 == 1 {
                    (*panel).result_notice = Some(text.clone());
                    SetTimer(window, RESULT_EXPIRY, 7000, None);
                } else {
                    (*panel).notice.clone_from(text);
                }
                let _ = SetWindowTextW((*panel).controls[5], PCWSTR(wide(text).as_ptr()));
                if (*panel).power_notice.is_none() && (*panel).page != Page::Notices {
                    let _ = SetWindowTextW((*panel).sidebar[7], PCWSTR(wide(text).as_ptr()));
                }
                return LRESULT(0);
            },
            WM_CONTEXTMENU if HWND(w.0 as isize) == unsafe { (*panel).controls[0] } => unsafe {
                if let Some((point, index, title)) = (*panel).history_context(l) {
                    let sender = (*panel).sender.clone();
                    match messages::context_menu(
                        window,
                        point,
                        &[w!("Открыть беседу"), w!("Копировать название")],
                    ) {
                        1 => {
                            let _ = sender.send(Command::Workspace(Input::Select(index)));
                        }
                        2 => messages::copy_notice(window, &title),
                        _ => {}
                    }
                }
                return LRESULT(0);
            },
            SELECT_PAGE => unsafe {
                (*panel).select_section(window, w.0, HWND(l.0));
                return LRESULT(0);
            },
            FOCUS_SECTION => unsafe {
                let panel = &mut *panel;
                let actual = if panel.page == Page::Section {
                    panel.section_id
                } else {
                    panel.page.navigation_id(panel.section_id)
                };
                let expected = if w.0 == OPEN_DICTATION && panel.dictation_open {
                    HOME
                } else {
                    w.0
                };
                if actual != expected
                    || (panel.page == Page::Section
                        && (!IsWindow(panel.child).as_bool()
                            || !IsWindowVisible(panel.child).as_bool()))
                {
                    return LRESULT(0);
                }
                if GetForegroundWindow() != window {
                    panel.pending_navigation_focus = Some(w.0);
                    let _ = FlashWindow(window, true);
                    return LRESULT(2);
                }
                panel.pending_navigation_focus = None;
                let button = GetDlgItem(window, panel.active_sidebar_id() as i32);
                if !IsWindowVisible(button).as_bool() || !IsWindowEnabled(button).as_bool() {
                    return LRESULT(2);
                }
                show_keyboard_focus(window);
                let _ = SetFocus(button);
                if GetFocus() != button {
                    return LRESULT(2);
                }
                return LRESULT(1);
            },
            GOO_CLOSE => unsafe {
                let panel = &mut *panel;
                let open = panel.tools_section() && panel.goo.open;
                if open {
                    panel.toggle_goo(window, false);
                }
                return LRESULT(open as isize);
            },
            MENTION_UPDATE => unsafe {
                (*panel).refresh_mention(window);
                return LRESULT(0);
            },
            MENTION_KEY => unsafe {
                (*panel).mention_key(window, w.0 as u16);
                return LRESULT(0);
            },
            OPEN_PALETTE => unsafe {
                (*panel).open_palette(window, HWND(l.0));
                return LRESULT(0);
            },
            RAIL_NAVIGATE => unsafe {
                let focused = GetFocus();
                let Some(target) = (*panel).sidebar_destination(window, focused, w.0 as u16) else {
                    return LRESULT(0);
                };
                show_keyboard_focus(window);
                if target != focused {
                    let _ = SetFocus(target);
                }
                return LRESULT(1);
            },
            WM_ACTIVATE => unsafe {
                if let Some(section) = (*panel).pending_navigation_focus.take() {
                    if w.0 & 0xffff == WA_ACTIVE as usize {
                        let _ = PostMessageW(window, FOCUS_SECTION, WPARAM(section), LPARAM(0));
                    }
                }
            },
            WM_DPICHANGED if l.0 != 0 => unsafe {
                let bounds = &*(l.0 as *const RECT);
                if IsZoomed(window).as_bool() {
                    let _ = SetWindowPos(
                        window,
                        None,
                        bounds.left,
                        bounds.top,
                        bounds.right - bounds.left,
                        bounds.bottom - bounds.top,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                } else {
                    fit_workspace_window(window, *bounds, (w.0 & 0xffff).max(96) as i32);
                }
                let state = &mut *panel;
                let mut child = GetWindow(window, GW_CHILD);
                while child.0 != 0 {
                    if child != state.child
                        && !(state.rich_transcript && child == state.controls[2])
                    {
                        let font = if state.sidebar[..2].contains(&child) {
                            brand::title_font(window)
                        } else if child == state.music_controls[0] {
                            crate::typography::at(window, lex_capsule::typography::Role::Heading)
                        } else {
                            crate::typography::control(child)
                        };
                        SendMessageW(child, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
                    }
                    child = GetWindow(child, GW_HWNDNEXT);
                }
                state.resize(window);
                return LRESULT(0);
            },
            WM_SIZE => unsafe {
                (*panel).resize(window);
                let _ = PostMessageW(window, COMPOSER_REFLOW, WPARAM(0), LPARAM(0));
            },
            WM_GETMINMAXINFO if l.0 != 0 => unsafe {
                let info = &mut *(l.0 as *mut MINMAXINFO);
                let scale = crate::ui_theme::window_dpi(window).max(96) as i32;
                let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
                let min = workspace_work_area(monitor)
                    .map(|work| workspace_min_size(scale, work))
                    .unwrap_or(SIZE {
                        cx: WORKSPACE_MIN_WIDTH * scale / 96,
                        cy: WORKSPACE_MIN_HEIGHT * scale / 96,
                    });
                info.ptMinTrackSize = POINT {
                    x: min.cx,
                    y: min.cy,
                };
                return LRESULT(0);
            },
            WM_PRINTCLIENT if w.0 != 0 => unsafe {
                let dc = HDC(w.0 as isize);
                let mut bounds = RECT::default();
                let _ = GetClientRect(window, &mut bounds);
                let _ = FillRect(dc, &bounds, (*panel).background);
                (*panel).paint_background(window, dc);
                return LRESULT(0);
            },
            WM_PAINT => unsafe {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &mut paint);
                let _ = FillRect(dc, &paint.rcPaint, (*panel).background);
                (*panel).paint_background(window, dc);
                let _ = EndPaint(window, &paint);
                return LRESULT(0);
            },
            WM_TIMER if w.0 == RESULT_EXPIRY => unsafe {
                let _ = KillTimer(window, RESULT_EXPIRY);
                let panel = &mut *panel;
                panel.result_notice = None;
                panel.revision = u64::MAX;
                panel.refresh();
                if panel.power_notice.is_none() && panel.page != Page::Notices {
                    let text = if panel.notice.is_empty() {
                        &panel.update_message
                    } else {
                        &panel.notice
                    };
                    let _ = SetWindowTextW(panel.sidebar[7], PCWSTR(wide(text).as_ptr()));
                }
            },
            WM_TIMER if w.0 == PALETTE_TIMER => unsafe { (*panel).palette_frame(window) },
            WM_TIMER if w.0 == GOO_TIMER => unsafe {
                let panel = &mut *panel;
                let moving = panel.goo.advance(popup_motion::reduced_motion());
                panel.position_goo(window);
                if !moving {
                    let _ = KillTimer(window, GOO_TIMER);
                }
            },
            organizer::CHECK_TASK => unsafe {
                let state = &*panel;
                if matches!(state.page, Page::Organizer | Page::Tools) {
                    if let Some(id) = state
                        .organizer_rows
                        .get(w.0)
                        .and_then(organizer::Row::open_task_id)
                    {
                        let _ = state
                            .sender
                            .send(Command::Workspace(Input::OrganizerComplete(id)));
                    }
                }
                return LRESULT(0);
            },
            WM_TIMER if w.0 == HOME_STATUS_TIMER => unsafe {
                let panel = &mut *panel;
                if !panel.home_status_motion.running(Instant::now())
                    || popup_motion::reduced_motion()
                    || IsIconic(window).as_bool()
                    || !IsWindowVisible(window).as_bool()
                {
                    panel.home_status_motion = Tween::new(Instant::now());
                    panel
                        .home_status_motion
                        .retarget(true, Instant::now(), Duration::ZERO);
                    let _ = KillTimer(window, HOME_STATUS_TIMER);
                }
                let _ = InvalidateRect(panel.home[1], None, false);
            },
            WM_TIMER if w.0 == MENTION_TIMER => unsafe {
                let panel = &mut *panel;
                let dt = elapsed(Instant::now(), &mut panel.mention_tick);
                panel
                    .mention_height
                    .advance(dt, popup_motion::reduced_motion());
                panel.position_mention(window);
                if !panel.mention_height.running() {
                    let _ = KillTimer(window, MENTION_TIMER);
                }
            },
            WM_TIMER if w.0 == MUSIC_TIMER => unsafe {
                let panel = &mut *panel;
                let adjusting = panel.music_layout.running(Instant::now());
                let music_target = panel.music.is_some();
                let previous = panel.music_layout.sample(Instant::now());
                panel.refresh_music(window);
                if adjusting
                    || previous < 0.97 && music_target
                    || !music_target && panel.music_bounds.bottom != 0
                {
                    panel.resize(window);
                }
                if panel.music_animate
                    && !panel.music_layout.running(Instant::now())
                    && !panel.music_switch.running()
                {
                    let delay = if popup_motion::reduced_motion() {
                        125
                    } else {
                        50
                    };
                    let _ = SetTimer(window, MUSIC_TIMER, delay, None);
                }
                let _ = InvalidateRect(panel.music_controls[3], None, false);
                if panel.music_animate
                    && panel.music.as_ref().is_some_and(|track| track.duration > 0)
                {
                    let _ = InvalidateRect(panel.music_controls[9], None, false);
                }
            },
            WM_TIMER if w.0 == DICTATION_LIVE_TIMER => unsafe {
                (*panel).refresh_dictation();
            },
            WM_TIMER if w.0 == DICTATION_COPY_TIMER => unsafe {
                let _ = KillTimer(window, DICTATION_COPY_TIMER);
                let _ = SetWindowTextW((*panel).dictation_controls[3], w!("Копировать"));
            },
            POSITION_REPLY_ACTIONS => unsafe {
                (*panel).position_reply_actions(window);
                return LRESULT(0);
            },
            COMPOSER_REFLOW => unsafe {
                (*panel).reflow_composer(window);
                return LRESULT(0);
            },
            WM_TIMER if w.0 == COPY_RESET_TIMER => unsafe {
                let state = &mut *panel;
                let button = state.controls[6];
                if let Some(interval) = state.copy_feedback.advance(popup_motion::reduced_motion())
                {
                    let _ = SetTimer(window, COPY_RESET_TIMER, interval, None);
                } else {
                    let _ = KillTimer(window, COPY_RESET_TIMER);
                    let _ = SetWindowTextW(button, w!("Копировать ответ"));
                }
                let _ = InvalidateRect(button, None, false);
            },
            WM_TIMER if w.0 == INDICATOR_TIMER => unsafe {
                let panel = &mut *panel;
                panel.rail.layout(window, panel.active_sidebar_id(), false);
            },
            WM_TIMER if w.0 == READ_ALONG_TIMER => unsafe {
                (*panel).refresh_spoken_word();
            },
            WM_TIMER => unsafe {
                (*panel).refresh();
                (*panel).refresh_palette();

                (*panel).refresh_updates();
                (*panel).refresh_home_status(window);
                (*panel).refresh_details();
                (*panel).refresh_dictation();
                (*panel).refresh_music(window);
            },
            WM_ERASEBKGND => return LRESULT(1),
            WM_CTLCOLORBTN => unsafe {
                let _ = SetBkColor(HDC(w.0 as isize), FIELD);
                return LRESULT((*panel).field.0);
            },
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => unsafe {
                let control = HWND(l.0);
                let state = &*panel;
                if msg == WM_CTLCOLOREDIT && control == state.palette_controls[0] {
                    let dc = HDC(w.0 as isize);
                    paint_card_under_control(window, control, dc, state.palette_search, true);
                    let _ = SetTextColor(dc, FG);
                    let _ = SetBkMode(dc, TRANSPARENT);
                    return LRESULT(GetStockObject(NULL_BRUSH).0);
                }
                if msg == WM_CTLCOLORSTATIC && state.page == Page::Home {
                    let music_label = state.music_controls[..2].contains(&control);
                    if music_label
                        || [state.dictation_controls[0], state.dictation_controls[5]]
                            .contains(&control)
                    {
                        let dc = HDC(w.0 as isize);
                        let bounds = if music_label {
                            state.music_bounds
                        } else {
                            state.bounds[1]
                        };
                        paint_card_under_control(window, control, dc, bounds, true);
                        let _ = SetBkMode(dc, TRANSPARENT);
                        let _ = SetTextColor(
                            dc,
                            if control == state.dictation_controls[5]
                                || control == state.music_controls[1]
                            {
                                MUTED
                            } else {
                                FG
                            },
                        );
                        return LRESULT(GetStockObject(NULL_BRUSH).0);
                    }
                }
                if matches!(state.page, Page::Conversation | Page::History)
                    && [state.controls[3], state.controls[5]].contains(&control)
                {
                    let dc = HDC(w.0 as isize);
                    paint_card_under_control(window, control, dc, state.bounds[1], true);
                    let _ = SetTextColor(dc, FG);
                    let _ = SetBkMode(dc, TRANSPARENT);
                    let _ = SetBkColor(dc, FIELD);
                    return LRESULT(GetStockObject(NULL_BRUSH).0);
                }
                let field = state.child.0 != 0 && IsChild(state.child, control).as_bool()
                    || state.controls[1..4].contains(&control)
                    || state.controls[5] == control
                    || state.details[..2].contains(&control)
                    || state.organizer_list == control
                    || state.palette_controls[..2].contains(&control)
                    || state.game_controls.contains(&control)
                    || state.dictation_controls[0] == control
                    || state.music_controls[..2].contains(&control)
                    || state.dictation_controls[2] == control
                    || state.dictation_controls[5] == control
                    || state.date_controls[..2].contains(&control)
                    || state.mention == control;
                let dc = HDC(w.0 as isize);
                let _ = SetBkColor(dc, if field { FIELD } else { BG });
                let _ = SetTextColor(
                    dc,
                    if state.dictation_controls[5] == control {
                        MUTED
                    } else {
                        FG
                    },
                );
                return LRESULT(if field {
                    (*panel).field.0
                } else {
                    (*panel).background.0
                });
            },
            WM_DRAWITEM if l.0 != 0 => unsafe {
                let item = &*(l.0 as *const DRAWITEMSTRUCT);
                let state = &*panel;
                let font = crate::typography::at(window, lex_capsule::typography::Role::Button);
                if media::draw(window, item, state) {
                    return LRESULT(1);
                } else if item.CtlID as usize == CHAT_STATUS {
                    read_along::draw(window, item, state);
                } else if item.CtlID as usize == HOME_STATUS {
                    draw_home_status(
                        item,
                        font,
                        state.home_status,
                        state.home_status_motion.sample(Instant::now()),
                    );
                } else if item.CtlType == windows::Win32::UI::Controls::ODT_COMBOBOX {
                    crate::input_settings::draw_combo_item(item);
                } else if matches!(item.CtlID as usize, MENTION_LIST | PICK) {
                    let date = if item.CtlID as usize == PICK {
                        state
                            .visible_chats
                            .get(item.itemID as usize)
                            .and_then(|&index| state.chat_dates.get(index))
                            .copied()
                            .flatten()
                    } else {
                        None
                    };
                    draw_mention_row(item, font, date);
                } else if item.CtlID as usize == organizer::CONTROL {
                    organizer::draw(item, &state.organizer_rows);
                } else if state.game_controls.contains(&item.hwndItem) {
                    let mut client = RECT::default();
                    let _ = GetClientRect(window, &mut client);
                    let scale = crate::ui_theme::window_dpi(window).max(96) as f32 / 96.;
                    let px = |dip: f32| (dip * scale).round() as i32;
                    let split = px(24.) + (client.right - px(48.)) * 53 / 100;
                    let (left, right) = if item.CtlID as usize == GAME_LATEST {
                        (split + px(8.), client.right - px(24.))
                    } else {
                        (px(24.), split)
                    };
                    paint_card_under_control(
                        window,
                        item.hwndItem,
                        item.hDC,
                        RECT {
                            left,
                            top: px(94.),
                            right,
                            bottom: state.rail.frame.top - px(14.),
                        },
                        false,
                    );
                    draw_gaming_status(window, item);
                } else if matches!(state.page, Page::Tools | Page::Organizer)
                    && matches!(
                        item.CtlID as usize,
                        FIRST_ACTION | SECOND_ACTION | THIRD_ACTION | TOOL_LIBRARY_CARD
                    )
                {
                    draw_tools_action(item, font);
                } else if let Some(index) = tabs(state.rail.developer)
                    .iter()
                    .position(|&id| id == item.CtlID as usize)
                {
                    draw_bottom_tab(window, item, font, &state.rail, index);
                } else if item.CtlID as usize == NEW && state.page == Page::Conversation {
                    let scale = crate::ui_theme::window_dpi(window).max(96) as f32 / 96.;
                    messages::draw_new_conversation(item, state.chat_rail(scale));
                } else if matches!(
                    item.CtlID as usize,
                    SEND | STOP_REPLY
                        | COPY_REPLY
                        | COMPOSE_ADD
                        | COMPOSE_COMMAND
                        | COMPOSE_MENTION
                ) {
                    let id = item.CtlID as usize;
                    let card = if id == COPY_REPLY {
                        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
                        state.chat_surface(11 * dpi / 96)
                    } else {
                        state.bounds[1]
                    };
                    paint_card_under_control(
                        window,
                        item.hwndItem,
                        item.hDC,
                        card,
                        id != COPY_REPLY,
                    );
                    messages::draw_chat_action(item, state.copy_feedback.amount());
                } else {
                    draw_button(
                        item,
                        font,
                        state.tools_section() && state.goo_tools().contains(&item.hwndItem),
                        state.tools_section()
                            && item.CtlID as usize
                                == if matches!(state.page, Page::Organizer | Page::Tools) {
                                    ORGANIZER
                                } else {
                                    state.section_id
                                },
                    );
                }
                return LRESULT(1);
            },
            WM_COMMAND => unsafe { (*panel).command(window, w.0) },
            WM_NCDESTROY => unsafe {
                lex_capsule::set_music_meter_visible(false);
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                let _ = KillTimer(window, 1);
                let _ = KillTimer(window, RESULT_EXPIRY);
                let _ = KillTimer(window, PALETTE_TIMER);
                let _ = KillTimer(window, MUSIC_TIMER);
                let _ = KillTimer(window, MENTION_TIMER);
                let _ = KillTimer(window, GOO_TIMER);
                let _ = KillTimer(window, HOME_STATUS_TIMER);
                let _ = KillTimer(window, DICTATION_LIVE_TIMER);
                let _ = KillTimer(window, DICTATION_COPY_TIMER);
                let _ = KillTimer(window, INDICATOR_TIMER);
                let state = Box::from_raw(panel);
                for brush in [state.field, state.background] {
                    let _ = DeleteObject(brush);
                }
            },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(window, msg, w, l) }
}

fn blend_color(from: COLORREF, to: COLORREF, amount: f32) -> COLORREF {
    COLORREF([0, 8, 16].into_iter().fold(0, |color, shift| {
        let from = ((from.0 >> shift) & 255) as f32;
        let to = ((to.0 >> shift) & 255) as f32;
        color | (((from + (to - from) * amount).round() as u32) << shift)
    }))
}

fn parse_date(value: &str) -> Result<Option<u64>, ()> {
    if value.is_empty() {
        return Ok(None);
    }
    let [year, month, day]: [&str; 3] = value
        .split('-')
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| ())?;
    if [year.len(), month.len(), day.len()] != [4, 2, 2] {
        return Err(());
    }
    let (year, month, day) = (
        year.parse::<u64>().map_err(|_| ())?,
        month.parse::<usize>().map_err(|_| ())?,
        day.parse::<u64>().map_err(|_| ())?,
    );
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return Err(());
    }
    let leap = |year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let lengths = [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=lengths[month - 1]).contains(&day) {
        return Err(());
    }
    let leaps = |y| y / 4 - y / 100 + y / 400;
    let days = (year - 1970) * 365 + leaps(year - 1) - leaps(1969)
        + lengths[..month - 1].iter().sum::<u64>()
        + day
        - 1;
    Ok(Some(days * 86_400))
}

fn paint_card_under_control(parent: HWND, child: HWND, dc: HDC, bounds: RECT, raised: bool) {
    crate::input_settings::paint_label_background(parent, child, dc, || {
        let dpi = crate::ui_theme::window_dpi(parent).max(96) as i32;
        let panel = unsafe { (GetWindowLongPtrW(parent, GWLP_USERDATA) as *const Panel).as_ref() };
        let diameter = if panel.is_some_and(|state| state.page == Page::Palette) {
            PALETTE_SEARCH_DIAMETER
        } else if let Some(state) =
            panel.filter(|state| matches!(state.page, Page::Home | Page::Conversation))
        {
            if bounds == state.bounds[1] {
                43
            } else if bounds == state.chat_surface(11 * dpi / 96) {
                50
            } else {
                47
            }
        } else {
            26
        };
        crate::ui_theme::card_surface(dc, bounds, (diameter * dpi + 48) / 96, raised);
    });
}

fn paint_transcript_backdrop(editor: HWND, dc: HDC) -> Option<u64> {
    unsafe {
        let parent = GetParent(editor);
        let panel = (GetWindowLongPtrW(parent, GWLP_USERDATA) as *const Panel).as_ref()?;
        let dpi = crate::ui_theme::window_dpi(parent).max(96) as i32;
        paint_card_under_control(parent, editor, dc, panel.chat_surface(11 * dpi / 96), false);
        if matches!(panel.page, Page::Home | Page::Conversation) {
            crate::input_settings::paint_label_background(parent, editor, dc, || {
                paint_workspace_wave(dc, panel.bounds[0], dpi as f32 / 96.);
            });
        }
        if panel.page == Page::Conversation {
            panel.conversation_day
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HomeStatus {
    Starting,
    Ready,
    TextOnly,
    Listening,
    Busy,
}

impl HomeStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Starting => "Подготовка",
            Self::Ready => "Готов к работе",
            Self::TextOnly => "Текстовый режим",
            Self::Listening => "Слушаю…",
            Self::Busy => "В работе",
        }
    }

    fn dot(self) -> COLORREF {
        match self {
            Self::Ready | Self::Listening => COLORREF(0x52d746),
            Self::Busy => FG,
            Self::Starting | Self::TextOnly => MUTED,
        }
    }
}

fn ready_letter_reveal(index: usize, reveal: f32) -> f32 {
    // Resolve the real glyphs in a fixed scrambled order. Each glyph brightens once.
    const ORDER: [u8; 14] = [1, 6, 0, 10, 3, 11, 7, 13, 4, 8, 2, 9, 5, 12];
    let delay = f32::from(ORDER[index % ORDER.len()]) / 26.;
    lex_capsule::motion::ease((reveal - delay) * 2.)
}

#[cfg(test)]
#[test]
fn ready_scramble_brightens_glyphs_in_different_order_without_reversing() {
    assert!(ready_letter_reveal(2, 0.25) > ready_letter_reveal(7, 0.25));
    for glyph in 0..14 {
        let values = (0..=16).map(|step| ready_letter_reveal(glyph, step as f32 / 16.));
        let collected: Vec<_> = values.collect();
        assert_eq!(collected[0], 0.);
        assert_eq!(collected[16], 1.);
        assert!(collected.windows(2).all(|pair| pair[0] <= pair[1]));
    }
}

fn draw_home_status(item: &DRAWITEMSTRUCT, font: HFONT, status: HomeStatus, reveal: f32) {
    crate::ui_theme::buffered_control(item.hDC, item.rcItem, |dc, area| {
        paint_home_status(dc, area, item.hwndItem, font, status, reveal);
    });
}

fn paint_home_status(
    dc: HDC,
    area: RECT,
    window: HWND,
    font: HFONT,
    status: HomeStatus,
    reveal: f32,
) {
    unsafe {
        let fill = HBRUSH(GetStockObject(DC_BRUSH).0);
        let _ = SetDCBrushColor(dc, BG);
        let _ = FillRect(dc, &area, fill);
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |value: i32| (value * dpi + 48) / 96;
        crate::ui_theme::card_surface(dc, area, area.bottom - area.top, false);

        let previous_font = SelectObject(dc, font);
        let mut text: Vec<_> = status.label().encode_utf16().collect();
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &text, &mut size);
        let icon_span = px(17);
        let left =
            (area.left + (area.right - area.left - size.cx - icon_span) / 2).max(area.left + px(9));
        let middle = (area.top + area.bottom) / 2;
        let previous_brush = SelectObject(dc, fill);
        let previous_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = SetDCBrushColor(dc, blend_color(MUTED, status.dot(), reveal));
        let _ = Ellipse(dc, left, middle - px(4), left + px(8), middle + px(4));
        let _ = SelectObject(dc, previous_pen);
        let _ = SelectObject(dc, previous_brush);
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, blend_color(MUTED, FG, reveal));
        let mut label = RECT {
            left: left + icon_span,
            right: area.right - px(9),
            ..area
        };
        if status == HomeStatus::Ready && size.cx <= label.right - label.left {
            let y = (area.top + area.bottom - size.cy) / 2;
            let mut x = label.left;
            for index in 0..text.len() {
                let _ = SetTextColor(
                    dc,
                    blend_color(COLORREF(0xbfbfbf), FG, ready_letter_reveal(index, reveal)),
                );
                let mut extent = SIZE::default();
                let _ = GetTextExtentPoint32W(dc, &text[..=index], &mut extent);
                let _ = ExtTextOutW(
                    dc,
                    x,
                    y,
                    ETO_CLIPPED,
                    Some(&label),
                    PCWSTR(text.as_ptr().add(index)),
                    1,
                    None,
                );
                x = label.left + extent.cx;
            }
        } else {
            let _ = DrawTextW(
                dc,
                &mut text,
                &mut label,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        let _ = SelectObject(dc, previous_font);
    }
}

fn draw_mention_row(item: &DRAWITEMSTRUCT, font: HFONT, date: Option<u64>) {
    unsafe {
        let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
        let history = item.CtlID as usize == PICK;
        let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as i32;
        let px = |v: i32| (v * dpi + 48) / 96;
        let fill = CreateSolidBrush(if history {
            BG
        } else if selected {
            PRESSED
        } else {
            FIELD
        });
        let _ = FillRect(item.hDC, &item.rcItem, fill);
        let _ = DeleteObject(fill);
        if item.itemID == u32::MAX {
            return;
        }
        let len = SendMessageW(
            item.hwndItem,
            LB_GETTEXTLEN,
            WPARAM(item.itemID as usize),
            LPARAM(0),
        )
        .0;
        let Ok(len) = usize::try_from(len) else {
            return;
        };
        if len == 0 {
            return;
        }
        let mut text = vec![0u16; len + 1];
        SendMessageW(
            item.hwndItem,
            LB_GETTEXT,
            WPARAM(item.itemID as usize),
            LPARAM(text.as_mut_ptr() as isize),
        );
        let margin = px(12);
        let mut rect = item.rcItem;
        if history {
            if selected {
                let mut face = rect;
                let _ = InflateRect(&mut face, -px(1), -px(2));
                crate::ui_theme::lit_card_surface(item.hDC, face, px(23), true, 13.);
            }
            draw_sidebar_icon(
                item.hDC,
                CONVERSATION,
                RECT {
                    left: rect.left + px(4),
                    right: rect.left + px(36),
                    ..rect
                },
                dpi,
                if selected { FG } else { MUTED },
            );
            rect.left += px(28);
        }
        rect.left += margin;
        rect.right -= margin;
        let previous = SelectObject(item.hDC, font);
        let _ = SetBkMode(item.hDC, TRANSPARENT);
        if let Some(date) = date
            .filter(|_| rect.right - rect.left >= px(120))
            .and_then(|date| messages::conversation_date(date, false))
        {
            let mut date: Vec<_> = date.encode_utf16().collect();
            let label =
                crate::typography::at(item.hwndItem, lex_capsule::typography::Role::Caption);
            let previous = SelectObject(item.hDC, label);
            let _ = SetTextColor(item.hDC, MUTED);
            let mut date_rect = RECT {
                left: rect.right - px(57),
                ..rect
            };
            let _ = DrawTextW(
                item.hDC,
                &mut date,
                &mut date_rect,
                DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_NOPREFIX,
            );
            let _ = SelectObject(item.hDC, previous);
            rect.right = date_rect.left - px(8);
        }
        let _ = SetTextColor(item.hDC, if selected || history { FG } else { MUTED });
        let _ = DrawTextW(
            item.hDC,
            &mut text[..len],
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = SelectObject(item.hDC, previous);
    }
}

fn draw_music_switch(item: &DRAWITEMSTRUCT, playing: f32) {
    unsafe {
        let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as f32 / 96.;
        let center = (item.rcItem.left + item.rcItem.right) / 2;
        let middle = (item.rcItem.top + item.rcItem.bottom) / 2;
        let foreground = if item.itemState.0 & ODS_DISABLED.0 == 0 {
            FG
        } else {
            MUTED
        };
        let glyphs = [
            (
                1. - playing,
                -1.,
                &[&[(-4., -6.), (6., 0.), (-4., 6.)][..]][..],
            ),
            (
                playing,
                1.,
                &[
                    &[(-5., -6.), (-2., -6.), (-2., 6.), (-5., 6.)][..],
                    &[(2., -6.), (5., -6.), (5., 6.), (2., 6.)][..],
                ][..],
            ),
        ];
        let pen = SelectObject(item.hDC, GetStockObject(NULL_PEN));
        for (amount, direction, parts) in glyphs {
            let opacity = amount.clamp(0., 1.);
            if opacity <= 0.01 {
                continue;
            }
            let angle = direction * (1. - opacity) * std::f32::consts::FRAC_PI_4;
            let (sin, cos) = angle.sin_cos();
            let scale = (0.6 + 0.4 * amount.clamp(0., 1.08)) * dpi;
            let brush = CreateSolidBrush(blend_color(HOVER, foreground, opacity));
            let previous = SelectObject(item.hDC, brush);
            for part in parts {
                let mut points = [POINT::default(); 4];
                for (point, &(x, y)) in points.iter_mut().zip(part.iter()) {
                    point.x = center + ((x * cos - y * sin) * scale).round() as i32;
                    point.y = middle + ((x * sin + y * cos) * scale).round() as i32;
                }
                let _ = Polygon(item.hDC, &points[..part.len()]);
            }
            let _ = SelectObject(item.hDC, previous);
            let _ = DeleteObject(brush);
        }
        let _ = SelectObject(item.hDC, pen);
    }
}

fn position_controls(positions: &[(HWND, i32, i32, i32, i32)]) {
    let flags = SWP_NOACTIVATE | SWP_NOZORDER;
    unsafe {
        if let Ok(mut batch) = BeginDeferWindowPos(positions.len() as i32) {
            let mut valid = true;
            for &(handle, x, y, width, height) in positions {
                if handle.0 == 0 {
                    continue;
                }
                match DeferWindowPos(batch, handle, None, x, y, width, height, flags) {
                    Ok(update) => batch = update,
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid && EndDeferWindowPos(batch).is_ok() {
                return;
            }
        }
        for &(handle, x, y, width, height) in positions {
            if handle.0 != 0 {
                let _ = SetWindowPos(handle, None, x, y, width, height, flags);
            }
        }
    }
}

static RICH_EDIT_AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn sync_detail_scrollbar(edit: HWND) {
    use windows::Win32::UI::Controls::{ShowScrollBar, EM_GETLINECOUNT};
    unsafe {
        let mut area = RECT::default();
        if GetClientRect(edit, &mut area).is_err() || area.bottom <= 0 {
            return;
        }
        let dc = GetDC(edit);
        if dc.0 == 0 {
            return;
        }
        let old = SelectObject(
            dc,
            HFONT(SendMessageW(edit, WM_GETFONT, WPARAM(0), LPARAM(0)).0),
        );
        let mut metrics = TEXTMETRICW::default();
        let measured = GetTextMetricsW(dc, &mut metrics).as_bool();
        let _ = SelectObject(dc, old);
        let _ = ReleaseDC(edit, dc);
        if measured {
            let lines = SendMessageW(edit, EM_GETLINECOUNT, WPARAM(0), LPARAM(0)).0 as i32;
            let overflow =
                lines.saturating_mul(metrics.tmHeight + metrics.tmExternalLeading) > area.bottom;
            let visible = GetWindowLongPtrW(edit, GWL_STYLE) as u32 & WS_VSCROLL.0 != 0;
            if overflow != visible {
                let _ = ShowScrollBar(edit, SB_VERT, overflow);
            }
        }
    }
}

fn caption_units(value: &str) -> i32 {
    value
        .encode_utf16()
        .filter(|&unit| unit != b'\n' as u16)
        .count() as i32
}

fn set_message_indent(editor: HWND, start: i32, end: i32, assistant: bool) {
    use windows::Win32::UI::Controls::RichEdit::{
        EM_SETPARAFORMAT, PARAFORMAT, PFM_RIGHTINDENT, PFM_STARTINDENT,
    };
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(editor, &mut client) };
    // The RichEdit placement API uses physical twips even when the workspace
    // visual QA overrides the application's design scale.
    let actual_dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(editor) }.max(96) as i32;
    let design_dpi = crate::ui_theme::window_dpi(editor).max(96) as i32;
    let scale = |dip| dip * design_dpi / 96;
    let twips = |pixels| pixels * 1440 / actual_dpi;
    let start_indent = if assistant {
        scale(83)
    } else {
        messages::conversation_user_indent(editor, start, end, client.right, design_dpi)
    };
    let layout = PARAFORMAT {
        cbSize: std::mem::size_of::<PARAFORMAT>() as u32,
        dwMask: PFM_RIGHTINDENT | PFM_STARTINDENT,
        dxStartIndent: twips(start_indent),
        dxRightIndent: twips(scale(if assistant { 34 } else { 12 })),
        ..Default::default()
    };
    unsafe {
        SendMessageW(
            editor,
            EM_SETSEL,
            WPARAM(start as usize),
            LPARAM(end as isize),
        );
        SendMessageW(
            editor,
            EM_SETPARAFORMAT,
            WPARAM(0),
            LPARAM((&layout as *const PARAFORMAT) as isize),
        );
    }
}

fn set_transcript_style(window: HWND, selection: bool, color: COLORREF, bold: bool) {
    use windows::Win32::UI::Controls::RichEdit::{
        CFE_AUTOBACKCOLOR, CFE_BOLD, CFM_BACKCOLOR, CFM_BOLD, CFM_COLOR, CFM_FACE, CHARFORMAT2W,
        CHARFORMATW, EM_SETCHARFORMAT, SCF_SELECTION,
    };
    let mut format = CHARFORMAT2W {
        Base: CHARFORMATW {
            cbSize: std::mem::size_of::<CHARFORMAT2W>() as u32,
            dwMask: CFM_BOLD | CFM_COLOR | CFM_FACE | CFM_BACKCOLOR,
            dwEffects: CFE_AUTOBACKCOLOR | if bold { CFE_BOLD } else { Default::default() },
            crTextColor: color,
            ..Default::default()
        },
        ..Default::default()
    };
    for (cell, unit) in format
        .Base
        .szFaceName
        .iter_mut()
        .zip(lex_capsule::typography::FAMILY.encode_utf16())
    {
        *cell = unit;
    }
    unsafe {
        let _ = SendMessageW(
            window,
            EM_SETCHARFORMAT,
            WPARAM(if selection { SCF_SELECTION as usize } else { 0 }),
            LPARAM((&format as *const CHARFORMAT2W) as isize),
        );
    }
}

fn paint_nav_pill(dc: HDC, r: RECT, diameter: i32) {
    use std::cell::RefCell;
    let width = r.right - r.left;
    let height = r.bottom - r.top;
    if width < 2 || height < 2 || !unsafe { RectVisible(dc, &r) }.as_bool() {
        return;
    }
    thread_local! {
        static SURFACE: RefCell<((i32, i32), Vec<u32>)> = const { RefCell::new(((0, 0), Vec::new())) };
    }
    SURFACE.with_borrow_mut(|(key, pixels)| {
        if *key != (width, height) {
            *key = (width, height);
            pixels.clear();
            let radius = (diameter.min(height).min(width) as f32 * 0.5).max(1.);
            for row in 0..height {
                let ny = (row as f32 + 0.5) / height as f32;
                let dy =
                    (row as f32 + 0.5 - height as f32 * 0.5).abs() - (height as f32 * 0.5 - radius);
                for col in 0..width {
                    let dx = (col as f32 + 0.5 - width as f32 * 0.5).abs()
                        - (width as f32 * 0.5 - radius);
                    let inset = radius - (dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.));
                    let light = (1. - ny) * 0.5 + (1. - col as f32 / width as f32) * 0.5;
                    let edge = 53. + light * 196.;
                    let shine = light * 34. * (-inset.max(0.) / 6.).exp();
                    let shade = 29. + 32. * (1. - ny) + shine;
                    let surface = shade + (edge - shade) * (1. - inset).clamp(0., 1.);
                    let base = (FIELD.0 & 255) as f32;
                    let gray =
                        (base + (surface - base) * (inset + 0.5).clamp(0., 1.)).round() as u32;
                    pixels.push(gray * 0x10101);
                }
            }
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let _ = SetDIBitsToDevice(
                dc,
                r.left,
                r.top,
                width as u32,
                height as u32,
                0,
                0,
                0,
                height as u32,
                pixels.as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
            );
        }
    });
}

unsafe fn show_keyboard_focus(window: HWND) {
    unsafe {
        let _ = SendMessageW(
            window,
            WM_CHANGEUISTATE,
            WPARAM(UIS_CLEAR as usize | ((UISF_HIDEFOCUS as usize) << 16)),
            LPARAM(0),
        );
    }
}

fn draw_keyboard_focus(item: &DRAWITEMSTRUCT, width: i32, height: i32) {
    unsafe {
        if item.itemState.0 & ODS_FOCUS.0 == 0
            || SendMessageW(item.hwndItem, WM_QUERYUISTATE, WPARAM(0), LPARAM(0)).0
                & UISF_HIDEFOCUS as isize
                != 0
        {
            return;
        }
        let center = (item.rcItem.left + item.rcItem.right) / 2;
        let bottom = item.rcItem.bottom - height;
        let old_pen = SelectObject(item.hDC, GetStockObject(NULL_PEN));
        let old_brush = SelectObject(item.hDC, GetStockObject(DC_BRUSH));
        let _ = SetDCBrushColor(item.hDC, FOCUS);
        let _ = RoundRect(
            item.hDC,
            center - width / 2,
            bottom - height,
            center + width / 2,
            bottom,
            height,
            height,
        );
        let _ = SelectObject(item.hDC, old_brush);
        let _ = SelectObject(item.hDC, old_pen);
    }
}

fn draw_bottom_tab(
    window: HWND,
    item: &DRAWITEMSTRUCT,
    font: HFONT,
    nav: &BottomNav,
    index: usize,
) {
    unsafe {
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |logical: i32| (logical * dpi + 48) / 96;
        let id = tabs(nav.developer)[index];
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        let visual = button_motion::visual(item.hwndItem, pressed, false);
        let fill = CreateSolidBrush(FIELD);
        let _ = FillRect(item.hDC, &item.rcItem, fill);
        let _ = DeleteObject(fill);
        if visual.hover > 0.01 || pressed {
            let state = if pressed { 1. } else { visual.hover * 0.72 };
            let surface = CreateSolidBrush(blend_color(FIELD, HOVER, state));
            let old = SelectObject(item.hDC, surface);
            let pen = SelectObject(item.hDC, GetStockObject(NULL_PEN));
            let r = item.rcItem;
            let _ = RoundRect(item.hDC, r.left, r.top, r.right, r.bottom, px(42), px(42));
            let _ = SelectObject(item.hDC, old);
            let _ = SelectObject(item.hDC, pen);
            let _ = DeleteObject(surface);
        }
        let mut position = POINT::default();
        let mut bounds = RECT::default();
        let _ = GetWindowRect(item.hwndItem, &mut bounds);
        let _ = ClientToScreen(window, &mut position);
        let mut pill = nav.pill;
        let _ = OffsetRect(&mut pill, position.x - bounds.left, position.y - bounds.top);
        paint_nav_pill(item.hDC, pill, px(50));
        let selected = nav.selected == index;
        let mut icon = item.rcItem;
        icon.bottom = icon.top + px(29);
        let icon_scale = if selected {
            1.11 * nav.pop.value.clamp(0.71, 1.17)
        } else {
            1.07
        };
        draw_sidebar_icon(
            item.hDC,
            id,
            icon,
            (dpi as f32 * icon_scale).round() as i32,
            if selected || visual.hover > 0.5 {
                FG
            } else {
                MUTED
            },
        );
        {
            let mut rect = item.rcItem;
            rect.top = icon.bottom - px(2);
            let prior = SelectObject(item.hDC, font);
            let _ = SetBkMode(item.hDC, TRANSPARENT);
            let _ = SetTextColor(item.hDC, if selected { FG } else { COLORREF(0xcccccc) });
            let mut label = [0u16; 64];
            let len = GetWindowTextW(item.hwndItem, &mut label).max(0) as usize;
            let _ = DrawTextW(
                item.hDC,
                &mut label[..len],
                &mut rect,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX | DT_CENTER,
            );
            let _ = SelectObject(item.hDC, prior);
        }
        draw_keyboard_focus(item, px(18), px(2));
    }
}

fn draw_gaming_status(window: HWND, item: &DRAWITEMSTRUCT) {
    use lex_capsule::typography::Role;

    unsafe {
        let dc = item.hDC;
        let dpi = crate::ui_theme::window_dpi(window).max(96) as i32;
        let px = |dip: i32| (dip * dpi + 48) / 96;
        let area = item.rcItem;
        let mut text = vec![0; GetWindowTextLengthW(item.hwndItem).max(0) as usize + 1];
        let length = GetWindowTextW(item.hwndItem, &mut text).max(0) as usize;
        crate::ui_theme::card_surface(dc, area, px(23), item.CtlID as usize != GAME_LATEST);
        if length == 0 {
            return;
        }
        let _ = SetBkMode(dc, TRANSPARENT);
        let prior = SelectObject(dc, crate::typography::at(window, Role::Caption));
        let mut label = RECT {
            left: area.left + px(11),
            right: area.right - px(11),
            top: area.top + px(8),
            bottom: area.bottom - px(5),
        };
        if item.CtlID as usize == GAME_LATEST {
            let _ = SelectObject(dc, crate::typography::at(window, Role::Body));
            let _ = SetTextColor(dc, FG);
            let _ = DrawTextW(
                dc,
                &mut text[..length],
                &mut label,
                DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        } else {
            let text = String::from_utf16_lossy(&text[..length]);
            let (caption, metric) = text.split_once('\n').unwrap_or((&text, ""));
            let session = item.CtlID as usize == GAME_PROCESS;
            let _ = SetTextColor(dc, if session { FG } else { MUTED });
            let _ = SelectObject(
                dc,
                crate::typography::at(
                    window,
                    if session {
                        Role::Emphasis
                    } else {
                        Role::Caption
                    },
                ),
            );
            if !caption.is_empty() {
                let mut caption: Vec<_> = caption.encode_utf16().collect();
                let _ = DrawTextW(
                    dc,
                    &mut caption,
                    &mut label,
                    DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
            if !metric.is_empty() {
                let compact = area.bottom - area.top < px(52);
                label.top += px(if compact {
                    13
                } else if session {
                    16
                } else {
                    18
                });
                label.bottom = area.bottom - px(2);
                let _ = SelectObject(
                    dc,
                    crate::typography::at(
                        window,
                        if session {
                            Role::Caption
                        } else if compact {
                            Role::Emphasis
                        } else {
                            Role::Heading
                        },
                    ),
                );
                let _ = SetTextColor(
                    dc,
                    if session || metric == "—" {
                        MUTED
                    } else {
                        FG
                    },
                );
                let mut value: Vec<_> = metric.encode_utf16().collect();
                let _ = DrawTextW(
                    dc,
                    &mut value,
                    &mut label,
                    DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
        }
        let _ = SelectObject(dc, prior);
    }
}

fn draw_tools_action(item: &DRAWITEMSTRUCT, font: HFONT) {
    unsafe {
        let area = item.rcItem;
        let fill = HBRUSH(GetStockObject(DC_BRUSH).0);
        let _ = SetDCBrushColor(item.hDC, BG);
        let _ = FillRect(item.hDC, &area, fill);
        let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as i32;
        let px = |dip: i32| (dip * dpi + 48) / 96;
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        let pointer = button_motion::visual(item.hwndItem, pressed, false);
        crate::ui_theme::lit_card_surface(
            item.hDC,
            area,
            px(26),
            true,
            11. * pointer.hover - 9. * pointer.press,
        );
        let (icon, caption, compact, detail) = match item.CtlID as usize {
            FIRST_ACTION => (
                FIRST_ACTION,
                "Добавить задачу",
                "Задача",
                "Запланировать дело",
            ),
            SECOND_ACTION => (
                SECOND_ACTION,
                "Добавить заметку",
                "Заметка",
                "Сохранить текст",
            ),
            THIRD_ACTION => (
                THIRD_ACTION,
                "Завершить задачу",
                "Завершить",
                "Отметить выполненной",
            ),
            _ => (
                DOCUMENTS,
                "Открыть библиотеку",
                "Файлы",
                "Источники и документы",
            ),
        };
        let caption = if area.right - area.left < px(158) {
            compact
        } else {
            caption
        };
        let icon_box = RECT {
            left: area.left + px(10),
            top: area.top + px(9),
            right: area.left + px(37),
            bottom: area.top + px(35),
        };
        draw_sidebar_icon(item.hDC, icon, icon_box, dpi, FG);
        let old = SelectObject(item.hDC, font);
        let _ = SetBkMode(item.hDC, TRANSPARENT);
        let _ = SetTextColor(item.hDC, FG);
        let mut label = RECT {
            left: area.left + px(12),
            top: area.top + px(39),
            right: area.right - px(9),
            bottom: area.bottom - px(7),
        };
        let mut text: Vec<_> = caption.encode_utf16().collect();
        let _ = DrawTextW(
            item.hDC,
            &mut text,
            &mut label,
            DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        if area.right - area.left >= px(133) && area.bottom - area.top >= px(77) {
            let _ = SelectObject(
                item.hDC,
                crate::typography::at(item.hwndItem, lex_capsule::typography::Role::Caption),
            );
            let _ = SetTextColor(item.hDC, MUTED);
            let mut secondary = RECT {
                top: area.top + px(61),
                ..label
            };
            let mut text: Vec<_> = detail.encode_utf16().collect();
            let _ = DrawTextW(
                item.hDC,
                &mut text,
                &mut secondary,
                DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        let _ = SelectObject(item.hDC, old);
        draw_keyboard_focus(item, px(18), px(2));
    }
}

fn draw_button(item: &DRAWITEMSTRUCT, font: HFONT, goo: bool, tool_selected: bool) {
    unsafe {
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
        let id = item.CtlID as usize;
        let disclosure = crate::input_settings::is_disclosure(id);
        let accent = id == SEND;
        let dpi = crate::ui_theme::window_dpi(item.hwndItem).max(96) as i32;
        let px = |logical: i32| (logical * dpi + 48) / 96;
        let visual = button_motion::visual(item.hwndItem, pressed, disabled);
        let mut text = [0u16; 128];
        let length = GetWindowTextW(item.hwndItem, &mut text).max(0) as usize;
        let rail = (440..=449).contains(&id) || (220..=227).contains(&id);
        let marked = rail && text.first() == Some(&0x25cf);
        let selected = marked || tool_selected;
        let base = if disabled {
            FIELD
        } else if accent {
            FOCUS
        } else if selected {
            PRESSED
        } else if rail || goo {
            BG
        } else {
            HOVER
        };
        let hover = if accent { FG } else { COLORREF(0x363636) };
        let pressed_fill = if accent { MUTED } else { PRESSED };
        let fill = blend_color(
            blend_color(base, hover, visual.hover),
            pressed_fill,
            visual.press,
        );
        let parent_fill = match id {
            HEADER_NOTICE | HEADER_PROFILE => BG,
            _ if rail || goo || id == GOO_TOGGLE => BG,
            CHECK_UPDATE | APPLY_UPDATE | DOCUMENTS | 107 | CUSTOM_COMMANDS | CLIPBOARD => BG,
            _ => FIELD,
        };
        let backdrop = CreateSolidBrush(parent_fill);
        let _ = FillRect(item.hDC, &item.rcItem, backdrop);
        let _ = DeleteObject(backdrop);
        let brush = CreateSolidBrush(fill);
        let edge = if selected {
            MUTED
        } else if rail || goo {
            blend_color(BG, BORDER, visual.hover)
        } else {
            blend_color(BORDER, MUTED, visual.hover * 0.45)
        };
        let pen = CreatePen(PS_SOLID, 1, edge);
        let previous_pen = SelectObject(item.hDC, pen);
        let previous_brush = SelectObject(item.hDC, brush);
        let inset = if visual.reduced { 0. } else { visual.press };
        let mut area = item.rcItem;
        let inset_x = (inset * px(1) as f32).round() as i32;
        let inset_y = (inset * px(1) as f32).round() as i32;
        let _ = InflateRect(&mut area, -inset_x, -inset_y);
        let _ = RoundRect(
            item.hDC,
            area.left,
            area.top,
            area.right,
            area.bottom,
            px(if matches!(id, HEADER_NOTICE | HEADER_PROFILE) {
                36
            } else if rail || goo || id == GOO_TOGGLE {
                28
            } else {
                ROW_RADIUS
            }),
            px(if matches!(id, HEADER_NOTICE | HEADER_PROFILE) {
                36
            } else if rail || goo || id == GOO_TOGGLE {
                28
            } else {
                ROW_RADIUS
            }),
        );
        let _ = SelectObject(item.hDC, previous_pen);
        let _ = SelectObject(item.hDC, previous_brush);
        let _ = DeleteObject(brush);
        let _ = DeleteObject(pen);
        if goo && tool_selected {
            crate::ui_theme::lit_card_surface(
                item.hDC,
                area,
                px(28),
                true,
                20. + visual.hover * 9. - visual.press * 10.,
            );
        }
        if !disabled
            && (selected
                || matches!(
                    id,
                    MUSIC_TOGGLE | FIRST_ACTION | SECOND_ACTION | THIRD_ACTION
                ))
        {
            let light = 8. * visual.hover - 12. * visual.press;
            crate::ui_theme::lit_card_surface(
                item.hDC,
                area,
                px(if selected { 30 } else { 18 }),
                true,
                light,
            );
        }
        let old_font = (font.0 != 0).then(|| SelectObject(item.hDC, font));
        let _ = SetBkMode(item.hDC, TRANSPARENT);
        let _ = SetTextColor(
            item.hDC,
            if disabled {
                MUTED
            } else if accent {
                BG
            } else {
                FG
            },
        );
        let mut rect = item.rcItem;
        let length = if marked {
            let prefix = text[..length]
                .iter()
                .skip(1)
                .take_while(|&&v| v == 32)
                .count()
                + 1;
            text.copy_within(prefix..length, 0);
            length - prefix
        } else {
            length
        };
        if rail {
            rect.left += px(16);
        }
        if goo {
            let icon = RECT {
                left: rect.left + px(9),
                right: rect.left + px(33),
                ..rect
            };
            draw_sidebar_icon(item.hDC, id, icon, dpi, if selected { FG } else { MUTED });
            rect.left = icon.right + px(6);
            rect.right -= px(6);
        }
        if disclosure || id == MUSIC_TOGGLE {
            rect.left += px(18);
        }
        let (length, mut text) = match id {
            COMPOSE_ADD | COMPOSE_COMMAND | COMPOSE_MENTION => (1, {
                text[0] = match id {
                    COMPOSE_ADD => 43,
                    COMPOSE_COMMAND => 47,
                    _ => 64,
                };
                text
            }),
            MUSIC_TOGGLE => (0, text),
            MUSIC_PREVIOUS => (1, {
                text[0] = 0x2039;
                text
            }),
            MUSIC_NEXT => (1, {
                text[0] = 0x203A;
                text
            }),
            _ => (length, text),
        };
        if matches!(id, HEADER_NOTICE | HEADER_PROFILE) {
            draw_sidebar_icon(
                item.hDC,
                id,
                item.rcItem,
                dpi,
                if disabled { MUTED } else { FG },
            );
        } else if goo
            || (matches!(id, FIRST_ACTION | SECOND_ACTION | THIRD_ACTION)
                && item.rcItem.bottom - item.rcItem.top >= px(50))
        {
            rect.left += px(3);
            rect.right -= px(3);
            let flags = DT_WORDBREAK | DT_NOPREFIX | if goo { DT_LEFT } else { DT_CENTER };
            let mut measured = rect;
            let _ = DrawTextW(
                item.hDC,
                &mut text[..length],
                &mut measured,
                flags | DT_CALCRECT,
            );
            rect.top += ((rect.bottom - rect.top) - (measured.bottom - measured.top)).max(0) / 2;
            let _ = DrawTextW(item.hDC, &mut text[..length], &mut rect, flags);
        } else {
            let _ = DrawTextW(
                item.hDC,
                &mut text[..length],
                &mut rect,
                (if disclosure || rail {
                    DT_LEFT
                } else {
                    DT_CENTER
                }) | DT_VCENTER
                    | DT_SINGLELINE
                    | DT_END_ELLIPSIS,
            );
        }
        if let Some(old) = old_font {
            let _ = SelectObject(item.hDC, old);
        }
        draw_keyboard_focus(item, px(18), px(2));
    }
}

pub(crate) unsafe fn dark_title_bar(window: HWND) {
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    unsafe {
        let Ok(module) = LoadLibraryExW(w!("dwmapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        else {
            return;
        };
        if let Some(raw) = GetProcAddress(module, windows::core::s!("DwmSetWindowAttribute")) {
            type Set = unsafe extern "system" fn(HWND, u32, *const std::ffi::c_void, u32) -> i32;
            let set = std::mem::transmute::<unsafe extern "system" fn() -> isize, Set>(raw);
            let enabled = BOOL(1);
            let _ = set(
                window,
                20,
                (&enabled as *const BOOL).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
            for (attribute, color) in [(34, BORDER), (35, BG), (36, FG)] {
                let _ = set(
                    window,
                    attribute,
                    (&color as *const COLORREF).cast(),
                    std::mem::size_of::<COLORREF>() as u32,
                );
            }
        }
        let _ = FreeLibrary(module);
    }
}

#[cfg(test)]
#[path = "workspace_dpi_qa.rs"]
mod dpi_qa;

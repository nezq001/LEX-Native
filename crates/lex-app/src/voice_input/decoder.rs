use super::{InputSource, RecognitionRequest, VoiceMode};
use lex_audio::{parakeet::Worker, speech::FRAME};
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::task::JoinHandle;

pub(crate) struct Metadata {
    pub engine: &'static str,
    pub source: InputSource,
    pub tail: u64,
    pub wake_check: bool,
    pub wake_prefix: Vec<i16>,
    pub app_preview: Option<String>,
    pub mode: VoiceMode,
}
pub(crate) struct Completion {
    pub metadata: Metadata,
    pub result: Result<(String, bool), String>,
    pub rejection: Option<Rejection>,
}

// A preliminary question or negation can veto a command, never supply one.
pub(super) fn app_preview(mode: VoiceMode, source: InputSource, preview: &str) -> Option<String> {
    if mode != VoiceMode::Command {
        return None;
    }
    let preview = strip_wake_word(preview).unwrap_or(preview);
    (matches!(source, InputSource::RightAlt | InputSource::Capsule)
        || crate::actions::app_command_warning(preview))
    .then(|| preview.to_owned())
}

impl Completion {
    pub(crate) fn check_app_request(&mut self, actions: &crate::actions::Actions) {
        if let (Some(preview), Ok((text, _))) = (&self.metadata.app_preview, &self.result) {
            let command = strip_wake_word(text)
                .or_else(|| steam_wake_candidate(text))
                .unwrap_or(text);
            if actions.disputed_app_request(preview, command) {
                self.result = Ok((String::new(), false));
                self.rejection = Some(Rejection::UncorroboratedCommand);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rejection {
    MissingWakeContext,
    MissingWakeWord,
    EmptyCommand,
    UncorroboratedCommand,
}

impl Rejection {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::MissingWakeContext => "missing_wake_context",
            Self::MissingWakeWord => "missing_wake_word",
            Self::EmptyCommand => "empty_command",
            Self::UncorroboratedCommand => "uncorroborated_command",
        }
    }
}

#[derive(Debug)]
pub(super) enum TaskError {
    Failed(String),
    Rejected(Rejection),
}

impl From<String> for TaskError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

pub(super) struct Task(
    pub(super) JoinHandle<Result<(String, bool), TaskError>>,
    Arc<AtomicBool>,
);
impl Task {
    #[cfg(test)]
    pub(super) fn new(handle: JoinHandle<Result<(String, bool), TaskError>>) -> Self {
        Self::with_cancel(handle, Arc::new(AtomicBool::new(false)))
    }
    pub(super) fn with_cancel(
        handle: JoinHandle<Result<(String, bool), TaskError>>,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self(handle, cancelled)
    }

    async fn finish(mut self) -> Result<(String, bool), TaskError> {
        (&mut self.0).await.unwrap_or_else(|error| {
            Err(TaskError::Failed(format!(
                "recognition task failed: {error}"
            )))
        })
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Release);
        self.0.abort();
    }
}
pub(super) struct Active {
    pub(super) task: Task,
    pub(super) metadata: Metadata,
}

pub(super) struct Recognizer {
    assets: PathBuf,
    runtime: PathBuf,
    pub(super) active: Option<Active>,
}
impl Recognizer {
    pub fn new(assets: PathBuf, runtime: PathBuf) -> Self {
        Self {
            assets,
            runtime,
            active: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub fn checking_wake(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.metadata.wake_check)
    }
    pub fn cancel(&mut self) {
        self.active.take();
    }
    pub async fn poll(&mut self) -> Option<Completion> {
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.task.0.is_finished())
        {
            return None;
        }
        let Active { task, metadata } = self.active.take().expect("finished recognition");
        let (result, rejection) = match task.finish().await {
            Ok(recognized) => (Ok(recognized), None),
            Err(TaskError::Failed(error)) => (Err(error), None),
            Err(TaskError::Rejected(reason)) => (Ok((String::new(), false)), Some(reason)),
        };
        Some(Completion {
            metadata,
            result,
            rejection,
        })
    }
    pub fn start(
        &mut self,
        request: RecognitionRequest<'_>,
        provisional_wake: Option<Vec<i16>>,
        worker: Option<Worker>,
        is_custom: impl Fn(&str) -> bool + Send + 'static,
        make_prompt: impl FnOnce(&str) -> String,
    ) -> io::Result<Option<bool>> {
        if self.busy() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "recognition already active",
            ));
        }
        let RecognitionRequest {
            engine,
            pcm,
            fallback,
            source,
            tail,
            wake_check,
            confirmed_wake,
            command_offset,
            explorer_followup,
            mode,
        } = request;
        if pcm.len() < 1600 || !engine.available(&self.assets, &self.runtime) {
            return Ok(None);
        }
        let assets = self.assets.clone();
        let runtime = self.runtime.clone();
        let app_prompt = (source == InputSource::Wake
            && matches!(engine, lex_audio::asr::Engine::Whisper))
        .then(|| make_prompt(fallback));
        let warmed = matches!(engine, lex_audio::asr::Engine::Parakeet)
            && worker
                .as_ref()
                .is_some_and(|worker| matches!(worker.status(), Some(Ok(_))));
        let quick_candidate = (source == InputSource::Wake
            && matches!(engine, lex_audio::asr::Engine::Whisper)
            && pcm.len() <= 4 * 16000
            && provisional_wake.is_none())
        .then(|| quick_wake_query(fallback))
        .flatten()
        .filter(|query| !is_custom(query));
        let expected = crate::custom_commands::key(fallback);
        let manual = mode == VoiceMode::Command
            && !wake_check
            && matches!(source, InputSource::RightAlt | InputSource::Capsule);
        let app_preview = app_preview(mode, source, &expected);
        let allow_local_recovery = !is_custom(&expected);
        let cursor_preview =
            (mode == VoiceMode::Command && allow_local_recovery).then(|| fallback.to_owned());
        let russian_candidate =
            source == InputSource::Wake && provisional_wake.is_none() && russian_preview(&expected);
        let probe_russian = russian_candidate && pcm.len() <= 4 * 16000;
        let verify_medium = wake_check
            && quick_candidate.is_none()
            && medium_wake_candidate(&expected)
            && allow_local_recovery
            && pcm.len() <= 4 * 16000;
        let wake_only =
            wake_check && expected.is_empty() && command_offset.is_none() && pcm.len() <= 2 * 16000;
        let continued_session = source == InputSource::VoiceSession;
        let followup_only = (source == InputSource::Wake || continued_session)
            && !wake_check
            && provisional_wake.is_none();
        // Follow-ups check the four-second limit on speech after trimming edge silence.
        let variant = if (followup_only
            || (wake_check
                && confirmed_wake
                && (expected.starts_with("объяснить ") || expected.starts_with("пока же "))))
            && russian_candidate
            && allow_local_recovery
            && mode == VoiceMode::Command
        {
            question_variant(&expected, &is_custom)
        } else {
            None
        };
        let alternative = if wake_check && confirmed_wake {
            question_alternative(variant.as_deref(), &is_custom)
        } else {
            None
        };
        let button_queries = crate::perception::BUTTON_VOICE_QUERIES
            .map(|query| (!is_custom(query)).then_some(query));
        let wake_prefix = if wake_only { pcm.clone() } else { Vec::new() };
        let probe_short = quick_candidate.is_some()
            || (wake_check && !expected.is_empty() && !verify_medium && pcm.len() <= 4 * 16000);
        let overridden_queries: Vec<_> = QUICK_WAKE_QUERIES
            .iter()
            .copied()
            .filter(|query| is_custom(query))
            .collect();
        let recover_windows = source == InputSource::RightAlt
            && mode == VoiceMode::Command
            && expected == "список окон"
            && !is_custom("список окон");
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = cancelled.clone();
        let job = tokio::task::spawn_blocking(move || {
            check_cancelled(&cancel)?;
            let recognition = lex_audio::asr::Recognition::cancellable(&assets, &runtime, &cancel);
            let button_agreement = |first: &str, second: &str| {
                allow_local_recovery
                    .then(|| corroborated_button(first, second, &button_queries))
                    .flatten()
            };
            let button_preview_agreement = |transcript: &str| {
                if !allow_local_recovery {
                    return None;
                }
                let query = crate::perception::button_voice_query(transcript)?;
                (button_queries.contains(&Some(query)) && button_preview_confirms(&expected, query))
                    .then_some(query)
            };
            let agrees_cursor = |candidate: &str| {
                cursor_preview
                    .as_deref()
                    .is_some_and(|preview| crate::cursor::agrees(candidate, preview))
            };
            let mut agreed_continuation = None;
            let mut unconfirmed_foreign_audio = false;
            let mut parakeet_wake = None;
            let mut topic = None;
            let cursor_candidate = |transcript: &str| {
                let command = strip_wake_word(transcript).unwrap_or(transcript);
                crate::cursor::parse(command).is_some_and(|movement| movement.is_ok())
            };
            let mut cursor_whole = None;
            let mut parakeet_followup = None;
            let question;
            let command_audio = if followup_only
                && !continued_session
                && mode == VoiceMode::Command
                && allow_local_recovery
                && explanation_prefix(&expected)
            {
                question = question_audio(&pcm);
                question.as_ref()
            } else if followup_only || provisional_wake.is_some() {
                acoustic_edges(&pcm)
            } else {
                &pcm
            };
            if continued_session {
                if let Some(worker) = worker.as_ref().filter(|worker| worker.can_recognize()) {
                    if let Ok(text) =
                        worker.recognize_cancellable(command_audio.to_vec(), cancel.clone())
                    {
                        if !text.trim().is_empty() {
                            if explorer_followup && command_audio.len() <= 3 * 16000 {
                                if let Some(preview) =
                                    crate::file_intents::current_file_name(&expected)
                                        .map(|name| crate::custom_commands::key(&name))
                                        .filter(|preview| !file_name_agrees(&text, preview))
                                {
                                    check_cancelled(&cancel)?;
                                    let verified = recognition
                                        .recognize_short_whisper(command_audio)
                                        .ok()
                                        .filter(|other| file_name_agrees(other, &preview));
                                    if let Some(verified) = verified {
                                        return Ok((verified, true));
                                    }
                                    if crate::file_intents::current_file_name(&text).is_none() {
                                        // A candidate local action remains unresolved. Don't turn it into chat.
                                        return Ok((String::new(), false));
                                    }
                                }
                            }
                            return Ok((text, false));
                        }
                    }
                    check_cancelled(&cancel)?;
                }
            }
            if !continued_session
                && (wake_check
                    || followup_only
                    || provisional_wake.is_some()
                    || quick_candidate.is_some())
                && command_audio.len() <= 4 * 16000
            {
                if let Some(worker) = worker.as_ref().filter(|worker| worker.can_recognize()) {
                    let mut foreign_whole = false;
                    if let Ok(text) =
                        worker.recognize_cancellable(command_audio.to_vec(), cancel.clone())
                    {
                        check_cancelled(&cancel)?;
                        foreign_whole = foreign_or_empty(&text) && strip_wake_word(&text).is_none();
                        // Only a final Vosk match plus a second, isolated name can open follow-up.
                        if wake_only && confirmed_wake && isolated_name(&text) {
                            return Ok((text, true));
                        }
                        if let Some(query) = strip_wake_word(&text)
                            .filter(|_| wake_check)
                            .and_then(button_preview_agreement)
                        {
                            return Ok((format!("Лекс {query}"), true));
                        }
                        if let Some(query) =
                            button_preview_agreement(&text).filter(|_| followup_only)
                        {
                            return Ok((query.to_owned(), true));
                        }
                        if wake_check {
                            if confirmed_wake && cursor_candidate(&text) {
                                cursor_whole = Some(text.clone());
                            }
                            if let Some(command) = strip_wake_word(&text) {
                                if confirmed_wake {
                                    if let Some(confirmed) =
                                        cursor_preview.as_deref().and_then(|preview| {
                                            crate::cursor::recover_wake_transcript(preview, &text)
                                        })
                                    {
                                        return Ok((format!("Лекс {confirmed}"), true));
                                    }
                                } else if agrees_cursor(command) {
                                    return Ok((text, true));
                                }
                            }
                        }
                        if wake_check
                            && confirmed_wake
                            && probe_russian
                            && command_offset.is_some()
                            && mode == VoiceMode::Command
                            && app_prompt.is_some()
                            && expected.split_whitespace().any(|word| {
                                matches!(word, "расскажи" | "открой" | "запусти" | "закрой")
                            })
                        {
                            let whole = crate::custom_commands::key(&text);
                            if let Some((_, query)) =
                                competing_address(&whole).filter(|(_, query)| {
                                    query.starts_with("расскажи про ")
                                        || app_phrase(query).is_some()
                                })
                            {
                                // An application prompt can turn a different name into "Lex".
                                let plain = recognition.recognize_russian_whisper(&pcm);
                                check_cancelled(&cancel)?;
                                let reject = if let Some(app) = app_phrase(query) {
                                    !plain.is_ok_and(|text| confirms_app_address(&text, app))
                                } else {
                                    plain.is_ok_and(|text| confirms_other_address(&whole, &text))
                                };
                                if reject {
                                    return Err(TaskError::Rejected(Rejection::MissingWakeWord));
                                }
                            }
                            if allow_local_recovery {
                                topic = topic_candidate(&text, &expected, &is_custom);
                            }
                        }
                        if wake_check && probe_russian && verified_wake_agreement(&text, &expected)
                        {
                            return Ok((text, false));
                        }
                        if wake_check && strip_wake_word(&text).is_some_and(|part| !part.is_empty())
                        {
                            parakeet_wake = Some(text.clone());
                        }
                        if followup_only
                            && allow_local_recovery
                            && (agreed_local_followup(&text, &expected)
                                || agreed_question(&text, &expected)
                                || (russian_candidate
                                    && mode == VoiceMode::Command
                                    && same_structure_topic(&text, &expected, &is_custom))
                                || variant.as_deref().is_some_and(|query| {
                                    probe_russian
                                        && query.starts_with("объясни ")
                                        && agreed_question(&text, query)
                                })
                                || agrees_cursor(&text))
                        {
                            return Ok((text, true));
                        }
                        if followup_only || provisional_wake.is_some() {
                            parakeet_followup = Some(text.clone());
                        }
                        let detected = strip_wake_word(&text).and_then(quick_wake_query);
                        let agreed = quick_candidate
                            .filter(|candidate| quick_wake_query(&text) == Some(*candidate));
                        if let Some(query) = detected
                            .or(agreed)
                            .filter(|query| !overridden_queries.contains(query))
                        {
                            return Ok((
                                if wake_check {
                                    format!("Лекс {query}")
                                } else {
                                    query.to_owned()
                                },
                                true,
                            ));
                        }
                    }
                    check_cancelled(&cancel)?;
                    if let Some((offset, command)) = command_offset
                        .filter(|_| worker.can_recognize())
                        .and_then(|offset| pcm.get(offset..).map(|part| (offset, part)))
                        .filter(|(_, samples)| samples.len() >= 3200)
                    {
                        if let Ok(text) =
                            worker.recognize_cancellable(command.to_vec(), cancel.clone())
                        {
                            unconfirmed_foreign_audio = foreign_whole && text.trim().is_empty();
                            if confirmed_wake {
                                if let Some(command) =
                                    cursor_preview.as_deref().and_then(|preview| {
                                        crate::cursor::recover_same_utterance(
                                            preview,
                                            cursor_whole.as_deref().unwrap_or(""),
                                            &text,
                                        )
                                    })
                                {
                                    return Ok((format!("Лекс {command}"), true));
                                }
                            }
                            if wake_check
                                && probe_russian
                                && (agrees_with_preview(&text, &expected)
                                    || same_section(&text, &expected)
                                    || agrees_cursor(&text))
                            {
                                agreed_continuation = Some(text.clone());
                            }
                            if let Some(query) = parakeet_wake
                                .as_deref()
                                .and_then(strip_wake_word)
                                .and_then(|command| button_agreement(command, &text))
                            {
                                return Ok((format!("Лекс {query}"), true));
                            }
                            if let Some(query) = cropped_wake_query(&text, &overridden_queries) {
                                return Ok((format!("Лекс {query}"), true));
                            }
                            if let Some(joined) = parakeet_wake
                                .as_deref()
                                .filter(|joined| joined_command_agrees(joined, &text))
                            {
                                return Ok((joined.to_owned(), true));
                            }
                            if wake_check
                                && confirmed_wake
                                && mode == VoiceMode::Command
                                && probe_russian
                                && allow_local_recovery
                                && app_prompt.is_some()
                                && app_question_preview(&expected)
                            {
                                if let Some(joined) = parakeet_wake
                                    .as_ref()
                                    .filter(|joined| same_app_question(joined, &text, &is_custom))
                                {
                                    return Ok((joined.clone(), true));
                                }
                            }
                            if let Some(query) = topic.as_deref().filter(|_| {
                                clipped_topic(&text, &is_custom) && agreed_continuation.is_none()
                            }) {
                                check_cancelled(&cancel)?;
                                if let Ok(joined) = recognition.recognize_topic_whisper(&pcm) {
                                    if confirms_topic(&joined, query) {
                                        return Ok((joined, false));
                                    }
                                }
                                check_cancelled(&cancel)?;
                            }
                            let query = variant.as_deref().unwrap_or(&expected);
                            if let Some(prompt) = app_prompt.as_deref().filter(|_| {
                                wake_check
                                    && confirmed_wake
                                    && probe_russian
                                    && mode == VoiceMode::Command
                                    && allow_local_recovery
                                    && (query.starts_with("объясни ")
                                        || query.starts_with("расскажи "))
                                    && agreed_question(&text, query)
                            }) {
                                // Vosk and the isolated command agree. Verify the name in Russian.
                                if let Ok(joined) =
                                    recognition.recognize_russian_followup(&pcm, prompt)
                                {
                                    if confirms_question(&joined, query, alternative) {
                                        return Ok((format!("Лекс {text}"), false));
                                    }
                                }
                            }
                        }
                        check_cancelled(&cancel)?;
                        // The rewind can include the end of «Лекс» and damage
                        // the next word. Retry from the measured boundary.
                        let cursor_retry = confirmed_wake
                            && (cursor_whole.is_some()
                                || cursor_preview
                                    .as_deref()
                                    .is_some_and(crate::cursor::wake_cursor_hint));
                        if cursor_retry {
                            let later = offset.saturating_add(960);
                            if let Some(command) =
                                pcm.get(later..).filter(|slice| slice.len() >= 3200)
                            {
                                if let Ok(text) =
                                    worker.recognize_cancellable(command.to_vec(), cancel.clone())
                                {
                                    if let Some(command) =
                                        cursor_preview.as_deref().and_then(|preview| {
                                            crate::cursor::recover_same_utterance(
                                                preview,
                                                cursor_whole.as_deref().unwrap_or(""),
                                                &text,
                                            )
                                        })
                                    {
                                        return Ok((format!("Лекс {command}"), true));
                                    }
                                }
                            }
                            check_cancelled(&cancel)?;
                        }
                        // A late boundary can clip the first phoneme. Retain another
                        // 100 ms and accept the retry only with independent agreement.
                        let earlier = offset.saturating_sub(1600);
                        if earlier < offset
                            && (quick_candidate.is_some() || parakeet_wake.is_some())
                        {
                            if let Ok(retry) = worker
                                .recognize_cancellable(pcm[earlier..].to_vec(), cancel.clone())
                            {
                                if let Some(joined) = parakeet_wake
                                    .as_deref()
                                    .filter(|joined| joined_command_agrees(joined, &retry))
                                {
                                    return Ok((joined.to_owned(), true));
                                }
                                if let Some(candidate) = quick_candidate.filter(|candidate| {
                                    cropped_wake_query(&retry, &overridden_queries)
                                        == Some(*candidate)
                                }) {
                                    return Ok((format!("Лекс {candidate}"), true));
                                }
                            }
                        }
                    }
                }
            }
            check_cancelled(&cancel)?;
            if wake_check && confirmed_wake && pcm.len() <= 4 * 16000 {
                if let Some(preview) = cursor_preview.as_deref() {
                    if crate::cursor::wake_cursor_command(preview) || cursor_whole.is_some() {
                        let whole = cursor_whole.as_deref().unwrap_or("");
                        // The wake prefix has been verified. Decode Russian
                        // without the application-name prompt or language probe.
                        if let Some(offset) = command_offset {
                            for start in [offset, offset.saturating_add(3 * FRAME)] {
                                let Some(cropped) =
                                    pcm.get(start..).filter(|samples| samples.len() >= 3200)
                                else {
                                    continue;
                                };
                                if let Ok(text) =
                                    recognition.recognize_russian_whisper(acoustic_edges(cropped))
                                {
                                    if let Some(command) =
                                        crate::cursor::recover_same_utterance(preview, whole, &text)
                                            .or_else(|| {
                                                crate::cursor::recover_russian_crop(preview, &text)
                                            })
                                    {
                                        return Ok((format!("Лекс {command}"), true));
                                    }
                                }
                                check_cancelled(&cancel)?;
                            }
                        }
                        if let Ok(text) =
                            recognition.recognize_russian_whisper(acoustic_edges(&pcm))
                        {
                            if let Some(command) =
                                crate::cursor::recover_wake_transcript(preview, &text).or_else(
                                    || crate::cursor::recover_same_utterance(preview, whole, &text),
                                )
                            {
                                return Ok((format!("Лекс {command}"), true));
                            }
                        }
                        check_cancelled(&cancel)?;
                        // A recognizable but incomplete motion can ask for
                        // its parameters without invoking the expensive generic retry.
                        if crate::cursor::parse(preview).is_some_and(|command| command.is_err()) {
                            return Ok((format!("Лекс {preview}"), false));
                        }
                    }
                }
            }
            let clock_from = |russian: &str| {
                confirmed_clock(variant.as_deref()?, parakeet_followup.as_deref()?, russian)
            };
            let mut russian_wake = None;
            // Verify one disputed word at a different tempo. Count the trimmed
            // audio against the four-second limit and keep normal checks on a miss.
            let retry = parakeet_followup.as_deref().filter(|candidate| {
                followup_only
                    && probe_russian
                    && mode == VoiceMode::Command
                    && allow_local_recovery
                    && app_prompt.is_some()
                    && question_retry(candidate, &expected, &is_custom)
            });
            if let Some(candidate) = retry {
                let speech = trim_silence(&pcm, 10);
                if speech.len() <= 4 * 16000 * 5 / 6
                    && recognition
                        .recognize_russian_whisper(&slower_question(speech))
                        .is_ok_and(|text| {
                            agrees_with_preview(&text, &crate::custom_commands::key(candidate))
                                && crate::perception::Request::parse(&text).is_none()
                        })
                {
                    return Ok((candidate.to_owned(), false));
                }
                check_cancelled(&cancel)?;
            }
            if probe_short || wake_only || (probe_russian && !verify_medium) {
                if let Ok(text) = recognition.recognize_short_whisper(&pcm) {
                    let command = if wake_check {
                        strip_wake_word(&text)
                    } else {
                        Some(text.as_str())
                    };
                    if wake_check && confirmed_wake {
                        if let Some(confirmed) = cursor_preview.as_deref().and_then(|preview| {
                            crate::cursor::recover_wake_transcript(preview, &text)
                        }) {
                            return Ok((format!("Лекс {confirmed}"), true));
                        }
                    }
                    if wake_check && confirmed_wake {
                        if let Some(full) = cursor_whole.as_deref() {
                            if let Some(confirmed) = cursor_preview.as_deref().and_then(|preview| {
                                crate::cursor::recover_same_utterance(preview, full, &text)
                            }) {
                                return Ok((format!("Лекс {confirmed}"), true));
                            }
                        }
                    }
                    if let Some(query) = command.and_then(|command| {
                        button_preview_agreement(command)
                            .or_else(|| {
                                parakeet_followup
                                    .as_deref()
                                    .filter(|_| followup_only)
                                    .and_then(|other| button_agreement(command, other))
                            })
                            .or_else(|| {
                                parakeet_wake
                                    .as_deref()
                                    .and_then(strip_wake_word)
                                    .and_then(|other| button_agreement(command, other))
                            })
                    }) {
                        return Ok((
                            if wake_check {
                                format!("Лекс {query}")
                            } else {
                                query.to_owned()
                            },
                            true,
                        ));
                    }
                    if let Some(clock) = clock_from(&text) {
                        return Ok((clock.to_owned(), false));
                    }
                    if probe_russian
                        && command.is_some_and(|part| {
                            agrees_with_preview(part, &expected)
                                || (wake_check
                                    && confirmed_wake
                                    && variant.as_deref().is_some_and(|query| {
                                        query.starts_with("покажи ") && agreed_question(part, query)
                                    }))
                                || same_context_command(part, &expected)
                                || agrees_cursor(part)
                        })
                    {
                        return Ok((text, false));
                    }
                    if wake_check && !wake_only {
                        if let Some(command) = command.filter(|part| !part.is_empty()) {
                            if parakeet_wake
                                .as_deref()
                                .and_then(strip_wake_word)
                                .is_some_and(|other| {
                                    agrees_with_preview(
                                        command,
                                        &crate::custom_commands::key(other),
                                    )
                                })
                            {
                                return Ok((text, false));
                            }
                            if let Some(agreed) = agreed_continuation.as_ref() {
                                return Ok((format!("Лекс {agreed}"), false));
                            }
                            if probe_russian
                                && russian_preview(&crate::custom_commands::key(command))
                            {
                                russian_wake = Some(text.clone());
                            }
                        }
                    }
                    // An app list can supply both the name and an invented English command.
                    if wake_check
                        && probe_russian
                        && mode == VoiceMode::Command
                        && allow_local_recovery
                        && app_prompt.is_some()
                        && quick_candidate.is_none()
                        && unconfirmed_foreign_audio
                        && command.is_none()
                    {
                        if let Ok(plain) = recognition.recognize_russian_whisper(&pcm) {
                            if strip_wake_word(&plain).is_none() {
                                return Err(TaskError::Rejected(Rejection::MissingWakeWord));
                            }
                        }
                        check_cancelled(&cancel)?;
                    }
                    // A verified standalone wake word authorizes the normal follow-up.
                    // Unconfirmed wake candidates retain the restricted quick-query path.
                    if wake_only && command == Some("") {
                        return Ok((text, false));
                    }
                    if command.and_then(quick_wake_query).is_some_and(|query| {
                        !overridden_queries.contains(&query)
                            && (wake_check || quick_candidate == Some(query))
                    }) {
                        return Ok((text, true));
                    }
                    if let Some(candidate) = quick_candidate
                        .filter(|query| wake_check && quick_wake_query(&text) == Some(*query))
                    {
                        return Ok((format!("Лекс {candidate}"), true));
                    }
                }
            } else if verify_medium {
                if let Ok(text) = recognition.recognize_medium_whisper(&pcm) {
                    if strip_wake_word(&text)
                        .is_some_and(|command| crate::custom_commands::key(command) == expected)
                    {
                        return Ok((text, true));
                    }
                }
            }
            if let Some((candidate, offset)) = quick_candidate.zip(command_offset) {
                if let Some(command) = pcm.get(offset..) {
                    if let Ok(text) = recognition.recognize_short_whisper(command) {
                        if cropped_wake_query(&text, &overridden_queries) == Some(candidate) {
                            return Ok((format!("Лекс {candidate}"), true));
                        }
                    }
                }
            }
            if wake_only {
                // Confirm the isolated Vosk match without prompting Whisper
                // to emit the wake word. Keep whole-word confirmation.
                if let Ok(text) = recognition.recognize_russian_whisper(&pcm) {
                    if strip_wake_word(&text) == Some("") {
                        return Ok(("Лекс".to_owned(), false));
                    }
                }
                return Ok((String::new(), false));
            }
            if followup_only && command_audio.len() <= 4 * 16000 && russian_preview(&expected) {
                if let Ok(text) = recognition.recognize_russian_whisper(command_audio) {
                    if let Some(query) = button_preview_agreement(&text).or_else(|| {
                        parakeet_followup
                            .as_deref()
                            .and_then(|other| button_agreement(&text, other))
                    }) {
                        return Ok((query.to_owned(), true));
                    }
                    if let Some(clock) = clock_from(&text) {
                        return Ok((clock.to_owned(), false));
                    }
                    let key = crate::custom_commands::key(&text);
                    if mode == VoiceMode::Command
                        && allow_local_recovery
                        && expected.contains(" не ")
                    {
                        if let Some(candidate) = parakeet_followup.as_deref().filter(|candidate| {
                            confirmed_contrast(candidate, &expected, &key, &is_custom)
                        }) {
                            return Ok((candidate.to_owned(), false));
                        }
                    }
                    if russian_preview(&key)
                        && (key == expected
                            || agrees_cursor(&text)
                            || (allow_local_recovery && agreed_local_followup(&text, &expected))
                            || same_section(&text, &expected)
                            || parakeet_followup
                                .as_deref()
                                .is_some_and(|other| agrees_with_preview(other, &key)))
                    {
                        return Ok((text, false));
                    }
                }
            }
            if let Some(mut prefix) = provisional_wake {
                if allow_local_recovery && !prefix.is_empty() {
                    let candidate = parakeet_followup.as_deref().and_then(|text| {
                        button_preview_agreement(text).or_else(|| {
                            (agreed_local_followup(text, &expected) || agrees_cursor(text))
                                .then_some(text)
                        })
                    });
                    let verifier = worker.as_ref().filter(|worker| worker.can_recognize());
                    if let (Some(candidate), Some(verifier)) = (candidate, verifier) {
                        check_cancelled(&cancel)?;
                        if verifier
                            .recognize_cancellable(acoustic_edges(&prefix).to_vec(), cancel.clone())
                            .is_ok_and(|wake| strip_wake_word(&wake) == Some(""))
                        {
                            return Ok((candidate.to_owned(), true));
                        }
                    }
                }
                let Some(prompt) = app_prompt.filter(|_| !prefix.is_empty()) else {
                    return Err(TaskError::Rejected(Rejection::MissingWakeContext));
                };
                check_cancelled(&cancel)?;
                // Independent word and command evidence still gates the fast
                // pass. Only skip Whisper's expensive automatic language probe.
                if russian_preview(&expected) {
                    let mut joined = prefix.clone();
                    joined.extend_from_slice(command_audio);
                    if let Ok(text) = recognition.recognize_russian_followup(&joined, &prompt) {
                        if let Some(command) = strip_wake_word(&text) {
                            let confirmed = corroborated_followup(
                                command,
                                &expected,
                                parakeet_followup.as_deref(),
                            );
                            if !confirmed.is_empty() {
                                return Ok((confirmed.to_owned(), false));
                            }
                        }
                    }
                    check_cancelled(&cancel)?;
                }
                prefix.extend_from_slice(&pcm);
                if prefix.len() <= 4 * 16000 && russian_preview(&expected) {
                    if let Ok(text) = recognition.recognize_short_whisper(&prefix) {
                        if let Some(command) = strip_wake_word(&text)
                            .filter(|command| agrees_with_preview(command, &expected))
                        {
                            return Ok((command.to_owned(), false));
                        }
                    }
                    check_cancelled(&cancel)?;
                }
                let text = recognition
                    .recognize_multilingual_whisper(&prefix, &prompt)
                    .map_err(|error| error.to_string())?;
                let joined_command = strip_wake_word(&text);
                let command = joined_command.unwrap_or_default();
                // Whisper can hallucinate the name when the two recordings
                // are joined. The continuation must also be corroborated by
                // an ASR pass that heard the follow-up on its own.
                let confirmed =
                    corroborated_followup(command, &expected, parakeet_followup.as_deref());
                if !confirmed.is_empty() {
                    return Ok((confirmed.to_owned(), false));
                }
                if let Some(candidate) = parakeet_followup.as_deref().filter(|candidate| {
                    let edits = followup_spelling_edits(command, candidate);
                    edits == Some(1)
                        || (edits == Some(2) && agrees_with_preview(candidate, &expected))
                }) {
                    check_cancelled(&cancel)?;
                    // Decode the command on its own. Both acoustic models must
                    // agree on the complete text before correcting the joined pass.
                    if let Ok(russian) = recognition.recognize_russian_whisper(command_audio) {
                        if agrees_with_preview(&russian, &crate::custom_commands::key(candidate)) {
                            return Ok((candidate.to_owned(), false));
                        }
                    }
                }
                let reason = match joined_command {
                    None => Rejection::MissingWakeWord,
                    Some(command) if command.trim().is_empty() => Rejection::EmptyCommand,
                    Some(_) => Rejection::UncorroboratedCommand,
                };
                return Err(TaskError::Rejected(reason));
            }
            check_cancelled(&cancel)?;
            if matches!(engine, lex_audio::asr::Engine::Parakeet) && (manual || worker.is_some()) {
                let verify_audio = (manual && pcm.len() <= 4 * 16000).then(|| pcm.clone());
                let text = if let Some(worker) = worker {
                    let text = worker
                        .recognize_cancellable(pcm, cancel.clone())
                        .map_err(|e| e.to_string())?;
                    if recover_windows && foreign_or_empty(&text) {
                        return Ok(("список окон".into(), true));
                    }
                    text
                } else {
                    recognition
                        .recognize(engine, &pcm)
                        .map_err(|e| e.to_string())?
                };
                let text = if manual {
                    check_manual_text(text, &expected, &is_custom, |heard| {
                        let audio = verify_audio.as_deref()?;
                        if heard.starts_with("что значит ") {
                            recognition.recognize_app_question(audio).ok()
                        } else {
                            recognition.recognize_russian_whisper(audio).ok()
                        }
                    })?
                } else {
                    text
                };
                check_cancelled(&cancel)?;
                return Ok((text, false));
            }
            let text = if let Some(prompt) = app_prompt {
                recognition.recognize_multilingual_whisper(&pcm, &prompt)
            } else {
                recognition.recognize(engine, &pcm)
            };
            text.map(|text| {
                if wake_check {
                    if strip_wake_word(&text).is_some_and(|command| !command.is_empty()) {
                        if let Some(agreed) = agreed_continuation {
                            return (format!("Лекс {agreed}"), false);
                        }
                    } else if let Some(russian) = russian_wake.or(parakeet_wake) {
                        // The full pass can omit the name already confirmed
                        // by another model and the wake detector.
                        return (russian, false);
                    } else if command_offset.is_some() {
                        let compact = acoustic_edges(&pcm);
                        if compact.len() <= 4 * 16000 && compact.len() != pcm.len() {
                            if let Some(worker) =
                                worker.as_ref().filter(|worker| worker.can_recognize())
                            {
                                if let Ok(retry) =
                                    worker.recognize_cancellable(compact.to_vec(), cancel.clone())
                                {
                                    if strip_wake_word(&retry)
                                        .is_some_and(|command| !command.is_empty())
                                    {
                                        return (retry, false);
                                    }
                                }
                            }
                        }
                    }
                }
                (text, false)
            })
            .map_err(|error| TaskError::Failed(error.to_string()))
        });
        self.active = Some(Active {
            task: Task::with_cancel(job, cancelled),
            metadata: Metadata {
                engine: engine.name(),
                source,
                tail,
                wake_check,
                wake_prefix,
                app_preview,
                mode,
            },
        });
        Ok(Some(warmed))
    }
}

// A single Russian pass avoids multilingual detection only when its complete
// transcript independently agrees with Vosk. Keep the multilingual fallback.
fn russian_preview(text: &str) -> bool {
    text.split_whitespace().nth(1).is_some()
        && text.chars().any(|c| matches!(c, 'а'..='я' | 'ё'))
        && text
            .chars()
            .all(|c| !c.is_alphabetic() || matches!(c, 'а'..='я' | 'ё'))
}

fn agrees_with_preview(text: &str, expected: &str) -> bool {
    crate::custom_commands::key(text) == expected
}

fn isolated_name(text: &str) -> bool {
    let name = text.trim().trim_end_matches(['.', '!', '?', ',']);
    name.eq_ignore_ascii_case("lex") || name.to_lowercase() == "лекс"
}

// Only hypotheses for comparison. Never send a reconstructed command to the router.
fn question_variant(preview: &str, is_custom: impl Fn(&str) -> bool) -> Option<String> {
    let (verb, tail) = preview.split_once(' ')?;
    let query = match verb {
        "объяснить" => format!("объясни {tail}"),
        "пока" => {
            let clock = format!("покажи {}", tail.strip_prefix("же ")?);
            return crate::actions::spoken_time_query(&clock, is_custom).then_some(clock);
        }
        _ if verb.starts_with("каж") => {
            let clipped = format!("кажи {tail}");
            let clock = format!("с{clipped}");
            if !crate::actions::asks_local_time(&clock) || is_custom(&clipped) {
                return None;
            }
            clock
        }
        _ => return None,
    };
    (!explanation_prefix(&query) && !is_custom(&query)).then_some(query)
}

// Whisper may clip the initial consonant of "скажи". Require the complete
// Parakeet clock question and all remaining words from both other decoders.
fn confirmed_clock<'a>(query: &str, parakeet: &'a str, russian: &str) -> Option<&'a str> {
    let restored = format!("с{}", russian.trim_start());
    (crate::actions::asks_local_time(&restored)
        && agrees_with_preview(&restored, query)
        && crate::actions::asks_local_time(parakeet)
        && agrees_with_preview(parakeet, query))
    .then_some(parakeet)
}

// Only veto a competing address. «Лец» and «лекция» also occur on genuine wakes.
fn competing_address(normalized: &str) -> Option<(&str, &str)> {
    let (name, question) = normalized.split_once(' ')?;
    let ending = name.strip_prefix("ле")?;
    (!ending.is_empty()
        && !ending.starts_with(['к', 'ц'])
        && name != "легс"
        && ending.chars().all(|c| matches!(c, 'а'..='я'))
        && (question.starts_with("расскажи ") || app_phrase(question).is_some()))
    .then_some((name, question))
}

fn confirms_other_address(whole: &str, plain: &str) -> bool {
    let Some((name, _)) = competing_address(whole) else {
        return false;
    };
    let other = crate::custom_commands::key(plain);
    competing_address(&other).is_some_and(|(second, command)| {
        command.starts_with("расскажи ")
            && (name == second || followup_spelling_edits(whole, &other) == Some(1))
    })
}

// The first Parakeet token is never evidence of the name. Whisper must verify
// the whole wake word and the complete question independently.
fn topic_candidate(whole: &str, preview: &str, is_custom: impl Fn(&str) -> bool) -> Option<String> {
    let normalized = crate::custom_commands::key(whole);
    let (first, query) = normalized.split_once(' ')?;
    let topic = query.strip_prefix("расскажи про ")?;
    if !first.starts_with("ле")
        || topic.contains(' ')
        || topic.chars().count() < 3
        || !topic.chars().all(|c| matches!(c, 'а'..='я'))
        || crate::perception::Request::parse(query).is_some()
        || is_custom(query)
    {
        return None;
    }
    let tail = preview.strip_prefix("расскажи ")?;
    let fused =
        tail != "про" && tail.starts_with('п') && tail.chars().all(|c| matches!(c, 'а'..='я'));
    if query != preview && tail.strip_prefix("по ") != Some(topic) && !fused {
        return None;
    }
    Some(query.to_owned())
}

// Only retry a clipped one- or two-letter topic. Preserve conflicting words and negations.
fn clipped_topic(part: &str, is_custom: impl Fn(&str) -> bool) -> bool {
    let normalized = crate::custom_commands::key(part);
    normalized
        .strip_prefix("расскажи про ")
        .is_some_and(|tail| {
            !matches!(tail, "не" | "ни")
                && (1..=2).contains(&tail.chars().count())
                && tail.chars().all(|c| matches!(c, 'а'..='я'))
                && !is_custom(&normalized)
        })
}

fn confirms_topic(joined: &str, query: &str) -> bool {
    crate::custom_commands::key(joined)
        .split_once(' ')
        .is_some_and(|(name, heard)| isolated_name(name) && heard == query)
}

fn explanation_prefix(text: &str) -> bool {
    [
        "объясни простыми словами ",
        "как работает ",
        "как устроен ",
        "почему ",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

fn question_retry(candidate: &str, preview: &str, is_custom: impl Fn(&str) -> bool) -> bool {
    let key = crate::custom_commands::key(candidate);
    let Some((prefix, last)) = key.rsplit_once(' ') else {
        return false;
    };
    let disputed = preview
        .strip_prefix(prefix)
        .and_then(|tail| tail.strip_prefix(' '));
    fn word(s: &str) -> bool {
        s.chars().count() >= 3
            && s.chars().all(|c| matches!(c, 'а'..='я'))
            && s != "без"
            && !s.starts_with("не")
            && !s.starts_with("ни")
    }
    // A disputed final vowel still requires Whisper to confirm the entire comparison.
    fn comparison(text: &str) -> Option<(&str, &str)> {
        let (left, right) = text.strip_prefix("чем отличается ")?.split_once(" от ")?;
        let stem = left.strip_suffix(['а', 'я', 'о', 'е', 'ы', 'и', 'у', 'ю'])?;
        let clipped = ["ого", "его", "ой", "ей", "ых", "их"]
            .iter()
            .any(|suffix| right.ends_with(suffix));
        (word(left) && word(right) && !clipped).then_some((stem, right))
    }
    if let Some(pair) = comparison(&key) {
        return preview != key
            && comparison(preview) == Some(pair)
            && !is_custom(&key)
            && crate::perception::Request::parse(preview).is_none()
            && crate::perception::Request::parse(candidate).is_none();
    }
    explanation_prefix(&key)
        && word(last)
        && (disputed.is_some_and(|other| other != last && word(other))
            || (preview == "объясни простыми словами" && prefix == preview))
        && !is_custom(&key)
        && crate::perception::Request::parse(preview).is_none()
        && agreed_question(candidate, &key)
}

// Stretch the verification copy by 6/5, interpolating between adjacent PCM16 samples.
fn slower_question(audio: &[i16]) -> Vec<i16> {
    (0..audio.len().saturating_sub(1) * 6)
        .step_by(5)
        .map(|i| {
            let left = i32::from(audio[i / 6]);
            let right = i32::from(audio[i / 6 + 1]);
            (left + ((right - left) * (i % 6) as i32).div_euclid(6)) as i16
        })
        .collect()
}

fn adjective_ending(word: &str) -> bool {
    ["ая", "яя", "ое", "ее", "ые", "ие", "ый", "ий", "ой"]
        .iter()
        .any(|ending| word.ends_with(ending))
}

fn compact_topic(topic: &str) -> bool {
    let word = |s: &str| s.chars().count() >= 3 && s.chars().all(|c| matches!(c, 'а'..='я'));
    match topic.split_once(' ') {
        Some((first, second)) => word(first) && adjective_ending(first) && word(second),
        None => word(topic),
    }
}

fn contrast_topic(topic: &str) -> bool {
    let Some((left, right)) = topic.strip_prefix("не ").and_then(|s| s.split_once(" а ")) else {
        return false;
    };
    [left, right].iter().all(|word| {
        !word.contains(' ')
            && compact_topic(word)
            && !adjective_ending(word)
            && !matches!(
                *word,
                "этот"
                    | "эта"
                    | "это"
                    | "эти"
                    | "без"
                    | "нет"
                    | "или"
                    | "для"
                    | "как"
                    | "что"
                    | "когда"
                    | "мои"
                    | "мой"
                    | "моя"
                    | "мое"
                    | "твои"
                    | "твой"
                    | "твоя"
                    | "твое"
            )
            && !matches!(
                *word,
                "включи"
                    | "выключи"
                    | "открой"
                    | "закрой"
                    | "запусти"
                    | "удали"
                    | "останови"
            )
    })
}

// Vosk and Parakeet must both hear "не". Whisper must confirm both nouns in order.
fn confirmed_contrast(
    candidate: &str,
    preview: &str,
    russian: &str,
    is_custom: impl Fn(&str) -> bool,
) -> bool {
    let key = crate::custom_commands::key(candidate);
    let Some((prefix, topic)) = key.split_once(" не ") else {
        return false;
    };
    let Some((head, rest)) = russian.split_once(" и ") else {
        return false;
    };
    (prefix.starts_with("зачем нуж") || prefix.starts_with("для чего нуж"))
        && prefix == head
        && topic == rest
        && preview.strip_suffix(['а', 'я']) == Some(key.as_str())
        && !is_custom(russian)
        && crate::perception::Request::parse(preview).is_none()
        && crate::perception::Request::parse(russian).is_none()
        && same_structure_topic(candidate, &key, is_custom)
}

// Permit inflection differences only within the same question and identical subject.
fn same_structure_topic(text: &str, expected: &str, is_custom: impl Fn(&str) -> bool) -> bool {
    fn subject(question: &str) -> Option<(&str, &str)> {
        let (stem, rest) = ["как устроен", "зачем нуж", "для чего нуж"]
            .iter()
            .find_map(|stem| question.strip_prefix(stem).map(|rest| (*stem, rest)))?;
        let (ending, topic) = rest.split_once(' ')?;
        let valid = match stem {
            "как устроен" => matches!(ending, "" | "а" | "о" | "ы"),
            _ => matches!(ending, "ен" | "на" | "но" | "ны"),
        };
        (valid && (compact_topic(topic) || (stem != "как устроен" && contrast_topic(topic))))
            .then_some((stem, topic))
    }
    let Some(topic) = subject(expected) else {
        return false;
    };
    let key = crate::custom_commands::key(text);
    subject(&key) == Some(topic)
        && !is_custom(&key)
        && crate::perception::Request::parse(expected).is_none()
        && if topic.1.starts_with("не ") {
            crate::perception::Request::parse(text).is_none()
        } else {
            agreed_question(text, &key)
        }
}

fn agreed_question(text: &str, expected: &str) -> bool {
    if crate::actions::asks_local_time(expected) {
        return crate::actions::asks_local_time(text) && agrees_with_preview(text, expected);
    }
    let purpose = [
        "зачем нужен ",
        "зачем нужна ",
        "зачем нужны ",
        "зачем нужно ",
        "для чего нужен ",
        "для чего нужна ",
        "для чего нужны ",
        "для чего нужно ",
        "откуда берется ",
        "откуда берутся ",
    ]
    .iter()
    .find_map(|prefix| expected.strip_prefix(prefix))
    .is_some_and(|topic| {
        // A clipped adjective or demonstrative still needs full verification.
        let last = topic.rsplit(' ').next().unwrap_or_default();
        compact_topic(topic)
            && !adjective_ending(last)
            && !matches!(
                last,
                "этот" | "эта" | "это" | "эти" | "когда" | "что" | "как"
            )
    });
    if purpose || expected.starts_with("как устроен") || expected.starts_with("как работают ")
    {
        let last = expected.rsplit(' ').next().unwrap_or_default();
        if last.chars().count() < 3 || matches!(last, "без" | "нет" | "для" | "или") {
            return false;
        }
    }
    // "Опиши экран …" and other action prefixes must keep the normal verification path.
    let question = [
        "расскажи про ",
        "расскажи о ",
        "расскажи об ",
        "что такое ",
        "что означает ",
        "сколько времени ",
        "как работают ",
        "как устроена ",
        "как устроено ",
        "как устроены ",
        "объясни что такое ",
        "объясни как ",
        "объясни почему ",
    ]
    .iter()
    .any(|prefix| expected.starts_with(prefix));
    (purpose || question || explanation_prefix(expected))
        && expected.chars().all(|c| matches!(c, 'а'..='я' | ' '))
        && crate::perception::Request::parse(text).is_none()
        && agrees_with_preview(text, expected)
}

// This spelling is only a confirmation of a term heard by both Vosk and Parakeet.
// Never substitute a topic from a similar-sounding question.
fn question_alternative(
    variant: Option<&str>,
    is_custom: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    let heard = "объясни что такое каш";
    (variant == Some("объясни что такое кэш") && !is_custom(heard)).then_some(heard)
}

fn confirms_question(joined: &str, query: &str, alternative: Option<&str>) -> bool {
    strip_wake_word(joined).is_some_and(|command| {
        let heard = crate::custom_commands::key(command);
        heard == query || alternative == Some(heard.as_str())
    })
}

fn corroborated_followup<'a>(
    command: &'a str,
    vosk_key: &str,
    parakeet: Option<&'a str>,
) -> &'a str {
    let key = crate::custom_commands::key(command);
    if key.is_empty() {
        return "";
    }
    if key == vosk_key
        || same_section(command, vosk_key)
        || parakeet
            .is_some_and(|other| agrees_with_preview(other, &key) || same_section(command, other))
    {
        return command;
    }
    // A shifted boundary can turn one word into part of its neighbour.
    // Return the separated transcription only when Vosk and Parakeet agree
    // exactly and the joined pass retains essentially the same letters.
    if let Some(candidate) = parakeet.filter(|candidate| {
        let candidate_key = crate::custom_commands::key(candidate);
        numeric_followup_agreement(&key, vosk_key, &candidate_key)
    }) {
        return candidate;
    }
    parakeet
        .filter(|candidate| agrees_with_preview(candidate, vosk_key))
        .filter(|candidate| {
            matches!(followup_spelling_edits(&key, candidate), Some(1 | 2))
                || followup_boundary_shift(&key, vosk_key)
        })
        .unwrap_or_default()
}

// Preserve both independently decoded operands. Mixed word/digit notation is
// equivalent; an explicitly different number in the joined pass is a conflict.
fn numeric_followup_agreement(joined: &str, vosk: &str, parakeet: &str) -> bool {
    use crate::system_intents::number;
    let joined: Vec<_> = joined.split_ascii_whitespace().collect();
    let vosk: Vec<_> = vosk.split_ascii_whitespace().collect();
    let parakeet: Vec<_> = parakeet.split_ascii_whitespace().collect();
    if joined.len() != vosk.len() || vosk.len() != parakeet.len() || vosk.len() < 6 {
        return false;
    }
    let mut operands = 0;
    let mut spoken_digit_difference = false;
    let mut repairs = 0;
    let mut intact_operand = false;
    for ((heard, expected), separate) in joined.into_iter().zip(vosk).zip(parakeet) {
        let expected_number = number(expected);
        if expected != separate {
            if expected_number.is_none() || expected_number != number(separate) {
                return false;
            }
            spoken_digit_difference = true;
        }
        if let Some(value) = expected_number {
            operands += 1;
            if number(heard).is_some_and(|heard_value| heard_value != value) {
                return false;
            }
        }
        intact_operand |= expected_number.is_some() && number(heard) == expected_number;
        spoken_digit_difference |=
            heard != expected && expected_number.is_some() && number(heard) == expected_number;
        if heard == expected || expected_number.is_some() && number(heard) == expected_number {
            continue;
        }
        repairs += 1;
        if repairs > 2
            || ![heard, expected].iter().all(|word| {
                word.chars().count() >= 4 && word.chars().all(|c| ('а'..='я').contains(&c))
            })
            || !within_two_letters(heard, expected)
        {
            return false;
        }
    }
    // This recovery also requires an intact numeric anchor in the joined pass.
    spoken_digit_difference && operands >= 2 && intact_operand
}

fn within_two_letters(a: &str, b: &str) -> bool {
    fn within(mut a: &[char], mut b: &[char], budget: usize) -> bool {
        while !a.is_empty() && !b.is_empty() && a[0] == b[0] {
            a = &a[1..];
            b = &b[1..];
        }
        if a.is_empty() || b.is_empty() {
            return a.len() + b.len() <= budget;
        }
        budget > 0
            && a.len().abs_diff(b.len()) <= budget
            && (within(&a[1..], &b[1..], budget - 1)
                || within(&a[1..], b, budget - 1)
                || within(a, &b[1..], budget - 1))
    }
    within(
        &a.chars().collect::<Vec<_>>(),
        &b.chars().collect::<Vec<_>>(),
        2,
    )
}

fn followup_boundary_shift(joined: &str, separate: &str) -> bool {
    let left: Vec<_> = joined.split_ascii_whitespace().collect();
    let right: Vec<_> = separate.split_ascii_whitespace().collect();
    if left.len() != right.len() || left.len() < 3 {
        return false;
    }
    let mut differences = left
        .iter()
        .zip(&right)
        .enumerate()
        .filter(|(_, (a, b))| a != b);
    let (Some((a, (x, y))), Some((b, (u, v)))) = (differences.next(), differences.next()) else {
        return false;
    };
    if b != a + 1
        || differences.next().is_some()
        || x.chars().count() == y.chars().count()
        || ![x, y, u, v]
            .iter()
            .all(|word| word.chars().count() >= 4 && word.chars().all(|c| ('а'..='я').contains(&c)))
    {
        return false;
    }
    let a = x.chars().chain(u.chars());
    let b = y.chars().chain(v.chars());
    a.clone().count() == b.clone().count() && a.zip(b).filter(|(a, b)| a != b).take(3).count() <= 2
}

// Require equal word boundaries and exactly one differing Cyrillic word.
// Numbers, short words (including negation) and app names written in Latin
// keep the exact-agreement path.
fn followup_spelling_edits(joined: &str, separate: &str) -> Option<usize> {
    let joined = crate::custom_commands::key(joined);
    let separate = crate::custom_commands::key(separate);
    let left = joined.split_ascii_whitespace();
    let right = separate.split_ascii_whitespace();
    let words = left.clone().count();
    if words < 3 || words != right.clone().count() {
        return None;
    }
    let mut differences = left.zip(right).filter(|(a, b)| a != b);
    let (a, b) = differences.next()?;
    let letters = a.chars().count();
    if differences.next().is_some()
        || letters < 4
        || letters != b.chars().count()
        || !a.chars().chain(b.chars()).all(|c| ('а'..='я').contains(&c))
    {
        return None;
    }
    Some(a.chars().zip(b.chars()).filter(|(a, b)| a != b).count())
}

// Keep quiet endings already in the buffer. A little zero padding gives the
// decoders context for the final syllable without waiting for another frame.
fn question_audio(pcm: &[i16]) -> std::borrow::Cow<'_, [i16]> {
    let audio = trim_silence(pcm, 20);
    let padded = audio.len() + 10 * FRAME;
    if padded > 4 * 16000 {
        return acoustic_edges(pcm).into();
    }
    let mut samples = Vec::with_capacity(padded);
    samples.extend_from_slice(audio);
    samples.resize(padded, 0);
    samples.into()
}

fn acoustic_edges(pcm: &[i16]) -> &[i16] {
    trim_silence(pcm, 5)
}

fn trim_silence(pcm: &[i16], tail_frames: usize) -> &[i16] {
    let mut voice = pcm
        .chunks_exact(FRAME)
        .enumerate()
        .filter_map(|(index, frame)| {
            let frame = <&[i16; FRAME]>::try_from(frame).expect("exact audio frame");
            frame_has_voice(frame).then_some(index * FRAME)
        });
    let Some(first) = voice.next() else {
        return pcm;
    };
    let last = voice.next_back().unwrap_or(first);
    let start = first.saturating_sub(5 * FRAME);
    let end = (last + (1 + tail_frames) * FRAME).min(pcm.len());
    &pcm[start..end]
}

fn corroborated_button(
    first: &str,
    second: &str,
    allowed: &[Option<&'static str>],
) -> Option<&'static str> {
    use crate::perception::button_voice_query;
    let query = button_voice_query(first)?;
    (button_voice_query(second) == Some(query) && allowed.contains(&Some(query))).then_some(query)
}

fn button_preview_confirms(preview: &str, query: &str) -> bool {
    use crate::perception::{button_voice_query, Request};
    if let Some(intent) = button_voice_query(preview) {
        return intent == query;
    }
    let Some(Request::FindButton(name)) = Request::parse(preview) else {
        return false;
    };
    let compact = |text: &str| {
        text.chars()
            .filter(|c| ('а'..='я').contains(c) && *c != 'ь')
            .collect::<String>()
    };
    let raw = crate::custom_commands::key(&name);
    if raw.chars().any(|c| !(('а'..='я').contains(&c) || c == ' ')) {
        return false;
    }
    let actual = compact(&raw);
    let expected = compact(query.rsplit_once(' ').map_or(query, |(_, name)| name));
    // Accept a narrow spelling/splitting defect in the second decoder only
    // after it already supplies the complete explicit screen-question prefix.
    expected.chars().take(3).eq(actual.chars().take(3)) && within_two_letters(&actual, &expected)
}

fn same_section(first: &str, second: &str) -> bool {
    use crate::workspace_navigation::Section;
    Section::parse_wake(first).is_some_and(|section| Section::parse_wake(second) == Some(section))
}

fn agreed_local_followup(text: &str, expected: &str) -> bool {
    use crate::file_intents::{parse_open, Action, Kind};
    use crate::scenario_service::ContextCommand;

    if ContextCommand::parse(text).is_some() {
        agrees_with_preview(text, expected) || same_context_command(text, expected)
    } else {
        agrees_with_preview(text, expected)
            && matches!(parse_open(text), Some(Ok(Action::Open(Kind::Folder, _))))
    }
}

fn same_context_command(command: &str, expected: &str) -> bool {
    use crate::scenario_service::ContextCommand;

    let Some(intent) = ContextCommand::parse(command) else {
        return false;
    };
    if ContextCommand::parse(expected) == Some(intent) {
        return true;
    }
    let command = crate::custom_commands::key(command);
    let Some((verb, arguments)) = command.split_once(' ') else {
        return false;
    };
    let Some((preview_verb, preview_arguments)) = expected.split_once(' ') else {
        return false;
    };
    // The second decoder must supply a complete local control, and the
    // acoustic preview must agree except for one letter in its verb.
    let letters = verb.chars().count();
    arguments == preview_arguments
        && letters >= 5
        && letters == preview_verb.chars().count()
        && verb
            .chars()
            .chain(preview_verb.chars())
            .all(|ch| ('а'..='я').contains(&ch))
        && verb
            .chars()
            .zip(preview_verb.chars())
            .filter(|(a, b)| a != b)
            .count()
            == 1
}

fn file_name_agrees(text: &str, expected: &str) -> bool {
    crate::file_intents::current_file_name(text)
        .is_some_and(|name| crate::custom_commands::key(&name) == expected)
}

// Compare the final word of the subject and preserve a trailing format request.
fn naming_question(preview: &str, heard: &str) -> bool {
    fn split(text: &str) -> Option<(&str, &str, &str)> {
        let rest = text.strip_prefix("как называется ")?;
        let (subject, format) = rest.split_once(" только ").unwrap_or((rest, ""));
        let (prefix, word) = subject.rsplit_once(' ').unwrap_or(("", subject));
        (word.chars().count() >= 4
            && word.chars().all(|c| ('а'..='я').contains(&c))
            && crate::spoken_numbers::parse(word, true).is_none()
            && !matches!(word, "нельзя" | "никогда" | "ничего" | "нигде"))
        .then_some((prefix, word, format))
    }
    let (Some((a, x, end)), Some((b, y, tail))) = (split(preview), split(heard)) else {
        return false;
    };
    a == b && end == tail && x.chars().next() == y.chars().next()
}

// Only repair a question. The preview and unprompted pass must identify the same app.
fn confirmed_app_question(
    preview: &str,
    heard: &str,
    is_custom: impl Fn(&str) -> bool,
    verify: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    use crate::installed_apps::canonical_name;
    let (verb, word) = heard.strip_prefix("что значит ")?.split_once(' ')?;
    if !matches!(verb, "открыть" | "запустить" | "закрыть")
        || !word.chars().all(|c| matches!(c, 'а'..='я'))
        || canonical_name(word).is_some()
    {
        return None;
    }
    let preview: Vec<_> = preview.split_whitespace().collect();
    let name = match preview.as_slice() {
        ["что" | "то" | "так", "значит", name] => *name,
        ["что" | "то" | "так", "значит", action, name]
            if *action == verb
                || *action == "так"
                || (*action == "запусти" && verb == "запустить") =>
        {
            *name
        }
        _ => return None,
    };
    let app = canonical_name(name)?;
    if name.chars().count() < 5 || word.starts_with(name) || !within_two_letters(name, word) {
        return None;
    }
    let reserved = |noun: &str| is_custom(noun) || is_custom(&format!("{verb} {noun}"));
    if reserved(word) || reserved(name) {
        return None;
    }
    let plain = crate::custom_commands::key(&verify(heard)?);
    let mut words = plain.split_whitespace();
    if !matches!(words.next()?, "что" | "то") || words.next()? != "значит" || words.next()? != verb
    {
        return None;
    }
    let target = words.next()?;
    (words.next().is_none() && canonical_name(target) == Some(app) && !reserved(target))
        .then(|| format!("Что значит {verb} {target}?"))
}

fn check_manual_text(
    text: String,
    preview: &str,
    is_custom: impl Fn(&str) -> bool,
    verify: impl FnOnce(&str) -> Option<String>,
) -> Result<String, TaskError> {
    let heard = crate::custom_commands::key(&text);
    if heard == preview {
        return Ok(text);
    }
    // A short English name may be a different program ("Team" vs "Steam").
    if let Some(("close", target)) = crate::actions::direct_app_command(&heard) {
        if target.is_ascii()
            && target.chars().any(|c| c.is_ascii_alphabetic())
            && crate::installed_apps::canonical_name(target).is_none()
            && !matches!(
                crate::system_intents::parse(&heard),
                Some(Ok(crate::system_intents::Action::Window(_, _)))
            )
            && !verify(&heard).is_some_and(|plain| agrees_with_preview(&plain, &heard))
        {
            return Err(TaskError::Rejected(Rejection::UncorroboratedCommand));
        }
    } else if naming_question(preview, &heard)
        && !is_custom(preview)
        && !is_custom(&heard)
        && crate::perception::Request::parse(preview).is_none()
        && crate::perception::Request::parse(&heard).is_none()
    {
        if let Some(plain) = verify(&heard).filter(|plain| agrees_with_preview(plain, preview)) {
            return Ok(plain);
        }
    } else if heard.starts_with("что значит ") && !is_custom(preview) && !is_custom(&heard)
    {
        if let Some(question) = confirmed_app_question(preview, &heard, &is_custom, verify) {
            if !is_custom(&crate::custom_commands::key(&question)) {
                return Ok(question);
            }
        }
    }
    Ok(text)
}

// Only compare actions to veto a different addressee. Never infer an app to launch.
fn app_phrase(normalized: &str) -> Option<(&str, &'static str)> {
    let (verb, name) = normalized.split_once(' ')?;
    if !matches!(verb, "открой" | "закрой" | "запусти") {
        return None;
    }
    Some((verb, crate::installed_apps::canonical_name(name)?))
}

fn confirms_app_address(plain: &str, app: (&str, &str)) -> bool {
    crate::custom_commands::key(plain)
        .split_once(' ')
        .is_some_and(|(name, command)| isolated_name(name) && app_phrase(command) == Some(app))
}

fn app_question_preview(preview: &str) -> bool {
    preview.split_whitespace().any(|word| word == "значит")
        && !preview
            .split_whitespace()
            .any(|word| matches!(word, "не" | "нет" | "ни" | "нельзя" | "и" | "или" | "стоп"))
}

fn same_app_question(joined: &str, cropped: &str, is_custom: impl Fn(&str) -> bool) -> bool {
    let full = crate::custom_commands::key(joined);
    let Some((name, query)) = full.split_once(' ') else {
        return false;
    };
    let part = crate::custom_commands::key(cropped);
    let subject = |phrase: &str| {
        crate::installed_apps::canonical_name(phrase.strip_prefix("что значит открыть ")?)
    };
    isolated_name(name)
        && subject(query).is_some_and(|app| subject(&part) == Some(app))
        && !is_custom(query)
        && !is_custom(&part)
}

fn joined_command_agrees(joined: &str, continuation: &str) -> bool {
    let Some(command) = strip_wake_word(joined) else {
        return false;
    };
    let command = crate::custom_commands::key(command);
    let continuation = strip_wake_word(continuation).unwrap_or(continuation);
    !command.is_empty() && agrees_with_preview(continuation, &command)
}

fn verified_wake_agreement(text: &str, expected: &str) -> bool {
    strip_wake_word(text).is_some_and(|command| {
        agrees_with_preview(command, expected)
            || same_section(command, expected)
            || same_context_command(command, expected)
    })
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("recognition cancelled".into())
    } else {
        Ok(())
    }
}

// A shortened acoustic context is used only after two independent decoders
// agree on the same read-only request. Every other transcript takes the full path.
const QUICK_WAKE_QUERIES: &[&str] = &[
    "покажи заметки",
    "покажи задачи",
    "покажи напоминания",
    "список окон",
    "покажи окна",
    "что у меня открыто",
    "какая громкость",
    "текущая громкость",
    "покажи громкость",
];

pub(crate) fn quick_wake_query(text: &str) -> Option<&'static str> {
    let key = crate::custom_commands::key(text);
    QUICK_WAKE_QUERIES
        .iter()
        .copied()
        .find(|query| *query == key)
}

fn cropped_wake_query(text: &str, overridden: &[&str]) -> Option<&'static str> {
    quick_wake_query(strip_wake_word(text).unwrap_or(text))
        .filter(|query| !overridden.contains(query))
}

pub(crate) fn frame_has_voice(frame: &[i16; FRAME]) -> bool {
    frame.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / FRAME as f64
        >= (0.006_f64 * 32768.).powi(2)
}

fn foreign_or_empty(text: &str) -> bool {
    text.chars().all(|c| {
        !c.is_alphabetic()
            || c.is_ascii_alphabetic()
            || matches!(c, '\u{00c0}'..='\u{024f}' | '\u{1e00}'..='\u{1eff}')
    })
}

fn medium_wake_candidate(text: &str) -> bool {
    text.is_empty()
        || quick_wake_query(text).is_some()
        || text
            .strip_prefix("заметка ")
            .is_some_and(|body| !body.is_empty())
        || text
            .strip_prefix("запомни ")
            .is_some_and(|body| !body.is_empty())
}

pub(crate) fn strip_wake_word(text: &str) -> Option<&str> {
    let text = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    let end = text
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(text.len());
    matches!(text[..end].to_lowercase().as_str(), "лекс" | "lex" | "легс")
        .then(|| text[end..].trim_start_matches(|c: char| !c.is_alphanumeric()))
}

// Vosk already matched the wake word. Accept this Whisper transcription of it
// only when the caller can route the rest to a complete built-in Steam command.
pub(crate) fn steam_wake_candidate(text: &str) -> Option<&str> {
    let text = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    let boundary = text.find(|c: char| !c.is_alphanumeric())?;
    (text[..boundary].to_lowercase() == "лег")
        .then(|| text[boundary..].trim_start_matches(|c: char| !c.is_alphanumeric()))
}

pub(crate) fn normalize_voice_text(text: &str, mode: VoiceMode) -> String {
    let text = text.trim();
    if mode != VoiceMode::Command {
        return text.to_owned();
    }
    let Some((first, rest)) = text.split_once(char::is_whitespace) else {
        return text.to_owned();
    };
    let first = first.trim_end_matches([',', ':']);
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':'));
    format!("{first} {rest}")
}

#[cfg(test)]
mod button_wake_tests {
    use super::*;

    #[test]
    fn requires_exact_button_intent_from_two_transcripts() {
        let allowed = crate::perception::BUTTON_VOICE_QUERIES.map(Some);
        let filter = allowed[1].unwrap();
        assert!(button_preview_confirms("где кнопка фил то", filter));
        assert_eq!(
            crate::perception::button_voice_query("Где кнопка Филтер?"),
            Some(filter),
        );
        assert!(!button_preview_confirms("где кнопка поиска", filter));
        assert!(!button_preview_confirms("где кнопка не фильтр", filter));
        assert!(!button_preview_confirms("открой фильтр", filter));
        assert!(!button_preview_confirms("где кнопка фильтр 2", filter));
        assert_eq!(
            corroborated_button(
                "Где кнопка поиска?",
                "Покажи, где кнопка поиск в этом окне",
                &allowed
            ),
            allowed[0],
        );
        for phrase in [
            "Не ищи кнопку поиска",
            "Где кнопка фильтра?",
            "Где кнопка поиска в браузере?",
            "Где кнопка",
        ] {
            assert_eq!(
                corroborated_button("Где кнопка поиска?", phrase, &allowed),
                None
            );
        }
        assert_eq!(
            corroborated_button(
                "Где кнопка поиска?",
                "Где значок поиска?",
                &[None, allowed[1]]
            ),
            None
        );
    }
}

#[cfg(test)]
mod short_wake_tests {
    #[test]
    fn two_unprompted_transcripts_must_agree_on_a_competing_address() {
        use super::confirms_other_address;
        let whole = "лев расскажи про океан";
        assert!(confirms_other_address(whole, "Лев, расскажи про кем."));
        assert!(confirms_other_address(
            "лес расскажи про океан",
            "Лес, расскажи про океан."
        ));
        assert!(confirms_other_address(
            "левка расскажи про океан",
            "Левха, расскажи про океан."
        ));
        assert!(!confirms_other_address(
            "левка расскажи про океан",
            "Левха, расскажи про море."
        ));
        for name in ["Лекс", "Lex", "Легс", "Лец", "Лекция", "Лиц"] {
            let line = format!("{name}, расскажи про океан.");
            assert!(!confirms_other_address(
                &crate::custom_commands::key(&line),
                &line
            ));
            assert!(!confirms_other_address(whole, &line));
        }
        for other in [
            "",
            "лев",
            "лес расскажи про океан",
            "лев открой окно",
            "не расскажи про океан",
        ] {
            assert!(!confirms_other_address(whole, other));
        }
    }

    #[test]
    fn topic_requires_an_independent_name_and_exact_question() {
        use super::{clipped_topic, confirms_topic, topic_candidate};
        let whole = "Лец, расскажи про океан.";
        let query = "расскажи про океан";
        for preview in [query, "расскажи паке", "расскажи по океан"] {
            assert_eq!(
                topic_candidate(whole, preview, |_| false).as_deref(),
                Some(query)
            );
        }
        assert!(topic_candidate(whole, "расскажи паке", |q| q == query).is_none());
        for preview in [
            "расскажи про оку",
            "расскажи про океаны",
            "расскажи про океан и море",
            "не расскажи про океан",
            "расскажи не про океан",
            "расскажи про",
            "открой браузер",
        ] {
            assert!(topic_candidate(whole, preview, |_| false).is_none());
        }
        for other in [
            "Не расскажи про океан",
            "Лец не расскажи про океан",
            "Лец расскажи про океан и море",
            "Лец расскажи про Steam",
            "Лец открой заметки",
            "Лец расскажи про ок",
        ] {
            assert!(topic_candidate(other, query, |_| false).is_none());
        }
        for part in ["Расскажи про кя.", "Расскажи про те.", "расскажи про ок"]
        {
            assert!(clipped_topic(part, |_| false));
        }
        assert!(!clipped_topic("расскажи про ок", |s| s == "расскажи про ок"));
        for part in [
            "расскажи про не",
            "расскажи про Оку",
            "Расскажи про море",
            "не расскажи про океан",
            "расскажи про океан и море",
            "расскажи про ок и море",
            "открой окно",
            "Service Kane",
        ] {
            assert!(!clipped_topic(part, |_| false));
        }
        assert!(confirms_topic("Лекс, расскажи про океан.", query));
        assert!(confirms_topic("Lex, расскажи про океан.", query));
        for transcript in [
            whole,
            "Лекция расскажи про океан",
            "Легс, расскажи про океан",
            "Лекс, расскажи про оке",
            "Лекс расскажи про океаны",
            "Лекс расскажи про Оку",
            "Лекс не расскажи про океан",
            "Лекс расскажи про океан и море",
            "Расскажи про океан",
        ] {
            assert!(!confirms_topic(transcript, query));
        }
    }

    #[test]
    fn question_retry_only_verifies_one_disputed_word() {
        use super::{question_retry, slower_question};
        let retry = |candidate, preview| question_retry(candidate, preview, |_| false);
        assert!(retry("Как устроен поезд?", "как устроен повесть"));
        let sea = "Чем отличается море от океана?";
        let preview = "чем отличается моря от океана";
        assert!(retry(sea, preview));
        assert!(!question_retry(sea, preview, |_| true));
        assert!(!retry(sea, "чем отличается озеро от океана"));
        assert!(!retry(
            "Чем отличается море от черного?",
            "чем отличается моря от черного"
        ));
        assert!(!super::agreed_question(
            sea,
            "чем отличается море от океана"
        ));
        for other in [
            "чем отличается море от океана",
            "чем отличается моря от реки",
            "чем отличается не море от океана",
            "чем отличается моря от океана и озера",
            "чем отличается моря от",
        ] {
            assert!(!retry(sea, other), "{other}");
        }
        assert!(retry(
            "Объясни простыми словами эхо.",
            "объясни простыми словами"
        ));
        for (candidate, preview) in [
            ("Как устроен поезд?", "как устроен поезд"),
            ("Как устроен поезд?", "как устроен ночной поезд"),
            ("Как устроен поезд?", "как работает поезд"),
            ("Как работает интернет?", "почему не работает интернет"),
            ("Почему снег белый?", "почему снег не белый"),
            ("Почему снег белый?", "почему снег нет"),
            ("Почему это нельзя?", "почему это можно"),
            ("Почему это можно?", "почему это нельзя"),
            ("Почему ответ верный?", "почему ответ неверный"),
            ("Почему ответ неверный?", "почему ответ верный"),
            ("Как работает экран?", "как работает 123"),
            ("Открой Стим.", "открой с ним"),
        ] {
            assert!(!retry(candidate, preview), "{preview}");
        }
        assert!(!question_retry(
            "Как устроен поезд?",
            "как устроен повесть",
            |s| s == "как устроен поезд"
        ));
        assert!(slower_question(&[]).is_empty());
        assert_eq!(slower_question(&[0, 6, 0, -6, 0, 6]), [0, 5, 2, -3, -4, 1]);
        assert_eq!(slower_question(&[i16::MIN, i16::MAX])[1], 21844);
    }

    #[test]
    fn disputed_ending_requires_both_words_of_the_same_topic() {
        use super::same_structure_topic;
        let text = "Как устроены атомные станции?";
        let preview = "как устроена атомные станции";
        assert!(same_structure_topic(text, preview, |_| false));
        assert!(!same_structure_topic(text, preview, |s| s == "как устроены атомные станции"));
        assert!(same_structure_topic(
            "Как устроена Солнечная система?",
            "как устроен солнечная система",
            |_| false
        ));
        for other in [
            "как устроена атомная станция",
            "как устроена не атомные станции",
            "как устроена атомные электростанции",
            "как устроена станции атомные",
            "как устроена станции",
            "как работают атомные станции",
            "открой атомные станции",
        ] {
            assert!(!same_structure_topic(text, other, |_| false), "{other}");
        }
        for part in [
            "не атом",
            "в сети",
            "лёд и",
            "окно на экране",
            "память ПК",
            "память DDR",
            "без сети",
            "нет связи",
            "для детей",
            "или атом",
            "едва земли",
            "система 32",
        ] {
            assert!(
                !same_structure_topic(
                    &format!("как устроены {part}"),
                    &format!("как устроена {part}"),
                    |_| false
                ),
                "{part}"
            );
        }
    }

    #[test]
    fn contrasts_keep_both_subjects_and_explicit_negation() {
        use super::{agreed_question, same_structure_topic};
        let sample = "Для чего нужен не телефон, а компьютер?";
        let preview = "для чего нужен не телефон а компьютера";
        let russian = "для чего нужен и телефон а компьютер";
        assert!(super::confirmed_contrast(sample, preview, russian, |_| {
            false
        }));
        assert!(!super::confirmed_contrast(
            sample,
            preview,
            russian,
            |key| key == russian
        ));
        assert!(!super::confirmed_contrast(
            sample,
            preview,
            russian,
            |key| key.ends_with("не телефон а компьютер")
        ));
        assert!(!super::confirmed_contrast(
            sample,
            "для чего нужен и телефон а компьютера",
            russian,
            |_| false
        ));
        assert!(!super::confirmed_contrast(
            sample,
            preview,
            "для чего нужен и телефон а планшет",
            |_| false
        ));
        let text = "Для чего нужен не компас, а магнит?";
        let key = "для чего нужен не компас а магнит";
        assert!(!agreed_question(text, key));
        assert!(same_structure_topic(text, key, |_| false));
        assert!(same_structure_topic(
            text,
            "для чего нужны не компас а магнит",
            |_| false
        ));
        assert!(!same_structure_topic(text, key, |_| true));
        for other in [
            "для чего нужен компас и магнит",
            "для чего нужен не компас а диск",
            "для чего нужен не компас а",
            "для чего нужен не компас а этот",
            "для чего нужен не компас а новый",
            "для чего нужен не компас а магнит и свет",
            "для чего нужен не компас а не магнит",
            "закрой не компас а магнит",
        ] {
            assert!(!same_structure_topic(text, other, |_| false));
            assert!(!agreed_question(text, other));
        }
        for clipped in [
            "зачем нужен не диск",
            "зачем нужен не диск а этот",
            "зачем нужен не диск а новый",
            "зачем нужен не диск а открой стим",
            "зачем нужны не батарейки а мои",
            "зачем нужен не диск а включи",
        ] {
            assert!(!same_structure_topic(clipped, clipped, |_| false));
            assert!(!agreed_question(clipped, clipped));
        }
    }

    #[test]
    fn structure_questions_preserve_the_entire_subject() {
        use super::{agreed_question, same_structure_topic};
        let agrees = |text, preview| same_structure_topic(text, preview, |_| false);
        for text in [
            "Как устроена память?",
            "Как устроено радио?",
            "Как устроены лёгкие?",
            "Как работают наушники?",
        ] {
            assert!(agreed_question(text, &crate::custom_commands::key(text)));
        }
        for partial in [
            "как устроена а",
            "как устроены пк",
            "как работают не",
            "как устроено без",
        ] {
            assert!(!agreed_question(partial, partial));
        }
        assert!(!agrees("Как устроен без?", "как устроена без"));
        assert!(agrees("Как устроен атом?", "как устроена атом"));
        assert!(agrees("Для чего нужно зеркало?", "для чего нужны зеркало"));
        assert!(agrees("Зачем нужны спутники?", "зачем нужна спутники"));
        assert!(!agrees("Зачем нужна память?", "для чего нужен память"));
        assert!(!agrees("Зачем нужен процессор?", "зачем нужен процесса"));
        assert!(!agrees("Зачем нужен диск?", "зачем нужен не диск"));
        assert!(!agrees("Зачем нужна эта?", "зачем нужен эта"));
        assert!(!same_structure_topic(
            "Зачем нужна память?",
            "зачем нужен память",
            |_| true
        ));
        assert!(agrees("Как устроены лёгкие?", "как устроена легкие"));
        assert!(!same_structure_topic(
            "Как устроен атом?",
            "как устроена атом",
            |s| s == "как устроен атом"
        ));
        for other in [
            "как устроена там",
            "как устроена атомная станция",
            "как устроена не атом",
            "как устроена атом сейчас",
            "как устроены атомы",
            "как устроится атом",
            "как работает атом",
            "как устроенной атом",
            "открой атом",
        ] {
            assert!(!agrees("Как устроен атом?", other), "{other}");
            assert!(!agrees(other, "как устроен атом"), "{other}");
        }
        assert!(!agrees("Как устроен ПК?", "как устроена пк"));
        assert!(!agrees("Как устроен GPT?", "как устроена gpt"));
        assert!(!agrees("Как устроен 123?", "как устроена 123"));
    }

    #[test]
    fn spoken_followup_requires_agreement_on_the_whole_question() {
        use super::agreed_question;
        for question in [
            "Почему снег белый?",
            "Как работает процессор?",
            "Как устроен двигатель?",
            "Объясни простыми словами фотосинтез.",
        ] {
            let expected = crate::custom_commands::key(question);
            assert!(agreed_question(question, &expected), "{question}");
            assert!(!agreed_question(question, &format!("{expected} сейчас")));
        }
        assert!(!agreed_question("Почему снег серый?", "почему снег белый"));
        assert!(super::question_variant("объяснить простыми словами снег", |_| false).is_none());
        for other in [
            "как открыть стим",
            "не объясни простыми словами",
            "почему 3",
            "опиши экран",
        ] {
            assert!(!agreed_question(other, other));
        }
    }

    #[test]
    fn warm_recognition_requires_whole_name_or_matching_explanation() {
        use super::{agreed_question, isolated_name};
        for word in ["Лекс.", "лекс", "LEX!"] {
            assert!(isolated_name(word));
        }
        for other in ["Алекс", "лексика", "Легс", "Лекс, удали", "не Лекс", ""]
        {
            assert!(!isolated_name(other));
        }
        for prompt in [
            "зачем нужна память",
            "для чего нужна звуковая карта",
            "зачем нужны облака",
            "для чего нужен интернет",
            "откуда берется свет",
            "откуда берутся облака",
        ] {
            assert!(agreed_question(prompt, prompt), "{prompt}");
        }
        assert!(!agreed_question(
            "Откуда берётся ветер?",
            "откуда берется свет"
        ));
        for partial in [
            "зачем нужна",
            "откуда берутся",
            "для чего нужен",
            "зачем нужен не",
            "зачем нужен не диск",
            "для чего нужна звуковая",
            "зачем нужен этот",
            "откуда берется свет когда",
        ] {
            assert!(!agreed_question(partial, partial));
        }
        let prompt = "расскажи про океан";
        assert!(agreed_question("Расскажи про океан.", prompt));
        assert!(agreed_question(
            "Объясни, что такое кэш.",
            "объясни что такое кэш"
        ));
        assert!(agreed_question("Расскажи об океане.", "расскажи об океане"));
        assert!(agreed_question("Который час?", "который час"));
        assert!(!agreed_question("Скажи «время».", "скажи время"));
        assert!(agreed_question(
            "Подскажи, сколько времени?",
            "подскажи сколько времени"
        ));
        assert!(!agreed_question("Который час?", "который час в токио"));
        assert!(!agreed_question("Который час в Токио?", "который час"));
        assert!(agreed_question(
            "Сколько времени прошло?",
            "сколько времени прошло"
        ));
        assert!(!agreed_question(
            "Сколько времени?",
            "сколько времени прошло"
        ));
        assert!(agreed_question(
            "Что означает слово стоп?",
            "что означает слово стоп"
        ));
        assert!(!agreed_question("Что такое кэш?", "что такое кеш"));
        let screen = "опиши экран подробнее";
        assert!(crate::perception::Request::parse(screen).is_some());
        assert!(!agreed_question("Опиши экран подробнее.", screen));
        assert!(!agreed_question("Расскажи про лес.", prompt));
        for other in [
            "открой папку фото",
            "не расскажи про океан",
            "опиши 3 файла",
            "объясни кэш",
        ] {
            assert!(!agreed_question(other, other));
        }
    }

    #[test]
    fn wake_question_needs_the_whole_name_and_the_same_request() {
        use super::{confirms_question, question_alternative};
        let query = "объясни что такое кэш";
        let alternative = question_alternative(Some(query), |_| false);
        assert!(confirms_question(
            "Лекс, объясни, что такое кэш.",
            query,
            None
        ));
        assert!(confirms_question(
            "Lex, объясни, что такое каш.",
            query,
            alternative
        ));
        let custom = question_alternative(Some(query), |q| q == "объясни что такое каш");
        assert!(!confirms_question(
            "Lex, объясни, что такое каш.",
            query,
            custom
        ));
        assert!(question_alternative(Some("объясни что такое лес"), |_| false).is_none());
        assert!(!confirms_question(
            "Лекс, объясни что такое вес",
            "объясни что такое лес",
            None
        ));
        for text in [
            "Объясни что такое кэш",
            "Лекция, объясни что такое кэш",
            "Лекс, не объясни что такое кэш",
            "Лекс, объясни что такое лес",
            "Лекс, объясни что такое кэш и открой окно",
            "Лекс.",
        ] {
            assert!(!confirms_question(text, query, alternative), "{text}");
        }
    }

    #[test]
    fn clipped_questions_require_matching_words_and_no_override() {
        use super::{agreed_question, confirmed_clock, question_variant};
        let clock = question_variant("каждая время", |_| false).unwrap();
        assert_eq!(
            confirmed_clock(&clock, "Скажи время.", "кажи время"),
            Some("Скажи время.")
        );
        assert!(confirmed_clock(&clock, "Скажи время в Токио.", "кажи время").is_none());
        assert!(confirmed_clock(&clock, "Скажи время.", "не кажи время").is_none());
        assert!(confirmed_clock(&clock, "Скажи «время».", "кажи время").is_none());
        assert!(confirmed_clock(&clock, "Скажи время.", "Кажи «время».").is_none());
        assert!(confirmed_clock(&clock, "Скажи время.", "Кажи время 🇯🇵?").is_none());
        assert_eq!(
            confirmed_clock(&clock, "Скажи время.", "Кажи время."),
            Some("Скажи время.")
        );
        for phrase in [
            "каждая время в токио",
            "каждый открой окно",
            "не время",
            "открой папку",
        ] {
            assert!(question_variant(phrase, |_| false).is_none());
        }
        for custom in ["скажи время", "кажи время"] {
            assert!(question_variant("каждая время", |q| q == custom).is_none());
        }
        let split = "пока же время";
        let query = question_variant(split, |_| false).unwrap();
        assert!(agreed_question("Покажи время.", &query));
        assert!(!agreed_question("Покажи время в Москве.", &query));
        for phrase in [
            "пока же время работы",
            "пока же время в москве",
            "пока не время",
        ] {
            assert!(question_variant(phrase, |_| false).is_none());
        }
        for custom in ["покажи время", "скажи время", "подскажи время"]
        {
            assert!(question_variant(split, |q| q == custom).is_none());
        }
        let preview = "объяснить почему тает лед";
        let query = question_variant(preview, |_| false).unwrap();
        assert!(agreed_question("Объясни, почему тает лёд.", &query));
        assert!(!agreed_question("Объясни, почему идёт дождь.", &query));
        assert!(question_variant(preview, |q| q == query).is_none());
    }

    #[test]
    fn polite_clock_followup_requires_both_decoders_to_keep_the_entire_question() {
        use super::{confirmed_clock, question_variant};
        let preview = "каждая пожалуйста какое сейчас время";
        let question = "Скажи, пожалуйста, какое сейчас время?";
        let first = "Кажи, пожалуйста, какое сейчас время?";
        let query = question_variant(preview, |_| false).unwrap();
        assert_eq!(confirmed_clock(&query, question, first), Some(question));
        for other in [
            "Кажи, пожалуйста, какое сейчас время в Токио?",
            "Кажи, пожалуйста, какое сейчас время осталось?",
            "Не кажи, пожалуйста, какое сейчас время?",
            "Кажи, какое сейчас время?",
            "Кажи, пожалуйста, «какое сейчас время»?",
        ] {
            assert!(confirmed_clock(&query, question, other).is_none());
        }
        assert!(
            question_variant(preview, |s| s == "скажи пожалуйста какое сейчас время").is_none()
        );
    }

    #[test]
    fn local_followup_recovery_requires_agreement_and_rejects_other_operations() {
        use super::agreed_local_followup;
        assert!(agreed_local_followup(
            "Открой папку Архив.",
            "открой папку архив"
        ));
        assert!(agreed_local_followup(
            "Очисти контекст команд.",
            "очисти контекст команд"
        ));
        assert!(!agreed_local_followup(
            "Открой папку Архив",
            "открой папку проекты"
        ));
        assert!(!agreed_local_followup(
            "Открой папку Архив",
            "не открой папку архив"
        ));
        assert!(!agreed_local_followup(
            "Удали папку Архив",
            "удали папку архив"
        ));
        assert!(!agreed_local_followup(
            "Очисти контекст команд",
            "контекст команд"
        ));
    }

    #[test]
    fn context_control_can_recover_one_letter_but_requires_wake_and_full_arguments() {
        assert!(super::verified_wake_agreement(
            "Лекс, повтори команду",
            "повторе команду"
        ));
        assert!(!super::verified_wake_agreement(
            "Повтори команду",
            "повторе команду"
        ));
        assert!(!super::verified_wake_agreement(
            "Лекс, очисти контекст команд",
            "команд"
        ));
        assert!(!super::verified_wake_agreement(
            "Лекс, повтори команду",
            "повторе действие"
        ));
        assert!(!super::verified_wake_agreement(
            "Лекс, повтори команду и открой файл",
            "повторе команду"
        ));
    }

    use super::{
        acoustic_edges, agrees_with_preview, corroborated_followup, cropped_wake_query,
        followup_spelling_edits, foreign_or_empty, quick_wake_query, russian_preview,
        strip_wake_word, verified_wake_agreement,
    };

    #[test]
    fn file_recovery_requires_a_complete_open_command_for_the_same_name() {
        use super::file_name_agrees;

        assert!(file_name_agrees("Открой, отчёт.", "отчет"));
        assert!(!file_name_agrees("Прочитай отчёт", "отчет"));
        assert!(!file_name_agrees("Открой счёт", "отчет"));
        assert!(!file_name_agrees("Открой отчёт из загрузок", "отчет"));
    }

    #[test]
    fn app_questions_require_the_same_subject_and_cannot_be_actions() {
        use super::{competing_address, confirms_app_address, same_app_question};
        assert!(competing_address("лев открой дискорд").is_some());
        let action = ("открой", "discord");
        assert!(confirms_app_address("Лекс, открой Discord.", action));
        for denied in [
            "Лев, открой Дискорд.",
            "Лекс, не открой Discord",
            "Лекс, закрой Дискорд",
            "Лекс, открой Discord и Steam",
            "Лекс, открой Стим",
            "",
        ] {
            assert!(!confirms_app_address(denied, action));
        }
        assert!(super::app_question_preview("значит от тим"));
        assert!(!super::app_question_preview("что значит не открыть стим"));
        assert!(!super::app_question_preview(
            "что значит открыть стим и дискорд"
        ));
        assert!(!super::app_question_preview("открой стим"));
        let joined = "Лекс, что значит открыть Стим?";
        let part = "Что значит открыть Steam?";
        assert!(same_app_question(joined, part, |_| false));
        for other in [
            "открой стим",
            "закрой дискорд",
            "что значит не открыть стим",
            "что значит открыть Discord",
            "что значит открыть Steam на YouTube",
            "что значит открыть Стим и Discord",
        ] {
            assert!(!same_app_question(joined, other, |_| false));
            assert!(!same_app_question(
                &format!("Лекс, {other}"),
                part,
                |_| false
            ));
        }
        assert!(!same_app_question(
            "Лев, что значит открыть стим?",
            part,
            |_| false
        ));
        assert!(!same_app_question(
            "Лекс, закрой стим",
            "закрой Steam",
            |_| false
        ));
        for custom in ["что значит открыть стим", "что значит открыть steam"]
        {
            assert!(!same_app_question(joined, part, |q| q == custom));
        }
    }

    #[test]
    fn uncertain_close_requires_the_same_full_command() {
        use super::{check_manual_text, Rejection, TaskError};
        let heard = "Закрой Team.";
        let check = |plain: Option<&str>| {
            check_manual_text(
                heard.into(),
                "за кого есть тим",
                |_| true,
                |_| plain.map(str::to_owned),
            )
        };
        for plain in [
            None,
            Some(""),
            Some("Закрой Стим."),
            Some("Открой Team."),
            Some("Не закрывай Team."),
        ] {
            assert!(matches!(
                check(plain),
                Err(TaskError::Rejected(Rejection::UncorroboratedCommand))
            ));
        }
        assert_eq!(check(Some(heard)).unwrap(), heard);
        for name in ["Team Viewer", "Team-Viewer", "Player2"] {
            assert!(matches!(
                check_manual_text(
                    format!("Закрой {name}."),
                    "за кого есть тим",
                    |_| false,
                    |_| None
                ),
                Err(TaskError::Rejected(Rejection::UncorroboratedCommand))
            ));
        }
        for (preview, text) in [
            ("закрой team", heard),
            ("закрой окно", "Close window"),
            ("за кого есть им", "Закрой Steam."),
            ("открой кот", "Открой Discord."),
        ] {
            assert_eq!(
                check_manual_text(text.into(), preview, |_| false, |_| panic!("extra pass"))
                    .unwrap(),
                text
            );
        }
    }

    #[test]
    fn naming_question_preserves_numbers_modifiers_and_requested_format() {
        use super::naming_question;
        for (a, b) in [
            ("первый спутник", "пятый спутник"),
            ("первый", "пятый"),
            ("девять", "десять"),
            ("корабль только название", "корабль только номер"),
            ("корабль только название", "корабль"),
            ("наш корабль", "не наш корабль"),
            ("2025", "2026"),
        ] {
            assert!(!naming_question(
                &format!("как называется {a}"),
                &format!("как называется {b}")
            ));
        }
    }

    #[test]
    fn naming_question_requires_a_full_independent_match() {
        use super::check_manual_text;
        let heard = "Как называется наш караб? Только название.";
        let expected = "как называется наш корабль только название";
        let verified = "Как называется наш корабль? Только название.";
        let check = |preview: &str, custom: &str, response: &str| {
            check_manual_text(
                heard.into(),
                preview,
                |s| s == custom,
                |_| Some(response.into()),
            )
            .unwrap()
        };
        assert_eq!(check(expected, "", verified), verified);
        assert_eq!(check(expected, expected, verified), heard);
        assert_eq!(check(expected, "", "Как называется наш корабль?"), heard);
        assert_eq!(check(expected, "", "Открой Telegram"), heard);
        for preview in [
            "как называется не наш корабль только название",
            "как называется ваш корабль только название",
            "как называется наш 2026 только название",
        ] {
            assert_eq!(check(preview, "", preview), heard);
        }
    }

    #[test]
    fn app_question_requires_a_matching_name_verb_and_no_custom_command() {
        use super::check_manual_text;
        let heard = "Что значит закрыть телего?";
        let preview = "то значит закрыть телега";
        let plain = "То значит закрыть телеграм.";
        let check = |verification: &str, custom: &str| {
            check_manual_text(
                heard.into(),
                preview,
                |s| s == custom,
                |_| Some(verification.into()),
            )
            .unwrap()
        };
        assert_eq!(check(plain, ""), "Что значит закрыть телеграм?");
        assert_eq!(
            check("то значит закрыть телега.", ""),
            "Что значит закрыть телега?"
        );
        assert_eq!(check("Что значит закрыть телеком?", ""), heard);
        for custom in [
            preview,
            "что значит закрыть телего",
            "что значит закрыть телеграм",
            "телего",
            "телега",
            "телеграм",
            "закрыть телего",
            "закрыть телега",
            "закрыть телеграм",
        ] {
            assert_eq!(check(plain, custom), heard);
        }
        for other in [
            "Закрыть телеграм",
            "То значит открыть телеграм",
            "То значит закрыть телеграм и стим",
            "Что значит закрыть дискорд",
            "Что значит не закрывать телеграм",
        ] {
            assert_eq!(check(other, ""), heard);
        }
        for (a, b) in [
            ("то значит не закрывать телега", heard),
            ("то значит открыть телега", heard),
            (
                "то значит открыть телеграм",
                "Что значит открыть телеграмму?",
            ),
            (preview, "Что значит закрыть телего 2?"),
            (preview, "Что значит закрыть телегу с сеном?"),
            (preview, "Что значит закрыть Discord?"),
            (preview, "Закрой телего"),
        ] {
            assert_eq!(
                check_manual_text(b.into(), a, |_| false, |_| panic!("extra pass")).unwrap(),
                b
            );
        }
    }

    #[test]
    fn joined_command_recovery_requires_an_explicit_wake_and_complete_agreement() {
        use super::joined_command_agrees;

        assert!(joined_command_agrees(
            "Лекс, какая громкость?",
            "Какая громкость."
        ));
        assert!(joined_command_agrees(
            "Лекс, открой папку Game",
            "Лекс открой папку Game"
        ));
        assert!(!joined_command_agrees(
            "Какая громкость?",
            "Какая громкость?"
        ));
        assert!(!joined_command_agrees(
            "Лекс, какая громкость?",
            "Громкость"
        ));
        assert!(!joined_command_agrees(
            "Лекс, открой папку Game",
            "Открой папку Games"
        ));
        assert!(!joined_command_agrees("Лекс", "Лекс"));
    }

    #[test]
    fn navigation_recognizers_can_agree_on_the_page_without_matching_case_or_wording() {
        assert!(verified_wake_agreement(
            "Лекс, открой настройку в Лексе.",
            "перейди в раздел настроек"
        ));
        assert!(!verified_wake_agreement(
            "Лец, открой настройку в Лексе.",
            "перейди в раздел настроек"
        ));
        assert!(!verified_wake_agreement(
            "Лекс, открой настройки в Лексе.",
            "открой раздел история"
        ));
        assert_eq!(
            corroborated_followup("Открой настройки в Lex", "открой раздел настроек", None),
            "Открой настройки в Lex"
        );
    }

    #[test]
    fn navigation_after_a_pause_preserves_a_section_when_recognizers_inflect_its_name() {
        let full = "Lex, перейдем раздел истории.";
        let continuation = strip_wake_word(full).unwrap();
        assert_eq!(
            corroborated_followup(
                continuation,
                "перейди в раздел историей",
                Some("Перейди в отделы истории.")
            ),
            continuation
        );
        assert_eq!(
            corroborated_followup(continuation, "перейди в раздел настроек", None),
            ""
        );
        assert!(strip_wake_word("Лец, перейдем раздел истории.").is_none());
    }

    #[test]
    fn provisional_followup_rejects_an_uncorroborated_hypothesis() {
        assert_eq!(
            corroborated_followup("Ты такой выкан", "ты такой его", Some("Что такое вулкан")),
            ""
        );
        assert_eq!(
            corroborated_followup("Закрой Discord", "не закрывай discord", None),
            ""
        );
        assert_eq!(
            corroborated_followup("Почему снег белый?", "почему снег белый", None),
            "Почему снег белый?"
        );
        assert_eq!(
            corroborated_followup("Столица Франции?", "лица франции", Some("Столица Франции")),
            "Столица Франции?"
        );
    }

    #[test]
    fn provisional_spelling_recovery_preserves_words_negation_and_numbers() {
        assert_eq!(
            followup_spelling_edits("Объясни почему снед белый", "Объясни, почему снег белый."),
            Some(1)
        );
        assert_eq!(
            followup_spelling_edits(
                "Как называется самая большая планета сомничной системы",
                "Как называется самая большая планета Солнечной системы?"
            ),
            Some(2)
        );
        for (joined, separate) in [
            ("ты такой выкан", "ты такой лк"),
            ("не открывай discord", "открывай discord"),
            ("громкость поставь 30", "громкость поставь 80"),
            ("открой уже Discofd", "открой уже Discord"),
            ("объясни почему снед серый", "объясни почему снег белый"),
            ("скажи ну почему снег белый", "скажи почему снег белый"),
        ] {
            assert_eq!(followup_spelling_edits(joined, separate), None, "{joined}");
        }
    }

    #[test]
    fn shifted_word_boundary_requires_full_agreement_between_separate_decoders() {
        let joined = "Независто лицу Франции?";
        let separate = "Назови столицу Франции.";
        assert_eq!(
            corroborated_followup(joined, "назови столицу франции", Some(separate)),
            separate
        );
        assert_eq!(
            corroborated_followup(joined, "назови столицу франции", None),
            ""
        );
        assert_eq!(
            corroborated_followup(
                joined,
                "назови столицу франции",
                Some("Назови столицу Италии")
            ),
            ""
        );
        assert_eq!(
            corroborated_followup(
                "Громкость поставь 30",
                "громкость поставь 80",
                Some("Громкость поставь 80")
            ),
            ""
        );
    }

    #[test]
    fn numeric_corroboration_preserves_operands_and_negation() {
        let vosk = "сколько будет семь умножить на восемь";
        let parakeet = "Сколько будет 7 умножить на 8?";
        assert_eq!(
            corroborated_followup("Колька будет всем умножить на 8.", vosk, Some(parakeet)),
            parakeet
        );
        assert_eq!(
            corroborated_followup("Колька будет всем умножить на 8.", vosk, Some(vosk)),
            vosk
        );
        for joined in [
            "Сколько будет пять умножить на 8?",
            "Колька будет всем умножить на 9.",
            "Колька будет всем не умножить на 8.",
            "Колька будет всем делить на 8.",
        ] {
            assert_eq!(corroborated_followup(joined, vosk, Some(parakeet)), "");
        }
        assert_eq!(
            corroborated_followup("Колька будет всем умножить на 8.", vosk, None),
            ""
        );
    }

    #[test]
    fn spoken_question_keeps_quiet_endings_without_changing_the_four_second_gate() {
        use lex_audio::speech::FRAME;
        let mut pcm = vec![0; 50 * FRAME];
        pcm[5 * FRAME..15 * FRAME].fill(2048);
        pcm[15 * FRAME..].fill(64);
        let audio = super::question_audio(&pcm);
        assert_eq!(&audio[..35 * FRAME], &pcm[..35 * FRAME]);
        assert_eq!(&audio[35 * FRAME..], &[0; 10 * FRAME]);
        for frames in [195, 196] {
            let mut pcm = vec![2048; frames * FRAME];
            pcm.resize(230 * FRAME, 0);
            assert_eq!(super::question_audio(&pcm).as_ref(), acoustic_edges(&pcm));
        }
    }

    #[test]
    fn recovery_trim_keeps_leading_and_trailing_audio() {
        use lex_audio::speech::FRAME;
        let mut pcm = vec![0; FRAME * 40];
        pcm[FRAME * 12..FRAME * 25].fill(2048);
        let compact = acoustic_edges(&pcm);
        assert_eq!(compact.len(), FRAME * 23);
        assert_eq!(compact[FRAME * 5], 2048);
        assert_eq!(compact[FRAME * 18], 0);
    }

    #[test]
    fn russian_probe_requires_complete_agreement() {
        assert!(russian_preview("почему снег белый"));
        assert!(agrees_with_preview(
            "Почему снег белый?",
            "почему снег белый"
        ));
        assert!(!agrees_with_preview("снег белый", "почему снег белый"));
        assert!(!agrees_with_preview(
            "почему снег белый и что это значит",
            "почему снег белый"
        ));
        assert!(!russian_preview("открой steam"));
        assert!(!russian_preview("лекс"));
        assert!(verified_wake_agreement(
            "Лекс, почему снег белый?",
            "почему снег белый"
        ));
        assert!(!verified_wake_agreement(
            "Почему снег белый?",
            "почему снег белый"
        ));
        assert!(!verified_wake_agreement(
            "Лекс, почему стейк белый?",
            "почему снег белый"
        ));
    }

    #[test]
    fn cropped_wake_requires_a_complete_builtin_read_query() {
        assert_eq!(
            cropped_wake_query("Какая громкость?", &[]),
            Some("какая громкость")
        );
        for phrase in [
            "громкость",
            "какая громкость в Discord",
            "не показывай громкость",
            "какая громкость и открой Steam",
            "поставь громкость 30",
        ] {
            assert_eq!(cropped_wake_query(phrase, &[]), None, "{phrase}");
        }
        assert_eq!(
            cropped_wake_query("Какая громкость?", &["какая громкость"]),
            None
        );
    }

    #[test]
    fn window_list_recovery_accepts_latin_accents_but_not_russian_results() {
        assert!(foreign_or_empty("Sä caukan"));
        assert!(foreign_or_empty(""));
        assert!(!foreign_or_empty("Покажи окна"));
        assert!(!foreign_or_empty("Chrome окно"));
    }

    #[test]
    fn short_path_requires_a_wake_prefix_and_an_exact_read_only_query() {
        assert_eq!(
            strip_wake_word("Lex, Покажи заметки!").and_then(quick_wake_query),
            Some("покажи заметки")
        );
        for phrase in [
            "Покажи заметки",
            "Лекс, не показывай заметки",
            "Лекс, покажи заметки и открой Steam",
            "Лекс, громкость 30",
            "Лекс, открой Discord",
            "Лекс, закрой Discord",
            "Лекс, покажи мои заметки",
        ] {
            assert_eq!(
                strip_wake_word(phrase).and_then(quick_wake_query),
                None,
                "{phrase}"
            );
        }
    }
}

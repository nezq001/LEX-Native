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
    pub mode: VoiceMode,
}
pub(crate) struct Completion {
    pub metadata: Metadata,
    pub result: Result<(String, bool), String>,
    pub rejection: Option<Rejection>,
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
        is_custom: impl Fn(&str) -> bool,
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
        let cursor_preview =
            (mode == VoiceMode::Command && !is_custom(&expected)).then(|| fallback.to_owned());
        let probe_russian = source == InputSource::Wake
            && provisional_wake.is_none()
            && pcm.len() <= 4 * 16000
            && russian_preview(&expected);
        let verify_medium = wake_check
            && quick_candidate.is_none()
            && medium_wake_candidate(&expected)
            && !is_custom(&expected)
            && pcm.len() <= 4 * 16000;
        let wake_only =
            wake_check && expected.is_empty() && command_offset.is_none() && pcm.len() <= 2 * 16000;
        let continued_session = source == InputSource::VoiceSession;
        let followup_only = (source == InputSource::Wake || continued_session)
            && !wake_check
            && provisional_wake.is_none();
        let allow_local_recovery = !is_custom(&expected);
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
            let mut parakeet_wake = None;
            let cursor_candidate = |transcript: &str| {
                let command = strip_wake_word(transcript).unwrap_or(transcript);
                crate::cursor::parse(command).is_some_and(|movement| movement.is_ok())
            };
            let mut cursor_whole = None;
            let mut parakeet_followup = None;
            let command_audio = if followup_only || provisional_wake.is_some() {
                acoustic_edges(&pcm)
            } else {
                &pcm
            };
            if continued_session {
                if let Some(worker) = worker
                    .as_ref()
                    .filter(|worker| matches!(worker.status(), Some(Ok(_))))
                {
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
                                    let verified = lex_audio::asr::Engine::recognize_short_whisper(
                                        &assets,
                                        &runtime,
                                        command_audio,
                                    )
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
                if let Some(worker) = worker
                    .as_ref()
                    .filter(|worker| matches!(worker.status(), Some(Ok(_))))
                {
                    if let Ok(text) =
                        worker.recognize_cancellable(command_audio.to_vec(), cancel.clone())
                    {
                        check_cancelled(&cancel)?;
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
                                || agreed_explanation(&text, &expected)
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
                        .filter(|_| matches!(worker.status(), Some(Ok(_))))
                        .and_then(|offset| pcm.get(offset..).map(|part| (offset, part)))
                        .filter(|(_, samples)| samples.len() >= 3200)
                    {
                        if let Ok(text) =
                            worker.recognize_cancellable(command.to_vec(), cancel.clone())
                        {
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
                                if let Ok(text) = lex_audio::asr::Engine::recognize_russian_whisper(
                                    &assets,
                                    &runtime,
                                    acoustic_edges(cropped),
                                ) {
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
                        if let Ok(text) = lex_audio::asr::Engine::recognize_russian_whisper(
                            &assets,
                            &runtime,
                            acoustic_edges(&pcm),
                        ) {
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
            let mut russian_wake = None;
            if probe_short || wake_only || (probe_russian && !verify_medium) {
                if let Ok(text) =
                    lex_audio::asr::Engine::recognize_short_whisper(&assets, &runtime, &pcm)
                {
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
                    if probe_russian
                        && command.is_some_and(|part| {
                            agrees_with_preview(part, &expected)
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
                if let Ok(text) =
                    lex_audio::asr::Engine::recognize_medium_whisper(&assets, &runtime, &pcm)
                {
                    if strip_wake_word(&text)
                        .is_some_and(|command| crate::custom_commands::key(command) == expected)
                    {
                        return Ok((text, true));
                    }
                }
            }
            if let Some((candidate, offset)) = quick_candidate.zip(command_offset) {
                if let Some(command) = pcm.get(offset..) {
                    if let Ok(text) =
                        lex_audio::asr::Engine::recognize_short_whisper(&assets, &runtime, command)
                    {
                        if cropped_wake_query(&text, &overridden_queries) == Some(candidate) {
                            return Ok((format!("Лекс {candidate}"), true));
                        }
                    }
                }
            }
            if wake_only {
                // Confirm the isolated Vosk match without prompting Whisper
                // to emit the wake word. Keep whole-word confirmation.
                if let Ok(text) =
                    lex_audio::asr::Engine::recognize_russian_whisper(&assets, &runtime, &pcm)
                {
                    if strip_wake_word(&text) == Some("") {
                        return Ok(("Лекс".to_owned(), false));
                    }
                }
                return Ok((String::new(), false));
            }
            if followup_only && command_audio.len() <= 4 * 16000 && russian_preview(&expected) {
                if let Ok(text) = lex_audio::asr::Engine::recognize_russian_whisper(
                    &assets,
                    &runtime,
                    command_audio,
                ) {
                    if let Some(query) = button_preview_agreement(&text).or_else(|| {
                        parakeet_followup
                            .as_deref()
                            .and_then(|other| button_agreement(&text, other))
                    }) {
                        return Ok((query.to_owned(), true));
                    }
                    let key = crate::custom_commands::key(&text);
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
                    let verifier = worker
                        .as_ref()
                        .filter(|worker| matches!(worker.status(), Some(Ok(_))));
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
                    if let Ok(text) = lex_audio::asr::Engine::recognize_russian_followup(
                        &assets, &runtime, &joined, &prompt,
                    ) {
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
                    if let Ok(text) =
                        lex_audio::asr::Engine::recognize_short_whisper(&assets, &runtime, &prefix)
                    {
                        if let Some(command) = strip_wake_word(&text)
                            .filter(|command| agrees_with_preview(command, &expected))
                        {
                            return Ok((command.to_owned(), false));
                        }
                    }
                    check_cancelled(&cancel)?;
                }
                let text = lex_audio::asr::Engine::recognize_multilingual_whisper(
                    &assets, &runtime, &prefix, &prompt,
                )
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
                    if let Ok(russian) = lex_audio::asr::Engine::recognize_russian_whisper(
                        &assets,
                        &runtime,
                        command_audio,
                    ) {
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
            if matches!(engine, lex_audio::asr::Engine::Parakeet) {
                if let Some(worker) = worker {
                    return worker
                        .recognize_cancellable(pcm, cancel.clone())
                        .map(|text| {
                            if recover_windows && foreign_or_empty(&text) {
                                ("список окон".into(), true)
                            } else {
                                (text, false)
                            }
                        })
                        .map_err(|error| TaskError::Failed(error.to_string()));
                }
            }
            let text = if let Some(prompt) = app_prompt {
                lex_audio::asr::Engine::recognize_multilingual_whisper(
                    &assets, &runtime, &pcm, &prompt,
                )
            } else {
                engine.recognize(&assets, &runtime, &pcm)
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
                            if let Some(worker) = worker
                                .as_ref()
                                .filter(|worker| matches!(worker.status(), Some(Ok(_))))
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

fn agreed_explanation(text: &str, expected: &str) -> bool {
    // "Опиши экран …" and other action prefixes must keep the normal verification path.
    [
        "расскажи про ",
        "расскажи о ",
        "объясни что такое ",
        "объясни как ",
        "объясни почему ",
    ]
    .iter()
    .any(|prefix| expected.starts_with(prefix))
        && expected.chars().all(|c| matches!(c, 'а'..='я' | ' '))
        && crate::perception::Request::parse(text).is_none()
        && agrees_with_preview(text, expected)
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

fn acoustic_edges(pcm: &[i16]) -> &[i16] {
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
    let end = (last + 6 * FRAME).min(pcm.len());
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

pub(crate) fn normalize_voice_text(text: &str) -> String {
    let text = text.trim();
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
    fn warm_recognition_requires_whole_name_or_matching_explanation() {
        use super::{agreed_explanation, isolated_name};
        for word in ["Лекс.", "лекс", "LEX!"] {
            assert!(isolated_name(word));
        }
        for other in ["Алекс", "лексика", "Легс", "Лекс, удали", "не Лекс", ""]
        {
            assert!(!isolated_name(other));
        }
        let prompt = "расскажи про океан";
        assert!(agreed_explanation("Расскажи про океан.", prompt));
        assert!(agreed_explanation(
            "Объясни, что такое кэш.",
            "объясни что такое кэш"
        ));
        let screen = "опиши экран подробнее";
        assert!(crate::perception::Request::parse(screen).is_some());
        assert!(!agreed_explanation("Опиши экран подробнее.", screen));
        assert!(!agreed_explanation("Расскажи про лес.", prompt));
        for other in [
            "открой папку фото",
            "не расскажи про океан",
            "опиши 3 файла",
            "объясни кэш",
        ] {
            assert!(!agreed_explanation(other, other));
        }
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

//! Reply speech lifecycle. No conversation, UI or LLM ownership belongs here.
mod read_along;

use lex_audio::{
    tts::{Piper, Playback},
    AudioResult,
};
use std::{
    io,
    ops::Range,
    time::{Duration, Instant},
};

pub(crate) struct Spoken<'a> {
    pub text: &'a str,
    pub word: Option<Range<usize>>,
}

trait Output {
    fn audible_started(&self) -> bool;
    fn first_output_us(&self) -> Option<u64>;
    fn finished(&mut self) -> AudioResult<bool>;
    fn level(&self) -> f32;
    fn mute(&self);
}

impl Output for Playback {
    fn audible_started(&self) -> bool {
        self.audible_started()
    }
    fn first_output_us(&self) -> Option<u64> {
        self.first_output_us()
    }
    fn finished(&mut self) -> AudioResult<bool> {
        self.finished()
    }
    fn level(&self) -> f32 {
        self.level()
    }
    fn mute(&self) {
        self.mute();
    }
}

struct Utterance<P> {
    enabled: bool,
    started: Instant,
    offset: usize,
    chunk_start: usize,
    visible: usize,
    playback: Option<P>,
    playback_started: Option<Instant>,
    first_audio_us: Option<u64>,
    failure: Option<String>,
}

impl<P: Output> Utterance<P> {
    fn new(enabled: bool, started: Instant) -> Self {
        Self {
            enabled,
            started,
            offset: 0,
            chunk_start: 0,
            visible: 0,
            playback: None,
            playback_started: None,
            first_audio_us: None,
            failure: None,
        }
    }

    fn visible_len(&self, text: &str) -> usize {
        if self.enabled {
            self.visible
        } else {
            text.len()
        }
    }

    fn fail(&mut self, error: impl std::fmt::Display, echo_until: &mut Instant) {
        if let Some(playback) = self.playback.take() {
            playback.mute();
            drop(playback);
        }
        self.enabled = false;
        self.failure = Some(error.to_string());
        *echo_until = Instant::now() + Duration::from_millis(250);
    }

    fn poll(
        &mut self,
        text: &str,
        finished: bool,
        echo_until: &mut Instant,
        first_audio: impl FnOnce(u64) -> AudioResult<()>,
        speak: impl FnOnce(&str) -> AudioResult<P>,
    ) -> AudioResult<bool> {
        if let Some(playback) = &mut self.playback {
            if self.visible < self.offset && playback.audible_started() {
                self.visible = self.offset;
            }
            if let Some(first) = playback
                .first_output_us()
                .filter(|_| self.first_audio_us.is_none())
            {
                let total = self
                    .playback_started
                    .expect("active playback")
                    .duration_since(self.started)
                    .as_micros() as u64
                    + first;
                self.first_audio_us = Some(total);
                first_audio(total)?;
            }
            match playback.finished() {
                Ok(true) => {
                    self.visible = self.offset;
                    self.playback = None;
                    *echo_until = Instant::now() + Duration::from_millis(250);
                }
                Ok(false) => {}
                Err(error) => {
                    self.fail(error, echo_until);
                    return Ok(finished);
                }
            }
        }
        if self.enabled && self.playback.is_none() {
            let pending = &text[self.offset..];
            if let Some(count) = speech_chunk(pending, finished) {
                self.chunk_start = self.offset;
                self.offset += count;
                let chunk = pending[..count].trim();
                if !chunk.is_empty() {
                    self.playback_started = Some(Instant::now());
                    match speak(chunk) {
                        Ok(playback) => self.playback = Some(playback),
                        Err(error) => {
                            self.fail(error, echo_until);
                            return Ok(finished);
                        }
                    }
                }
            }
        }
        Ok(finished && self.playback.is_none() && (!self.enabled || self.offset == text.len()))
    }
}

pub(crate) struct Service<'a> {
    piper: Option<&'a Piper>,
    aligner: Option<read_along::Aligner>,
    alignment_plan: Option<read_along::Plan>,
    alignment: Option<read_along::Chunk>,
    enabled: bool,
    current: Option<Utterance<Playback>>,
    prepared: Option<(String, Option<Playback>)>,
    echo_until: Instant,
    failed: bool,
    error: Option<String>,
}

impl<'a> Service<'a> {
    pub(crate) fn new(piper: Option<&'a Piper>) -> Self {
        Self {
            piper,
            aligner: piper.and_then(read_along::Aligner::for_piper),
            alignment_plan: None,
            alignment: None,
            enabled: piper.is_some(),
            current: None,
            prepared: None,
            echo_until: Instant::now(),
            failed: false,
            error: None,
        }
    }
    // A change applies to the next reply, preserving the current turn's policy.
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled && self.piper.is_some() && !self.failed;
    }
    pub(crate) fn retry(&mut self, enabled: bool) {
        self.failed = false;
        self.set_enabled(enabled);
    }
    pub(crate) fn unavailable(&self) -> bool {
        self.piper.is_none() || self.failed
    }
    pub(crate) fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
    pub(crate) fn begin(&mut self, started: Instant) -> AudioResult<()> {
        if self.current.is_some() {
            return Err(io::Error::other("previous speech still active").into());
        }
        self.current = Some(Utterance::new(self.enabled, started));
        Ok(())
    }
    pub(crate) fn poll(
        &mut self,
        text: &str,
        finished: bool,
        first_audio: impl FnOnce(u64) -> AudioResult<()>,
    ) -> AudioResult<bool> {
        let current = self
            .current
            .as_mut()
            .ok_or_else(|| io::Error::other("no active speech"))?;
        let piper = self.piper;
        let aligner = &mut self.aligner;
        let plan = &mut self.alignment_plan;
        let alignment = &mut self.alignment;
        let prepared = &mut self.prepared;
        let complete =
            current.poll(text, finished, &mut self.echo_until, first_audio, |chunk| {
                let piper = piper.ok_or_else(|| io::Error::other("speech backend unavailable"))?;
                *alignment = None;
                *plan = aligner.as_ref().and_then(|_| read_along::Plan::new(chunk));
                if let Some((expected, Some(mut playback))) = prepared.take() {
                    if expected == chunk && playback.release_prepared() {
                        return Ok(playback);
                    }
                }
                if plan.is_some() {
                    piper.speak_for_alignment(chunk)
                } else {
                    piper.speak(chunk)
                }
            })?;
        if let Some(playback) = &mut current.playback {
            if playback.audible_started() && prepared.is_none() {
                let pending = &text[current.offset..];
                if let (Some(piper), Some(count)) = (piper, speech_chunk(pending, finished)) {
                    let chunk = pending[..count].trim();
                    if !chunk.is_empty() {
                        // Speculation is optional. On failure, retry normally at the boundary.
                        *prepared = Some((
                            chunk.to_owned(),
                            piper.prepare(chunk, aligner.is_some()).ok(),
                        ));
                    }
                }
            }
            // Allocate no model and run no decoder on the path to the first audio callback.
            if playback.first_output_us().is_some() {
                if let (Some(plan), Some(aligner)) = (plan.take(), aligner) {
                    *alignment = aligner.submit(plan);
                }
            }
            if let Some(alignment) = alignment {
                if let Some(pcm) = playback.take_alignment_pcm() {
                    alignment.offer_pcm(pcm);
                }
                alignment.receive();
            }
        } else {
            *prepared = None;
            *alignment = None;
            *plan = None;
        }
        if let Some(error) = current.failure.take() {
            self.failed = true;
            self.enabled = false;
            self.error = Some(error);
        }
        Ok(complete)
    }
    pub(crate) fn visible<'t>(&self, text: &'t str) -> &'t str {
        self.current
            .as_ref()
            .map_or(text, |u| &text[..u.visible_len(text)])
    }
    pub(crate) fn first_audio_us(&self) -> Option<u64> {
        self.current.as_ref()?.first_audio_us
    }
    pub(crate) fn spoken_chunk<'text>(&self, text: &'text str) -> Option<Spoken<'text>> {
        let current = self.current.as_ref()?;
        let playback = current.playback.as_ref()?;
        if !playback.audible_started() {
            return None;
        }
        let text = text.get(current.chunk_start..current.offset)?.trim();
        let word = playback
            .position_ms()
            .and_then(|ms| self.alignment.as_ref()?.word(ms));
        Some(Spoken { text, word })
    }

    pub(crate) fn playing(&self) -> bool {
        self.current.as_ref().is_some_and(|s| s.playback.is_some())
    }
    pub(crate) fn level(&self) -> f32 {
        self.current
            .as_ref()
            .and_then(|s| s.playback.as_ref())
            .map_or(0., Output::level)
    }
    pub(crate) fn echo_clear(&self) -> bool {
        Instant::now() >= self.echo_until
    }
    // Mute before the caller publishes Listening; release after generation cancellation.
    pub(crate) fn mute(&self) -> bool {
        let playback = self.current.as_ref().and_then(|s| s.playback.as_ref());
        if let Some(playback) = playback {
            Output::mute(playback);
        }
        if let Some(alignment) = &self.alignment {
            alignment.cancel();
        }
        playback.is_some_and(|playback| playback.first_output_us().is_some())
    }
    pub(crate) fn stop(&mut self) {
        self.prepared = None;
        self.alignment_plan = None;
        self.alignment = None;
        self.current = None;
    }
}

fn speech_chunk(text: &str, finished: bool) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let mut split = None;
    for (index, character) in text.char_indices() {
        if index >= 240 {
            return Some(split.filter(|&boundary| boundary > 0).unwrap_or(index));
        }
        if character.is_whitespace() {
            split = Some(index);
        }
        if character == '.'
            && text[..index].ends_with(|c: char| c.is_ascii_digit())
            && !text[index + 1..].starts_with(char::is_whitespace)
            && (!finished || index + 1 < text.len())
        {
            continue;
        }
        if (index >= 12 && matches!(character, '.' | '!' | '?' | '\n'))
            || (!finished
                && index >= 48
                && matches!(character, ',' | ';' | ':')
                && text[index + 1..].starts_with(char::is_whitespace))
        {
            return Some(index + character.len_utf8());
        }
    }
    finished.then_some(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};
    struct Fake {
        done: Rc<Cell<bool>>,
        muted: Rc<Cell<bool>>,
        first: Option<u64>,
        fail: bool,
    }
    impl Output for Fake {
        fn audible_started(&self) -> bool {
            self.first.is_some()
        }
        fn first_output_us(&self) -> Option<u64> {
            self.first
        }
        fn finished(&mut self) -> AudioResult<bool> {
            if self.fail {
                Err(io::Error::other("backend failed").into())
            } else {
                Ok(self.done.get())
            }
        }
        fn level(&self) -> f32 {
            0.3
        }
        fn mute(&self) {
            self.muted.set(true);
        }
    }
    fn fake(done: Rc<Cell<bool>>) -> Fake {
        Fake {
            done,
            muted: Rc::new(Cell::new(false)),
            first: Some(10),
            fail: false,
        }
    }
    #[test]
    fn stream_can_start_at_a_complete_clause_but_not_inside_a_number() {
        let clause = "Когда процессор получает запрос,";
        assert_eq!(
            speech_chunk(&format!("{clause} он проверяет"), false),
            Some(clause.len())
        );
        assert_eq!(
            speech_chunk("Результат вычислений составил 12,34", false),
            None
        );
        assert_eq!(
            speech_chunk("Результат вычислений составил 12.34", false),
            None
        );
    }
    #[test]
    fn waits_for_sentence_and_keeps_utf8_boundaries() {
        assert!(speech_chunk("Это первый фрагмент", false).is_none());
        assert_eq!(
            speech_chunk("Это первый фрагмент. А это второй", false),
            Some("Это первый фрагмент.".len())
        );
        assert_eq!(
            speech_chunk("Новая реплика", true),
            Some("Новая реплика".len())
        );
        let long = "слово ".repeat(80);
        assert!(long.is_char_boundary(speech_chunk(&long, false).unwrap()));
    }
    #[test]
    fn streaming_is_serial_reports_first_audio_once_and_gates_echo() {
        let now = Instant::now();
        let mut echo = now;
        let mut speech = Utterance::<Fake>::new(true, now);
        let done = Rc::new(Cell::new(false));
        let mut chunks = Vec::new();
        let mut events = 0;
        let text = "Это первый фрагмент. Второй фрагмент.";
        for step in 0..4 {
            done.set(step >= 2);
            let complete = speech
                .poll(
                    text,
                    true,
                    &mut echo,
                    |_| {
                        events += 1;
                        Ok(())
                    },
                    |chunk| {
                        chunks.push(chunk.to_owned());
                        Ok(fake(done.clone()))
                    },
                )
                .unwrap();
            assert_eq!(complete, step == 3);
            let first = "Это первый фрагмент.";
            assert_eq!(
                &text[..speech.visible_len(text)],
                ["", first, first, text][step]
            );
        }
        assert_eq!(chunks, ["Это первый фрагмент.", "Второй фрагмент."]);
        assert_eq!(events, 1);
        assert!(echo > Instant::now());
    }
    #[test]
    fn disabled_reply_never_invokes_backend_or_sets_echo() {
        let now = Instant::now();
        let mut echo = now;
        let mut speech = Utterance::<Fake>::new(false, now);
        assert!(!speech
            .poll("текст", false, &mut echo, |_| panic!(), |_| panic!())
            .unwrap());
        assert!(speech
            .poll("текст", true, &mut echo, |_| panic!(), |_| panic!())
            .unwrap());
        assert_eq!(echo, now);
    }
    #[test]
    fn backend_error_stops_speech_but_keeps_waiting_for_text() {
        let now = Instant::now();
        let mut echo = now;
        let mut speech = Utterance::<Fake>::new(true, now);
        speech
            .poll(
                "Первая фраза. Вторая фраза.",
                true,
                &mut echo,
                |_| Ok(()),
                |_| {
                    let mut output = fake(Rc::new(Cell::new(false)));
                    output.fail = true;
                    Ok(output)
                },
            )
            .unwrap();
        let muted = speech.playback.as_ref().unwrap().muted.clone();
        assert!(!speech
            .poll(
                "Первая фраза. Вторая фраза.",
                false,
                &mut echo,
                |_| Ok(()),
                |_| panic!()
            )
            .unwrap());
        assert!(speech.failure.is_some());
        assert!(!speech.enabled);
        assert!(speech.playback.is_none());
        assert!(muted.get());
        assert!(speech
            .poll(
                "Полный ответ из нескольких фраз.",
                true,
                &mut echo,
                |_| panic!(),
                |_| panic!()
            )
            .unwrap());
    }

    #[test]
    fn synthesis_start_error_falls_back_without_retrying_the_chunk() {
        let now = Instant::now();
        let mut echo = now;
        let mut speech = Utterance::<Fake>::new(true, now);
        assert!(!speech
            .poll(
                "Готовая первая фраза.",
                false,
                &mut echo,
                |_| panic!(),
                |_| Err(io::Error::other("device missing").into())
            )
            .unwrap());
        assert_eq!(speech.failure.as_deref(), Some("device missing"));
        assert!(speech
            .poll(
                "Готовая первая фраза. Новый текст.",
                true,
                &mut echo,
                |_| panic!(),
                |_| panic!()
            )
            .unwrap());
    }

    #[test]
    fn first_audio_callback_error_is_not_a_backend_failure() {
        let now = Instant::now();
        let mut echo = now;
        let mut speech = Utterance::<Fake>::new(true, now);
        speech
            .poll(
                "Первая фраза.",
                true,
                &mut echo,
                |_| Ok(()),
                |_| Ok(fake(Rc::new(Cell::new(false)))),
            )
            .unwrap();
        assert!(speech
            .poll(
                "Первая фраза.",
                true,
                &mut echo,
                |_| Err(io::Error::other("UI event failed").into()),
                |_| panic!()
            )
            .is_err());
        assert!(speech.failure.is_none());
    }
    #[test]
    fn unavailable_voice_and_concurrent_turns_are_handled() {
        let mut service = Service::new(None);
        service.set_enabled(true);
        service.begin(Instant::now()).unwrap();
        assert!(service.begin(Instant::now()).is_err());
        assert!(service
            .poll("Ответ без голоса", true, |_| panic!())
            .unwrap());
        assert!(!service.mute());
        service.stop();
        assert!(service.echo_clear());
        assert!(service.poll("", true, |_| panic!()).is_err());
        service.begin(Instant::now()).unwrap();
    }

    #[test]
    fn mute_precedes_release_without_marking_completion() {
        let output = fake(Rc::new(Cell::new(false)));
        let muted = output.muted.clone();
        Output::mute(&output);
        assert!(muted.get());
        assert!(!output.done.get());
    }

    #[test]
    #[ignore = "requires Windows output device and isolated Piper and Vosk assets"]
    fn windows_read_along_words_and_first_audio() -> AudioResult<()> {
        const PHRASE: &str = "Проверим окружение и зависимости.";
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let piper = Piper::open(
            &assets.join("runtime/piper/piper.exe"),
            &assets.join("models/piper/ru_RU-denis-medium.onnx"),
        )?;
        let mut baseline = Service::new(Some(&piper));
        baseline.aligner = None;
        let mut aligned = Service::new(Some(&piper));
        assert!(aligned.aligner.is_some());
        let mut seen = std::collections::BTreeSet::new();
        for pair in 0..6 {
            for index in [pair % 2, 1 - pair % 2] {
                let service = if index == 0 {
                    &mut baseline
                } else {
                    &mut aligned
                };
                let started = Instant::now();
                service.begin(started)?;
                let mut first = None;
                let mut observed_scheduled = None;
                loop {
                    let complete = service.poll(PHRASE, true, |time| {
                        first = Some(time);
                        Ok(())
                    })?;
                    if let Some(spoken) = service.spoken_chunk(PHRASE) {
                        observed_scheduled.get_or_insert_with(|| started.elapsed().as_micros());
                        if let Some(word) = spoken.word {
                            seen.insert(&spoken.text[word]);
                        }
                    }
                    if complete {
                        break;
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(12),
                        "Piper did not complete"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                println!(
                    "{}",
                    serde_json::json!({
                    "pair": pair, "aligned": index == 1, "first_audio_us": first.unwrap(),
                    "scheduled_observed_us": observed_scheduled.unwrap()
                    })
                );
                service.stop();
            }
        }
        assert!(
            seen.contains("окружение") && seen.contains("зависимости"),
            "{seen:?}"
        );
        println!("{}", serde_json::json!({"seen_words": seen}));
        Ok(())
    }
}

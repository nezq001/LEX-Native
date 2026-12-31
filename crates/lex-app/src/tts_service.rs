//! Reply speech lifecycle. No conversation, UI or LLM ownership belongs here.
mod read_along;

use lex_audio::{
    tts::{Piper, Playback, Preloaded},
    AudioResult,
};
use std::{
    borrow::Cow,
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
    prepared: Option<(String, Option<P>)>,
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
            prepared: None,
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
        self.prepared = None;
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
        speak: impl FnOnce(&str, Option<P>) -> AudioResult<P>,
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
            // Finishing generation can move a comma break to the end of the sentence.
            let (count, prepared) = match self.prepared.take() {
                Some((prefix, Some(audio))) if pending.starts_with(&prefix) => {
                    (Some(prefix.len()), Some(audio))
                }
                _ => (speech_chunk(pending, finished), None),
            };
            if let Some(count) = count {
                self.chunk_start = self.offset;
                self.offset += count;
                if let Some(chunk) = speech_text(&pending[..count]) {
                    self.playback_started = Some(Instant::now());
                    match speak(&chunk, prepared) {
                        Ok(playback) => self.playback = Some(playback),
                        Err(error) => {
                            self.fail(error, echo_until);
                            return Ok(finished);
                        }
                    }
                } else {
                    self.visible = self.offset;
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
    caption: Range<usize>,
    duration_ms: Option<u32>,
    enabled: bool,
    current: Option<Utterance<Playback>>,
    preload: Option<AudioResult<Preloaded<'a>>>,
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
            caption: 0..0,
            duration_ms: None,
            enabled: piper.is_some(),
            current: None,
            preload: None,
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
        let preload = &mut self.preload;
        let aligner = &mut self.aligner;
        let plan = &mut self.alignment_plan;
        let alignment = &mut self.alignment;
        let complete = current.poll(
            text,
            finished,
            &mut self.echo_until,
            first_audio,
            |chunk, prepared| {
                let piper = piper.ok_or_else(|| io::Error::other("speech backend unavailable"))?;
                *alignment = None;
                self.duration_ms = None;
                *plan = aligner.as_ref().and_then(|_| read_along::Plan::new(chunk));
                if let Some(mut playback) = prepared {
                    if playback.release_prepared() {
                        return Ok(playback);
                    }
                }
                // The sample clock also drives captions for numbers and mixed scripts.
                match preload.take().and_then(Result::ok) {
                    Some(ready) => ready.speak_for_alignment(chunk),
                    None => piper.speak_for_alignment(chunk),
                }
            },
        )?;
        // Only speculative while the first phrase is still arriving. Retain an
        // error until the real attempt so a failed launch cannot repeat per token.
        if current.enabled
            && !finished
            && current.offset == 0
            && preload.is_none()
            && !text.trim().is_empty()
        {
            *preload = piper.map(Piper::preload);
        }
        if complete {
            *preload = None;
        }
        if let Some(playback) = &mut current.playback {
            if playback.audible_started() && current.prepared.is_none() {
                let pending = &text[current.offset..];
                if let (Some(piper), Some(count)) = (piper, speech_chunk(pending, finished)) {
                    if let Some(chunk) = speech_text(&pending[..count]) {
                        // Speculation is optional. On failure, retry normally at the boundary.
                        current.prepared = Some((
                            pending[..count].to_owned(),
                            piper.prepare(&chunk, true).ok(),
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
            if playback.first_output_us().is_some() {
                if let Some(pcm) = playback.take_alignment_pcm() {
                    self.duration_ms = Some((pcm.len() / 16) as u32);
                    if let Some(alignment) = alignment {
                        alignment.offer_pcm(pcm);
                    }
                }
            }
            if let Some(alignment) = alignment {
                alignment.receive();
            }
            if playback.audible_started() {
                let chunk = &text[current.chunk_start..current.offset];
                let ms = playback.position_ms().unwrap_or_default();
                let aligned = alignment.as_ref().and_then(|a| a.revealed_end(ms));
                let start = current.chunk_start + chunk.len() - chunk.trim_start().len();
                let end = start + caption_end(chunk.trim(), ms, self.duration_ms, aligned);
                self.caption = start..end.max(self.caption.end);
            }
        } else {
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
    pub(crate) fn caption_range(&self, text: &str) -> Range<usize> {
        if self.current.as_ref().is_some_and(|u| u.enabled) {
            self.caption.clone()
        } else {
            0..text.len()
        }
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
        self.alignment_plan = None;
        self.alignment = None;
        self.caption = 0..0;
        self.duration_ms = None;
        self.preload = None;
        self.current = None;
    }
}

// Prefer measured onsets. Until alignment arrives, estimate progress from
// the playback clock and PCM duration. Never cut a word or repeat a prefix.
fn caption_end(text: &str, ms: u32, duration: Option<u32>, aligned: Option<usize>) -> usize {
    let at = if let Some(end) = aligned {
        end
    } else {
        let chars = text.chars().count();
        let total = duration.unwrap_or((chars as u32).saturating_mul(75)).max(1);
        let index = chars * ms.min(total) as usize / total as usize;
        text.char_indices()
            .nth(index)
            .map_or(text.len(), |(i, _)| i)
    };
    at + text[at..]
        .find(char::is_whitespace)
        .unwrap_or(text.len() - at)
}

// Piper can read out bold markers or emit only silence for a punctuation tail.
fn speech_text(text: &str) -> Option<Cow<'_, str>> {
    let text = text.trim();
    if !text
        .chars()
        .any(|c| !c.is_whitespace() && !".,;:!?…«»”’\"'()]}—-*_`".contains(c))
    {
        return None;
    }
    let mut spoken = Cow::Borrowed(text);
    for (at, _) in text.match_indices("**") {
        let before = &text[..at];
        let after = &text[at + 2..];
        if before
            .trim_end()
            .ends_with(|c: char| c.is_ascii_alphanumeric() || c == ')')
            && after
                .trim_start()
                .trim_start_matches(['+', '-', '.', '('])
                .starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        if before.is_empty()
            || after.is_empty()
            || before.ends_with(char::is_whitespace) != after.starts_with(char::is_whitespace)
            || before.ends_with(['(', '[', '«'])
            || after.starts_with([',', '.', '!', '?', ':', ';', ')', ']', '»'])
        {
            // Keep byte offsets for word timing, even if the closing marker arrives later.
            spoken.to_mut().replace_range(at..at + 2, "  ");
        }
    }
    // Keep punctuation in the UI and byte positions in the alignment copy.
    for (at, _) in text.match_indices('.') {
        if internal_period(&text[..at], &text[at + 1..], true, true) {
            spoken.to_mut().replace_range(at..at + 1, " ");
        }
    }
    Some(spoken)
}

fn continues_after_period(before: &str, after: &str, finished: bool) -> bool {
    // A dot can arrive before a file extension or decimal digits. Keep ordinary
    // Russian sentences ready on the final dot without waiting for another token.
    if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c.is_lowercase())
        || (!finished && after.is_empty() && before.ends_with(|c: char| c.is_ascii_alphanumeric()))
    {
        return true;
    }
    internal_period(before, after, finished, false)
}

fn internal_period(before: &str, after: &str, finished: bool, spoken: bool) -> bool {
    let mut words = before.split_whitespace().rev();
    let word = words.next().unwrap_or_default().trim_start_matches('*');
    let previous = words.next().unwrap_or_default();
    let next = after.trim_start_matches([' ', '\t', '\u{a0}', '\u{202f}', '*']);
    let pending = next.is_empty() && !finished;
    // A single capital can be a label. Only join initials in pairs.
    let initial =
        |s: &str| s.chars().count() == 1 && s.starts_with(|c: char| matches!(c, 'А'..='Я' | 'Ё'));
    if word.split('.').all(initial) {
        if pending {
            return true;
        }
        if word.contains('.') || previous.strip_suffix('.').is_some_and(initial) {
            // shortcut: assume a preceding capitalized word is a surname until name parsing is available.
            let prior = if word.contains('.') {
                previous
            } else {
                words.next().unwrap_or_default()
            };
            return !prior.starts_with(char::is_uppercase) && next.starts_with(char::is_uppercase);
        }
        return next.split_once('.').is_some_and(|(head, _)| initial(head))
            || (!finished && initial(next));
    }
    if spoken {
        let soften = match word {
            "ул" | "кв" | "корп" | "ч" | "мин" | "сек" | "руб" | "коп" => true,
            "д" => next.starts_with(|c: char| c.is_ascii_digit()),
            _ => false,
        };
        if !soften || next.len() == after.len() {
            return false;
        }
    }
    match word {
        "г" if previous.ends_with(|c: char| c.is_ascii_digit()) => {
            pending || next.starts_with(char::is_lowercase)
        }
        "г" | "ул" | "пр" | "пл" => pending || next.starts_with(char::is_alphabetic),
        "т" => pending || next.starts_with(['е', 'д', 'п']),
        "рис" | "кв" | "корп" => pending || next.starts_with(|c: char| c.is_ascii_digit()),
        "е" | "д" | "п" | "т.е" | "т.д" | "т.п" | "см" | "напр" | "руб" | "коп" | "мин" | "сек"
        | "ч" => pending || next.starts_with(|c: char| c.is_lowercase() || c.is_ascii_digit()),
        _ => false,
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
        if character == '.' && continues_after_period(&text[..index], &text[index + 1..], finished)
        {
            continue;
        }
        if character == '?'
            && text[..index]
                .split_whitespace()
                .next_back()
                .is_some_and(|word| word.contains("://"))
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
    #[test]
    fn captions_follow_onsets_and_fall_back_to_whole_words() {
        let phrase = "Лекс видит кэш.";
        assert_eq!(&phrase[..caption_end(phrase, 0, None, None)], "Лекс");
        assert_eq!(
            &phrase[..caption_end(phrase, 700, Some(1500), None)],
            "Лекс видит"
        );
        assert_eq!(
            &phrase[..caption_end(phrase, 1000, Some(1500), Some("Лекс".len()))],
            "Лекс"
        );
        assert_eq!(
            caption_end(phrase, 1, None, Some(phrase.len() - 1)),
            phrase.len()
        );
        assert_eq!(
            caption_end("В 12:30", 800, Some(700), None),
            "В 12:30".len()
        );
    }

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
    fn spoken_text_keeps_file_names_urls_and_abbreviations_together() {
        for sentence in [
            "Файл называется Cargo.toml.",
            "Читайте на https://example.org/find?q=lex.",
            "Это пояснение, т. е. подсказка.",
            "Подробности см. в тексте.",
            "Откройте рис. 2 для примера.",
            "Отправьте письмо в г. Омск.",
            "Список дел и т. д.",
            "Длина равна 20 см.",
            "Цена составила 15 руб. 30 коп.",
            "Цена составила 15 руб.\u{a0}30 коп.",
            "Сумма равна 15 **руб.**\u{202f}30 коп.",
            "Осталось **2 мин. 10 сек.** до конца.",
            "Осталось 2 мин. 10 сек. до конца.",
            "Это было в 2024 г.",
        ] {
            let text = format!("{sentence} Затем продолжим.");
            for (end, _) in text.char_indices() {
                if let Some(count) = speech_chunk(&text[..end], false) {
                    assert_eq!(&text[..count], sentence);
                }
            }
            assert_eq!(speech_chunk(&text, false), Some(sentence.len()));
            assert_eq!(speech_chunk(&text, true), Some(sentence.len()));
            assert_eq!(speech_chunk(sentence, true), Some(sentence.len()));
        }
        let ready = "Готов обычный ответ.";
        assert_eq!(speech_chunk(ready, false), Some(ready.len()));
        assert_eq!(
            speech_chunk(&format!("{ready}Дальше."), true),
            Some(ready.len())
        );
    }

    #[test]
    fn streamed_initials_and_measurements_keep_caption_positions() {
        for sentence in [
            "Эту книгу написал А. С. Пушкин.",
            "Автор текста А.С. Пушкин.",
            "Автор текста А.\u{a0}С.\u{202f}Пушкин.",
            "Работы начались в 2024 г. после проверки.",
            "Перерыв продлится 2 ч. 15 мин. до старта.",
            "Мы живём на ул. Лесной в д. 8 кв. 12.",
            "Цена составила 20 руб. 30 коп.",
            "Живу в г.Москве на ул.Лесной.",
            "Я помог им.",
            "Автор — Пушкин А. С.",
            "Автор — Пушкин А.С.",
        ] {
            let reply = format!("{sentence} Далее ещё фраза.");
            for (end, _) in reply.char_indices() {
                if let Some(n) = speech_chunk(&reply[..end], false) {
                    assert_eq!(&reply[..n], sentence);
                }
            }
            assert_eq!(speech_chunk(&reply, true), Some(sentence.len()));
            let spoken = speech_text(sentence).unwrap();
            assert_eq!(spoken.len(), sentence.len());
            assert!(spoken.ends_with('.'));
        }
        assert_eq!(
            speech_text("Это текст А. С. Пушкина.").unwrap(),
            "Это текст А  С  Пушкина."
        );
        assert_eq!(
            speech_text("Ещё 2 ч. 15 мин. до старта.").unwrap(),
            "Ещё 2 ч  15 мин  до старта."
        );
        for text in [
            "Пример 12.34 и 1.5.",
            "В 2024 г. прошёл год.",
            "Это т. е. пример.",
            "Файл ул.txt.",
            "Адрес https://example.org.",
            "Файл Cargo.toml.",
            "Это 2024 г.",
            "Ответ А. Затем Б.",
        ] {
            assert_eq!(speech_text(text).as_deref(), Some(text));
        }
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
    fn spoken_bold_preserves_caption_offsets_and_arithmetic() {
        for raw in [
            "**Ответ готов.",
            "Это **очень важно** сейчас.",
            "Это **важно:** сохраните файл.",
            "Сравните (**пример**), затем **итог**.",
            "** Затем ещё.",
        ] {
            let spoken = speech_text(raw).unwrap();
            assert_eq!(spoken, raw.replace("**", "  "));
            assert_eq!(spoken.find("готов"), raw.find("готов"));
            assert_eq!(spoken.len(), raw.len());
        }
        let math = "Пример: 2**3, 2 ** 3, 2**(3 + 4), 2** 3, 2 **3, 2**.5 или x**-2.";
        assert_eq!(speech_text(math).as_deref(), Some(math));
    }

    #[test]
    fn spoken_punctuation_finishes_without_an_extra_voice_request() {
        let now = Instant::now();
        assert_eq!(speech_text(" 3 ").as_deref(), Some("3"));
        assert_eq!(speech_text(" + ").as_deref(), Some("+"));
        assert_eq!(speech_text("!» Дальше.").as_deref(), Some("!» Дальше."));
        for tail in ["..", "»", "?!", "!»", "…", "  ", "**", "__", "```", "**."] {
            let mut speech = Utterance::<Fake>::new(true, now);
            let mut echo = now;
            let first = "Ответ готов.";
            let text = format!("{first}{tail}");
            assert!(!speech
                .poll(
                    first,
                    false,
                    &mut echo,
                    |_| panic!(),
                    |chunk, _| {
                        assert_eq!(chunk, first);
                        Ok(fake(Rc::new(Cell::new(true))))
                    },
                )
                .unwrap());
            assert!(speech
                .poll(
                    &text,
                    true,
                    &mut echo,
                    |_| Ok(()),
                    |chunk, _| panic!("unexpected voice request for {chunk:?}"),
                )
                .unwrap());
            assert_eq!(speech.visible_len(&text), text.len());
        }
    }

    #[test]
    fn prepared_clause_survives_generation_finishing_during_playback() {
        let now = Instant::now();
        let mut echo = now;
        let mut speech = Utterance::<Fake>::new(true, now);
        let first = "Это первый фрагмент.";
        let clause = " Когда процессор получает запрос,";
        let tail = " он проверяет кэш.";
        let partial = format!("{first}{clause} он");
        let text = format!("{first}{clause}{tail}");
        let done = Rc::new(Cell::new(false));
        speech
            .poll(
                &partial,
                false,
                &mut echo,
                |_| Ok(()),
                |chunk, prepared| {
                    assert!(prepared.is_none());
                    assert_eq!(chunk, first);
                    Ok(fake(done.clone()))
                },
            )
            .unwrap();
        let pending = &partial[speech.offset..];
        let count = speech_chunk(pending, false).unwrap();
        assert_eq!(&pending[..count], clause);
        let clause_done = Rc::new(Cell::new(false));
        speech.prepared = Some((pending[..count].to_owned(), Some(fake(clause_done.clone()))));
        done.set(true);
        speech
            .poll(
                &text,
                true,
                &mut echo,
                |_| Ok(()),
                |chunk, prepared| {
                    assert_eq!(chunk, clause.trim());
                    Ok(prepared.expect("prepared audio must be reused"))
                },
            )
            .unwrap();
        assert_eq!(speech.visible_len(&text), first.len());
        assert_eq!(&text[speech.offset..], tail);
        assert!(!speech
            .poll(&text, true, &mut echo, |_| panic!(), |_, _| panic!())
            .unwrap());
        assert_eq!(speech.visible_len(&text), first.len() + clause.len());
        assert_eq!(&text[speech.offset..], tail);
        clause_done.set(true);
        speech
            .poll(
                &text,
                true,
                &mut echo,
                |_| panic!(),
                |chunk, prepared| {
                    assert!(prepared.is_none());
                    assert_eq!(chunk, tail.trim());
                    Ok(fake(done.clone()))
                },
            )
            .unwrap();
        assert_eq!(speech.visible_len(&text), first.len() + clause.len());
        assert!(speech
            .poll(&text, true, &mut echo, |_| panic!(), |_, _| panic!())
            .unwrap());
        assert_eq!(speech.visible_len(&text), text.len());
    }

    #[test]
    fn failed_or_stale_preparation_keeps_normal_sentence_boundaries() {
        let now = Instant::now();
        let mut echo = now;
        let text = "Когда процессор получает запрос, он проверяет кэш.";
        for previous in [
            ("Когда процессор получает запрос,", None),
            (
                "Если процессор получает запрос,",
                Some(fake(Rc::new(Cell::new(false)))),
            ),
        ] {
            let mut speech = Utterance::<Fake>::new(true, now);
            speech.prepared = Some((previous.0.into(), previous.1));
            speech
                .poll(
                    text,
                    true,
                    &mut echo,
                    |_| panic!(),
                    |chunk, prepared| {
                        assert_eq!(chunk, text);
                        assert!(prepared.is_none());
                        Ok(fake(Rc::new(Cell::new(false))))
                    },
                )
                .unwrap();
            assert!(speech.prepared.is_none());
        }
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
                    |chunk, _| {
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
            .poll("текст", false, &mut echo, |_| panic!(), |_, _| panic!())
            .unwrap());
        assert!(speech
            .poll("текст", true, &mut echo, |_| panic!(), |_, _| panic!())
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
                |_, _| {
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
                |_, _| panic!()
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
                |_, _| panic!()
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
                |_, _| Err(io::Error::other("device missing").into())
            )
            .unwrap());
        assert_eq!(speech.failure.as_deref(), Some("device missing"));
        assert!(speech
            .poll(
                "Готовая первая фраза. Новый текст.",
                true,
                &mut echo,
                |_| panic!(),
                |_, _| panic!()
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
                |_, _| Ok(fake(Rc::new(Cell::new(false)))),
            )
            .unwrap();
        assert!(speech
            .poll(
                "Первая фраза.",
                true,
                &mut echo,
                |_| Err(io::Error::other("UI event failed").into()),
                |_, _| panic!()
            )
            .is_err());
        assert!(speech.failure.is_none());
    }
    #[test]
    #[ignore = "requires isolated Piper assets, no output device"]
    fn windows_preload_streaming_voice_cancels_without_playback() -> AudioResult<()> {
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let piper = Piper::open(
            &assets.join("runtime/piper/piper.exe"),
            &assets.join("models/piper/ru_RU-denis-medium.onnx"),
        )?;
        let mut service = Service::new(Some(&piper));
        for enabled in [false, true, true] {
            service.set_enabled(enabled);
            service.begin(Instant::now())?;
            service.poll(" ", false, |_| panic!())?;
            assert!(service.preload.is_none());
            for text in ["Лёд", "Лёд плавает"] {
                assert_eq!(speech_chunk(text, false), None);
                service.poll(text, false, |_| panic!())?;
                assert_eq!(matches!(service.preload, Some(Ok(_))), enabled);
            }
            service.stop();
            assert!(service.preload.is_none());
        }
        Ok(())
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

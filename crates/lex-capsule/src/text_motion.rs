//! Motion for actual Lex dictation and answer events, using the reference springs.
use std::time::{Duration, Instant};

use crate::motion::Spring;

pub(super) const PROMPT_SPRING: (f32, f32) = (420., 34.);
const PILL_SPRING: (f32, f32) = (240., 24.);
// Once real text arrives, overlap expansion and text reveal. A voice
// answer may already be speaking while the preview is revealing.
const OPEN: Duration = Duration::from_millis(100);
const SHOW_TEXT: Duration = Duration::from_millis(185);
const CORRECTION_STAGGER: Duration = Duration::from_millis(35);
const CORRECTION_DURATION: Duration = Duration::from_millis(530);

pub(super) struct AnswerReveal {
    thinking: bool,
    reveal: Option<Instant>,
    pub width: Spring,
    pub height: Spring,
    pub text: Spring,
}

impl AnswerReveal {
    pub fn new() -> Self {
        Self {
            thinking: false,
            reveal: None,
            width: Spring::new(64., PILL_SPRING.0, PILL_SPRING.1),
            height: Spring::new(40., PILL_SPRING.0, PILL_SPRING.1),
            text: Spring::new(0., 260., 28.),
        }
    }

    pub fn running(&self) -> bool {
        self.reveal.is_some()
            || self.width.running()
            || self.height.running()
            || self.text.running()
    }

    pub fn update(
        &mut self,
        thinking: bool,
        answer_height: Option<f32>,
        now: Instant,
        dt: f32,
        reduced: bool,
    ) {
        if let Some(height) = answer_height {
            if self.thinking && !reduced {
                self.reveal = Some(now);
            }
            let wait = self
                .reveal
                .filter(|_| !reduced)
                .map_or(SHOW_TEXT, |start| now.saturating_duration_since(start));
            if wait >= OPEN {
                self.width.aim(356.);
                self.height.aim(height);
            }
            if wait >= SHOW_TEXT {
                self.text.aim(1.);
                self.reveal = None;
            }
        } else {
            self.reveal = None;
            self.width.aim(64.);
            self.height.aim(40.);
            self.text.aim(0.);
        }
        self.thinking = thinking && answer_height.is_none();
        for spring in [&mut self.width, &mut self.height, &mut self.text] {
            spring.advance(dt, reduced);
        }
    }
}

pub(super) struct Correction {
    pub before: String,
    pub prefix: String,
    pub after: String,
    pub suffix: String,
    start: Instant,
    land: Spring,
}

impl Correction {
    pub fn new(previous: &str, next: &str, now: Instant) -> Option<Self> {
        if previous.trim().is_empty() || previous == next {
            return None;
        }
        let mut prefix = 0;
        let mut suffix = 0;
        // Keep complete shared words still. Long phrases retain their wrap.
        if previous.chars().count().max(next.chars().count()) <= 42 {
            for ((_, old), (i, new)) in previous.char_indices().zip(next.char_indices()) {
                if old != new {
                    break;
                }
                if new.is_whitespace() {
                    prefix = i + new.len_utf8();
                }
            }
            let mut count = 0;
            for (old, new) in previous[prefix..]
                .chars()
                .rev()
                .zip(next[prefix..].chars().rev())
            {
                if old != new {
                    break;
                }
                count += new.len_utf8();
                if new.is_whitespace() {
                    suffix = count;
                }
            }
        }
        Some(Self {
            before: previous[prefix..previous.len() - suffix].to_owned(),
            prefix: next[..prefix].to_owned(),
            after: next[prefix..next.len() - suffix].to_owned(),
            suffix: next[next.len() - suffix..].to_owned(),
            start: now,
            land: Spring::new(-10., 300., 2. * 0.9 * 300_f32.sqrt()),
        })
    }

    pub fn update(&mut self, now: Instant, dt: f32, reduced: bool) -> Option<(f32, f32, f32, f32)> {
        let elapsed = now.saturating_duration_since(self.start);
        if reduced || elapsed >= CORRECTION_DURATION {
            return None;
        }
        let seconds = elapsed.as_secs_f32();
        let incoming = (elapsed.saturating_sub(CORRECTION_STAGGER).as_secs_f32() * 7.).min(1.);
        if incoming != 0. {
            self.land.aim(0.);
            self.land.advance(dt, false);
        }
        Some((
            96. * seconds * seconds,
            (1. - seconds * 4.).max(0.),
            self.land.value,
            incoming,
        ))
    }
}

pub(super) fn prompt_height(text: &str) -> f32 {
    // Approximate the 330-DIP measure at 14 DIP Inter. Clamp the overlay to
    // three lines, then let its native Text element elide remaining content.
    let mut lines = 1;
    let mut used = 0;
    for (index, paragraph) in text.lines().enumerate() {
        if index > 0 {
            lines += 1;
            used = 0;
        }
        for word in paragraph.split_whitespace() {
            let width = word.chars().count();
            if used != 0 && used + 1 + width > 43 {
                lines += 1;
                used = 0;
            }
            used += width + usize::from(used != 0);
            if used > 43 {
                lines += (used - 1) / 43;
                used = (used - 1) % 43 + 1;
            }
        }
    }
    32. + 16. * (lines.min(3) - 1) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_use_shared_edges_and_unicode_boundaries() {
        let change =
            Correction::new("Лекс, стейк белый?", "Лекс, снег белый?", Instant::now()).unwrap();
        assert_eq!(
            (
                change.prefix.as_str(),
                change.before.as_str(),
                change.after.as_str(),
                change.suffix.as_str()
            ),
            ("Лекс, ", "стейк", "снег", " белый?")
        );
        assert!(Correction::new("", "Лекс", Instant::now()).is_none());
        let changed = Correction::new(
            "Да, был дождь сегодня.",
            "Нет, был снег сегодня.",
            Instant::now(),
        )
        .unwrap();
        assert_eq!(changed.suffix, " сегодня.");
    }

    #[test]
    fn prompt_expands_and_reversal_preserves_its_position() {
        assert_eq!(prompt_height("Первая строка"), 32.);
        assert_eq!(prompt_height("Первая строка\nВторая строка"), 48.);
        assert_eq!(prompt_height(&"длинный текст ".repeat(40)), 64.);
        let mut spring = Spring::new(0., PROMPT_SPRING.0, PROMPT_SPRING.1);
        spring.aim(64.);
        spring.advance(1. / 60., false);
        let middle = spring.value;
        spring.aim(32.);
        assert_eq!(spring.value, middle);
        spring.advance(0., true);
        assert_eq!(spring.value, 32.);
    }

    #[test]
    fn answer_merges_only_when_thinking_and_reduced_motion_snaps() {
        let now = Instant::now();
        let mut reveal = AnswerReveal::new();
        reveal.update(true, None, now, 1. / 60., false);
        reveal.update(
            false,
            Some(48.),
            now + Duration::from_millis(100),
            1. / 60.,
            false,
        );
        assert_eq!(reveal.width.value, 64.);
        assert_eq!(reveal.text.value, 0.);
        reveal.update(
            false,
            Some(48.),
            now + Duration::from_millis(300),
            1. / 60.,
            false,
        );
        assert!(reveal.width.value > 64.);
        assert!(reveal.text.value > 0.);
        reveal.update(false, None, now + Duration::from_millis(900), 0., true);
        reveal.update(false, Some(64.), now + Duration::from_millis(950), 0., true);
        assert_eq!(reveal.width.value, 356.);
        assert_eq!(reveal.text.value, 1.);
    }
}

//! Capsule feedback priority, independent of rendering and audio execution.
use crate::VoiceState;
use std::time::{Duration, Instant};
const RESULT_TIME: Duration = Duration::from_secs(5);
const WARNING_TIME: Duration = Duration::from_secs(10);
const CANCELLATION_LABEL: &str = "Отмена";
#[derive(Default)]
pub(super) struct Feedback {
    result: Option<(VoiceState, String, Instant)>,
    warning: Option<(String, Instant)>,
}
impl Feedback {
    pub fn warn(&mut self, text: &str, now: Instant) {
        if text.is_empty() {
            return;
        }
        let until = now + WARNING_TIME;
        self.warning = Some((text.into(), until));
        if let Some((_, _, end)) = &mut self.result {
            *end = (*end).max(until + RESULT_TIME);
        }
    }
    pub fn result(&mut self, state: VoiceState, text: &str, now: Instant) {
        let text = if state == VoiceState::Cancelled {
            self.warning = None;
            CANCELLATION_LABEL
        } else {
            text
        };
        let until = self
            .warning
            .as_ref()
            .map_or(now, |(_, until)| *until)
            .max(now);
        self.result = Some((state, text.into(), until + RESULT_TIME));
    }
    pub fn state_changed(&mut self, state: VoiceState) {
        if state != VoiceState::Idle {
            self.result = None;
        }
        if matches!(
            state,
            VoiceState::Wake
                | VoiceState::Listening
                | VoiceState::Recognizing
                | VoiceState::Thinking
                | VoiceState::Executing
                | VoiceState::Speaking
                | VoiceState::Cancelled
        ) {
            self.warning = None;
        }
    }
    pub fn clear(&mut self) {
        self.result = None;
        self.warning = None;
    }
    pub fn warning(&self) -> bool {
        self.warning.is_some()
    }
    pub fn visible(&self) -> bool {
        self.result.is_some() || self.warning()
    }
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self
            .result
            .as_ref()
            .is_some_and(|(_, _, until)| now >= *until)
        {
            self.result = None;
            changed = true;
        }
        if self
            .warning
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.warning = None;
            changed = true;
        }
        changed
    }
    pub fn caption(&self, state: VoiceState) -> (VoiceState, &str) {
        if let Some((text, _)) = &self.warning {
            return (VoiceState::Error, text);
        }
        if state == VoiceState::Idle {
            return self
                .result
                .as_ref()
                .map_or((VoiceState::Idle, ""), |(state, text, _)| {
                    (*state, text.as_str())
                });
        }
        (
            state,
            match state {
                VoiceState::Wake => "Лекс услышал обращение",
                VoiceState::Listening => "Слушает",
                VoiceState::Recognizing => "Распознаёт",
                VoiceState::Thinking => "Думает",
                VoiceState::Executing => "Выполняет",
                VoiceState::Speaking => "Отвечает",
                VoiceState::Success => "Готово",
                VoiceState::Error => "Ошибка",
                VoiceState::Cancelled => CANCELLATION_LABEL,
                VoiceState::Idle => "",
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VoiceState;
    use std::time::{Duration, Instant};
    #[test]
    fn warning_is_visible_while_thinking_and_survives_success_in_same_tick() {
        let now = Instant::now();
        let mut feedback = Feedback::default();
        feedback.warn("Нет озвучивания", now);
        assert_eq!(
            feedback.caption(VoiceState::Thinking),
            (VoiceState::Error, "Нет озвучивания")
        );
        feedback.result(VoiceState::Success, "Громкость 100%", now);
        assert_eq!(
            feedback.caption(VoiceState::Idle),
            (VoiceState::Error, "Нет озвучивания")
        );
        assert!(feedback.visible());
        feedback.expire(now + Duration::from_secs(10));
        assert_eq!(
            feedback.caption(VoiceState::Idle),
            (VoiceState::Success, "Громкость 100%")
        );
        feedback.expire(now + Duration::from_secs(15));
        assert!(!feedback.visible());
    }
    #[test]
    fn new_input_and_manual_hide_dismiss_warning_without_blocking_controls() {
        let now = Instant::now();
        let mut feedback = Feedback::default();
        for state in [
            VoiceState::Wake,
            VoiceState::Listening,
            VoiceState::Thinking,
            VoiceState::Cancelled,
        ] {
            feedback.warn("Нет озвучивания", now);
            feedback.state_changed(state);
            assert!(!feedback.visible());
        }
        feedback.warn("Нет озвучивания", now);
        feedback.clear();
        assert!(!feedback.visible());
    }
    #[test]
    fn completed_answer_is_not_lost_when_warning_arrives_later() {
        let now = Instant::now();
        let mut feedback = Feedback::default();
        feedback.result(VoiceState::Idle, "Полный ответ", now);
        feedback.warn("Нет озвучивания", now + Duration::from_secs(1));
        feedback.expire(now + Duration::from_secs(11));
        assert_eq!(
            feedback.caption(VoiceState::Idle),
            (VoiceState::Idle, "Полный ответ")
        );
    }
}

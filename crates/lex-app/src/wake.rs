use std::{collections::VecDeque, path::Path};

use lex_audio::{
    speech::{wave_frames, Event, Speech, FRAME},
    AudioResult, Vosk,
};
use serde::Serialize;

const COMMAND_MS: u64 = 140;

pub struct Wake<'a> {
    model: &'a Vosk,
    detector: Speech<'a>,
    buffered: VecDeque<[i16; FRAME]>,
    onset_ms: Option<u64>,
    preview: bool,
    completed: String,
    preview_end_ms: Option<u64>,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WakeEvent {
    Preview {
        #[serde(skip)]
        partial: String,
    },
    Partial {
        text: String,
    },
    Rejected,
    Matched {
        text: String,
        #[serde(skip)]
        vad_tail_ms: u64,
        #[serde(skip)]
        command_reused: bool,
        #[serde(skip)]
        preview_only: bool,
        #[serde(skip)]
        command_offset: Option<usize>,
        #[serde(skip)]
        pcm: Vec<i16>,
    },
}

impl<'a> Wake<'a> {
    pub fn new(model: &'a Vosk) -> AudioResult<Self> {
        Ok(Self {
            model,
            detector: Speech::wake(model)?,
            buffered: VecDeque::with_capacity(760),
            onset_ms: None,
            preview: false,
            completed: String::new(),
            preview_end_ms: None,
        })
    }

    pub fn reset(&mut self) {
        self.detector.reset();
        self.clear();
    }

    fn clear(&mut self) {
        self.buffered.clear();
        self.onset_ms = None;
        self.preview = false;
        self.completed.clear();
        self.preview_end_ms = None;
    }

    pub fn feed(
        &mut self,
        pcm: &[i16; FRAME],
        command: &mut Speech<'_>,
    ) -> AudioResult<Option<WakeEvent>> {
        // Retain at most one utterance, including enough leading frames for Vosk timestamps.
        if self.buffered.len() == 760 {
            self.buffered.pop_front();
        }
        self.buffered.push_back(*pcm);
        for event in self.detector.feed(pcm)? {
            match event {
                Event::SpeechStart { onset_ms, .. } => self.onset_ms = Some(onset_ms),
                Event::Partial { wake_end_ms, .. }
                    if !self.preview && self.matches(wake_end_ms) =>
                {
                    self.preview = true;
                    self.preview_end_ms = wake_end_ms;
                    command.reset();
                    let from = self
                        .detector
                        .audio_ms()
                        .saturating_sub(self.buffered.len() as u64 * 20);
                    let start = wake_end_ms.expect("matched wake boundary");
                    let skip = (start.saturating_sub(from) / 20) as usize;
                    let mut partial = String::new();
                    for frame in self.buffered.iter().skip(skip) {
                        for event in command.feed(frame)? {
                            match event {
                                Event::Partial { text, .. } => partial = text,
                                Event::Final { text, .. } => append(&mut self.completed, &text),
                                Event::SpeechStart { .. } => {}
                            }
                        }
                    }
                    return Ok(Some(WakeEvent::Preview { partial }));
                }
                Event::Final {
                    wake_end_ms,
                    last_active_ms,
                    audio_ms,
                    ..
                } => {
                    let final_end = wake_end_ms.filter(|_| self.matches(wake_end_ms));
                    let end = final_end
                        .or_else(|| continuation_boundary(self.preview_end_ms, last_active_ms));
                    let result = if let Some(end) = end {
                        let mut text = String::new();
                        let has_command = last_active_ms.saturating_sub(end) >= COMMAND_MS;
                        let from = audio_ms.saturating_sub(self.buffered.len() as u64 * 20);
                        // Retain the end of the wake word to avoid clipping the first command phoneme.
                        let command_offset = has_command.then(|| {
                            (end.saturating_sub(from).saturating_sub(60) / 20) as usize * FRAME
                        });
                        let command_reused = has_command && self.preview_end_ms == Some(end);
                        if command_reused {
                            text = std::mem::take(&mut self.completed);
                            for event in command.feed(pcm)? {
                                if let Event::Final { text: part, .. } = event {
                                    append(&mut text, &part);
                                }
                            }
                            append(&mut text, &command.finish_now()?);
                        } else if has_command {
                            command.reset();
                            let from = self
                                .detector
                                .audio_ms()
                                .saturating_sub(self.buffered.len() as u64 * 20);
                            // Cut at the wake word boundary, retaining the command in the same breath.
                            let skip = (end.saturating_sub(from) / 20) as usize;
                            for frame in self.buffered.iter().skip(skip) {
                                for event in command.feed(frame)? {
                                    if let Event::Final { text: part, .. } = event {
                                        append(&mut text, &part);
                                    }
                                }
                            }
                            append(&mut text, &command.finish_now()?);
                        }
                        let pcm: Vec<_> = self.buffered.iter().flatten().copied().collect();
                        // A suffix of a single word like «лексика» can sound like a short command.
                        let after_ms = if has_command {
                            last_active_ms
                                .saturating_sub(from)
                                .saturating_sub(COMMAND_MS)
                        } else {
                            0
                        };
                        if text.split_whitespace().nth(1).is_none()
                            && self.model.confusable_wake(&pcm, after_ms)?
                        {
                            Some(WakeEvent::Rejected)
                        } else {
                            Some(WakeEvent::Matched {
                                text,
                                vad_tail_ms: audio_ms.saturating_sub(last_active_ms),
                                command_reused,
                                preview_only: final_end.is_none(),
                                command_offset,
                                pcm,
                            })
                        }
                    } else if self.preview {
                        Some(WakeEvent::Rejected)
                    } else {
                        None
                    };
                    self.clear();
                    return Ok(result);
                }
                _ => {}
            }
        }
        // The wake detector validates the prefix. Decode the remainder for the
        // preview only; final confirmation and command dispatch still use Whisper.
        if self.preview {
            for event in command.feed(pcm)? {
                match event {
                    Event::Partial { mut text, .. } => {
                        if !self.completed.is_empty() {
                            let mut full = self.completed.clone();
                            append(&mut full, &text);
                            text = full;
                        }
                        return Ok(Some(WakeEvent::Partial { text }));
                    }
                    Event::Final { text, .. } => append(&mut self.completed, &text),
                    Event::SpeechStart { .. } => {}
                }
            }
        }
        if self.onset_ms.is_none() && self.buffered.len() > 12 {
            self.buffered.pop_front();
        }
        Ok(None)
    }

    fn matches(&self, end_ms: Option<u64>) -> bool {
        self.onset_ms
            .zip(end_ms)
            .is_some_and(|(onset, end)| end > onset && end - onset <= 950)
    }
}

// The preview was already checked against the onset. A changed final segmentation
// can be retried with the whole utterance, but only if it contains a continuation.
fn continuation_boundary(preview: Option<u64>, last_active_ms: u64) -> Option<u64> {
    preview.filter(|end| last_active_ms.saturating_sub(*end) >= COMMAND_MS)
}

pub fn append(output: &mut String, part: &str) {
    if !part.is_empty() {
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(part);
    }
}

pub fn replay(model: &Vosk, wav: &Path) -> AudioResult<Vec<WakeEvent>> {
    let mut wake = Wake::new(model)?;
    let mut command = Speech::new(model)?;
    let mut events = Vec::new();
    for frame in wave_frames(wav)? {
        if let Some(event) = wake.feed(&frame, &mut command)? {
            events.push(event);
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::continuation_boundary;

    #[test]
    fn valid_preview_survives_final_segmentation_only_with_continuation() {
        assert_eq!(continuation_boundary(Some(380), 710), Some(380));
        assert_eq!(continuation_boundary(Some(380), 500), None);
        assert_eq!(continuation_boundary(None, 710), None);
    }
}

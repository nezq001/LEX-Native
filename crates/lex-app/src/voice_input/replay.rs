use super::frame_has_voice;
use lex_audio::{
    speech::{wave_frames, FRAME},
    AudioResult,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};
pub(crate) struct Replay {
    pub frames: std::vec::IntoIter<[i16; FRAME]>,
    next: Option<Instant>,
    pub finished: bool,
    pub ptt: bool,
    pub speech_end_remaining: Option<usize>,
}

impl Replay {
    pub fn open(path: &Path, ptt: bool) -> AudioResult<Self> {
        let mut frames = wave_frames(path)?;
        // Align benchmark timestamps with the final active frame of the fixture.
        let speech_end = frames.iter().rposition(frame_has_voice);
        if ptt {
            if let Some(end) = speech_end {
                // Let quiet final consonants reach the recognizer before the fixture releases PTT.
                frames.truncate(end + 11);
            }
        }
        let speech_end_remaining = speech_end.map(|end| frames.len() - end - 1);
        Ok(Self {
            frames: frames.into_iter(),
            next: None,
            finished: false,
            ptt,
            speech_end_remaining,
        })
    }

    pub fn frame(&mut self, now: Instant, model_ready: bool) -> Option<[i16; FRAME]> {
        if !model_ready || self.finished {
            return None;
        }
        let next = self.next.get_or_insert(now + Duration::from_secs(3));
        if now < *next {
            return None;
        }
        *next += Duration::from_millis(20);
        let frame = self.frames.next();
        self.finished = frame.is_none();
        frame
    }
}

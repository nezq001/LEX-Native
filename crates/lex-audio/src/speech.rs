use crate::{vosk::Decoder, AudioResult, Vosk};
use serde::Serialize;
use std::{collections::VecDeque, time::Instant};

pub const SAMPLE_RATE: u32 = 16000;
pub const FRAME: usize = 320;
const FRAME_MS: u64 = 20;
const START_FRAMES: u32 = 3;
const END_FRAMES: u32 = 21;
const DICTATION_END_FRAMES: u32 = 40;
const MAX_FRAMES: u32 = 750;
const PREROLL: usize = 12;

#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    SpeechStart {
        onset_ms: u64,
        detected_ms: u64,
    },
    Partial {
        text: String,
        #[serde(skip)]
        wake_end_ms: Option<u64>,
        audio_ms: u64,
    },
    Final {
        text: String,
        #[serde(skip)]
        wake_end_ms: Option<u64>,
        last_active_ms: u64,
        audio_ms: u64,
        finalize_ms: u64,
    },
}

pub struct Speech<'a> {
    decoder: Decoder<'a>,
    buffered: VecDeque<[i16; FRAME]>,
    frames: u64,
    voiced: u32,
    silence: u32,
    active: u32,
    noise: f64,
    previous: String,
    segments: Vec<String>,
    fed_frames: u64,
    decoder_origin_ms: i64,
    wake_end_ms: Option<u64>,
}

impl<'a> Speech<'a> {
    pub fn new(model: &'a Vosk) -> AudioResult<Self> {
        Ok(Self::with_decoder(model.decoder()?))
    }

    pub fn wake(model: &'a Vosk) -> AudioResult<Self> {
        Ok(Self::with_decoder(model.wake_decoder()?))
    }

    fn with_decoder(decoder: Decoder<'a>) -> Self {
        Self {
            decoder,
            buffered: VecDeque::with_capacity(PREROLL),
            frames: 0,
            voiced: 0,
            silence: 0,
            active: 0,
            noise: 0.002,
            previous: String::new(),
            segments: Vec::new(),
            fed_frames: 0,
            decoder_origin_ms: 0,
            wake_end_ms: None,
        }
    }

    pub fn reset(&mut self) {
        self.decoder.reset();
        self.buffered.clear();
        self.voiced = 0;
        self.silence = 0;
        self.active = 0;
        self.previous.clear();
        self.segments.clear();
        self.wake_end_ms = None;
    }

    pub fn audio_ms(&self) -> u64 {
        self.frames * FRAME_MS
    }

    fn wake_time(&self, decoder_ms: Option<u64>) -> Option<u64> {
        decoder_ms.and_then(|ms| (ms as i64 + self.decoder_origin_ms).try_into().ok())
    }

    pub fn finish_now(&mut self) -> AudioResult<String> {
        let text = if self.active > 0 {
            self.finish_utterance()?.0
        } else {
            String::new()
        };
        self.reset();
        Ok(text)
    }

    fn finish_utterance(&mut self) -> AudioResult<(String, Option<u64>)> {
        let last = self.decoder.finish()?;
        let wake = if self.segments.is_empty() {
            self.wake_time(last.wake_end_ms)
        } else {
            self.wake_end_ms
        };
        if !last.text.is_empty() {
            self.segments.push(last.text);
        }
        Ok((self.segments.join(" "), wake))
    }

    pub fn feed(&mut self, frame: &[i16; FRAME]) -> AudioResult<Vec<Event>> {
        self.feed_with_end_frames(frame, END_FRAMES)
    }

    pub fn feed_dictation(&mut self, frame: &[i16; FRAME]) -> AudioResult<Vec<Event>> {
        self.feed_with_end_frames(frame, DICTATION_END_FRAMES)
    }

    fn feed_with_end_frames(
        &mut self,
        frame: &[i16; FRAME],
        end_frames: u32,
    ) -> AudioResult<Vec<Event>> {
        self.frames += 1;
        let audio_ms = self.audio_ms();
        let rms = (frame
            .iter()
            .map(|x| (f64::from(*x) / 32768.).powi(2))
            .sum::<f64>()
            / FRAME as f64)
            .sqrt();
        let voiced = rms >= (self.noise * 3.).max(0.006);
        let mut events = Vec::new();
        if self.active == 0 {
            if self.buffered.len() == PREROLL {
                self.buffered.pop_front();
            }
            self.buffered.push_back(*frame);
            if !voiced {
                self.noise = (0.95 * self.noise + 0.05 * rms).clamp(0.001, 0.025);
                self.voiced = 0;
                return Ok(events);
            }
            self.voiced += 1;
            if self.voiced < START_FRAMES {
                return Ok(events);
            }
            self.active = 1;
            events.push(Event::SpeechStart {
                onset_ms: audio_ms - u64::from(START_FRAMES) * FRAME_MS,
                detected_ms: audio_ms,
            });
            self.decoder_origin_ms = audio_ms as i64
                - ((self.fed_frames + self.buffered.len() as u64) * FRAME_MS) as i64;
            while let Some(frame) = self.buffered.pop_front() {
                self.fed_frames += 1;
                if self.decoder.accept(&frame)? {
                    self.push_result()?;
                }
            }
            return Ok(events);
        }
        self.active += 1;
        self.silence = if voiced { 0 } else { self.silence + 1 };
        self.fed_frames += 1;
        if self.decoder.accept(frame)? {
            self.push_result()?;
        }
        if self.silence >= end_frames || self.active >= MAX_FRAMES {
            let started = Instant::now();
            let (text, wake_end_ms) = self.finish_utterance()?;
            let last_active_ms = audio_ms - u64::from(self.silence) * FRAME_MS;
            self.reset();
            events.push(Event::Final {
                text,
                wake_end_ms,
                last_active_ms,
                audio_ms,
                finalize_ms: started.elapsed().as_millis() as u64,
            });
        } else if self.active % 5 == 0 {
            let partial = self.decoder.partial()?;
            let mut text = self.segments.join(" ");
            let wake_end_ms = if self.segments.is_empty() {
                self.wake_time(partial.wake_end_ms)
            } else {
                self.wake_end_ms
            };
            if !partial.text.is_empty() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&partial.text);
            }
            if !text.is_empty() && text != self.previous {
                self.previous.clone_from(&text);
                events.push(Event::Partial {
                    text,
                    audio_ms,
                    wake_end_ms,
                });
            }
        }
        Ok(events)
    }

    fn push_result(&mut self) -> AudioResult<()> {
        let text = self.decoder.result()?;
        if !text.text.is_empty() {
            if self.segments.is_empty() {
                self.wake_end_ms = self.wake_time(text.wake_end_ms);
            }
            self.segments.push(text.text);
        }
        Ok(())
    }
}

pub fn wave_frames(path: &std::path::Path) -> AudioResult<Vec<[i16; FRAME]>> {
    let mut wave = hound::WavReader::open(path)?;
    let spec = wave.spec();
    if spec.channels != 1
        || spec.sample_rate != SAMPLE_RATE
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
        || wave.duration() > SAMPLE_RATE * 30
    {
        return Err(std::io::Error::other(
            "expected mono PCM16 WAV at 16000 Hz, at most 30 seconds",
        )
        .into());
    }
    let mut frames = Vec::new();
    let mut frame = [0; FRAME];
    let mut position = 0;
    for sample in wave.samples::<i16>() {
        frame[position] = sample?;
        position += 1;
        if position == FRAME {
            frames.push(frame);
            position = 0;
            frame = [0; FRAME];
        }
    }
    if position != 0 {
        frames.push(frame);
    }
    frames.extend(std::iter::repeat_n([0; FRAME], 25));
    Ok(frames)
}

pub fn replay(model: &Vosk, path: &std::path::Path) -> AudioResult<Vec<Event>> {
    let mut speech = Speech::new(model)?;
    let mut events = Vec::new();
    for frame in wave_frames(path)? {
        events.extend(speech.feed(&frame)?);
    }
    Ok(events)
}

//! Desktop isolates all Vosk native calls, including reset/destruction.
mod alignment;
mod native;
mod process;
use crate::AudioResult;
pub use alignment::WordTiming;
pub(crate) use native::{narrow_engine_path, Library, Recognition};
pub use process::run_worker;
use std::{
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

enum Backend {
    Native(native::Vosk),
    Process(process::Session),
}
pub struct Vosk {
    backend: Backend,
}
impl Vosk {
    /// In-process ABI retained for explicit CLI/diagnostic use.
    pub fn open(dll: &Path, model: &Path) -> AudioResult<Self> {
        Ok(Self {
            backend: Backend::Native(native::Vosk::open(dll, model)?),
        })
    }
    /// Load lazily in an owned helper; failed startup remains explicitly retryable.
    pub fn isolated(dll: &Path, model: &Path) -> Self {
        Self::isolated_cancellable(dll, model, Arc::default())
    }

    pub fn isolated_cancellable(dll: &Path, model: &Path, cancel: Arc<AtomicBool>) -> Self {
        Self {
            backend: Backend::Process(process::Session::new(dll, model, cancel)),
        }
    }
    pub fn failed(&self) -> bool {
        matches!(&self.backend, Backend::Process(session) if session.failed())
    }
    pub fn recover(&self) {
        if let Backend::Process(session) = &self.backend {
            session.recover();
        }
    }
    /// Reject an isolated candidate when the same acoustic model strongly
    /// prefers a competing word ending after `after_ms` relative to the PCM start.
    pub fn confusable_wake(&self, pcm: &[i16], after_ms: u64) -> AudioResult<bool> {
        if pcm.is_empty() || pcm.len() > 2 * 16000 {
            return Ok(false);
        }
        match &self.backend {
            Backend::Native(model) => model.confusable_wake(pcm, after_ms),
            Backend::Process(session) => session.confusable_wake(pcm, after_ms),
        }
    }
    /// Derive conservative word intervals from 16 kHz mono audio and its known text.
    /// Unsupported text or an uncertain lexical/timing match returns no alignment.
    /// This synchronous operation belongs on an owned audio worker.
    pub fn align_words(
        &self,
        pcm: &[i16],
        words: &[String],
    ) -> AudioResult<Option<Vec<WordTiming>>> {
        if !alignment::valid_request(pcm, words) {
            return Ok(None);
        }
        match &self.backend {
            Backend::Native(model) => model.align_words(pcm, words),
            Backend::Process(session) => session.align_words(pcm, words),
        }
    }
    /// Warm the owned alignment helper before PCM arrives, off the GUI thread.
    pub fn prepare_alignment(&self) -> AudioResult<()> {
        match &self.backend {
            Backend::Native(_) => Ok(()),
            Backend::Process(session) => session.prepare_alignment(),
        }
    }
    pub(crate) fn decoder(&self) -> AudioResult<Decoder<'_>> {
        self.create(false)
    }
    pub(crate) fn wake_decoder(&self) -> AudioResult<Decoder<'_>> {
        self.create(true)
    }
    fn create(&self, wake: bool) -> AudioResult<Decoder<'_>> {
        Ok(match &self.backend {
            Backend::Native(model) => Decoder::Native(if wake {
                model.wake_decoder()?
            } else {
                model.decoder()?
            }),
            Backend::Process(session) => Decoder::Process(session.decoder(wake)?),
        })
    }
}
pub(crate) enum Decoder<'a> {
    Native(native::Decoder<'a>),
    Process(process::Decoder<'a>),
}
impl Decoder<'_> {
    pub(crate) fn accept(&mut self, pcm: &[i16]) -> AudioResult<bool> {
        match self {
            Self::Native(d) => d.accept(pcm),
            Self::Process(d) => d.accept(pcm),
        }
    }
    pub(crate) fn partial(&mut self) -> AudioResult<Recognition> {
        match self {
            Self::Native(d) => d.partial(),
            Self::Process(d) => d.read(process::Phase::Partial),
        }
    }
    pub(crate) fn result(&mut self) -> AudioResult<Recognition> {
        match self {
            Self::Native(d) => d.result(),
            Self::Process(d) => d.read(process::Phase::Result),
        }
    }
    pub(crate) fn finish(&mut self) -> AudioResult<Recognition> {
        match self {
            Self::Native(d) => d.finish(),
            Self::Process(d) => d.read(process::Phase::Final),
        }
    }
    pub(crate) fn reset(&mut self) {
        match self {
            Self::Native(d) => d.reset(),
            Self::Process(d) => d.reset(),
        }
    }
}

#[cfg(test)]
mod alignment_tests {
    use super::*;

    #[test]
    fn unsupported_alignment_never_starts_a_missing_helper() {
        let model = Vosk::isolated(Path::new("missing.dll"), Path::new("missing-model"));
        assert!(model.align_words(&[], &["лекс".into()]).unwrap().is_none());
        assert!(model.align_words(&[0], &["25".into()]).unwrap().is_none());
        assert!(!model.failed());
    }

    #[test]
    #[ignore = "requires installed Vosk assets and a known 16 kHz PCM fixture"]
    fn windows_vosk_align_words_from_known_pcm() {
        let assets = std::path::PathBuf::from(
            std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("prepared Vosk assets"),
        );
        let wave = std::env::var_os("LEX_WORD_ALIGNMENT_PCM").expect("prepared phrase-0.wav");
        let mut wave = hound::WavReader::open(wave).unwrap();
        let format = wave.spec();
        assert_eq!(format.sample_rate, 16000);
        assert_eq!(format.channels, 1);
        assert_eq!(format.bits_per_sample, 16);
        assert_eq!(format.sample_format, hound::SampleFormat::Int);
        let pcm = wave
            .samples::<i16>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let model = Vosk::open(
            &assets.join("runtime/vosk/libvosk.dll"),
            &assets.join("models/vosk"),
        )
        .unwrap();
        let words: Vec<String> = "проверим окружение и зависимости затем откроем три файла"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let started = std::time::Instant::now();
        let timings = model.align_words(&pcm, &words).unwrap().unwrap();
        println!(
            "known PCM word alignment {} us",
            started.elapsed().as_micros()
        );
        assert_eq!(timings.len(), words.len());
        assert!(timings.iter().all(|word| {
            word.start_ms < word.end_ms && u64::from(word.end_ms) * 16 <= pcm.len() as u64
        }));
        assert!(timings
            .windows(2)
            .all(|words| words[0].end_ms <= words[1].start_ms));
        let wrong: Vec<String> = "привет я лекс готов помочь с настройкой проекта"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert!(model.align_words(&pcm, &wrong).unwrap().is_none());
        assert!(model.align_words(&pcm, &["25".into()]).unwrap().is_none());
        assert!(model
            .align_words(&pcm, &["несуществующеесловодляпроверки".into()])
            .unwrap()
            .is_none());
    }
}

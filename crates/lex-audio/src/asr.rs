use std::{
    fs::{self, File},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crate::AudioResult;

#[derive(Clone, Copy)]
pub enum Engine {
    Whisper,
    Parakeet,
}

#[derive(Clone, Copy)]
enum WhisperHint<'a> {
    Wake,
    UnpromptedRussian,
    AppQuestion,
    Applications(&'a str),
    RussianApplications(&'a str),
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Self::Whisper => "whisper",
            Self::Parakeet => "parakeet-int8",
        }
    }

    pub fn available(self, assets: &Path, runtime: &Path) -> bool {
        self.executable(runtime).is_file()
            && match self {
                Self::Whisper => assets.join("models/whisper-native/small-q5.bin").is_file(),
                Self::Parakeet => [
                    "encoder.int8.onnx",
                    "decoder.int8.onnx",
                    "joiner.int8.onnx",
                    "tokens.txt",
                ]
                .iter()
                .all(|name| assets.join("models/parakeet-native").join(name).is_file()),
            }
    }

    fn executable(self, runtime: &Path) -> PathBuf {
        runtime.join(match self {
            Self::Whisper => "whisper/whisper-cli.exe",
            Self::Parakeet => "parakeet/sherpa-onnx-offline.exe",
        })
    }

    pub fn recognize(self, assets: &Path, runtime: &Path, pcm: &[i16]) -> AudioResult<String> {
        Recognition::new(assets, runtime).recognize(self, pcm)
    }

    pub fn recognize_short_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
    ) -> AudioResult<String> {
        Recognition::new(assets, runtime).recognize_short_whisper(pcm)
    }

    pub fn recognize_medium_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
    ) -> AudioResult<String> {
        Recognition::new(assets, runtime).recognize_medium_whisper(pcm)
    }

    pub fn recognize_russian_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
    ) -> AudioResult<String> {
        Recognition::new(assets, runtime).recognize_russian_whisper(pcm)
    }

    /// Bounded, fixed-language pass for an already detected Russian follow-up.
    pub fn recognize_russian_followup(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
        prompt: &str,
    ) -> AudioResult<String> {
        Recognition::new(assets, runtime).recognize_russian_followup(pcm, prompt)
    }

    pub fn recognize_multilingual_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
        app_names: &str,
    ) -> AudioResult<String> {
        Recognition::new(assets, runtime).recognize_multilingual_whisper(pcm, app_names)
    }

    fn recognize_with_context(
        self,
        request: &Recognition<'_>,
        pcm: &[i16],
        context: Option<u16>,
        hint: WhisperHint<'_>,
    ) -> AudioResult<String> {
        request.check_cancelled()?;
        let assets = request.assets;
        let runtime = request.runtime;
        if pcm.len() < 1600 || !pcm.iter().any(|sample| sample.unsigned_abs() > 500) {
            return Ok(String::new());
        }
        let directory = Scratch::new()?;
        let wave = directory.0.join("audio.wav");
        let mut writer = hound::WavWriter::create(
            &wave,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )?;
        for &sample in pcm {
            writer.write_sample(sample)?;
        }
        writer.finalize()?;
        let executable = self.executable(runtime);
        let output = directory.0.join("engine.log");
        let log = File::create(&output)?;
        let mut command = Command::new(&executable);
        command
            .current_dir(executable.parent().expect("runtime directory"))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .creation_flags(0x08000000);
        let transcript = directory.0.join("transcript");
        match self {
            Self::Whisper => {
                if let Some(context) = context {
                    command.arg("-ac").arg(context.to_string());
                }
                let (language, prompt) = match hint {
                    WhisperHint::Wake => ("ru", Some("Лекс.")),
                    WhisperHint::UnpromptedRussian | WhisperHint::AppQuestion => ("ru", None),
                    WhisperHint::Applications(names) => ("auto", Some(names)),
                    WhisperHint::RussianApplications(names) => ("ru", Some(names)),
                };
                let cpus = std::thread::available_parallelism().map_or(0, usize::from);
                command
                    .arg("-m")
                    .arg(ascii_path(
                        &assets.join("models/whisper-native/small-q5.bin"),
                    )?)
                    .args(["-l", language])
                    .args(["-t", whisper_threads(hint, context, cpus)])
                    .args(["-bs", "1", "-nt", "-ng", "-otxt", "-of"])
                    .current_dir(&directory.0)
                    .arg("transcript");
                if let Some(prompt) = prompt {
                    command.args(["--prompt", prompt]);
                }
                command.arg("audio.wav");
            }
            Self::Parakeet => {
                let root = assets.join("models/parakeet-native");
                for (flag, file) in [
                    ("--encoder", "encoder.int8.onnx"),
                    ("--decoder", "decoder.int8.onnx"),
                    ("--joiner", "joiner.int8.onnx"),
                    ("--tokens", "tokens.txt"),
                ] {
                    let mut option = std::ffi::OsString::from(flag);
                    option.push("=");
                    option.push(root.join(file));
                    command.arg(option);
                }
                command
                    .args(["--model-type=nemo_transducer", "--num-threads=4"])
                    .arg(&wave);
            }
        }
        request.check_cancelled()?;
        let mut child = command.spawn()?;
        drop(command);
        let status = match request.wait(&mut child, self) {
            Ok(status) => status,
            Err(error) => {
                if child.kill().is_ok() {
                    child.wait()?;
                } else {
                    // Keep the WAV owned until a child that refused termination exits.
                    drop(directory.remove_on_exit(child)?);
                }
                return Err(error.into());
            }
        };
        if !status.success() {
            return Err(
                io::Error::other(format!("{}: код завершения {status}", self.name())).into(),
            );
        }
        let text = match self {
            Self::Whisper => whisper_text(&fs::read(transcript.with_extension("txt"))?).to_owned(),
            Self::Parakeet => parse_sherpa(&String::from_utf8_lossy(&fs::read(output)?))?,
        };
        Ok(text.split_whitespace().collect::<Vec<_>>().join(" "))
    }
}

/// All passes of one utterance share the same cancellation signal.
pub struct Recognition<'a> {
    assets: &'a Path,
    runtime: &'a Path,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> Recognition<'a> {
    fn new(assets: &'a Path, runtime: &'a Path) -> Self {
        Self {
            assets,
            runtime,
            cancel: None,
        }
    }

    pub fn cancellable(assets: &'a Path, runtime: &'a Path, cancel: &'a AtomicBool) -> Self {
        Self {
            assets,
            runtime,
            cancel: Some(cancel),
        }
    }

    fn check_cancelled(&self) -> io::Result<()> {
        if self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "recognition cancelled",
            ));
        }
        Ok(())
    }

    fn wait(&self, child: &mut Child, engine: Engine) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            self.check_cancelled()?;
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, engine.name()));
            }
            std::thread::sleep(Duration::from_millis(12));
        }
    }

    pub fn recognize(&self, engine: Engine, pcm: &[i16]) -> AudioResult<String> {
        engine.recognize_with_context(self, pcm, None, WhisperHint::Wake)
    }

    pub fn recognize_short_whisper(&self, pcm: &[i16]) -> AudioResult<String> {
        Engine::Whisper.recognize_with_context(self, pcm, Some(256), WhisperHint::Wake)
    }

    pub fn recognize_medium_whisper(&self, pcm: &[i16]) -> AudioResult<String> {
        Engine::Whisper.recognize_with_context(self, pcm, Some(384), WhisperHint::Wake)
    }

    // Short topic questions need room for the last syllable, without application hints.
    pub fn recognize_topic_whisper(&self, pcm: &[i16]) -> AudioResult<String> {
        Engine::Whisper.recognize_with_context(
            self,
            pcm,
            Some(384),
            WhisperHint::RussianApplications("Лекс. Lex."),
        )
    }

    // Preserve the final syllable of the app name without suggesting a target.
    pub fn recognize_app_question(&self, pcm: &[i16]) -> AudioResult<String> {
        Engine::Whisper.recognize_with_context(self, pcm, Some(384), WhisperHint::AppQuestion)
    }

    pub fn recognize_russian_whisper(&self, pcm: &[i16]) -> AudioResult<String> {
        let context = whisper_context(pcm.len());
        Engine::Whisper.recognize_with_context(self, pcm, context, WhisperHint::UnpromptedRussian)
    }

    /// Bounded, fixed-language pass for an already detected Russian follow-up.
    pub fn recognize_russian_followup(&self, pcm: &[i16], prompt: &str) -> AudioResult<String> {
        let Some(context) = whisper_context(pcm.len()) else {
            return Ok(String::new());
        };
        Engine::Whisper.recognize_with_context(
            self,
            pcm,
            Some(context),
            WhisperHint::RussianApplications(prompt),
        )
    }

    pub fn recognize_multilingual_whisper(
        &self,
        pcm: &[i16],
        app_names: &str,
    ) -> AudioResult<String> {
        // Whisper consumes 50 encoder positions per second. Round up and
        // leave room for trailing silence without processing a 30-second window.
        let context = whisper_context(pcm.len());
        let text = Engine::Whisper.recognize_with_context(
            self,
            pcm,
            context,
            WhisperHint::Applications(app_names),
        )?;
        if text.is_empty() && context.is_some() {
            Engine::Whisper.recognize_with_context(
                self,
                pcm,
                None,
                WhisperHint::Applications(app_names),
            )
        } else {
            Ok(text)
        }
    }
}

#[cfg(test)]
#[test]
fn cancelled_pass_never_starts_a_fallback() {
    let flag = AtomicBool::new(true);
    let missing = Path::new("missing-assets");
    let request = Recognition::cancellable(missing, missing, &flag);
    let pcm = [1500; 3200];
    for result in [
        request.recognize(Engine::Whisper, &pcm),
        request.recognize_short_whisper(&pcm),
        request.recognize_medium_whisper(&pcm),
        request.recognize_topic_whisper(&pcm),
        request.recognize_app_question(&pcm),
        request.recognize_russian_whisper(&pcm),
        request.recognize_russian_followup(&pcm, ""),
        request.recognize_multilingual_whisper(&pcm, ""),
        request.recognize(Engine::Parakeet, &pcm),
    ] {
        assert_eq!(
            result.unwrap_err().downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
    }
}

#[cfg(test)]
#[test]
fn deferred_cleanup_releases_files_after_natural_exit() {
    use std::os::windows::fs::OpenOptionsExt;
    let scratch = Scratch::new().unwrap();
    let path = scratch.0.clone();
    let output = File::options()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(path.join("engine.log"))
        .unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .creation_flags(0x08000000)
        .stdout(output)
        .spawn()
        .unwrap();
    let cleanup = scratch.remove_on_exit(child).unwrap();
    assert!(cleanup.join().unwrap().unwrap().success());
    assert!(!path.exists());
}

fn whisper_threads(hint: WhisperHint<'_>, context: Option<u16>, cpus: usize) -> &'static str {
    if cpus < 12 {
        return "4";
    }
    match (hint, context) {
        // Language detection runs an extra encoder pass even for a short command.
        (WhisperHint::Applications(_), Some(256)) => "8",
        (WhisperHint::UnpromptedRussian, Some(256)) | (WhisperHint::AppQuestion, Some(384)) => "6",
        _ => "4",
    }
}

#[cfg(test)]
#[test]
fn only_short_detection_and_unprompted_checks_with_headroom_get_more_threads() {
    use WhisperHint::*;
    let short = whisper_context(61_440);
    for hint in [Applications(""), UnpromptedRussian] {
        assert_eq!(whisper_threads(hint, short, 0), "4");
        assert_eq!(whisper_threads(hint, short, 11), "4");
        assert_eq!(whisper_threads(hint, whisper_context(61_441), 16), "4");
        assert_eq!(whisper_threads(hint, None, 16), "4");
    }
    assert_eq!(whisper_threads(Applications(""), short, 12), "8");
    assert_eq!(whisper_threads(UnpromptedRussian, short, 12), "6");
    assert_eq!(whisper_threads(RussianApplications(""), short, 16), "4");
    assert_eq!(whisper_threads(Wake, short, 16), "4");
    assert_eq!(whisper_threads(AppQuestion, Some(384), 11), "4");
    assert_eq!(whisper_threads(AppQuestion, Some(384), 12), "6");
    for hint in [
        Wake,
        UnpromptedRussian,
        Applications(""),
        RussianApplications(""),
    ] {
        assert_eq!(whisper_threads(hint, Some(384), 16), "4");
    }
}

fn whisper_context(samples: usize) -> Option<u16> {
    (samples <= 8 * 16000)
        .then(|| (samples.div_ceil(320) + 64).next_multiple_of(64).max(256) as u16)
}

// whisper.cpp can write an incomplete UTF-8 token. Never submit a fragment
// of that hypothesis or mistake it for an I/O failure of the backend.
fn whisper_text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes)
        .unwrap_or_default()
        .trim_start_matches('\u{feff}')
}

#[cfg(test)]
#[test]
fn malformed_whisper_output_is_not_a_partial_command() {
    assert_eq!(whisper_text("Лекс".as_bytes()), "Лекс");
    assert_eq!(whisper_text(b"Lex open Discord \xd0"), "");
    assert_eq!(whisper_text("\u{feff}Lex".as_bytes()), "Lex");
}

pub(crate) fn ascii_path(path: &Path) -> io::Result<std::ffi::OsString> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetShortPathNameW(long: *const u16, short: *mut u16, n: u32) -> u32;
    }
    if path.to_str().is_some_and(str::is_ascii) {
        return Ok(path.into());
    }
    let input = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let mut output = vec![0u16; 32_768];
    let length =
        unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
            as usize;
    if length == 0 || length >= output.len() {
        return Err(io::Error::last_os_error());
    }
    let short = std::ffi::OsString::from_wide(&output[..length]);
    if short.to_str().is_some_and(str::is_ascii) {
        Ok(short)
    } else {
        Err(io::Error::other(
            "Для этого движка требуется путь Windows без кириллицы или короткое имя 8.3",
        ))
    }
}

pub(crate) struct Scratch(pub(crate) PathBuf);
impl Scratch {
    fn remove_on_exit(
        self,
        mut child: Child,
    ) -> io::Result<std::thread::JoinHandle<io::Result<ExitStatus>>> {
        std::thread::Builder::new()
            .name("lex-asr-cleanup".into())
            .spawn(move || {
                let result = child.wait();
                drop(self);
                result
            })
    }

    pub(crate) fn new() -> io::Result<Self> {
        static ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("lex-asr-{}-{clock:x}-{id}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        for name in ["audio.wav", "engine.log", "transcript.txt"] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn parse_sherpa(log: &str) -> io::Result<String> {
    for line in log.lines().rev() {
        if let Some(start) = line.find('{') {
            if let Ok(record) = serde_json::from_str::<serde_json::Value>(&line[start..]) {
                if let Some(text) = record.get("text").and_then(serde_json::Value::as_str) {
                    return Ok(text.to_owned());
                }
            }
        }
    }
    Err(io::Error::other("Parakeet не вернул расшифровку"))
}

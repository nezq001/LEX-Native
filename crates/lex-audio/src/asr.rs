use std::{
    fs::{self, File},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
        self.recognize_with_context(assets, runtime, pcm, None, WhisperHint::Wake)
    }

    pub fn recognize_short_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
    ) -> AudioResult<String> {
        Self::Whisper.recognize_with_context(assets, runtime, pcm, Some(256), WhisperHint::Wake)
    }

    pub fn recognize_medium_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
    ) -> AudioResult<String> {
        Self::Whisper.recognize_with_context(assets, runtime, pcm, Some(384), WhisperHint::Wake)
    }

    pub fn recognize_russian_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
    ) -> AudioResult<String> {
        let context = whisper_context(pcm.len());
        Self::Whisper.recognize_with_context(
            assets,
            runtime,
            pcm,
            context,
            WhisperHint::UnpromptedRussian,
        )
    }

    /// Bounded, fixed-language pass for an already detected Russian follow-up.
    pub fn recognize_russian_followup(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
        prompt: &str,
    ) -> AudioResult<String> {
        let Some(context) = whisper_context(pcm.len()) else {
            return Ok(String::new());
        };
        Self::Whisper.recognize_with_context(
            assets,
            runtime,
            pcm,
            Some(context),
            WhisperHint::RussianApplications(prompt),
        )
    }

    pub fn recognize_multilingual_whisper(
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
        app_names: &str,
    ) -> AudioResult<String> {
        // Whisper consumes 50 encoder positions per second. Round up and
        // leave room for trailing silence without processing a 30-second window.
        let context = whisper_context(pcm.len());
        let text = Self::Whisper.recognize_with_context(
            assets,
            runtime,
            pcm,
            context,
            WhisperHint::Applications(app_names),
        )?;
        if text.is_empty() && context.is_some() {
            Self::Whisper.recognize_with_context(
                assets,
                runtime,
                pcm,
                None,
                WhisperHint::Applications(app_names),
            )
        } else {
            Ok(text)
        }
    }

    fn recognize_with_context(
        self,
        assets: &Path,
        runtime: &Path,
        pcm: &[i16],
        context: Option<u16>,
        hint: WhisperHint<'_>,
    ) -> AudioResult<String> {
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
                    WhisperHint::UnpromptedRussian => ("ru", None),
                    WhisperHint::Applications(names) => ("auto", Some(names)),
                    WhisperHint::RussianApplications(names) => ("ru", Some(names)),
                };
                command
                    .arg("-m")
                    .arg(ascii_path(
                        &assets.join("models/whisper-native/small-q5.bin"),
                    )?)
                    .args(["-l", language])
                    .args(["-t", "4", "-bs", "1", "-nt", "-ng", "-otxt", "-of"])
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
        let mut child = command.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "{}: код завершения {status}",
                        self.name()
                    ))
                    .into());
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(io::ErrorKind::TimedOut, self.name()).into());
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        let text = match self {
            Self::Whisper => whisper_text(&fs::read(transcript.with_extension("txt"))?).to_owned(),
            Self::Parakeet => parse_sherpa(&String::from_utf8_lossy(&fs::read(output)?))?,
        };
        Ok(text.split_whitespace().collect::<Vec<_>>().join(" "))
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

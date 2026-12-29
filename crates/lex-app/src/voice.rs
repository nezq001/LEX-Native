use lex_audio::{
    device::Capture,
    speech::{replay, wave_frames, Event, Speech, FRAME},
    tts::{Piper, Playback},
    AudioResult, Vosk,
};
use serde::Serialize;
use serde_json::json;
use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(20);

pub fn run(command: &OsStr, args: &[OsString]) -> AudioResult<()> {
    match (command.to_str(), args) {
        (Some("audio-wake-replay"), [dll, model, wave]) => {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            emit(&crate::wake::replay(&vosk, Path::new(wave))?)?;
        }
        (Some("audio-replay"), [dll, model, wave]) => {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            emit(&replay(&vosk, Path::new(wave))?)?;
        }
        (Some("audio-listen"), [dll, model, seconds]) => {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            listen(&vosk, None, duration(seconds)?, false)?;
        }
        (Some("audio-speak"), [executable, model, text]) => {
            let piper = Piper::open(Path::new(executable), Path::new(model))?;
            let mut playback = piper.speak(
                text.to_str()
                    .ok_or_else(|| io::Error::other("invalid text"))?,
            )?;
            let deadline = Instant::now() + Duration::from_secs(60);
            while !playback.finished()? {
                if Instant::now() >= deadline {
                    return Err(io::Error::other("Piper timed out").into());
                }
                thread::sleep(TICK);
            }
            emit(&json!({"event":"tts_complete","first_output_us":playback.first_output_us()}))?;
        }
        (Some("audio-demo"), [dll, model, executable, voice, seconds, options @ ..])
            if options.is_empty() || (options.len() == 1 && options[0] == "--headphones") =>
        {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            let piper = Piper::open(Path::new(executable), Path::new(voice))?;
            listen(&vosk, Some(&piper), duration(seconds)?, !options.is_empty())?;
        }
        (Some("audio-barge-replay"), [dll, model, executable, voice, wave]) => {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            let piper = Piper::open(Path::new(executable), Path::new(voice))?;
            barge_replay(&vosk, &piper, Path::new(wave))?;
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid audio command; use --help",
            )
            .into())
        }
    }
    Ok(())
}

pub(crate) fn duration(value: &OsStr) -> AudioResult<Duration> {
    let seconds: u64 = value
        .to_str()
        .ok_or_else(|| io::Error::other("invalid duration"))?
        .parse()?;
    if !(1..=120).contains(&seconds) {
        return Err(io::Error::other("duration must be 1–120 seconds").into());
    }
    Ok(Duration::from_secs(seconds))
}

pub(crate) fn emit(value: &impl Serialize) -> AudioResult<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, value)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn listen(
    vosk: &Vosk,
    piper: Option<&Piper>,
    duration: Duration,
    headphones: bool,
) -> AudioResult<()> {
    let mut speech = Speech::new(vosk)?;
    let mut capture = Capture::open()?;
    emit(&json!({"event":"ready","microphone":capture.name,"barge_in":headphones}))?;
    let end = Instant::now() + duration;
    let mut frame = [0; FRAME];
    let mut position = 0;
    let mut playback: Option<Playback> = None;
    let mut audio_seen = false;
    let mut echo_tail = Instant::now();
    let mut frames = 0;
    let mut peak = 0;
    while Instant::now() < end {
        if let Some(reply) = playback.as_mut() {
            if let Some(first) = reply.first_output_us().filter(|_| !audio_seen) {
                emit(&json!({"event":"tts_first_output","first_output_us":first}))?;
                audio_seen = true;
            }
            if reply.finished()? {
                playback.take();
                if !headphones {
                    speech.reset();
                    echo_tail = Instant::now() + Duration::from_millis(250);
                }
            }
        }
        if !capture.next(&mut frame, &mut position, TICK)? {
            continue;
        }
        frames += 1;
        peak = peak.max(
            frame
                .iter()
                .map(|sample| sample.unsigned_abs())
                .max()
                .unwrap_or(0),
        );
        if !headphones && (playback.is_some() || Instant::now() < echo_tail) {
            continue;
        }
        for event in speech.feed(&frame)? {
            if matches!(event, Event::SpeechStart { .. }) && playback.is_some() {
                interrupt(&mut playback, &event)?;
            }
            emit(&event)?;
            if let Event::Final { text, .. } = event {
                if let Some(piper) = piper.filter(|_| !text.is_empty()) {
                    playback = Some(piper.speak(&format!("Я услышал: {text}."))?);
                    audio_seen = false;
                }
            }
        }
    }
    emit(&json!({"event":"capture_complete","frames":frames,"peak_pcm16":peak}))?;
    Ok(())
}

fn interrupt(playback: &mut Option<Playback>, event: &Event) -> AudioResult<()> {
    if let Some(reply) = playback.take() {
        let started = Instant::now();
        let first = reply.first_output_us();
        reply.mute();
        let mute_us = started.elapsed().as_micros() as u64;
        drop(reply);
        emit(
            &json!({"event":"interrupted","first_output_us":first,"mute_us":mute_us,
            "release_us":started.elapsed().as_micros() as u64,"vad":event}),
        )?;
    }
    Ok(())
}

fn barge_replay(vosk: &Vosk, piper: &Piper, wave: &Path) -> AudioResult<()> {
    let frames = wave_frames(wave)?;
    let mut speech = Speech::new(vosk)?;
    let mut playback = Some(piper.speak("Я читаю длинный тестовый ответ. Продолжаю говорить для проверки прерывания. Ответ должен остановиться, когда пользователь начнёт новую реплику.")?);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let reply = playback.as_mut().expect("test output active");
        if let Some(first) = reply.first_output_us() {
            emit(&json!({"event":"tts_first_output","first_output_us":first}))?;
            break;
        }
        if reply.finished()? || Instant::now() >= deadline {
            return Err(io::Error::other("no output to interrupt").into());
        }
        thread::sleep(TICK);
    }
    let start = Instant::now();
    for (index, frame) in frames.iter().enumerate() {
        thread::sleep((start + TICK * index as u32).saturating_duration_since(Instant::now()));
        for event in speech.feed(frame)? {
            if matches!(event, Event::SpeechStart { .. }) {
                interrupt(&mut playback, &event)?;
            }
            emit(&event)?;
        }
    }
    if playback.is_some() {
        return Err(io::Error::other("fixture did not trigger speech interruption").into());
    }
    Ok(())
}

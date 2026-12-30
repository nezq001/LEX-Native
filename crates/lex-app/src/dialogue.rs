use crate::voice::{duration, emit};
use lex_audio::{
    device::Capture,
    speech::{wave_frames, Event as SpeechEvent, Speech, FRAME},
    tts::Piper,
    AudioResult, Vosk,
};
use lex_capsule::{VoiceCapsule, VoiceState};
use lex_llm::{Backend, Engine, Event, Generation, Message};
use serde_json::json;
use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::error::TryRecvError;

const TICK: Duration = Duration::from_millis(5);

pub fn handles(command: &str) -> bool {
    matches!(
        command,
        "llm-ask" | "llm-speak" | "audio-chat" | "audio-chat-replay"
    )
}

pub async fn run(command: &OsStr, args: &[OsString]) -> AudioResult<()> {
    let (args, options) = VoiceOptions::parse(command, args)?;
    let [backend, executable, model, rest @ ..] = args else {
        return Err(io::Error::other("llama-server, Qwen model and backend required").into());
    };
    let backend: Backend = text(backend)?.parse()?;
    let visuals = VoiceVisuals::start(options)?;
    let engine = Engine::start(Path::new(executable), Path::new(model), backend)
        .await
        .map_err(llm_error)?;
    emit(&json!({"event":"llm_ready","runtime":engine.ready()}))?;
    match (command.to_str(), rest) {
        (Some("llm-ask"), [prompt]) => {
            let mut chat = Chat::new(None);
            chat.start(&engine, text(prompt)?, 160)?;
            chat.finish().await?;
        }
        (Some("llm-speak"), [piper, voice, prompts @ ..]) if !prompts.is_empty() => {
            let piper = Piper::open(Path::new(piper), Path::new(voice))?;
            let mut chat = Chat::new(Some(&piper));
            for prompt in prompts {
                chat.context.replace(Vec::new());
                chat.start(&engine, text(prompt)?, 160)?;
                chat.finish().await?;
            }
        }
        (Some("audio-chat"), [dll, model, piper, voice, seconds]) => {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            let piper = Piper::open(Path::new(piper), Path::new(voice))?;
            let mut chat = Chat::new(Some(&piper));
            chat.visuals = visuals;
            microphone(
                &mut chat,
                &engine,
                &vosk,
                duration(seconds)?,
                options.headphones,
            )
            .await?;
        }
        (Some("audio-chat-replay"), [dll, model, piper, voice, wav, initial @ ..])
            if initial.len() <= 1 =>
        {
            let vosk = Vosk::open(Path::new(dll), Path::new(model))?;
            let piper = Piper::open(Path::new(piper), Path::new(voice))?;
            let mut chat = Chat::new(Some(&piper));
            chat.visuals = visuals;
            replay_interruption(
                &mut chat,
                &engine,
                &vosk,
                Path::new(wav),
                initial.first().map(Path::new),
            )
            .await?;
        }
        _ => return Err(io::Error::other("invalid Qwen command; use --help").into()),
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct VoiceOptions {
    capsule: bool,
    reduced_motion: bool,
    headphones: bool,
}

impl VoiceOptions {
    fn parse<'a>(command: &OsStr, mut args: &'a [OsString]) -> AudioResult<(&'a [OsString], Self)> {
        let mut options = Self {
            capsule: matches!(command.to_str(), Some("audio-chat" | "audio-chat-replay")),
            ..Self::default()
        };
        if !options.capsule {
            return Ok((args, options));
        }
        while let Some((last, positional)) = args.split_last() {
            match last.to_str() {
                Some("--no-capsule") if options.capsule => options.capsule = false,
                Some("--reduced-motion") if !options.reduced_motion => {
                    options.reduced_motion = true
                }
                Some("--headphones") if command == "audio-chat" && !options.headphones => {
                    options.headphones = true;
                }
                Some(flag) if flag.starts_with("--") => {
                    return Err(io::Error::other(format!(
                        "unsupported or repeated option: {flag}"
                    ))
                    .into());
                }
                _ => break,
            }
            args = positional;
        }
        Ok((args, options))
    }
}

struct VoiceVisuals {
    workspace: bool,
    ui: Option<VoiceCapsule>,
    state: VoiceState,
    partial: std::cell::RefCell<String>,
}

impl Default for VoiceVisuals {
    fn default() -> Self {
        Self {
            workspace: false,
            ui: None,
            state: VoiceState::Idle,
            partial: Default::default(),
        }
    }
}

impl VoiceVisuals {
    fn start(options: VoiceOptions) -> AudioResult<Self> {
        if !options.capsule {
            return Ok(Self::default());
        }
        let ui = match VoiceCapsule::start(options.reduced_motion) {
            Ok(ui) => ui,
            Err(error) => {
                eprintln!("LEX Native capsule unavailable: {error}");
                return Ok(Self::default());
            }
        };
        emit(&json!({"event":"capsule_state","state":VoiceState::Idle.name()}))?;
        Ok(Self {
            workspace: false,
            ui: Some(ui),
            state: VoiceState::Idle,
            partial: Default::default(),
        })
    }

    fn reply_ui(&self) -> Option<&VoiceCapsule> {
        self.ui.as_ref().filter(|_| !self.workspace)
    }

    fn set(&mut self, state: VoiceState) -> AudioResult<()> {
        if self.state != state {
            let leaving_playback = self.state == VoiceState::Speaking;
            self.state = state;
            if !matches!(
                state,
                VoiceState::Wake | VoiceState::Listening | VoiceState::Recognizing
            ) {
                self.partial.get_mut().clear();
            }
            if let Some(ui) = self.reply_ui() {
                if leaving_playback {
                    ui.playback_level(0.);
                }
                ui.set_state(state);
                emit(&json!({"event":"capsule_state","state":state.name()}))?;
            }
        }
        Ok(())
    }
}

fn text(value: &OsStr) -> io::Result<&str> {
    value
        .to_str()
        .ok_or_else(|| io::Error::other("expected Unicode text"))
}

fn llm_error(error: Box<dyn std::error::Error + Send + Sync>) -> io::Error {
    io::Error::other(error)
}

struct Turn {
    id: u64,
    prompt: Option<String>,
    outcome: VoiceState,
    started: Instant,
    generation: Option<Generation>,
    limited: bool,
    output: String,
    first_text_us: Option<u64>,
}

impl Turn {
    fn finish_generation(&mut self, limited: bool) {
        self.generation = None;
        self.limited = limited;
        if limited {
            // Speech may have already consumed even a whitespace-only prefix.
            if !self.output.trim().is_empty() {
                self.output.push_str("…\n");
            }
            self.output.push_str("Достигнут предел длины ответа.");
        }
    }
}

pub(crate) struct Chat<'a> {
    tts: crate::tts_service::Service<'a>,
    last_reply: Option<(String, VoiceState, bool)>,
    context: crate::dialogue_context::Context,
    sequence: u64,
    turn: Option<Turn>,
    visuals: VoiceVisuals,
    generation_failed: bool,
    speech_error: Option<String>,
}

impl<'a> Chat<'a> {
    pub(crate) fn new(piper: Option<&'a Piper>) -> Self {
        Self {
            tts: crate::tts_service::Service::new(piper),
            last_reply: None,
            context: crate::dialogue_context::Context::default(),
            sequence: 0,
            turn: None,
            visuals: VoiceVisuals::default(),
            generation_failed: false,
            speech_error: None,
        }
    }

    pub(crate) fn attach_capsule(&mut self) -> AudioResult<()> {
        self.visuals = VoiceVisuals::start(VoiceOptions {
            capsule: true,
            ..VoiceOptions::default()
        })?;
        Ok(())
    }

    pub(crate) fn capsule_action(&self) -> Option<lex_capsule::CapsuleAction> {
        self.visuals.ui.as_ref()?.take_action()
    }

    pub(crate) fn set_input_level(&self, pcm: &[i16]) -> f32 {
        let sum = pcm
            .iter()
            .map(|&sample| (f32::from(sample) / 32768.0).powi(2))
            .sum::<f32>();
        let rms = (sum / pcm.len().max(1) as f32).sqrt();
        let level = (rms * 8.).min(1.);
        if let Some(ui) = &self.visuals.ui {
            ui.set_level(level);
        }
        level
    }

    pub(crate) fn show_visual_result(&self, text: &str) {
        if let Some(ui) = &self.visuals.ui {
            ui.show_result(VoiceState::Idle, text);
        }
    }

    pub(crate) fn show_outcome(&self, state: VoiceState, text: &str) {
        if let Some(ui) = self.visuals.reply_ui() {
            ui.show_result(state, text);
        }
    }

    pub(crate) fn show_speech_warning(&self) {
        if let Some(ui) = &self.visuals.ui {
            ui.show_warning("Нет озвучивания. Включите голос в трее.");
        }
    }

    pub(crate) fn display(&self, device: &str) {
        if let Some(ui) = &self.visuals.ui {
            ui.display(device);
        }
    }

    pub(crate) fn visualizer(&self, enabled: bool) {
        if let Some(ui) = &self.visuals.ui {
            ui.visualizer(enabled);
        }
    }

    pub(crate) fn transcript(&self, text: &str) -> bool {
        let mut previous = self.visuals.partial.borrow_mut();
        if *previous == text {
            return false;
        }
        text.clone_into(&mut previous);
        if let Some(ui) = &self.visuals.ui {
            ui.transcript(text);
        }
        true
    }

    pub(crate) fn final_transcript(&self, text: &str) -> bool {
        let mut previous = self.visuals.partial.borrow_mut();
        let changed = *previous != text;
        text.clone_into(&mut previous);
        if let Some(ui) = &self.visuals.ui {
            ui.final_transcript(text);
        }
        changed
    }

    pub(crate) fn visual_state(&self) -> VoiceState {
        self.visuals.state
    }

    pub(crate) fn set_visual_state(&mut self, state: VoiceState) -> AudioResult<()> {
        self.visuals.set(state)
    }

    pub(crate) fn available_for_wake(&self) -> bool {
        self.turn.is_none() && self.tts.echo_clear()
    }

    pub(crate) fn is_active(&self) -> bool {
        self.turn.is_some()
    }

    pub(crate) fn stop_turn(&self, headphones: bool) -> Option<u64> {
        let turn = self.turn.as_ref()?;
        (headphones || (!self.playing() && self.tts.echo_clear())).then_some(turn.id)
    }

    pub(crate) fn mute_output(&self) {
        self.tts.mute();
    }

    pub(crate) fn playing(&self) -> bool {
        self.tts.playing()
    }

    pub(crate) fn generating(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| turn.generation.is_some())
    }

    pub(crate) fn first_response(&self) -> Option<(u64, u64, u64)> {
        let turn = self.turn.as_ref()?;
        Some((turn.id, turn.first_text_us?, self.tts.first_audio_us()?))
    }

    pub(crate) fn streamed_response(&self) -> Option<(u64, u64, &str)> {
        let turn = self.turn.as_ref()?;
        let text = self.tts.visible(&turn.output);
        if text.is_empty() {
            return None;
        }
        Some((turn.id, turn.first_text_us?, text))
    }

    pub(crate) fn spoken_chunk(&self) -> Option<crate::tts_service::Spoken<'_>> {
        self.tts.spoken_chunk(&self.turn.as_ref()?.output)
    }

    pub(crate) fn begin_workspace_reply(&mut self) -> AudioResult<()> {
        self.visuals.set(VoiceState::Idle)?;
        self.visuals.workspace = true;
        self.tts.set_enabled(false);
        Ok(())
    }

    // A command with only a visual result must also complete a typed turn.
    pub(crate) fn command_notice(&mut self, state: VoiceState, text: &str) -> AudioResult<()> {
        if self.visuals.workspace {
            self.reply_outcome(text.to_owned(), state)
        } else {
            self.show_outcome(state, text);
            Ok(())
        }
    }

    pub(crate) fn set_voice(&mut self, enabled: bool) {
        self.visuals.workspace = false;
        self.tts.set_enabled(enabled);
    }

    pub(crate) fn retry_voice(&mut self, enabled: bool) {
        self.tts.retry(enabled);
    }

    pub(crate) fn speech_unavailable(&self) -> bool {
        self.tts.unavailable()
    }

    pub(crate) fn take_speech_error(&mut self) -> Option<String> {
        self.speech_error.take()
    }

    pub(crate) fn set_context(&mut self, history: Vec<Message>) {
        self.context.replace(history);
    }

    pub(crate) fn take_reply(&mut self) -> Option<(String, VoiceState, bool)> {
        self.last_reply.take()
    }

    pub(crate) fn reply(&mut self, text: String) -> AudioResult<()> {
        self.reply_outcome(text, VoiceState::Idle)
    }

    pub(crate) fn has_context(&self) -> bool {
        !self.context.messages().is_empty()
    }

    pub(crate) fn answering_question(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.prompt.is_some())
    }

    pub(crate) fn reply_to_question(&mut self, prompt: String, text: String) -> AudioResult<()> {
        self.begin_reply(text, VoiceState::Idle, Some(prompt))
    }

    pub(crate) fn reply_outcome(&mut self, text: String, outcome: VoiceState) -> AudioResult<()> {
        self.begin_reply(text, outcome, None)
    }

    fn begin_reply(
        &mut self,
        text: String,
        outcome: VoiceState,
        prompt: Option<String>,
    ) -> AudioResult<()> {
        if self.turn.is_some() {
            return Err(io::Error::other("previous turn still active").into());
        }
        let started = Instant::now();
        self.generation_failed = false;
        self.tts.begin(started)?;
        if outcome == VoiceState::Idle && !self.tts.visible(&text).is_empty() {
            if let Some(ui) = self.visuals.reply_ui() {
                ui.answer(&text);
            }
        }
        self.sequence += 1;
        self.turn = Some(Turn {
            id: self.sequence,
            prompt,
            outcome,
            started,
            generation: None,
            limited: false,
            output: text,
            first_text_us: None,
        });
        Ok(())
    }

    pub(crate) fn start(
        &mut self,
        engine: &Engine,
        prompt: &str,
        max_tokens: u32,
    ) -> AudioResult<()> {
        if self.turn.is_some() {
            return Err(io::Error::other("previous turn still active").into());
        }
        let started = Instant::now();
        let generation = engine
            .generate(prompt, self.context.messages(), max_tokens)
            .map_err(llm_error)?;
        self.begin_generation(generation, Some(prompt.to_owned()), started)
    }

    pub(crate) fn start_edit(
        &mut self,
        engine: &Engine,
        instruction: &str,
        selected: &str,
    ) -> AudioResult<()> {
        let started = Instant::now();
        let generation = engine
            .edit_selection(instruction, selected)
            .map_err(llm_error)?;
        self.begin_generation(generation, None, started)
    }

    fn begin_generation(
        &mut self,
        generation: lex_llm::Generation,
        prompt: Option<String>,
        started: Instant,
    ) -> AudioResult<()> {
        if self.turn.is_some() {
            return Err(io::Error::other("previous turn still active").into());
        }
        self.tts.begin(started)?;
        self.generation_failed = false;
        self.sequence += 1;
        let id = self.sequence;
        self.turn = Some(Turn {
            id,
            prompt,
            outcome: VoiceState::Idle,
            started,
            generation: Some(generation),
            limited: false,
            output: String::new(),
            first_text_us: None,
        });
        emit(&json!({"event":"turn_started","turn":id}))?;
        self.visuals.set(VoiceState::Thinking)
    }

    pub(crate) fn tick(&mut self) -> AudioResult<()> {
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        let had_generation = turn.generation.is_some();
        let previous = self.tts.caption_range(&turn.output);
        for _ in 0..16 {
            let Some(generation) = &mut turn.generation else {
                break;
            };
            match generation.try_next() {
                Ok(Event::Text(delta)) => {
                    if !delta.trim().is_empty() && turn.first_text_us.is_none() {
                        turn.first_text_us = Some(us(turn.started));
                    }
                    turn.output.push_str(&delta);
                    emit(
                        &json!({"event":"text_delta","turn":turn.id,"text":delta,"first_text_us":turn.first_text_us}),
                    )?;
                }
                Ok(Event::Done { limited }) => {
                    turn.finish_generation(limited);
                    emit(
                        &json!({"event":"text_complete","turn":turn.id,"generation_us":us(turn.started),"limited":limited}),
                    )?;
                }
                Ok(Event::Failed(error)) => {
                    self.generation_failed = true;
                    return Err(io::Error::other(error).into());
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.generation_failed = true;
                    return Err(io::Error::other("Qwen stream disconnected").into());
                }
            }
        }
        if turn.generation.is_none() && turn.output.trim().is_empty() {
            self.generation_failed = had_generation;
            return Err(io::Error::other("Qwen completed without visible text").into());
        }
        let complete = self
            .tts
            .poll(&turn.output, turn.generation.is_none(), |total| {
                emit(&json!({"event":"first_audio","turn":turn.id,"first_audio_us":total}))?;
                self.visuals.set(VoiceState::Speaking)
            })?;
        if let Some(error) = self.tts.take_error() {
            self.speech_error = Some(error);
            // Completion publishes the final caption before Idle starts its timeout.
            if !complete {
                self.visuals.set(VoiceState::Thinking)?;
            }
        }
        let caption = if complete {
            0..turn.output.len()
        } else {
            self.tts.caption_range(&turn.output)
        };
        if caption != previous
            && (turn.first_text_us.is_some()
                || turn.outcome == VoiceState::Idle
                || self.tts.first_audio_us().is_some())
        {
            if let Some(ui) = self.visuals.reply_ui() {
                ui.answer(&turn.output[caption]);
            }
        }
        if self.visuals.state == VoiceState::Speaking {
            if let Some(ui) = &self.visuals.ui {
                ui.playback_level(self.tts.level());
            }
        }
        if complete {
            let first_audio_us = self.tts.first_audio_us();
            self.tts.stop();
            let turn = self.turn.take().expect("completed turn");
            self.visuals.set(VoiceState::Idle)?;
            emit(
                &json!({"event":"turn_complete","turn":turn.id,"text":turn.output,
                "first_text_us":turn.first_text_us,"first_audio_us":first_audio_us,
                "total_us":us(turn.started)}),
            )?;
            self.last_reply = Some((turn.output.clone(), turn.outcome, turn.limited));
            if let Some(prompt) = turn.prompt.filter(|_| !turn.limited) {
                self.context.complete(prompt, turn.output);
            }
        }
        Ok(())
    }

    pub(crate) fn generation_failed(&self) -> bool {
        self.generation_failed
    }

    pub(crate) async fn interrupt(&mut self, next: VoiceState) -> AudioResult<bool> {
        self.generation_failed = false;
        let Some(mut turn) = self.turn.take() else {
            self.visuals.set(next)?;
            return Ok(false);
        };
        let started = Instant::now();
        let had_audio = self.tts.mute();
        // Mute before publishing Listening, so the UI never claims the old audio is still playing.
        let state_result = self.visuals.set(next);
        let active = turn.generation.is_some();
        if let Some(generation) = turn.generation.take() {
            generation.cancel().await;
        }
        self.tts.stop();
        emit(
            &json!({"event":"turn_interrupted","turn":turn.id,"generation_active":active,
            "audio_active":had_audio,"cancel_us":us(started)}),
        )?;
        state_result?;
        Ok(active && had_audio)
    }

    async fn finish(&mut self) -> AudioResult<()> {
        let deadline = Instant::now() + Duration::from_secs(160);
        while self.turn.is_some() {
            self.tick()?;
            if Instant::now() >= deadline {
                return Err(io::Error::other("dialogue timed out").into());
            }
            tokio::time::sleep(TICK).await;
        }
        Ok(())
    }
}

fn us(started: Instant) -> u64 {
    started.elapsed().as_micros() as u64
}

async fn speech_event(
    chat: &mut Chat<'_>,
    engine: &Engine,
    event: SpeechEvent,
    max_tokens: u32,
) -> AudioResult<bool> {
    let cancelled = if matches!(event, SpeechEvent::SpeechStart { .. }) {
        chat.interrupt(VoiceState::Listening).await?
    } else {
        false
    };
    emit(&event)?;
    if let SpeechEvent::Final { text, .. } = event {
        if text.is_empty() {
            chat.visuals.set(VoiceState::Idle)?;
        } else {
            chat.start(engine, &text, max_tokens)?;
        }
    }
    Ok(cancelled)
}

async fn microphone(
    chat: &mut Chat<'_>,
    engine: &Engine,
    vosk: &Vosk,
    duration: Duration,
    headphones: bool,
) -> AudioResult<()> {
    let mut speech = Speech::new(vosk)?;
    let mut capture = Capture::open()?;
    emit(&json!({"event":"ready","microphone":capture.name,"barge_in":headphones}))?;
    let deadline = Instant::now() + duration;
    let mut pcm = [0; FRAME];
    let mut position = 0;
    let mut gated = false;
    while Instant::now() < deadline {
        if capture.next(&mut pcm, &mut position, Duration::ZERO)? {
            let speaking = chat.tts.playing();
            if headphones || (!speaking && chat.tts.echo_clear()) {
                gated = false;
                for event in speech.feed(&pcm)? {
                    speech_event(chat, engine, event, 160).await?;
                }
            } else if !gated {
                speech.reset();
                gated = true;
            }
        } else {
            tokio::time::sleep(TICK).await;
        }
        chat.tick()?;
    }
    chat.interrupt(VoiceState::Idle).await?;
    Ok(())
}

async fn replay_interruption(
    chat: &mut Chat<'_>,
    engine: &Engine,
    vosk: &Vosk,
    wav: &Path,
    initial: Option<&Path>,
) -> AudioResult<()> {
    let frames = wave_frames(wav)?;
    let mut speech = Speech::new(vosk)?;
    let mut audio_clock = tokio::time::interval(Duration::from_millis(20));
    audio_clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    if let Some(initial) = initial {
        for frame in wave_frames(initial)? {
            audio_clock.tick().await;
            for event in speech.feed(&frame)? {
                speech_event(chat, engine, event, 384).await?;
            }
        }
        if chat.turn.is_none() {
            return Err(io::Error::other("initial WAV did not produce a question").into());
        }
    } else {
        chat.start(engine, "Назови двадцать интересных фактов о планетах. Каждый факт — отдельное полное предложение. Продолжай до конца списка.", 384)?;
    }
    let ready = Instant::now() + Duration::from_secs(35);
    loop {
        chat.tick()?;
        if chat.tts.first_audio_us().is_some() {
            break;
        }
        if Instant::now() >= ready || chat.turn.is_none() {
            return Err(io::Error::other("no Qwen audio to interrupt").into());
        }
        tokio::time::sleep(TICK).await;
    }
    audio_clock.reset();
    let mut cancelled = false;
    for frame in frames {
        audio_clock.tick().await;
        for event in speech.feed(&frame)? {
            if !cancelled && matches!(event, SpeechEvent::SpeechStart { .. }) {
                let server_was_busy = engine.is_busy().await.map_err(llm_error)?;
                cancelled = speech_event(chat, engine, event, 96).await? && server_was_busy;
                if !cancelled {
                    return Err(io::Error::other("fixture missed concurrent Qwen and audio").into());
                }
                let started = Instant::now();
                engine
                    .wait_idle(Duration::from_secs(5))
                    .await
                    .map_err(llm_error)?;
                emit(
                    &json!({"event":"llama_idle_after_cancel","pid":engine.ready().pid,"idle_us":us(started)}),
                )?;
            } else {
                speech_event(chat, engine, event, 96).await?;
            }
        }
        chat.tick()?;
    }
    if !cancelled || chat.sequence != 2 {
        return Err(io::Error::other("interruption did not produce a new utterance").into());
    }
    chat.finish().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_routing_is_independent_of_speech_preference() {
        let mut chat = Chat::new(None);
        chat.set_visual_state(VoiceState::Listening).unwrap();
        chat.begin_workspace_reply().unwrap();
        assert_eq!(chat.visual_state(), VoiceState::Idle);
        assert!(chat.visuals.workspace);
        chat.command_notice(VoiceState::Error, "Нет команды")
            .unwrap();
        chat.tick().unwrap();
        assert_eq!(chat.take_reply().unwrap().0, "Нет команды");
        chat.set_voice(false);
        assert!(!chat.visuals.workspace);
    }

    #[test]
    fn no_visible_text_at_the_length_limit_is_not_a_model_failure() -> AudioResult<()> {
        let mut chat = Chat::new(None);
        let prefix = "            \n";
        chat.reply_to_question("Вопрос".into(), prefix.into())?;
        chat.turn.as_mut().unwrap().finish_generation(true);
        chat.tick()?;
        let (text, _, limited) = chat.take_reply().unwrap();
        assert!(limited);
        assert_eq!(
            text.strip_prefix(prefix),
            Some("Достигнут предел длины ответа.")
        );
        assert!(!chat.generation_failed());
        assert!(!chat.has_context());
        Ok(())
    }

    #[tokio::test]
    async fn local_explanation_keeps_only_the_finished_dialogue() -> AudioResult<()> {
        let mut chat = Chat::new(None);
        let question = "Что значит закрыть ДС?";
        chat.reply_to_question(question.into(), "Отменённый ответ".into())?;
        assert!(chat.answering_question());
        chat.interrupt(VoiceState::Idle).await?;
        assert!(chat.context.messages().is_empty());
        chat.reply_to_question(question.into(), "Закрыть окна Discord.".into())?;
        chat.tick()?;
        assert!(!chat.answering_question());
        assert!(chat.has_context());
        assert_eq!(chat.context.messages()[0].content, question);
        assert_eq!(chat.context.messages()[1].content, "Закрыть окна Discord.");
        chat.reply("Готово".into())?;
        assert!(!chat.answering_question());
        chat.tick()?;
        assert_eq!(chat.context.messages().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_turn_cannot_authorize_stop_for_the_next_reply() -> AudioResult<()> {
        let mut chat = Chat::new(None);
        chat.reply("Первый ответ".into())?;
        let first = chat.stop_turn(true).unwrap();
        chat.mute_output();
        chat.interrupt(VoiceState::Idle).await?;
        assert_eq!(chat.stop_turn(true), None);
        assert!(chat.take_reply().is_none());
        chat.reply("Второй ответ".into())?;
        assert_ne!(chat.stop_turn(true).unwrap(), first);
        chat.tick()?;
        assert_eq!(chat.take_reply().unwrap().0, "Второй ответ");
        Ok(())
    }

    #[test]
    #[ignore = "requires Qwen, Parakeet and LEX_CACHE_QUESTION_WAV (Russian cache question)"]
    fn windows_dialogue_voice_to_text_followup() -> AudioResult<()> {
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let wave = std::env::var("LEX_CACHE_QUESTION_WAV")?;
        let pcm: Vec<_> = wave_frames(Path::new(&wave))?
            .into_iter()
            .flatten()
            .collect();
        let prompt =
            lex_audio::asr::Engine::Parakeet.recognize(&assets, &assets.join("runtime"), &pcm)?;
        assert!(prompt.to_lowercase().contains("кэш") || prompt.to_lowercase().contains("кеш"));
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let engine = Engine::start(
                    &assets.join("runtime/llama/llama-server.exe"),
                    &assets.join("models/llm/Qwen3.5-4B-Q4_K_M.gguf"),
                    Backend::Cpu,
                )
                .await
                .map_err(llm_error)?;
                let mut chat = Chat::new(None);
                for request in [prompt.as_str(), "А теперь одним предложением."]
                {
                    chat.start(&engine, request, 256)?;
                    chat.finish().await?;
                    let answer = chat.take_reply().unwrap().0.to_lowercase();
                    assert!(answer.contains("кэш") || answer.contains("кеш"), "{answer}");
                }
                Ok(())
            })
    }

    #[test]
    #[ignore = "requires isolated installed Qwen and native llama.cpp on Windows"]
    fn windows_dialogue_context_qwen_restore_switch_and_cancel() -> AudioResult<()> {
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let model = std::fs::read_dir(assets.join("models/llm"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "gguf")
            })
            .ok_or_else(|| io::Error::other("Qwen fixture missing"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let engine = Engine::start(
                &assets.join("runtime/llama/llama-server.exe"),
                &model,
                Backend::Cpu,
            )
            .await
            .map_err(llm_error)?;
            let profile = crate::test_profile::TestProfile::new();
            let path = profile.path().join("conversations.json");
            let mut history = crate::dialogue_context::Service::open(path.clone());
            let mut chat = Chat::new(None);
            let prompt =
                "Запомни для нашей беседы: тестовый маяк называется Ладога. Ответь кратко.";
            history.begin(prompt.into(), true);
            chat.start(&engine, prompt, 96)?;
            chat.finish().await?;
            let answer = chat.take_reply().expect("completed answer").0;
            history.finish(&answer)?;
            drop(history);
            let mut history = crate::dialogue_context::Service::open(path);
            chat.set_context(history.context());
            assert_eq!(chat.context.messages().len(), 2);
            chat.start(
                &engine,
                "Как называется наш тестовый маяк? Ответь только названием.",
                64,
            )?;
            chat.finish().await?;
            let answer = chat.take_reply().expect("contextual answer").0;
            assert!(
                answer.to_lowercase().contains("ладога"),
                "context not reflected: {answer}"
            );
            let saved = chat.context.messages().len();
            chat.start(
                &engine,
                "Назови двадцать интересных фактов о планетах.",
                160,
            )?;
            chat.interrupt(VoiceState::Idle).await?;
            engine
                .wait_idle(Duration::from_secs(5))
                .await
                .map_err(llm_error)?;
            assert_eq!(chat.context.messages().len(), saved);
            assert!(chat.take_reply().is_none());
            assert!(history.select(None)?);
            chat.set_context(history.context());
            assert!(chat.context.messages().is_empty());
            chat.reply("Локальная команда не является репликой пользователя".into())?;
            chat.finish().await?;
            assert!(chat.context.messages().is_empty());
            assert!(history.select(Some(0))?);
            chat.set_context(history.context());
            assert_eq!(chat.context.messages()[0].content, prompt);
            for (request, answer) in [
                (
                    "Объясни простыми словами, почему небо голубое",
                    "Небо кажется голубым из-за того, что солнечный свет, проходя через атмосферу, рассеивается в воздухе, и коротковолновый синий цвет рассеивается сильнее, чем другие.",
                ),
                (
                    "Почему оно краснеет на закате?",
                    "На закате небо краснеет, потому что свет проходит через большую толщу атмосферы, и синий цвет полностью рассеивается, оставив нам только длинные красные и оранжевые волны.",
                ),
                (
                    "Назови столицу Франции",
                    "Столицей Франции является Париж.",
                ),
            ] {
                chat.context.complete(request.into(), answer.into());
            }
            chat.start(&engine, "На какой реке стоит этот город?", 160)?;
            chat.finish().await?;
            let followup = chat.take_reply().expect("contextual follow-up").0;
            let followup_lower = followup.to_lowercase();
            assert!(
                followup_lower.contains("сен") && followup_lower.contains("париж"),
                "last answer did not resolve the reference: {followup}"
            );
            chat.set_context(Vec::new());
            chat.start(&engine, "Подробно объясни устройство компьютера.", 4)?;
            chat.finish().await?;
            let (partial, _, limited) = chat.take_reply().expect("limited answer");
            assert!(limited);
            assert!(partial.ends_with("…\nДостигнут предел длины ответа."), "{partial}");
            assert!(!chat.has_context());
            emit(
                &json!({"event":"context_verified","restored_pairs":1,"qwen_answer":answer,
                "cancel_preserved":true,"new_conversation_empty":true,"backend":"cpu"}),
            )?;
            Ok(())
        })
    }

    #[test]
    #[ignore = "requires Windows output device and isolated installed Piper and Vosk assets"]
    fn windows_tts_service_reply_interrupt_and_restart() -> AudioResult<()> {
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let piper = Piper::open(
            &assets.join("runtime/piper/piper.exe"),
            &assets.join("models/piper/ru_RU-denis-medium.onnx"),
        )?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let mut chat = Chat::new(Some(&piper));
            chat.reply("Проверим окружение и зависимости. Затем откроем три файла.".into())?;
            assert!(chat.spoken_chunk().is_none());
            assert!(chat
                .tts
                .visible(&chat.turn.as_ref().unwrap().output)
                .is_empty());
            // A settings change does not retroactively silence an already started reply.
            chat.set_voice(false);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut peak = 0_f32;
            while chat.tts.first_audio_us().is_none()
                || peak == 0.
                || chat.spoken_chunk().and_then(|spoken| spoken.word).is_none()
            {
                chat.tick()?;
                peak = peak.max(chat.tts.level());
                assert!(
                    Instant::now() < deadline,
                    "Piper did not produce callback audio"
                );
                tokio::time::sleep(TICK).await;
            }
            assert!(chat.tts.playing());
            assert!(chat.tts.first_audio_us().unwrap() > 0);
            assert_eq!(
                chat.tts.visible(&chat.turn.as_ref().unwrap().output),
                "Проверим окружение и зависимости."
            );
            chat.interrupt(VoiceState::Listening).await?;
            assert!(!chat.tts.playing());
            assert!(chat.tts.first_audio_us().is_none());
            assert!(
                chat.spoken_chunk().is_none(),
                "cancelled speech must clear read-along"
            );
            assert!(
                chat.take_reply().is_none(),
                "cancelled reply must not complete"
            );
            chat.reply("Следующий ответ без озвучивания".into())?;
            chat.tick()?;
            assert!(!chat.is_active());
            assert_eq!(
                chat.take_reply().unwrap().0,
                "Следующий ответ без озвучивания"
            );
            chat.set_voice(true);
            chat.reply_outcome(
                "Сейчас двенадцать часов. Повторный запуск голоса работает.".into(),
                VoiceState::Success,
            )?;
            let mut first = false;
            let mut second = false;
            let deadline = Instant::now() + Duration::from_secs(25);
            while chat.is_active() {
                chat.tick()?;
                if let Some(spoken) = chat.spoken_chunk() {
                    if spoken.text.starts_with("Сейчас") {
                        assert!(!second);
                        first = true;
                    } else {
                        assert!(first && spoken.text.starts_with("Повторный"));
                        second = true;
                    }
                }
                assert!(Instant::now() < deadline);
                tokio::time::sleep(TICK).await;
            }
            assert!(first && second);
            assert!(chat.take_reply().is_some());
            assert!(
                !chat.available_for_wake(),
                "natural completion must suppress echo"
            );
            tokio::time::sleep(Duration::from_millis(260)).await;
            assert!(chat.available_for_wake());
            Ok(())
        })
    }
}

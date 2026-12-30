//! Microphone, acoustic decoders/buffers and STT task ownership; no UI or executors.
use lex_audio::{device::Capture, parakeet::Worker, speech::FRAME, AudioResult};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

mod acoustic;
mod decoder;
mod replay;
pub(crate) use acoustic::{Operation, Output};
use decoder::Recognizer;
pub(crate) use decoder::{
    frame_has_voice, normalize_voice_text, quick_wake_query, steam_wake_candidate, strip_wake_word,
    Completion,
};
pub(crate) use replay::Replay;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VoiceMode {
    Command,
    Dictate,
    Write,
    Selection,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputSource {
    Wake,
    RightAlt,
    Capsule,
    VoiceSession,
    ExplorerFollowup,
    DictationHotkey,
    Workspace,
    #[cfg(test)]
    Test,
}

impl InputSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::RightAlt => "right_alt",
            Self::Capsule => "capsule",
            Self::VoiceSession => "voice_session",
            Self::ExplorerFollowup => "explorer_followup",
            Self::DictationHotkey => "dictation_hotkey",
            Self::Workspace => "workspace",
            #[cfg(test)]
            Self::Test => "test",
        }
    }

    pub(crate) fn addresses_lex(self) -> bool {
        matches!(self, Self::Wake | Self::VoiceSession)
    }
}

pub(crate) struct RecognitionRequest<'a> {
    pub engine: lex_audio::asr::Engine,
    pub pcm: Vec<i16>,
    pub fallback: &'a str,
    pub source: InputSource,
    pub tail: u64,
    pub wake_check: bool,
    pub confirmed_wake: bool,
    pub command_offset: Option<usize>,
    pub explorer_followup: bool,
    pub mode: VoiceMode,
}
pub(crate) struct Started {
    pub engine: &'static str,
    pub warmed: bool,
    pub speech_tail_ms: Option<f64>,
}
pub(crate) struct DeviceError {
    pub message: String,
    pub report: bool,
    pub opening: bool,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Markers {
    last_voice: Option<Instant>,
    provisional: bool,
}

struct Buffers {
    pcm: [i16; FRAME],
    position: usize,
    recorded: Vec<i16>,
    wake_prefix: Vec<i16>,
    backlog: VecDeque<([i16; FRAME], Instant)>,
    markers: Markers,
}
impl Default for Buffers {
    fn default() -> Self {
        Self {
            pcm: [0; FRAME],
            position: 0,
            recorded: Vec::new(),
            wake_prefix: Vec::new(),
            backlog: VecDeque::new(),
            markers: Markers::default(),
        }
    }
}
impl Buffers {
    fn clear(&mut self) {
        self.recorded.clear();
        self.wake_prefix.clear();
        self.backlog.clear();
        self.markers = Markers::default();
        self.position = 0;
    }
    fn note_frame(&mut self, at: Instant) {
        if frame_has_voice(&self.pcm) {
            self.markers.last_voice = Some(at);
        }
    }
    fn record_frame(&mut self) {
        self.recorded.extend_from_slice(&self.pcm);
    }
    fn pad_partial(&mut self) -> bool {
        if self.position == 0 {
            return false;
        }
        self.recorded.extend_from_slice(&self.pcm[..self.position]);
        self.pcm[self.position..].fill(0);
        self.position = 0;
        true
    }
    fn buffer_wake(&mut self, at: Instant) {
        if self.backlog.len() < 750 {
            self.backlog.push_back((self.pcm, at));
        }
    }
    fn take_backlog(&mut self) -> VecDeque<([i16; FRAME], Instant)> {
        std::mem::take(&mut self.backlog)
    }
}

struct Microphone {
    capture: Option<Capture>,
    retry: Instant,
    failed: bool,
    last_reported: Option<String>,
}
impl Microphone {
    fn new() -> Self {
        Self {
            capture: None,
            retry: Instant::now(),
            failed: false,
            last_reported: None,
        }
    }
    fn can_open(&self, now: Instant) -> bool {
        self.capture.is_none() && now >= self.retry
    }
    fn failure(&mut self, message: String, opening: bool, now: Instant) -> DeviceError {
        self.capture = None;
        self.retry = now + Duration::from_secs(2);
        let report = !self.failed;
        self.failed = true;
        DeviceError {
            message,
            report,
            opening,
        }
    }
    fn reset_device(&mut self, now: Instant) {
        self.capture = None;
        self.retry = now;
        self.failed = false;
    }
    fn changed(&mut self) -> Option<Option<String>> {
        let name = self.capture.as_ref().map(|capture| capture.name.as_str());
        if name == self.last_reported.as_deref() {
            return None;
        }
        self.last_reported = name.map(str::to_owned);
        Some(self.last_reported.clone())
    }
}

pub(crate) struct Service {
    worker: Option<acoustic::Worker>,
    paths: Option<(PathBuf, PathBuf)>,
    pub changed: Arc<tokio::sync::Notify>,
    ready: bool,
    sequence: u64,
    active: Option<u64>,
    discard: bool,
    resets: usize,
    reset: (bool, bool),
    cancel_by: Option<Instant>,
    buffers: Buffers,
    microphone: Microphone,
    recognizer: Recognizer,
    error: Option<String>,
}
impl Service {
    pub fn new(assets: PathBuf, runtime: PathBuf, speech: Option<&Path>) -> Self {
        let paths = (runtime.join("vosk/libvosk.dll"), assets.join("models/vosk"));
        let mut service = Self::text_only(assets, runtime);
        if let Some(root) = speech {
            service.recognizer = Recognizer::new(root.to_owned(), root.join("runtime"));
        }
        service.paths = Some(paths);
        service.recover();
        service
    }
    pub fn text_only(assets: PathBuf, runtime: PathBuf) -> Self {
        Self {
            worker: None,
            paths: None,
            changed: Arc::default(),
            ready: false,
            sequence: 0,
            active: None,
            discard: false,
            resets: 0,
            reset: (false, false),
            cancel_by: None,
            buffers: Buffers::default(),
            microphone: Microphone::new(),
            recognizer: Recognizer::new(assets, runtime),
            error: None,
        }
    }
    pub fn recover(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let Some((dll, model)) = &self.paths else {
            return;
        };
        match acoustic::Worker::start(dll.clone(), model.clone(), self.changed.clone()) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => self.error = Some(error.to_string()),
        }
    }
    pub fn running(&self) -> bool {
        self.active.is_some() || self.resets != 0
    }
    pub fn cancel_acoustic(&mut self) {
        if self.ready {
            // A normal reset keeps the warm helper. If a discarded call or the
            // reset stalls, replace the worker and signal cancellation directly.
            self.cancel_by = Some(Instant::now() + Duration::from_millis(45));
        }
    }
    pub fn close_acoustic(&mut self) {
        self.worker = None;
        self.ready = false;
        self.active = None;
        self.discard = false;
        self.resets = 0;
        self.reset = (false, false);
        self.cancel_by = None;
    }
    fn flush_reset(&mut self) -> std::io::Result<()> {
        if self.ready && self.reset != (false, false) {
            let (wake, speech) = std::mem::take(&mut self.reset);
            self.worker
                .as_ref()
                .expect("ready Vosk worker")
                .send(0, Operation::Reset { wake, speech })?;
            self.resets += 1;
        }
        Ok(())
    }
    pub fn request(&mut self, operation: Operation) -> AudioResult<()> {
        let result = (|| {
            self.flush_reset()?;
            assert!(self.active.is_none(), "one acoustic request at a time");
            self.sequence = self.sequence.wrapping_add(1).max(1);
            self.worker
                .as_ref()
                .ok_or_else(|| std::io::Error::other("Vosk unavailable"))?
                .send(self.sequence, operation)?;
            self.active = Some(self.sequence);
            self.discard = false;
            Ok(())
        })();
        self.decoder_result(result)
    }
    pub fn acoustic_result(&mut self) -> AudioResult<Option<Output>> {
        let result = self.poll_acoustic();
        self.decoder_result(result)
    }
    fn poll_acoustic(&mut self) -> AudioResult<Option<Output>> {
        if self.worker.is_none() {
            if let Some(error) = &self.error {
                return Err(std::io::Error::other(error.clone()).into());
            }
            return Ok(None);
        }
        while let Some(reply) = self.worker.as_ref().and_then(acoustic::Worker::poll) {
            let (id, output) = reply.map_err(std::io::Error::other)?;
            match output {
                Output::Ready => {
                    self.ready = true;
                    return Ok(Some(output));
                }
                Output::Reset => self.resets = self.resets.saturating_sub(1),
                _ if self.active == Some(id) => {
                    self.active = None;
                    if !std::mem::take(&mut self.discard) {
                        return Ok(Some(output));
                    }
                }
                _ => {}
            }
        }
        self.flush_reset()?;
        if self
            .cancel_by
            .is_some_and(|deadline| Instant::now() >= deadline)
            && self.running()
        {
            self.close_acoustic();
            self.recover();
        } else if !self.running() {
            self.cancel_by = None;
        }
        Ok(None)
    }
    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
    fn decoder_result<T>(&mut self, result: AudioResult<T>) -> AudioResult<T> {
        if let Err(error) = &result {
            self.error.get_or_insert_with(|| error.to_string());
            self.microphone.capture = None;
            self.recognizer.cancel();
            self.close_acoustic();
            self.buffers.clear();
            self.buffers.pcm.fill(0);
        }
        result
    }
    pub fn available(&self) -> bool {
        self.ready
    }
    pub fn busy(&self) -> bool {
        self.recognizer.busy()
    }
    pub fn checking_wake(&self) -> bool {
        self.recognizer.checking_wake()
    }
    pub async fn poll(&mut self) -> Option<Completion> {
        self.recognizer.poll().await
    }
    pub fn start(
        &mut self,
        request: RecognitionRequest<'_>,
        worker: Option<Worker>,
        is_custom: impl Fn(&str) -> bool + Send + 'static,
        make_prompt: impl FnOnce(&str) -> String,
    ) -> std::io::Result<Option<Started>> {
        if !self.available() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "voice input is unavailable",
            ));
        }
        let engine = request.engine.name();
        let prefix = self
            .buffers
            .markers
            .provisional
            .then(|| self.take_wake_prefix());
        let started = self
            .recognizer
            .start(request, prefix, worker, is_custom, make_prompt)?;
        Ok(started.map(|warmed| {
            self.buffers.markers.provisional = false;
            Started {
                engine,
                warmed,
                speech_tail_ms: self
                    .buffers
                    .markers
                    .last_voice
                    .take()
                    .map(|at| at.elapsed().as_secs_f64() * 1000.0),
            }
        }))
    }
    pub fn ensure_microphone(
        &mut self,
        need: bool,
        name: Option<&str>,
        now: Instant,
    ) -> Option<DeviceError> {
        if !need || !self.available() {
            self.microphone.capture = None;
            self.buffers.position = 0;
            return None;
        }
        if self.microphone.can_open(now) {
            match Capture::open_named(name) {
                Ok(capture) => {
                    self.microphone.capture = Some(capture);
                    self.microphone.failed = false;
                }
                Err(error) => return Some(self.microphone.failure(error.to_string(), true, now)),
            }
        }
        None
    }
    pub fn read_microphone(&mut self, now: Instant) -> Result<bool, DeviceError> {
        let Some(capture) = self.microphone.capture.as_mut() else {
            return Ok(false);
        };
        capture
            .next(
                &mut self.buffers.pcm,
                &mut self.buffers.position,
                Duration::ZERO,
            )
            .map_err(|error| self.microphone.failure(error.to_string(), false, now))
    }
    pub fn reset_device(&mut self, now: Instant) {
        self.microphone.reset_device(now);
    }
    pub fn close_microphone(&mut self) {
        self.microphone.capture = None;
    }
    pub fn microphone_changed(&mut self) -> Option<Option<String>> {
        self.microphone.changed()
    }
    pub fn reset_utterance(&mut self) {
        self.buffers.clear();
        self.recognizer.cancel();
        if self.ready {
            self.discard = self.active.is_some();
            self.reset = (true, true);
        }
    }
    pub fn reset_wake(&mut self) {
        if self.ready {
            self.reset.0 = true;
        }
    }
    pub fn frame(&self) -> &[i16; FRAME] {
        &self.buffers.pcm
    }
    pub fn set_frame(&mut self, frame: [i16; FRAME]) {
        self.buffers.pcm = frame;
    }
    pub fn note_frame(&mut self, at: Instant) {
        self.buffers.note_frame(at);
    }
    pub fn record_frame(&mut self) {
        self.buffers.record_frame();
    }
    pub fn record_followup_frame(&mut self) {
        if self.buffers.recorded.len() < 16 * 16000 {
            self.buffers.record_frame();
        }
    }
    pub fn take_recording(&mut self) -> Vec<i16> {
        std::mem::take(&mut self.buffers.recorded)
    }
    #[cfg(test)]
    pub fn has_recording(&self) -> bool {
        !self.buffers.recorded.is_empty()
    }
    pub fn trim_recording(&mut self, keep: usize) {
        self.buffers
            .recorded
            .drain(..self.buffers.recorded.len().saturating_sub(keep));
    }
    pub fn markers(&self) -> Markers {
        self.buffers.markers
    }
    pub fn restore_markers(&mut self, markers: Markers) {
        self.buffers.markers = markers;
    }
    pub fn take_provisional(&mut self) -> bool {
        std::mem::take(&mut self.buffers.markers.provisional)
    }
    pub fn take_wake_prefix(&mut self) -> Vec<i16> {
        std::mem::take(&mut self.buffers.wake_prefix)
    }
    pub fn set_wake_prefix(&mut self, prefix: Vec<i16>) {
        self.buffers.wake_prefix = prefix;
    }
    pub fn prepare_followup(&mut self, provisional: bool) {
        if self.ready {
            self.reset.1 = true;
        }
        self.buffers.recorded.clear();
        self.buffers.markers.last_voice = None;
        self.buffers.markers.provisional = provisional;
    }
    pub fn clear_backlog(&mut self) {
        self.buffers.backlog.clear();
    }
    pub fn buffer_wake(&mut self, at: Instant) {
        self.buffers.buffer_wake(at);
    }
    pub fn ready_for_wake_command(&self, provisional: bool) -> bool {
        !provisional && !self.busy() && !self.backlog_has_voice()
    }
    pub fn backlog_has_voice(&self) -> bool {
        self.buffers
            .backlog
            .iter()
            .any(|(frame, _)| frame_has_voice(frame))
    }
    pub fn take_backlog(&mut self) -> VecDeque<([i16; FRAME], Instant)> {
        self.buffers.take_backlog()
    }
    pub fn frame_operation(&self, wake: bool) -> Operation {
        Operation::Frame(self.buffers.pcm, wake)
    }
    pub fn dictation_frame_operation(&self) -> Operation {
        Operation::DictationFrame(self.buffers.pcm)
    }
    pub fn finish_operation(&mut self) -> Operation {
        Operation::Finish(self.buffers.pad_partial().then_some(self.buffers.pcm))
    }
}

#[cfg(test)]
mod tests;

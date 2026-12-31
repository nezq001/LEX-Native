mod job;
mod process;
mod read_ahead;
mod timeline;

use crate::{vosk::narrow_engine_path, AudioResult};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::Receiver,
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// One idle Piper process for a pending phrase. No output device is opened.
pub struct Preloaded<'a> {
    piper: &'a Piper,
    child: process::Process,
    stdin: fs::File,
    stdout: process::Output,
}

impl Preloaded<'_> {
    pub fn speak_for_alignment(self, text: &str) -> AudioResult<Playback> {
        self.piper.start(text, true, false, Some(self))
    }
}

pub struct Piper {
    executable: PathBuf,
    voice: PathBuf,
    config: PathBuf,
    source_rate: u32,
}

#[derive(Default)]
struct State {
    visual_rms: AtomicU32,
    held: AtomicBool,
    muted: AtomicBool,
    input_done: AtomicBool,
    drained: AtomicBool,
    failed: AtomicBool,
    first_us: AtomicU64,
    first_scheduled_us: AtomicU64,
    progress_us: AtomicU64,
    last_scheduled_us: AtomicU64,
}

pub struct Playback {
    stream: Option<cpal::Stream>,
    child: process::Process,
    reader: Option<JoinHandle<io::Result<()>>>,
    source_reader: Option<JoinHandle<io::Result<()>>>,
    alignment_pcm: Option<Receiver<Vec<i16>>>,
    clock: Option<timeline::Clock>,
    state: Arc<State>,
    started: Instant,
}

impl Piper {
    /// Existing runtime and voice locations, for optional local alignment resources.
    pub fn paths(&self) -> (&Path, &Path) {
        (&self.executable, &self.voice)
    }

    pub fn open(executable: &Path, voice: &Path) -> AudioResult<Self> {
        let executable = narrow_engine_path(executable)?;
        let config = narrow_engine_path(&voice.with_extension("onnx.json"))?;
        let voice = narrow_engine_path(voice)?;
        let metadata: serde_json::Value = serde_json::from_slice(&fs::read(&config)?)?;
        let source_rate = metadata["audio"]["sample_rate"]
            .as_u64()
            .filter(|rate| (8000..=96000).contains(rate))
            .ok_or_else(|| io::Error::other("Piper voice sample rate unavailable"))?
            as u32;
        Ok(Self {
            executable,
            voice,
            config,
            source_rate,
        })
    }

    pub fn speak(&self, text: &str) -> AudioResult<Playback> {
        self.start(text, false, false, None)
    }

    /// Capture a bounded copy of the real Piper PCM for asynchronous word alignment.
    /// Playback begins immediately and never waits for the alignment consumer.
    pub fn speak_for_alignment(&self, text: &str) -> AudioResult<Playback> {
        self.start(text, true, false, None)
    }

    /// Synthesize one phrase into the bounded buffer without consuming it on the device.
    pub fn prepare(&self, text: &str, alignment: bool) -> AudioResult<Playback> {
        self.start(text, alignment, true, None)
    }

    /// Overlap voice loading with text generation. Drop to cancel without playback.
    pub fn preload(&self) -> AudioResult<Preloaded<'_>> {
        let cwd = self
            .executable
            .parent()
            .ok_or_else(|| io::Error::other("invalid Piper path"))?;
        let espeak_data = cwd.join("espeak-ng-data");
        let (child, stdin, stdout) = process::Process::start(
            &self.executable,
            cwd,
            &[
                OsStr::new("--model"),
                self.voice.as_os_str(),
                OsStr::new("--config"),
                self.config.as_os_str(),
                OsStr::new("--espeak_data"),
                espeak_data.as_os_str(),
                OsStr::new("--output_raw"),
                // The next phrase has its own startup latency.
                OsStr::new("--sentence_silence"),
                OsStr::new("0.05"),
            ],
        )?;
        Ok(Preloaded {
            piper: self,
            child,
            stdin,
            stdout,
        })
    }

    fn start(
        &self,
        text: &str,
        alignment: bool,
        held: bool,
        preload: Option<Preloaded<'_>>,
    ) -> AudioResult<Playback> {
        // The fixed-size request fits in the 4 KiB stdin pipe, including the newline.
        if text.trim().is_empty() || text.len() > 3000 {
            return Err(io::Error::other("Piper text must contain 1 to 3000 UTF-8 bytes").into());
        }
        let started = Instant::now();
        let DeviceOutput {
            stream,
            state,
            writer,
            output_rate,
            clock,
        } = open_output(started, alignment, held)?;
        let Preloaded {
            child,
            mut stdin,
            mut stdout,
            ..
        } = match preload {
            Some(ready) if matches!(ready.child.try_wait(), Ok(None)) => ready,
            _ => self.preload()?,
        };
        let mut playback = Playback {
            stream: Some(stream),
            child,
            reader: None,
            source_reader: None,
            alignment_pcm: None,
            clock,
            state,
            started,
        };
        let state = playback.state.clone();
        let source_rate = self.source_rate;
        let text = text.to_owned();
        if alignment {
            let (source_reader, mut pcm, ready) =
                read_ahead::start(stdin, stdout, text, source_rate, state.clone());
            playback.source_reader = Some(source_reader);
            playback.alignment_pcm = Some(ready);
            playback.reader = Some(thread::spawn(move || {
                let result =
                    forward_pcm(&mut pcm, writer, &state, source_rate, output_rate, started);
                state.input_done.store(true, Ordering::Release);
                result
            }));
        } else {
            playback.reader = Some(thread::spawn(move || {
                let result = (|| {
                    stdin.write_all(text.as_bytes())?;
                    stdin.write_all(b"\n")?;
                    drop(stdin);
                    forward_pcm(
                        &mut stdout,
                        writer,
                        &state,
                        source_rate,
                        output_rate,
                        started,
                    )
                })();
                state.input_done.store(true, Ordering::Release);
                result
            }));
        }
        Ok(playback)
    }
}

#[cfg(test)]
fn isolated_piper() -> AudioResult<Piper> {
    let root = PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
    Piper::open(
        &root.join("runtime/piper/piper.exe"),
        &root.join("models/piper/ru_RU-denis-medium.onnx"),
    )
}

#[cfg(test)]
#[test]
#[ignore = "requires isolated Piper assets, no output device"]
fn windows_cancel_piper_during_first_phrase_and_restart() -> AudioResult<()> {
    let piper = isolated_piper()?;
    let cancel = |child: &mut process::Process| -> io::Result<u128> {
        assert!(child.try_wait()?.is_none());
        let start = Instant::now();
        child.stop();
        let elapsed = start.elapsed();
        assert!(child.try_wait()?.is_some());
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        Ok(elapsed.as_micros())
    };
    for delay_ms in [0, 5, 50, 150, 350, 750] {
        let mut loading = piper.preload()?;
        thread::sleep(Duration::from_millis(delay_ms));
        println!(
            "loading delay_ms={delay_ms} cancel_us={}",
            cancel(&mut loading.child)?
        );
    }
    for wait_for_pcm in [false, true] {
        let mut pending = piper.preload()?;
        // Keep stdin open so the process is still live at cancellation.
        writeln!(pending.stdin, "Первая фраза прервана.")?;
        if wait_for_pcm {
            pending.stdout.read_exact(&mut [0; 2048])?;
        }
        println!(
            "first_pcm={wait_for_pcm} cancel_us={}",
            cancel(&mut pending.child)?
        );
        drop(pending);

        let mut next = piper.preload()?;
        writeln!(next.stdin, "Проверка следующей фразы.")?;
        drop(next.stdin);
        let mut pcm = Vec::new();
        next.stdout.read_to_end(&mut pcm)?;
        assert!(pcm.len() > 16000 && pcm.iter().any(|&b| b != 0));
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires isolated Piper assets, reads PCM without playback"]
fn windows_preload_voice_pcm() -> AudioResult<()> {
    let piper = isolated_piper()?;
    for ahead in [false, true, true, false] {
        let start = Instant::now();
        let Preloaded {
            mut stdin,
            mut stdout,
            child,
            ..
        } = piper.preload()?;
        if ahead {
            thread::sleep(Duration::from_millis(900));
        }
        let sent = if ahead { Instant::now() } else { start };
        assert!(child.try_wait()?.is_none());
        stdin.write_all("Лёд плавает на поверхности воды.\n".as_bytes())?;
        drop(stdin);
        let mut head = [0; 2048];
        stdout.read_exact(&mut head)?;
        let first_ms = sent.elapsed().as_millis();
        let mut pcm = Vec::new();
        stdout.read_to_end(&mut pcm)?;
        assert!(pcm.len() > 16000 && pcm.iter().any(|&byte| byte != 0));
        println!(
            "ahead={ahead} first_ms={first_ms} total_ms={}",
            sent.elapsed().as_millis()
        );
    }
    Ok(())
}

impl Playback {
    pub fn release_prepared(&mut self) -> bool {
        if !self.state.held.load(Ordering::Acquire)
            || self.state.muted.load(Ordering::Acquire)
            || self
                .child
                .try_wait()
                .map_or(true, |status| status.is_some_and(|s| !s.success()))
            || (self.state.input_done.load(Ordering::Acquire)
                && self.state.progress_us.load(Ordering::Acquire) == 0)
        {
            return false;
        }
        self.state
            .progress_us
            .store(self.started.elapsed().as_micros() as u64, Ordering::Release);
        if !matches!(self.finished(), Ok(false)) {
            return false;
        }
        self.state.held.store(false, Ordering::Release);
        true
    }

    /// Return the complete, bounded 16 kHz mono Piper recording once it is available.
    /// Long, truncated, cancelled or failed utterances provide no alignment input.
    pub fn take_alignment_pcm(&mut self) -> Option<Vec<i16>> {
        if self.state.muted.load(Ordering::Acquire) || self.state.failed.load(Ordering::Acquire) {
            self.alignment_pcm = None;
            return None;
        }
        self.alignment_pcm.as_ref()?.try_recv().ok()
    }

    /// Position within actual Piper PCM, based on WASAPI's scheduled sample intervals.
    /// Output underruns hold this position until the next PCM interval reaches playback.
    pub fn position_ms(&self) -> Option<u32> {
        if self.state.muted.load(Ordering::Acquire) || self.state.failed.load(Ordering::Acquire) {
            return None;
        }
        self.clock.as_ref()?.position_ms(self.started.elapsed())
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.state.visual_rms.load(Ordering::Relaxed))
    }

    pub fn first_output_us(&self) -> Option<u64> {
        match self.state.first_us.load(Ordering::Acquire) {
            0 => None,
            value => Some(value),
        }
    }

    /// Whether the first audible PCM sample has reached its scheduled playback time.
    pub fn audible_started(&self) -> bool {
        let first = self.state.first_scheduled_us.load(Ordering::Acquire);
        first != 0
            && !self.state.muted.load(Ordering::Acquire)
            && self.started.elapsed().as_micros() >= u128::from(first)
    }

    pub fn finished(&mut self) -> AudioResult<bool> {
        if self
            .source_reader
            .as_ref()
            .is_some_and(|reader| reader.is_finished())
        {
            self.source_reader
                .take()
                .expect("finished Piper source reader")
                .join()
                .map_err(|_| io::Error::other("Piper source reader panicked"))??;
        }
        if let Some(reason) = stalled(
            self.started.elapsed().as_micros() as u64,
            self.state.progress_us.load(Ordering::Acquire),
        ) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, reason).into());
        }
        if self.state.failed.load(Ordering::Acquire) {
            return Err(io::Error::other("output stream failed").into());
        }
        if self
            .reader
            .as_ref()
            .is_some_and(|reader| reader.is_finished())
        {
            let reader = self.reader.take().expect("finished Piper reader");
            reader
                .join()
                .map_err(|_| io::Error::other("Piper reader panicked"))??;
        }
        if self.state.drained.load(Ordering::Acquire)
            && self.started.elapsed().as_micros()
                >= u128::from(self.state.last_scheduled_us.load(Ordering::Acquire))
        {
            if let Some(status) = self.child.try_wait()? {
                if !status.success() || self.first_output_us().is_none() {
                    return Err(io::Error::other("Piper did not produce audio").into());
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Mute the callback before dropping the output stream and stopping Piper.
    pub fn mute(&self) {
        self.state.muted.store(true, Ordering::Release);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.mute();
        self.stream.take();
        self.child.stop();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.source_reader.take() {
            let _ = reader.join();
        }
    }
}

struct DeviceOutput {
    stream: cpal::Stream,
    state: Arc<State>,
    writer: Producer<f32>,
    output_rate: u32,
    clock: Option<timeline::Clock>,
}

fn open_output(started: Instant, alignment: bool, held: bool) -> AudioResult<DeviceOutput> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| io::Error::other("no default output device"))?;
    let format = device.default_output_config()?;
    let output_rate = format.sample_rate().0;
    let (writer, reader) = RingBuffer::new((output_rate / 4) as usize);
    let state = Arc::new(State::default());
    state.held.store(held, Ordering::Relaxed);
    let (clock_writer, clock) = if alignment {
        let (writer, clock) = timeline::channel(output_rate);
        (Some(writer), Some(clock))
    } else {
        (None, None)
    };
    let config = format.config();
    let stream = match format.sample_format() {
        SampleFormat::F32 => output::<f32>(
            &device,
            &config,
            reader,
            state.clone(),
            started,
            clock_writer,
        )?,
        SampleFormat::I16 => output::<i16>(
            &device,
            &config,
            reader,
            state.clone(),
            started,
            clock_writer,
        )?,
        SampleFormat::U16 => output::<u16>(
            &device,
            &config,
            reader,
            state.clone(),
            started,
            clock_writer,
        )?,
        _ => return Err(io::Error::other("unsupported output sample format").into()),
    };
    stream.play()?;
    Ok(DeviceOutput {
        stream,
        state,
        writer,
        output_rate,
        clock,
    })
}

/// A short microphone-ready sound on the same output path as speech.
pub struct ListeningCue {
    _stream: cpal::Stream,
    state: Arc<State>,
    started: Instant,
}

fn cue_samples(pcm: &[u8]) -> io::Result<impl Read + '_> {
    // Allow the output to start before the short tone. The complete cue must fit
    // in the quarter-second ring while held, without waiting on the microphone loop.
    const LEAD: &[u8] = &[0; 80 * 24 * 2];
    if pcm.is_empty() || pcm.len() % 2 != 0 || pcm.len() > 24_000 / 2 - LEAD.len() {
        return Err(io::Error::other("invalid length for 24 kHz listening cue"));
    }
    Ok(LEAD.chain(pcm))
}

impl ListeningCue {
    /// Prebuffer signed 16-bit mono PCM at 24 kHz, without starting Piper.
    pub fn start(pcm: &[u8]) -> AudioResult<Self> {
        let mut samples = cue_samples(pcm)?;
        let started = Instant::now();
        let DeviceOutput {
            stream,
            writer,
            state,
            output_rate,
            ..
        } = open_output(started, false, true)?;
        forward_pcm(&mut samples, writer, &state, 24_000, output_rate, started)?;
        state.input_done.store(true, Ordering::Release);
        state.held.store(false, Ordering::Release);
        Ok(Self {
            _stream: stream,
            state,
            started,
        })
    }

    pub fn finished(&self) -> bool {
        let elapsed = self.started.elapsed();
        self.state.failed.load(Ordering::Acquire)
            || elapsed >= Duration::from_secs(1)
            || (self.state.drained.load(Ordering::Acquire)
                && elapsed.as_micros()
                    >= u128::from(self.state.last_scheduled_us.load(Ordering::Acquire)))
    }
}

fn output<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut reader: Consumer<f32>,
    state: Arc<State>,
    started: Instant,
    mut clock: Option<timeline::Writer>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let rate = u64::from(config.sample_rate.0);
    let errors = state.clone();
    device.build_output_stream(
        config,
        move |data: &mut [T], info| {
            if state.held.load(Ordering::Acquire) {
                data.fill(T::from_sample(0.0));
                return;
            }
            let callback_us = started.elapsed().as_micros() as u64;
            let timestamp = info.timestamp();
            let delay_us = timestamp
                .playback
                .duration_since(&timestamp.callback)
                .unwrap_or_default()
                .as_micros() as u64;
            let scheduled_us = callback_us + delay_us;
            let mut last = None;
            let mut drained = false;
            let mut energy = 0.;
            let mut span_start = None;
            for (index, frame) in data.chunks_exact_mut(channels).enumerate() {
                let sample = if state.muted.load(Ordering::Acquire) {
                    0.
                } else {
                    match reader.pop() {
                        Ok(value) => {
                            if span_start.is_none() {
                                span_start = Some(index);
                            }
                            last = Some(index);
                            value
                        }
                        Err(_) => {
                            if let (Some(clock), Some(first)) = (&mut clock, span_start.take()) {
                                clock.push(scheduled_us, first, index);
                            }
                            drained |= state.input_done.load(Ordering::Acquire);
                            0.
                        }
                    }
                };
                if sample.abs() > 0.001 && state.first_us.load(Ordering::Relaxed) == 0 {
                    state.first_scheduled_us.store(
                        (scheduled_us + index as u64 * 1_000_000 / rate).max(1),
                        Ordering::Release,
                    );
                    state.first_us.store(
                        started.elapsed().as_micros().max(1) as u64,
                        Ordering::Release,
                    );
                }
                energy += sample * sample;
                frame.fill(T::from_sample(sample));
            }
            if let (Some(clock), Some(first)) = (&mut clock, span_start.take()) {
                clock.push(scheduled_us, first, data.len() / channels);
            }
            let rms = (energy / (data.len() / channels).max(1) as f32).sqrt();
            state
                .visual_rms
                .store((rms * 8.).min(1.).to_bits(), Ordering::Relaxed);
            if let Some(index) = last {
                let end_us = scheduled_us + (index as u64 + 1) * 1_000_000 / rate;
                state.last_scheduled_us.store(end_us, Ordering::Release);
            }
            if drained {
                state.drained.store(true, Ordering::Release);
            }
        },
        move |_| errors.failed.store(true, Ordering::Release),
        None,
    )
}

fn forward_pcm(
    input: &mut impl Read,
    mut output: Producer<f32>,
    state: &State,
    source_rate: u32,
    target_rate: u32,
    started: Instant,
) -> io::Result<()> {
    let mut buffer = [0; 4096];
    let mut leftover = 0;
    let mut phase = 0;
    let mut previous = 0.;
    loop {
        let count = input.read(&mut buffer[leftover..])?;
        if count == 0 {
            return if leftover == 0 {
                Ok(())
            } else {
                Err(io::Error::other("truncated Piper PCM"))
            };
        }
        let end = count + leftover;
        for chunk in buffer[..end].chunks_exact(2) {
            let sample = f32::from(i16::from_le_bytes([chunk[0], chunk[1]])) / 32768.;
            phase += target_rate;
            while phase >= source_rate {
                phase -= source_rate;
                let position = 1. - phase as f32 / target_rate as f32;
                let value = previous + (sample - previous) * position;
                while output.push(value).is_err() {
                    if state.muted.load(Ordering::Acquire) || state.failed.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
            state.progress_us.store(
                started.elapsed().as_micros().max(1) as u64,
                Ordering::Release,
            );
            previous = sample;
        }
        leftover = end % 2;
        if leftover != 0 {
            buffer[0] = buffer[end - 1];
        }
        if state.muted.load(Ordering::Acquire) {
            return Ok(());
        }
    }
}

// Producer progress includes playback backpressure, not just the first audio callback.
fn stalled(elapsed_us: u64, progress_us: u64) -> Option<&'static str> {
    if elapsed_us >= 180_000_000 {
        Some("Piper playback exceeded three minutes")
    } else if progress_us == 0 && elapsed_us >= 10_000_000 {
        Some("Piper produced no PCM within ten seconds")
    } else if progress_us != 0 && elapsed_us.saturating_sub(progress_us) >= 5_000_000 {
        Some("Piper audio stalled for five seconds")
    } else {
        None
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    #[test]
    fn listening_cue_fits_held_output_and_preserves_samples() {
        assert!(cue_samples(&[]).is_err());
        assert!(cue_samples(&[1]).is_err());
        assert!(cue_samples(&[0; 170 * 48 + 2]).is_err());
        let pcm = [0x20, 0x10].repeat(170 * 24);
        for rate in [44_100, 48_000] {
            let (writer, mut reader) = RingBuffer::new(rate as usize / 2);
            let mut samples = cue_samples(&pcm).unwrap();
            forward_pcm(
                &mut samples,
                writer,
                &State::default(),
                24_000,
                rate,
                Instant::now(),
            )
            .unwrap();
            assert_eq!(reader.slots(), rate as usize / 4);
            for _ in 0..rate * 80 / 1000 {
                assert_eq!(reader.pop().unwrap(), 0.);
            }
            // The resampler interpolates the very first sample from silence.
            reader.pop().unwrap();
            assert_eq!(reader.pop().unwrap(), 0x1020 as f32 / 32768.);
        }
    }

    #[test]
    fn cancellation_releases_full_pcm_queue_without_an_output_callback() {
        let (producer, _consumer) = RingBuffer::new(1);
        let state = State::default();
        state.muted.store(true, Ordering::Release);
        let mut pcm = io::Cursor::new(vec![0; 8192]);
        let start = Instant::now();
        forward_pcm(&mut pcm, producer, &state, 16000, 16000, start).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }
    #[test]
    fn incomplete_pcm_is_an_error_not_a_successful_playback() {
        let (producer, _consumer) = RingBuffer::new(4);
        let mut pcm = io::Cursor::new(vec![0]);
        assert!(forward_pcm(
            &mut pcm,
            producer,
            &State::default(),
            16000,
            16000,
            Instant::now()
        )
        .is_err());
    }
    #[test]
    fn watchdog_distinguishes_slow_start_progress_and_stall() {
        assert!(stalled(9_000_000, 0).is_none());
        assert!(stalled(10_000_000, 0).is_some());
        assert!(stalled(20_000_000, 19_000_000).is_none());
        assert!(stalled(20_000_000, 14_000_000).is_some());
        assert!(stalled(180_000_000, 179_900_000).is_some());
    }
}

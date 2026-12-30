use super::{native, Recognition, WordTiming};
use crate::AudioResult;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::HashMap,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
const PREFIX: &str = "LEX_VOSK_V1 ";
const START: Duration = Duration::from_secs(15);
const CALL: Duration = Duration::from_secs(2);
#[derive(Serialize, Deserialize)]
pub(crate) enum Phase {
    Partial,
    Result,
    Final,
}
#[derive(Serialize, Deserialize)]
enum Request {
    Create {
        id: u64,
        wake: bool,
    },
    CheckWake {
        pcm: Vec<i16>,
        #[serde(default)]
        after_ms: u64,
    },
    PrepareAlignment,
    AlignWords {
        pcm: Vec<i16>,
        words: Vec<String>,
    },
    Accept {
        id: u64,
        pcm: Vec<i16>,
    },
    Read {
        id: u64,
        phase: Phase,
    },
    Reset {
        id: u64,
    },
    Free {
        id: u64,
    },
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Ready,
    Done,
    Accepted(bool),
    ConfusableWake(bool),
    Timings(Option<Vec<WordTiming>>),
    Text(Recognition),
    Error(String),
}
struct Process {
    child: Child,
    input: Option<ChildStdin>,
    alignment_writer: Option<AlignmentWriter>,
    output: Receiver<io::Result<Reply>>,
    cancel: Arc<AtomicBool>,
}

// Only alignment uses a large protocol message. Its owned writer allows the
// serial audio worker to stop a helper even if that helper stops reading stdin.
struct AlignmentWriter {
    input: Option<SyncSender<Vec<u8>>>,
    written: Receiver<io::Result<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AlignmentWriter {
    fn start(mut pipe: ChildStdin) -> io::Result<Self> {
        let (send, input) = mpsc::sync_channel::<Vec<u8>>(1);
        let (complete, written) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("lex-vosk-alignment-input".into())
            .spawn(move || {
                while let Ok(bytes) = input.recv() {
                    let result = pipe.write_all(&bytes).and_then(|_| pipe.flush());
                    let failed = result.is_err();
                    if complete.send(result).is_err() || failed {
                        break;
                    }
                }
            })?;
        Ok(Self {
            input: Some(send),
            written,
            thread: Some(thread),
        })
    }

    fn write(&self, request: &Request, cancel: &AtomicBool) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(request)?;
        bytes.push(b'\n');
        self.input
            .as_ref()
            .expect("owned alignment writer")
            .try_send(bytes)
            .map_err(|_| io::Error::other("Vosk alignment writer is unavailable"))?;
        receive(&self.written, CALL, cancel)
    }
}

impl Drop for AlignmentWriter {
    fn drop(&mut self) {
        self.input.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn receive<T>(
    output: &Receiver<io::Result<T>>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Vosk cancelled"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match output.recv_timeout(remaining.min(Duration::from_millis(10))) {
            Ok(reply) => {
                if cancel.load(Ordering::Acquire) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "Vosk cancelled"));
                }
                return reply;
            }
            Err(RecvTimeoutError::Timeout) if !remaining.is_zero() => {}
            Err(error) => {
                return Err(io::Error::other(format!(
                    "Vosk helper timeout/disconnect: {error}"
                )))
            }
        }
    }
}

impl Process {
    fn start(dll: &Path, model: &Path, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let executable = std::env::current_exe()?.with_file_name("lex-native.exe");
        let mut child = Command::new(executable)
            .arg("vosk-worker")
            .arg(dll)
            .arg(model)
            .arg(std::process::id().to_string())
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().expect("piped Vosk input");
        let output = child.stdout.take().expect("piped Vosk output");
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                // Bounded protocol records; PCM is only sent in the other direction.
                let mut line = String::new();
                let read = output.by_ref().take(65537).read_line(&mut line);
                let reply = match read {
                    Ok(0) => Err(io::Error::other("Vosk helper disconnected")),
                    Ok(_) if line.len() > 65536 => {
                        Err(io::Error::other("Vosk helper reply too large"))
                    }
                    Ok(_) => line
                        .strip_prefix(PREFIX)
                        .ok_or_else(|| io::Error::other("invalid Vosk helper protocol"))
                        .and_then(|s| serde_json::from_str(s).map_err(io::Error::other)),
                    Err(e) => Err(e),
                };
                let failed = reply.is_err();
                if tx.send(reply).is_err() || failed {
                    break;
                }
            }
        });
        let mut process = Self {
            child,
            input: Some(input),
            alignment_writer: None,
            output: rx,
            cancel,
        };
        match process.receive(START)? {
            Reply::Ready => Ok(process),
            Reply::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::other("Vosk helper not ready")),
        }
    }
    fn receive(&mut self, timeout: Duration) -> io::Result<Reply> {
        receive(&self.output, timeout, &self.cancel)
    }
    fn call(&mut self, request: &Request) -> io::Result<Reply> {
        if matches!(request, Request::AlignWords { .. }) && self.alignment_writer.is_none() {
            let pipe = self.input.take().expect("owned Vosk input");
            self.alignment_writer = Some(AlignmentWriter::start(pipe)?);
        }
        if let Some(writer) = &self.alignment_writer {
            writer.write(request, &self.cancel)?;
        } else {
            let mut input = BufWriter::new(self.input.as_mut().expect("owned Vosk input"));
            serde_json::to_writer(&mut input, request)?;
            input.write_all(b"\n")?;
            input.flush()?;
        }
        match self.receive(CALL)? {
            Reply::Error(e) => Err(io::Error::other(e)),
            reply => Ok(reply),
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Killing the helper closes the pipe before joining a possibly blocked writer.
        self.alignment_writer.take();
    }
}
struct State {
    process: Option<Process>,
    failed: bool,
    next: u64,
    floor: u64,
}
pub(super) struct Session {
    dll: PathBuf,
    model: PathBuf,
    state: RefCell<State>,
    cancel: Arc<AtomicBool>,
}
impl Session {
    pub fn new(dll: &Path, model: &Path, cancel: Arc<AtomicBool>) -> Self {
        Self {
            dll: dll.into(),
            model: model.into(),
            cancel,
            state: RefCell::new(State {
                process: None,
                failed: false,
                next: 0,
                floor: 0,
            }),
        }
    }
    pub fn failed(&self) -> bool {
        self.state.borrow().failed
    }
    pub fn recover(&self) {
        let mut state = self.state.borrow_mut();
        state.process = None;
        state.failed = false;
        state.floor = state.next;
    }
    fn call(&self, request: &Request) -> AudioResult<Reply> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Vosk cancelled").into());
        }
        let mut state = self.state.borrow_mut();
        let id = match request {
            Request::Create { id, .. }
            | Request::Accept { id, .. }
            | Request::Read { id, .. }
            | Request::Reset { id }
            | Request::Free { id } => Some(*id),
            Request::CheckWake { .. } | Request::PrepareAlignment | Request::AlignWords { .. } => {
                None
            }
        };
        if id.is_some_and(|id| id <= state.floor) {
            return Err(io::Error::other("stale Vosk decoder generation").into());
        }
        if state.failed {
            return Err(
                io::Error::other("Vosk unavailable; explicitly re-enable voice to retry").into(),
            );
        }
        let result = (|| {
            if state.process.is_none() {
                state.process = Some(Process::start(&self.dll, &self.model, self.cancel.clone())?);
            }
            state
                .process
                .as_mut()
                .expect("started Vosk helper")
                .call(request)
        })();
        if result.is_err() {
            state.failed = true;
            state.process = None;
        }
        Ok(result?)
    }
    pub fn confusable_wake(&self, pcm: &[i16], after_ms: u64) -> AudioResult<bool> {
        match self.call(&Request::CheckWake {
            pcm: pcm.to_vec(),
            after_ms,
        })? {
            Reply::ConfusableWake(result) => Ok(result),
            _ => Err(io::Error::other("invalid Vosk wake verification reply").into()),
        }
    }

    pub fn prepare_alignment(&self) -> AudioResult<()> {
        match self.call(&Request::PrepareAlignment)? {
            Reply::Done => Ok(()),
            _ => Err(io::Error::other("invalid Vosk alignment readiness reply").into()),
        }
    }

    pub fn align_words(
        &self,
        pcm: &[i16],
        words: &[String],
    ) -> AudioResult<Option<Vec<WordTiming>>> {
        match self.call(&Request::AlignWords {
            pcm: pcm.to_vec(),
            words: words.to_vec(),
        })? {
            Reply::Timings(timings) => Ok(timings),
            _ => Err(io::Error::other("invalid Vosk alignment reply").into()),
        }
    }

    pub fn decoder(&self, wake: bool) -> AudioResult<Decoder<'_>> {
        let id = {
            let mut state = self.state.borrow_mut();
            state.next = state
                .next
                .checked_add(1)
                .ok_or_else(|| io::Error::other("Vosk decoder IDs exhausted"))?;
            state.next
        };
        match self.call(&Request::Create { id, wake })? {
            Reply::Done => Ok(Decoder { session: self, id }),
            _ => Err(io::Error::other("invalid Vosk create reply").into()),
        }
    }
}
pub(crate) struct Decoder<'a> {
    session: &'a Session,
    id: u64,
}
impl Decoder<'_> {
    pub fn accept(&mut self, pcm: &[i16]) -> AudioResult<bool> {
        if pcm.len() > 320 {
            return Err(io::Error::other("Vosk helper frame exceeds 20ms").into());
        }
        match self.session.call(&Request::Accept {
            id: self.id,
            pcm: pcm.to_vec(),
        })? {
            Reply::Accepted(value) => Ok(value),
            _ => Err(io::Error::other("invalid Vosk accept reply").into()),
        }
    }
    pub fn read(&mut self, phase: Phase) -> AudioResult<Recognition> {
        match self.session.call(&Request::Read { id: self.id, phase })? {
            Reply::Text(value) => Ok(value),
            _ => Err(io::Error::other("invalid Vosk text reply").into()),
        }
    }
    pub fn reset(&mut self) {
        let _ = self.session.call(&Request::Reset { id: self.id });
    }
}
impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        let _ = self.session.call(&Request::Free { id: self.id });
    }
}
fn reply(value: Reply) -> AudioResult<()> {
    let mut out = io::stdout().lock();
    out.write_all(PREFIX.as_bytes())?;
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
/// Internal trusted helper. Native calls and destruction can be killed with this process.
pub fn run_worker(dll: &Path, model: &Path, parent: u32) -> AudioResult<()> {
    crate::parakeet::process::watch_parent(parent)?;
    let model = match native::Vosk::open(dll, model) {
        Ok(model) => model,
        Err(e) => {
            reply(Reply::Error(e.to_string()))?;
            return Ok(());
        }
    };
    let mut decoders = HashMap::new();
    reply(Reply::Ready)?;
    for line in io::stdin().lock().lines() {
        let request: Request = serde_json::from_str(&line?)?;
        let result: AudioResult<Reply> = (|| match request {
            Request::Create { id, wake } => {
                let decoder = if wake {
                    model.wake_decoder()?
                } else {
                    model.decoder()?
                };
                decoders.insert(id, decoder);
                Ok(Reply::Done)
            }
            Request::CheckWake { pcm, after_ms } => {
                if pcm.is_empty() || pcm.len() > 2 * 16000 {
                    return Err(io::Error::other("invalid Vosk wake verification length").into());
                }
                Ok(Reply::ConfusableWake(
                    model.confusable_wake(&pcm, after_ms)?,
                ))
            }
            Request::PrepareAlignment => Ok(Reply::Done),
            Request::AlignWords { pcm, words } => {
                Ok(Reply::Timings(model.align_words(&pcm, &words)?))
            }
            Request::Free { id } => {
                decoders.remove(&id);
                Ok(Reply::Done)
            }
            Request::Accept { id, pcm } => Ok(Reply::Accepted(
                decoders
                    .get_mut(&id)
                    .ok_or_else(|| io::Error::other("stale Vosk decoder"))?
                    .accept(&pcm)?,
            )),
            Request::Read { id, phase } => {
                let decoder = decoders
                    .get_mut(&id)
                    .ok_or_else(|| io::Error::other("stale Vosk decoder"))?;
                Ok(Reply::Text(match phase {
                    Phase::Partial => decoder.partial()?,
                    Phase::Result => decoder.result()?,
                    Phase::Final => decoder.finish()?,
                }))
            }
            Request::Reset { id } => {
                decoders
                    .get_mut(&id)
                    .ok_or_else(|| io::Error::other("stale Vosk decoder"))?
                    .reset();
                Ok(Reply::Done)
            }
        })();
        reply(result.unwrap_or_else(|e| Reply::Error(e.to_string())))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_rejects_a_queued_reply_and_stops_waiting_for_a_missing_reply() {
        let cancel = Arc::new(AtomicBool::new(true));
        let (send, output) = mpsc::sync_channel(1);
        send.send(Ok(Reply::Done)).unwrap();
        let error = receive(&output, CALL, &cancel).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        cancel.store(false, Ordering::Release);
        assert!(matches!(
            receive(&output, CALL, &cancel).unwrap(),
            Reply::Done
        ));

        let stop = cancel.clone();
        let thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            stop.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let error = receive(&output, START, &cancel).err().unwrap();
        thread.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    #[ignore = "launches an isolated Windows helper that deliberately stops reading stdin"]
    fn windows_alignment_cancel_unblocks_a_stalled_helper_pipe() {
        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let (_send, output) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut process = Process {
            child,
            input: Some(input),
            alignment_writer: None,
            output,
            cancel: cancel.clone(),
        };
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            cancel.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let error = process
            .call(&Request::AlignWords {
                pcm: vec![i16::MIN; 15 * 16000],
                words: vec!["тест".into()],
            })
            .err()
            .unwrap();
        assert!(process.alignment_writer.is_some());
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        drop(process);
        stopper.join().unwrap();
        let cancelled_ms = started.elapsed().as_millis();
        assert!(
            cancelled_ms < 1500,
            "helper cancellation took {cancelled_ms} ms"
        );
        println!("alignment_stalled_pipe_cancel_ms={cancelled_ms}");
    }

    #[test]
    #[ignore = "requires isolated installed Vosk assets and LEX_WORD_ALIGNMENT_PCM"]
    fn windows_alignment_cancel_and_recover_with_real_vosk() {
        let assets = PathBuf::from(std::env::var_os("LEX_MODEL_TEST_ASSETS").unwrap());
        let wave = PathBuf::from(std::env::var_os("LEX_WORD_ALIGNMENT_PCM").unwrap());
        let pcm: Vec<i16> = crate::speech::wave_frames(&wave)
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        let words: Vec<String> = "проверим окружение и зависимости затем откроем три файла"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let long_pcm: Vec<_> = pcm.iter().copied().cycle().take(pcm.len() * 3).collect();
        let long_words: Vec<_> = words
            .iter()
            .cloned()
            .cycle()
            .take(words.len() * 3)
            .collect();
        assert!(long_pcm.len() <= 15 * 16000);
        let cancel = Arc::new(AtomicBool::new(false));
        let session = Session::new(
            &assets.join("runtime/vosk/libvosk.dll"),
            &assets.join("models/vosk"),
            cancel.clone(),
        );
        session.prepare_alignment().unwrap();
        let old_pid;
        let elapsed;
        {
            let mut state = session.state.borrow_mut();
            let process = state.process.as_mut().unwrap();
            old_pid = process.child.id();
            let writer = AlignmentWriter::start(process.input.take().unwrap()).unwrap();
            process.alignment_writer = Some(writer);
            process
                .alignment_writer
                .as_ref()
                .unwrap()
                .write(
                    &Request::AlignWords {
                        pcm: long_pcm,
                        words: long_words,
                    },
                    &cancel,
                )
                .unwrap();
            assert!(
                matches!(process.output.try_recv(), Err(mpsc::TryRecvError::Empty)),
                "the intended active alignment had already finished"
            );
            let started = Instant::now();
            cancel.store(true, Ordering::Release);
            let error = process.receive(CALL).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            state.process = None;
            elapsed = started.elapsed();
        }
        cancel.store(false, Ordering::Release);
        session.recover();
        let aligned = session.align_words(&pcm, &words).unwrap().unwrap();
        assert_eq!(aligned.len(), words.len());
        let new_pid = session.state.borrow().process.as_ref().unwrap().child.id();
        assert_ne!(new_pid, old_pid);
        session.prepare_alignment().unwrap();
        assert_eq!(
            session.state.borrow().process.as_ref().unwrap().child.id(),
            new_pid
        );
        assert!(elapsed < Duration::from_secs(1));
        println!(
            "alignment_active_vosk_cancel_ms={}, recovered=true, warm_helper_reused=true",
            elapsed.as_millis()
        );
    }

    #[test]
    fn protocol_preserves_exact_pcm_and_word_timing() {
        let request = Request::Accept {
            id: 42,
            pcm: vec![i16::MIN, 0, i16::MAX],
        };
        let decoded: Request =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        assert!(
            matches!(decoded, Request::Accept { id: 42, pcm } if pcm == [i16::MIN, 0, i16::MAX])
        );
        let decoded: Reply = serde_json::from_slice(
            &serde_json::to_vec(&Reply::Text(Recognition {
                text: "лекс".into(),
                wake_end_ms: Some(420),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            matches!(decoded, Reply::Text(r) if r.text == "лекс" && r.wake_end_ms == Some(420))
        );
    }
    #[test]
    fn alignment_protocol_preserves_audio_words_and_fallback() {
        let request = Request::AlignWords {
            pcm: vec![i16::MIN, 0, i16::MAX],
            words: vec!["лекс".into()],
        };
        let decoded: Request =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        assert!(matches!(decoded, Request::AlignWords { pcm, words }
            if pcm == [i16::MIN, 0, i16::MAX] && words == ["лекс"]));
        for timings in [
            None,
            Some(vec![WordTiming {
                start_ms: 120,
                end_ms: 420,
            }]),
        ] {
            let decoded: Reply = serde_json::from_slice(
                &serde_json::to_vec(&Reply::Timings(timings.clone())).unwrap(),
            )
            .unwrap();
            assert!(matches!(decoded, Reply::Timings(value) if value == timings));
        }
    }
    #[test]
    fn failed_session_does_not_auto_restart_and_recovery_keeps_ids_monotonic() {
        let session = Session::new(Path::new("missing"), Path::new("missing"), Arc::default());
        {
            let mut state = session.state.borrow_mut();
            state.failed = true;
            state.next = 7;
        }
        assert!(session.decoder(false).is_err());
        assert!(session.state.borrow().process.is_none());
        session.recover();
        let state = session.state.borrow();
        assert!(!state.failed);
        assert_eq!(state.next, 8);
        assert_eq!(state.floor, 8);
        drop(state);
        assert!(session.call(&Request::Free { id: 7 }).is_err());
        assert!(!session.failed());
        assert!(session.state.borrow().process.is_none());
    }
}

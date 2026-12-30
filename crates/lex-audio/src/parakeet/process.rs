//! Own and supervise one warm native recognizer process; never terminate a Rust thread.
use super::Recognizer;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(20);
const PREFIX: &[u8] = b"LEX_PARAKEET_V1 ";
const MAX_REPLY: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Reply {
    Ready,
    Text { text: String },
    Error { message: String },
}
#[derive(Serialize, Deserialize)]
struct Input {
    path: PathBuf,
}
struct Request {
    path: PathBuf,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Sender<io::Result<String>>,
}
struct Lifetime(Arc<AtomicBool>);
impl Drop for Lifetime {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

type Warmup = Option<io::Result<u64>>;

fn can_attempt(status: &Warmup) -> bool {
    match status {
        Some(Ok(_)) => true,
        Some(Err(error)) => error.kind() == io::ErrorKind::Interrupted,
        None => false,
    }
}

#[derive(Clone)]
pub struct Worker {
    queue: mpsc::SyncSender<Request>,
    status: Arc<Mutex<Warmup>>,
    _lifetime: Arc<Lifetime>,
    startup_cancel: Arc<AtomicBool>,
}
impl Worker {
    pub fn start(runtime: &Path, assets: &Path) -> io::Result<Self> {
        let current = std::env::current_exe()?;
        let parent = current
            .parent()
            .ok_or_else(|| io::Error::other("worker executable directory"))?;
        let executable = [
            parent.join("lex-native.exe"),
            parent.join("../lex-native.exe"),
        ]
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Parakeet requires sibling lex-native.exe",
            )
        })?;
        let (queue, requests) = mpsc::sync_channel::<Request>(1);
        let status = Arc::new(Mutex::new(None));
        let state = status.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let startup_cancel = Arc::new(AtomicBool::new(false));
        let initial_cancel = startup_cancel.clone();
        let runtime = runtime.to_owned();
        let assets = assets.to_owned();
        thread::Builder::new()
            .name("lex-parakeet-supervisor".into())
            .spawn(move || {
                let mut process = load(
                    &executable,
                    &runtime,
                    &assets,
                    &initial_cancel,
                    &stopped,
                    Instant::now() + TIMEOUT,
                    &state,
                )
                .ok();
                while !stopped.load(Ordering::Acquire) {
                    let request = match requests.recv_timeout(POLL) {
                        Ok(request) => request,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if request.cancelled.load(Ordering::Acquire) {
                        let _ = request.reply.send(Err(cancelled()));
                        continue;
                    }
                    if process
                        .as_mut()
                        .is_some_and(|p| !matches!(p.child.try_wait(), Ok(None)))
                    {
                        process = None;
                    }
                    let active = match &mut process {
                        Some(active) => active,
                        None => match load(
                            &executable,
                            &runtime,
                            &assets,
                            &request.cancelled,
                            &stopped,
                            request.deadline,
                            &state,
                        ) {
                            Ok(child) => process.insert(child),
                            Err(error) => {
                                // A late cancellation must not replace the recorded startup failure.
                                let _ = request.reply.send(Err(error));
                                continue;
                            }
                        },
                    };
                    let result = active.recognize(
                        &request.path,
                        &request.cancelled,
                        &stopped,
                        request.deadline,
                    );
                    if let Err(error) = &result {
                        // Kill/reap before releasing the caller or permitting another request.
                        drop(process.take());
                        if let Ok(mut status) = state.lock() {
                            *status = Some(Err(io::Error::new(error.kind(), error.to_string())));
                        }
                    }
                    let _ = request.reply.send(result);
                }
                drop(process);
            })?;
        Ok(Self {
            queue,
            status,
            _lifetime: Arc::new(Lifetime(stop)),
            startup_cancel,
        })
    }
    pub fn status(&self) -> Option<Result<u64, String>> {
        self.status
            .lock()
            .ok()?
            .as_ref()
            .map(|status| status.as_ref().copied().map_err(ToString::to_string))
    }
    /// A cancelled child is reloaded on demand. Real failures keep the fallback.
    pub fn can_recognize(&self) -> bool {
        self.status.lock().is_ok_and(|status| can_attempt(&status))
    }
    pub fn recognize(&self, pcm: Vec<i16>) -> io::Result<String> {
        self.recognize_cancellable(pcm, Arc::new(AtomicBool::new(false)))
    }
    pub fn recognize_cancellable(
        &self,
        pcm: Vec<i16>,
        cancelled_flag: Arc<AtomicBool>,
    ) -> io::Result<String> {
        let deadline = Instant::now() + TIMEOUT;
        if cancelled_flag.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        if pcm.len() < 1600 || !pcm.iter().any(|s| s.unsigned_abs() > 500) {
            return Ok(String::new());
        }
        if pcm.len() > 30 * 16000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Parakeet input exceeds 30 seconds",
            ));
        }
        let scratch = crate::asr::Scratch::new()?;
        let path = scratch.0.join("audio.wav");
        let _audio_file = write_pcm(&path, &pcm)?;
        let (reply, rx) = mpsc::channel();
        self.queue
            .try_send(Request {
                path,
                deadline,
                cancelled: cancelled_flag.clone(),
                reply,
            })
            .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error.to_string()))?;
        wait_result(&rx, &cancelled_flag, &self.startup_cancel, deadline)
    }
}
fn wait_result(
    rx: &mpsc::Receiver<io::Result<String>>,
    cancel: &AtomicBool,
    startup_cancel: &AtomicBool,
    deadline: Instant,
) -> io::Result<String> {
    let mut timed_out = false;
    loop {
        if Instant::now() >= deadline {
            timed_out = true;
        }
        if timed_out || cancel.load(Ordering::Acquire) {
            // This token controls only the first eager warmup, not later requests.
            startup_cancel.store(true, Ordering::Release);
        }
        match rx.recv_timeout(POLL) {
            Ok(result) => {
                return if timed_out {
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Parakeet worker timed out",
                    ))
                } else {
                    result
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "Parakeet supervisor stopped",
                ))
            }
        }
    }
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Parakeet recognition cancelled")
}
fn receive(
    rx: &mpsc::Receiver<io::Result<Reply>>,
    cancel: &AtomicBool,
    stop: &AtomicBool,
    deadline: Instant,
) -> io::Result<Reply> {
    loop {
        if cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Parakeet worker timed out",
            ));
        }
        match rx.recv_timeout(remaining.min(POLL)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "Parakeet worker disconnected",
                ))
            }
        }
    }
}
fn load(
    executable: &Path,
    runtime: &Path,
    assets: &Path,
    cancel: &AtomicBool,
    stop: &AtomicBool,
    deadline: Instant,
    state: &Mutex<Warmup>,
) -> io::Result<Process> {
    if let Ok(mut status) = state.lock() {
        *status = None;
    }
    let at = Instant::now();
    let result = Process::start(executable, runtime, assets, cancel, stop, deadline);
    if let Ok(mut status) = state.lock() {
        *status = Some(
            result
                .as_ref()
                .map(|_| at.elapsed().as_millis() as u64)
                .map_err(|error| io::Error::new(error.kind(), error.to_string())),
        );
    }
    result.map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted {
            error
        } else {
            io::Error::new(
                error.kind(),
                "Parakeet worker could not start; retry after repairing resources",
            )
        }
    })
}
struct Process {
    child: Child,
    input: ChildStdin,
    replies: mpsc::Receiver<io::Result<Reply>>,
}
impl Process {
    fn start(
        executable: &Path,
        runtime: &Path,
        assets: &Path,
        cancel: &AtomicBool,
        stop: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<Self> {
        if cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Parakeet worker timed out",
            ));
        }
        let mut child = Command::new(executable)
            .arg("parakeet-worker")
            .arg(runtime)
            .arg(assets)
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(0x08000000)
            .spawn()?;
        let input = child.stdin.take().expect("piped input");
        let stdout = child.stdout.take().expect("piped output");
        let (send, replies) = mpsc::channel();
        let process = Self {
            child,
            input,
            replies,
        };
        thread::Builder::new()
            .name("lex-parakeet-output".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let message = read_reply(&mut reader);
                    let failed = message.is_err();
                    if send.send(message).is_err() || failed {
                        break;
                    }
                }
            })?;
        match receive(&process.replies, cancel, stop, deadline)? {
            Reply::Ready => Ok(process),
            Reply::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::other("Unexpected Parakeet startup response")),
        }
    }
    fn recognize(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        stop: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<String> {
        if cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let mut request = serde_json::to_vec(&Input {
            path: path.to_owned(),
        })?;
        request.push(b'\n');
        if request.len() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Parakeet request path too long",
            ));
        }
        self.input.write_all(&request)?;
        self.input.flush()?;
        match receive(&self.replies, cancel, stop, deadline)? {
            Reply::Text { text } => Ok(text),
            Reply::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::other("Unexpected Parakeet recognition response")),
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn read_reply(reader: &mut impl BufRead) -> io::Result<Reply> {
    loop {
        let mut line = Vec::new();
        let size = reader
            .by_ref()
            .take(MAX_REPLY + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Parakeet worker closed output",
            ));
        }
        if size as u64 > MAX_REPLY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Parakeet response too long",
            ));
        }
        if let Some(json) = line.strip_prefix(PREFIX) {
            return serde_json::from_slice(json).map_err(io::Error::other);
        }
    }
}
fn emit(reply: Reply) -> io::Result<()> {
    let mut output = io::stdout().lock();
    output.write_all(PREFIX)?;
    serde_json::to_writer(&mut output, &reply)?;
    output.write_all(b"\n")?;
    output.flush()
}
/// Internal CLI protocol; the native ABI and warm model live only in this child.
pub fn run_worker(runtime: &Path, assets: &Path, parent: u32) -> io::Result<()> {
    watch_parent(parent)?;
    let recognizer = match Recognizer::open(runtime, assets).and_then(|r| {
        r.recognize(&[0; 6400])?;
        Ok(r)
    }) {
        Ok(recognizer) => recognizer,
        Err(error) => {
            emit(Reply::Error {
                message: error.to_string(),
            })?;
            return Err(error);
        }
    };
    emit(Reply::Ready)?;
    let mut input = io::stdin().lock();
    loop {
        let mut line = String::new();
        let read = input.by_ref().take(4097).read_line(&mut line)?;
        if read == 0 {
            return Ok(());
        }
        if read > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Parakeet request too long",
            ));
        }
        let request: Input = serde_json::from_str(&line)?;
        let result = read_pcm(&request.path).and_then(|pcm| recognizer.recognize(&pcm));
        emit(match result {
            Ok(text) => Reply::Text { text },
            Err(error) => Reply::Error {
                message: error.to_string(),
            },
        })?;
    }
}
// Keep the file handle alive until the supervisor acknowledges cleanup. Windows
// deletes audio even if the owner crashes; readers must allow FILE_SHARE_DELETE.
fn write_pcm(path: &Path, pcm: &[i16]) -> io::Result<std::fs::File> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .access_mode(0x80000000 | 0x40000000 | 0x00010000)
        .share_mode(0x1 | 0x2 | 0x4)
        .attributes(0x100)
        .custom_flags(0x04000000)
        .open(path)?;
    let mut writer = hound::WavWriter::new(
        io::BufWriter::new(&mut file),
        hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .map_err(io::Error::other)?;
    for &sample in pcm {
        writer.write_sample(sample).map_err(io::Error::other)?;
    }
    writer.finalize().map_err(io::Error::other)?;
    Ok(file)
}

fn read_pcm(path: &Path) -> io::Result<Vec<i16>> {
    let mut wave = hound::WavReader::open(path).map_err(io::Error::other)?;
    let spec = wave.spec();
    if spec.channels != 1
        || spec.sample_rate != 16000
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
        || wave.duration() > 30 * 16000
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid Parakeet PCM input",
        ));
    }
    wave.samples::<i16>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)
}

pub(crate) fn watch_parent(parent: u32) -> io::Result<()> {
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn TerminateProcess(process: *mut std::ffi::c_void, code: u32) -> i32;
    }
    // The helper only watches its owner and can terminate only itself.
    let handle = unsafe { OpenProcess(0x00100000, 0, parent) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let handle = handle as usize;
    match thread::Builder::new()
        .name("lex-parakeet-parent".into())
        .spawn(move || unsafe {
            let result = WaitForSingleObject(handle as *mut _, u32::MAX);
            CloseHandle(handle as *mut _);
            if result == 0 {
                // The native decoder may own locks: do not run its DLL detach code.
                TerminateProcess(GetCurrentProcess(), 1);
            }
        }) {
        Ok(_) => Ok(()),
        Err(error) => {
            unsafe {
                CloseHandle(handle as *mut _);
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_recognition_retries_cancellation_but_not_failed_models() {
        assert!(can_attempt(&Some(Ok(0))));
        assert!(can_attempt(&Some(Err(cancelled()))));
        assert!(!can_attempt(&None));
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::NotFound,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::InvalidData,
        ] {
            assert!(!can_attempt(&Some(Err(kind.into()))));
        }
    }

    #[test]
    fn only_cancellation_during_startup_allows_retry() {
        let status = Mutex::new(None);
        let cancel = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        let missing = Path::new("missing-worker");
        let start = |deadline| load(missing, missing, missing, &cancel, &stop, deadline, &status);
        let expired = start(Instant::now());
        cancel.store(true, Ordering::Release);
        assert!(matches!(expired, Err(err) if err.kind() == io::ErrorKind::TimedOut));
        assert!(!can_attempt(&status.lock().unwrap()));
        let interrupted = start(Instant::now() + TIMEOUT);
        assert!(matches!(interrupted, Err(err) if err.kind() == io::ErrorKind::Interrupted));
        assert!(can_attempt(&status.lock().unwrap()));
    }

    #[test]
    fn timeout_does_not_become_user_cancellation_or_disable_whisper_fallback() {
        let (send, rx) = mpsc::channel();
        send.send(Err(io::Error::new(io::ErrorKind::TimedOut, "expired")))
            .unwrap();
        let cancel = AtomicBool::new(false);
        let startup = AtomicBool::new(false);
        assert_eq!(
            wait_result(&rx, &cancel, &startup, Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(!cancel.load(Ordering::Acquire));
        assert!(startup.load(Ordering::Acquire));
    }
    #[test]
    fn queued_cancellation_interrupts_initial_warmup_before_acknowledgement() {
        let (send, rx) = mpsc::channel();
        let startup = Arc::new(AtomicBool::new(false));
        let observed = startup.clone();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !observed.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline);
                thread::sleep(POLL);
            }
            send.send(Err(cancelled())).unwrap();
        });
        assert_eq!(
            wait_result(
                &rx,
                &AtomicBool::new(true),
                &startup,
                Instant::now() + TIMEOUT
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::Interrupted
        );
        worker.join().unwrap();
    }
    #[test]
    fn audio_transfer_file_is_readable_then_deleted_when_owner_closes() {
        let scratch = crate::asr::Scratch::new().unwrap();
        let path = scratch.0.join("audio.wav");
        let pcm = [3000i16, -12000, 0, 18].repeat(4097);
        let owner = write_pcm(&path, &pcm).unwrap();
        assert_eq!(read_pcm(&path).unwrap(), pcm);
        drop(owner);
        assert!(!path.exists());
    }
    #[test]
    fn worker_input_preserves_exact_pcm_without_vad_padding() {
        let scratch = crate::asr::Scratch::new().unwrap();
        let path = scratch.0.join("audio.wav");
        let pcm = [17i16, -31, 12000, 0, -17000];
        let mut wave = hound::WavWriter::create(
            &path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for sample in pcm {
            wave.write_sample(sample).unwrap();
        }
        wave.finalize().unwrap();
        assert_eq!(read_pcm(&path).unwrap(), pcm);
    }
    #[test]
    fn cancellation_and_shutdown_are_checked_before_a_reply() {
        for stopping in [false, true] {
            let (send, rx) = mpsc::channel();
            send.send(Ok(Reply::Ready)).unwrap();
            assert_eq!(
                receive(
                    &rx,
                    &AtomicBool::new(!stopping),
                    &AtomicBool::new(stopping),
                    Instant::now() + TIMEOUT
                )
                .unwrap_err()
                .kind(),
                io::ErrorKind::Interrupted
            );
        }
    }
    #[test]
    fn timeout_and_disconnect_are_bounded_errors() {
        let (send, rx) = mpsc::channel();
        assert_eq!(
            receive(
                &rx,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                Instant::now()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
        drop(send);
        assert_eq!(
            receive(
                &rx,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
                Instant::now() + TIMEOUT
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
    #[test]
    fn reply_protocol_is_bounded_and_skips_native_logs() {
        let mut data = std::io::Cursor::new(
            b"native log\nLEX_PARAKEET_V1 {\"kind\":\"text\",\"text\":\"ok\"}\n",
        );
        assert!(matches!(read_reply(&mut data).unwrap(), Reply::Text{text} if text=="ok"));
        assert!(read_reply(&mut std::io::Cursor::new(vec![
            b'x';
            MAX_REPLY as usize + 1
        ]))
        .is_err());
        assert!(read_reply(&mut std::io::Cursor::new(Vec::<u8>::new())).is_err());
    }
}

//! One owner for the synchronous Vosk state and its native helper.
use crate::wake::{Wake, WakeEvent};
use lex_audio::{
    speech::{Event, Speech, FRAME},
    AudioResult, Vosk,
};
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Instant,
};
use tokio::sync::Notify;

pub(crate) enum Operation {
    Frame([i16; FRAME], bool),
    DictationFrame([i16; FRAME]),
    Finish(Option<[i16; FRAME]>),
    Reset { wake: bool, speech: bool },
}

pub(crate) enum Output {
    Ready,
    Wake(Option<WakeEvent>, f64),
    Speech(Vec<Event>, u64),
    Finished(String),
    Reset,
}
type Job = (u64, Operation);
type Reply = Result<(u64, Output), String>;

pub(super) struct Worker {
    jobs: mpsc::SyncSender<Job>,
    replies: mpsc::Receiver<Reply>,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    pub fn start(dll: PathBuf, model: PathBuf, changed: Arc<Notify>) -> io::Result<Self> {
        let (jobs, queue) = mpsc::sync_channel(8);
        let (results, replies) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        thread::Builder::new()
            .name("lex-vosk-input".into())
            .spawn(move || {
                let report = |result| {
                    let sent = results.send(result).is_ok();
                    changed.notify_one();
                    sent
                };
                let result = decode(dll, model, stop, queue, &report);
                if let Err(error) = result {
                    report(Err(error.to_string()));
                }
            })?;
        Ok(Self {
            jobs,
            replies,
            cancel,
        })
    }

    pub fn send(&self, id: u64, job: Operation) -> io::Result<()> {
        self.jobs.try_send((id, job)).map_err(|error| {
            io::Error::other(match error {
                mpsc::TrySendError::Full(_) => "Vosk input queue is full",
                mpsc::TrySendError::Disconnected(_) => "Vosk input worker has stopped",
            })
        })
    }

    pub fn poll(&self) -> Option<Reply> {
        match self.replies.try_recv() {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("Vosk input worker disconnected".into()))
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

fn decode(
    dll: PathBuf,
    model: PathBuf,
    cancel: Arc<AtomicBool>,
    jobs: mpsc::Receiver<Job>,
    report: &impl Fn(Reply) -> bool,
) -> AudioResult<()> {
    let vosk = Vosk::isolated_cancellable(&dll, &model, cancel.clone());
    let mut wake = Wake::new(&vosk)?;
    let mut speech = Speech::new(&vosk)?;
    if !report(Ok((0, Output::Ready))) {
        return Ok(());
    }
    while let Ok((id, job)) = jobs.recv() {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let output = match job {
            Operation::Frame(frame, true) => {
                let started = Instant::now();
                let event = wake.feed(&frame, &mut speech)?;
                Output::Wake(event, started.elapsed().as_secs_f64() * 1000.0)
            }
            Operation::Frame(frame, false) => {
                let events = speech.feed(&frame)?;
                Output::Speech(events, speech.audio_ms())
            }
            Operation::DictationFrame(frame) => {
                let events = speech.feed_dictation(&frame)?;
                Output::Speech(events, speech.audio_ms())
            }
            Operation::Finish(partial) => {
                let mut text = String::new();
                if let Some(frame) = partial {
                    for event in speech.feed(&frame)? {
                        if let Event::Final { text: part, .. } = event {
                            crate::wake::append(&mut text, &part);
                        }
                    }
                }
                crate::wake::append(&mut text, &speech.finish_now()?);
                Output::Finished(text)
            }
            Operation::Reset {
                wake: reset_wake,
                speech: reset_speech,
            } => {
                if reset_wake {
                    wake.reset();
                }
                if reset_speech {
                    speech.reset();
                }
                Output::Reset
            }
        };
        if vosk.failed() {
            return Err(io::Error::other("Vosk helper failed while resetting the decoder").into());
        }
        if !report(Ok((id, output))) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn test_worker() -> (
    Worker,
    mpsc::Sender<Reply>,
    mpsc::Receiver<Job>,
    Arc<AtomicBool>,
) {
    let (jobs, requests) = mpsc::sync_channel(8);
    let (results, replies) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    (
        Worker {
            jobs,
            replies,
            cancel: cancel.clone(),
        },
        results,
        requests,
        cancel,
    )
}

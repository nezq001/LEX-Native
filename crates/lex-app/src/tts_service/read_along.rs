use lex_audio::{tts::Piper, Vosk, WordTiming};
use std::{
    ops::Range,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

const MODEL_IDLE: Duration = Duration::from_secs(15);

pub(super) struct Aligner {
    dll: PathBuf,
    model: PathBuf,
    worker: Option<Worker>,
}

struct Worker {
    queue: SyncSender<Job>,
    cancellation: Arc<Cancellation>,
}

#[derive(Default)]
struct Cancellation {
    active: Mutex<Option<Arc<AtomicBool>>>,
    session: Arc<AtomicBool>,
}

struct ActiveJob<'a> {
    cancellation: &'a Cancellation,
    token: &'a Arc<AtomicBool>,
}

impl Cancellation {
    fn bind<'a>(&'a self, token: &'a Arc<AtomicBool>) -> Option<ActiveJob<'a>> {
        let mut active = self.active.lock().ok()?;
        if token.load(Ordering::Acquire) {
            return None;
        }
        // Only the serial worker binds after the preceding helper operation ended.
        self.session.store(false, Ordering::Release);
        *active = Some(token.clone());
        Some(ActiveJob {
            cancellation: self,
            token,
        })
    }

    fn cancel(&self, token: &Arc<AtomicBool>) {
        token.store(true, Ordering::Release);
        if let Ok(active) = self.active.lock() {
            if active
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, token))
            {
                self.session.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for ActiveJob<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.cancellation.active.lock() {
            if active
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, self.token))
            {
                *active = None;
            }
        }
    }
}

struct Job {
    words: Vec<String>,
    pcm: Receiver<Option<Vec<i16>>>,
    result: SyncSender<Option<Vec<WordTiming>>>,
    cancelled: Arc<AtomicBool>,
}

pub(super) struct Plan {
    words: Vec<String>,
    ranges: Vec<Range<usize>>,
}

impl Plan {
    pub(super) fn new(text: &str) -> Option<Self> {
        let (words, ranges) = tokenize(text)?;
        Some(Self { words, ranges })
    }
}

pub(super) struct Chunk {
    ranges: Vec<Range<usize>>,
    pcm: Option<SyncSender<Option<Vec<i16>>>>,
    result: Receiver<Option<Vec<WordTiming>>>,
    timings: Option<Vec<WordTiming>>,
    cancelled: Arc<AtomicBool>,
    cancellation: Arc<Cancellation>,
}

impl Aligner {
    pub(super) fn for_piper(piper: &Piper) -> Option<Self> {
        let (executable, voice) = piper.paths();
        // These are the sibling directories of the installed Piper and Vosk packages.
        let dll = executable.parent()?.parent()?.join("vosk/libvosk.dll");
        let model = voice.parent()?.parent()?.join("vosk");
        (dll.is_file() && model.is_dir()).then_some(Self {
            dll,
            model,
            worker: None,
        })
    }

    pub(super) fn submit(&mut self, plan: Plan) -> Option<Chunk> {
        let (send_pcm, pcm) = mpsc::sync_channel(1);
        let (result, receive) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let job = Job {
            words: plan.words,
            pcm,
            result,
            cancelled: cancelled.clone(),
        };
        let mut chunk = Chunk {
            ranges: plan.ranges,
            pcm: Some(send_pcm),
            result: receive,
            timings: None,
            cancelled,
            cancellation: self.worker.as_ref().map_or_else(
                || Arc::new(Cancellation::default()),
                |worker| worker.cancellation.clone(),
            ),
        };
        let job = if let Some(worker) = &self.worker {
            match worker.queue.try_send(job) {
                Ok(()) => return Some(chunk),
                Err(TrySendError::Full(_)) => return None,
                Err(TrySendError::Disconnected(job)) => job,
            }
        } else {
            job
        };
        // A disconnected idle worker cannot own the new job's cancellation binding.
        chunk.cancellation = Arc::new(Cancellation::default());
        self.spawn(job, chunk.cancellation.clone())?;
        Some(chunk)
    }

    fn spawn(&mut self, job: Job, cancellation: Arc<Cancellation>) -> Option<()> {
        let (queue, jobs) = mpsc::sync_channel::<Job>(1);
        let dll = self.dll.clone();
        let model = self.model.clone();
        let worker_cancel = cancellation.clone();
        thread::Builder::new()
            .name("lex-read-along".into())
            .spawn(move || {
                let model = Vosk::isolated_cancellable(&dll, &model, worker_cancel.session.clone());
                while let Ok(job) = jobs.recv_timeout(MODEL_IDLE) {
                    let Some(_active) = worker_cancel.bind(&job.cancelled) else {
                        continue;
                    };
                    if model.failed() {
                        model.recover();
                    }
                    if model.prepare_alignment().is_err() {
                        continue;
                    }
                    if let Ok(Some(pcm)) = job.pcm.recv() {
                        if job.cancelled.load(Ordering::Acquire) {
                            continue;
                        }
                        let timings = model.align_words(&pcm, &job.words).ok().flatten();
                        if !job.cancelled.load(Ordering::Acquire) {
                            let _ = job.result.try_send(timings);
                        }
                    }
                }
            })
            .ok()?;
        queue.try_send(job).ok()?;
        self.worker = Some(Worker {
            queue,
            cancellation,
        });
        Some(())
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Chunk {
    pub(super) fn cancel(&self) {
        self.cancellation.cancel(&self.cancelled);
        if let Some(send) = &self.pcm {
            // A full channel already contains PCM; its receiver checks cancelled
            // before decoding. An empty channel needs a wake-up before Chunk drops.
            let _ = send.try_send(None);
        }
    }

    pub(super) fn offer_pcm(&mut self, pcm: Vec<i16>) {
        if let Some(send) = self.pcm.take() {
            let _ = send.try_send(Some(pcm));
        }
    }

    pub(super) fn receive(&mut self) {
        if self.cancelled.load(Ordering::Acquire) {
            self.timings = None;
            return;
        }
        if let Ok(Some(timings)) = self.result.try_recv() {
            if timings.len() == self.ranges.len() {
                self.timings = Some(timings);
            }
        }
    }

    pub(super) fn revealed_end(&self, ms: u32) -> Option<usize> {
        if self.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let next = self
            .timings
            .as_ref()?
            .partition_point(|word| word.start_ms <= ms);
        Some(self.ranges.get(next.saturating_sub(1))?.end)
    }

    pub(super) fn word(&self, ms: u32) -> Option<Range<usize>> {
        if self.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let index = word_at(self.timings.as_deref()?, ms)?;
        self.ranges.get(index).cloned()
    }
}

fn word_at(timings: &[WordTiming], ms: u32) -> Option<usize> {
    let next = timings.partition_point(|word| word.start_ms <= ms);
    let index = next.checked_sub(1)?;
    (ms < timings[index].end_ms).then_some(index)
}

fn tokenize(text: &str) -> Option<(Vec<String>, Vec<Range<usize>>)> {
    let mut words = Vec::new();
    let mut ranges = Vec::new();
    let mut start = None;
    for (index, character) in text.char_indices().chain([(text.len(), ' ')]) {
        if matches!(character, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё') {
            start.get_or_insert(index);
        } else {
            if character.is_alphanumeric() {
                return None;
            }
            if let Some(left) = start.take() {
                words.push(text[left..index].to_lowercase());
                ranges.push(left..index);
            }
        }
    }
    (2..=64).contains(&words.len()).then_some((words, ranges))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn started_alignment_is_cancelled_without_cancelling_a_new_or_queued_job() {
        let cancellation = Cancellation::default();
        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        let queued = Arc::new(AtomicBool::new(false));
        let active = cancellation.bind(&first).unwrap();
        cancellation.cancel(&queued);
        assert!(!cancellation.session.load(Ordering::Acquire));
        cancellation.cancel(&first);
        assert!(cancellation.session.load(Ordering::Acquire));
        drop(active);
        let next = cancellation.bind(&second).unwrap();
        assert!(!cancellation.session.load(Ordering::Acquire));
        // A late destructor from the previous reply cannot cancel this binding.
        cancellation.cancel(&first);
        assert!(!cancellation.session.load(Ordering::Acquire));
        cancellation.cancel(&second);
        assert!(cancellation.session.load(Ordering::Acquire));
        drop(next);
        assert!(cancellation.bind(&queued).is_none());
    }

    #[test]
    fn cancel_wakes_prepared_pcm_waiter_before_chunk_is_dropped() {
        let cancellation = Arc::new(Cancellation::default());
        let token = Arc::new(AtomicBool::new(false));
        let (pcm, receive_pcm) = mpsc::sync_channel(1);
        let (_result, result) = mpsc::sync_channel(1);
        let chunk = Chunk {
            ranges: Vec::new(),
            pcm: Some(pcm),
            result,
            timings: None,
            cancelled: token.clone(),
            cancellation: cancellation.clone(),
        };
        let (prepared, waiting) = mpsc::sync_channel(1);
        let (finished, ended) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let _active = cancellation.bind(&token).unwrap();
            prepared.send(()).unwrap();
            let pcm = receive_pcm.recv().unwrap();
            finished
                .send(pcm.is_none() && token.load(Ordering::Acquire))
                .unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(1)).unwrap();
        chunk.cancel();
        assert!(ended.recv_timeout(Duration::from_secs(1)).unwrap());
        worker.join().unwrap();
        // Keeping the Chunk alive mirrors mute before generation cancellation.
        assert!(chunk.cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn cancelled_result_does_not_replace_the_new_replys_word_timing() {
        let cancellation = Arc::new(Cancellation::default());
        let make = |range| {
            let (result, receiver) = mpsc::sync_channel(1);
            let (pcm, _) = mpsc::sync_channel(1);
            let chunk = Chunk {
                ranges: vec![range],
                pcm: Some(pcm),
                result: receiver,
                timings: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                cancellation: cancellation.clone(),
            };
            (result, chunk)
        };
        let (old_result, mut old) = make(0..8);
        let (new_result, mut current) = make(12..20);
        old.cancel();
        let times = vec![WordTiming {
            start_ms: 20,
            end_ms: 80,
        }];
        old_result.send(Some(times.clone())).unwrap();
        new_result.send(Some(times)).unwrap();
        old.receive();
        current.receive();
        assert_eq!(old.word(40), None);
        assert_eq!(current.word(40), Some(12..20));
        drop(old);
        assert_eq!(current.word(40), Some(12..20));

        // STOP must hide an already aligned word before generation cancellation finishes.
        let mut service = crate::tts_service::Service::new(None);
        service.alignment = Some(current);
        service.mute();
        assert_eq!(service.alignment.as_ref().unwrap().word(40), None);
        assert_eq!(service.alignment.as_ref().unwrap().revealed_end(40), None);
        service.stop();
        assert!(service.alignment.is_none());
    }

    #[test]
    fn token_ranges_refer_to_the_original_cyrillic_and_reject_ambiguous_spelling() {
        let text = "«Привет», Лекс! Всё готово.";
        let (tokens, ranges) = tokenize(text).unwrap();
        assert_eq!(tokens, ["привет", "лекс", "всё", "готово"]);
        let sources: Vec<_> = ranges.into_iter().map(|range| &text[range]).collect();
        assert_eq!(sources, ["Привет", "Лекс", "Всё", "готово"]);
        assert!(tokenize("Осталось 25 минут").is_none());
        assert!(tokenize("Открой README").is_none());
    }

    #[test]
    fn current_word_is_empty_in_acoustic_gaps_and_switches_at_the_measured_start() {
        let timings = [
            WordTiming {
                start_ms: 55,
                end_ms: 201,
            },
            WordTiming {
                start_ms: 570,
                end_ms: 750,
            },
        ];
        assert_eq!(
            [54, 55, 200, 201, 569, 570, 750].map(|ms| word_at(&timings, ms)),
            [None, Some(0), Some(0), None, None, Some(1), None]
        );
    }
}

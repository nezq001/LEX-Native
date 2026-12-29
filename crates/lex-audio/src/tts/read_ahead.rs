//! Read Piper independently of the device's 250 ms output buffer.
//! Both read-ahead and the optional alignment recording are strictly bounded.
use super::State;
use std::{
    io::{self, Read, Write},
    sync::{
        atomic::Ordering,
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const BLOCK_BYTES: usize = 4096;
const MAX_SECONDS: usize = 12;

pub(super) struct Input {
    receiver: Receiver<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let read = self.current.read(buffer)?;
            if read != 0 {
                return Ok(read);
            }
            match self.receiver.recv() {
                Ok(block) => self.current = io::Cursor::new(block),
                Err(_) => return Ok(0),
            }
        }
    }
}

pub(super) fn start(
    mut stdin: impl Write + Send + 'static,
    mut stdout: impl Read + Send + 'static,
    text: String,
    source_rate: u32,
    state: Arc<State>,
) -> (JoinHandle<io::Result<()>>, Input, Receiver<Vec<i16>>) {
    let capacity = (source_rate as usize * 2 * MAX_SECONDS).div_ceil(BLOCK_BYTES);
    let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
    let (ready, recording) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        stdin.write_all(text.as_bytes())?;
        stdin.write_all(b"\n")?;
        drop(stdin);
        read_source(&mut stdout, sender, ready, source_rate, &state)
    });
    (
        reader,
        Input {
            receiver,
            current: io::Cursor::new(Vec::new()),
        },
        recording,
    )
}

fn read_source(
    source: &mut impl Read,
    sender: SyncSender<Vec<u8>>,
    ready: SyncSender<Vec<i16>>,
    source_rate: u32,
    state: &State,
) -> io::Result<()> {
    let limit = source_rate as usize * 2 * MAX_SECONDS;
    let mut recording = Some(Vec::new());
    let mut buffer = [0; BLOCK_BYTES];
    loop {
        if state.muted.load(Ordering::Acquire) || state.failed.load(Ordering::Acquire) {
            return Ok(());
        }
        let count = source.read(&mut buffer)?;
        if count == 0 {
            if let Some(pcm) = recording.filter(|pcm| !pcm.is_empty() && pcm.len() % 2 == 0) {
                if !state.muted.load(Ordering::Acquire) {
                    let _ = ready.try_send(resample(&pcm, source_rate));
                }
            }
            return Ok(());
        }
        if recording
            .as_ref()
            .is_some_and(|pcm| pcm.len() + count > limit)
        {
            recording = None;
        }
        if let Some(pcm) = &mut recording {
            pcm.extend_from_slice(&buffer[..count]);
        }
        let mut block = buffer[..count].to_vec();
        loop {
            match sender.try_send(block) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return Ok(()),
                Err(TrySendError::Full(pending)) => {
                    if state.muted.load(Ordering::Acquire) || state.failed.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    block = pending;
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }
}

fn resample(pcm: &[u8], source_rate: u32) -> Vec<i16> {
    let source_count = pcm.len() / 2;
    let count = source_count * 16000 / source_rate as usize;
    let sample = |index: usize| {
        let index = index.min(source_count - 1) * 2;
        f64::from(i16::from_le_bytes([pcm[index], pcm[index + 1]]))
    };
    (0..count)
        .map(|index| {
            let position = index as f64 * f64::from(source_rate) / 16000.;
            let left = position as usize;
            let fraction = position - left as f64;
            (sample(left) + (sample(left + 1) - sample(left)) * fraction).round() as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_finishes_without_device_consuming_the_read_ahead() {
        let pcm: Vec<_> = (0..32000_i16).flat_map(i16::to_le_bytes).collect();
        let (sender, input) = mpsc::sync_channel(20);
        let (ready, recording) = mpsc::sync_channel(1);
        read_source(
            &mut io::Cursor::new(pcm.clone()),
            sender,
            ready,
            16000,
            &State::default(),
        )
        .unwrap();
        let aligned = recording.try_recv().unwrap();
        assert_eq!(aligned.len(), pcm.len() / 2);
        assert_eq!(aligned[1234], 1234);
        let mut forwarded = Vec::new();
        let mut input = Input {
            receiver: input,
            current: io::Cursor::new(Vec::new()),
        };
        input.read_to_end(&mut forwarded).unwrap();
        assert_eq!(forwarded, pcm);
    }

    #[test]
    fn full_read_ahead_releases_on_cancellation() {
        struct CancelAfterRead<'a>(&'a State);
        impl Read for CancelAfterRead<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                bytes.fill(0);
                self.0.muted.store(true, Ordering::Release);
                Ok(bytes.len())
            }
        }
        let state = State::default();
        let (sender, _input) = mpsc::sync_channel(1);
        sender.send(vec![0; BLOCK_BYTES]).unwrap();
        let (ready, _recording) = mpsc::sync_channel(1);
        let started = std::time::Instant::now();
        read_source(&mut CancelAfterRead(&state), sender, ready, 16000, &state).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn ineligible_recording_still_forwards_all_source_pcm() {
        let pcm = vec![0; 16000 * 2 * (MAX_SECONDS + 1)];
        let (sender, input) = mpsc::sync_channel(pcm.len().div_ceil(BLOCK_BYTES));
        let (ready, recording) = mpsc::sync_channel(1);
        read_source(
            &mut io::Cursor::new(pcm.clone()),
            sender,
            ready,
            16000,
            &State::default(),
        )
        .unwrap();
        assert!(recording.try_recv().is_err());
        assert_eq!(
            input.iter().map(|block| block.len()).sum::<usize>(),
            pcm.len()
        );
    }
}

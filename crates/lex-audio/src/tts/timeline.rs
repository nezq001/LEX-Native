//! The callback publishes PCM intervals without locking or allocating.
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    cell::RefCell,
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const CAPACITY: usize = 512;

#[derive(Clone, Copy)]
struct Span {
    scheduled_us: u64,
    first_frame: u64,
    frames: u64,
}

pub(super) struct Writer {
    output: Producer<Span>,
    next_frame: u64,
    rate: u32,
    failed: Arc<AtomicBool>,
}

struct Reader {
    input: Consumer<Span>,
    pending: VecDeque<Span>,
    previous: Option<Span>,
}

pub(super) struct Clock {
    reader: RefCell<Reader>,
    rate: u32,
    failed: Arc<AtomicBool>,
}

pub(super) fn channel(rate: u32) -> (Writer, Clock) {
    let (output, input) = RingBuffer::new(CAPACITY);
    let failed = Arc::new(AtomicBool::new(false));
    (
        Writer {
            output,
            next_frame: 0,
            rate,
            failed: failed.clone(),
        },
        Clock {
            reader: RefCell::new(Reader {
                input,
                pending: VecDeque::with_capacity(16),
                previous: None,
            }),
            rate,
            failed,
        },
    )
}

impl Writer {
    pub(super) fn push(&mut self, scheduled_us: u64, first: usize, end: usize) {
        let frames = end.saturating_sub(first) as u64;
        if frames == 0 {
            return;
        }
        let span = Span {
            scheduled_us: scheduled_us + first as u64 * 1_000_000 / u64::from(self.rate),
            first_frame: self.next_frame,
            frames,
        };
        self.next_frame += frames;
        if self.output.push(span).is_err() {
            // A stale UI cannot safely infer an elapsed source position across gaps.
            self.failed.store(true, Ordering::Release);
        }
    }
}

impl Clock {
    pub(super) fn position_ms(&self, elapsed: Duration) -> Option<u32> {
        if self.failed.load(Ordering::Acquire) {
            return None;
        }
        let now = elapsed.as_micros() as u64;
        let mut reader = self.reader.borrow_mut();
        while let Ok(span) = reader.input.pop() {
            if reader.pending.len() == CAPACITY {
                self.failed.store(true, Ordering::Release);
                return None;
            }
            reader.pending.push_back(span);
        }
        // Keep only the latest interval whose first sample has reached the device.
        while reader
            .pending
            .front()
            .is_some_and(|span| span.scheduled_us <= now)
        {
            reader.previous = reader.pending.pop_front();
        }
        let span = reader.previous?;
        let played =
            ((now - span.scheduled_us) * u64::from(self.rate) / 1_000_000).min(span.frames);
        let frames = span.first_frame + played;
        u32::try_from(frames * 1000 / u64::from(self.rate)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_waits_for_scheduled_samples_and_holds_during_underrun() {
        let (mut writer, clock) = channel(1000);
        writer.push(100_000, 0, 20);
        writer.push(180_000, 5, 25);
        let at = |ms| clock.position_ms(Duration::from_millis(ms));
        assert_eq!(at(99), None);
        assert_eq!(at(105), Some(5));
        assert_eq!(at(125), Some(20));
        assert_eq!(at(184), Some(20));
        assert_eq!(at(190), Some(25));
        assert_eq!(at(210), Some(40));
    }

    #[test]
    fn timing_overflow_disables_alignment_without_waiting_for_consumer() {
        let (mut writer, clock) = channel(1000);
        for index in 0..=CAPACITY {
            writer.push(index as u64 * 1000, 0, 1);
        }
        assert_eq!(clock.position_ms(Duration::from_secs(1)), None);
    }
}

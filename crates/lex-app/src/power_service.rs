//! Power countdown and dispatch ownership; UI receives status/result events only.
use crate::power::{self, Action, Countdown, Kind};
use std::{io, time::Instant};
use tokio::task::JoinHandle;

#[derive(Debug)]
pub(crate) struct Reply {
    pub text: String,
    pub cancelled: bool,
}

pub(crate) enum Event {
    WindowsResult {
        result: io::Result<()>,
        replay: bool,
    },
    Status {
        text: Option<String>,
        notify: bool,
    },
}

struct Dispatch(JoinHandle<io::Result<()>>);
impl Dispatch {
    async fn finish(mut self) -> Result<io::Result<()>, tokio::task::JoinError> {
        (&mut self.0).await
    }
}
impl Drop for Dispatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct Service {
    countdown: Countdown,
    last_status: Option<String>,
    job: Option<Dispatch>,
    replay: bool,
    closed: bool,
}

impl Service {
    pub fn new(replay: bool) -> Self {
        Self {
            countdown: Countdown::default(),
            last_status: None,
            job: None,
            replay,
            closed: false,
        }
    }

    pub fn busy(&self) -> bool {
        self.countdown.pending() || self.job.is_some()
    }

    pub fn request(&mut self, action: Action, now: Instant) -> io::Result<Reply> {
        match action {
            Action::Cancel => Ok(self.cancel()),
            Action::Schedule(kind) => {
                if self.closed {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "power scheduler is closed",
                    ));
                }
                if self.job.is_some() {
                    return Err(io::Error::other("Запрос питания уже передан Windows."));
                }
                self.countdown.schedule(kind, now)?;
                Ok(Reply { text: format!("{} через {} с. Для отмены скажите «отмени питание» или откройте меню трея.",kind.label(),power::DELAY.as_secs()), cancelled: false })
            }
        }
    }

    pub fn cancel(&mut self) -> Reply {
        let (text, cancelled) = self.countdown.cancel_status(self.job.is_some());
        Reply {
            text: text.into(),
            cancelled,
        }
    }

    pub async fn poll(
        &mut self,
        now: Instant,
        busy: bool,
        before_dispatch: impl FnOnce(Kind, bool) -> io::Result<()>,
    ) -> io::Result<Vec<Event>> {
        self.tick(now, busy, before_dispatch, |kind, replay| {
            tokio::task::spawn_blocking(move || power::execute(kind, replay))
        })
        .await
    }

    #[cfg(test)]
    async fn poll_with(
        &mut self,
        now: Instant,
        busy: bool,
        launch: impl FnOnce(Kind, bool) -> JoinHandle<io::Result<()>>,
    ) -> io::Result<Vec<Event>> {
        self.tick(now, busy, |_, _| Ok(()), launch).await
    }

    async fn tick(
        &mut self,
        now: Instant,
        busy: bool,
        before_dispatch: impl FnOnce(Kind, bool) -> io::Result<()>,
        launch: impl FnOnce(Kind, bool) -> JoinHandle<io::Result<()>>,
    ) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        if self.closed {
            return Ok(events);
        }
        if self.job.as_ref().is_some_and(|job| job.0.is_finished()) {
            let result = self
                .job
                .take()
                .expect("finished power request")
                .finish()
                .await
                .map_err(io::Error::other)?;
            events.push(Event::WindowsResult {
                result,
                replay: self.replay,
            });
        }
        if let Some(kind) = self.countdown.take_due(now, busy) {
            // Preserve the existing fail-before-launch dispatch trace ordering.
            before_dispatch(kind, self.replay)?;
            self.job = Some(Dispatch(launch(kind, self.replay)));
        }
        let status = self.countdown.status(now);
        if self.last_status != status {
            let notify = self.last_status.is_none() && status.is_some();
            self.last_status.clone_from(&status);
            events.push(Event::Status {
                text: status,
                notify,
            });
        }
        Ok(events)
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.countdown.cancel();
        self.last_status = None;
        // A started native power action cannot be undone by aborting a handle.
        // This only prevents a queued worker from starting, where Tokio permits it.
        self.job.take();
    }
}

#[cfg(test)]
mod tests;

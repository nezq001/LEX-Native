//! Selected game window and delayed capture intent; no UI, model or capture ownership.
use crate::screen_capture::{Target, GAME_CHECK};
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, task::JoinHandle};

const DELAY: Duration = Duration::from_secs(3);
const SETTINGS: &str = "gaming-cards.json";

pub(crate) fn cards_enabled(profile: &Path) -> bool {
    let path = profile.join(SETTINGS);
    match crate::profile::read::<Option<bool>>(&path) {
        Ok(enabled) => enabled.unwrap_or(true),
        Err(_) => true,
    }
}

pub(crate) fn save_cards_enabled(profile: &Path, enabled: bool) -> io::Result<()> {
    crate::profile::write(&profile.join(SETTINGS), &enabled)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event<T = Target> {
    Selected { build_id: Option<u64> },
    Busy,
    NotActive,
    Request { target: T, question: String },
}

// The type parameter keeps the selection policy testable without fabricated HWNDs.
pub(crate) struct Service<T = Target> {
    target: Option<T>,
    pending: Option<(Instant, Option<String>)>,
    verifying: Option<Verification<T>>,
}

struct Verification<T> {
    result: oneshot::Receiver<Option<(T, Option<u64>)>>,
    worker: JoinHandle<()>,
    question: Option<String>,
    deadline: Instant,
}

impl<T> Drop for Verification<T> {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl<T> Default for Service<T> {
    fn default() -> Self {
        Self {
            target: None,
            pending: None,
            verifying: None,
        }
    }
}

impl<T: Copy> Service<T> {
    pub fn choose(&mut self, now: Instant) {
        self.verifying = None;
        self.pending = Some((now + DELAY, None));
    }

    pub fn ask(&mut self, question: &str, now: Instant) {
        self.verifying = None;
        let question = if question.trim().is_empty() {
            "Что передо мной и куда идти?".into()
        } else {
            question.to_owned()
        };
        self.pending = Some((now + DELAY, Some(question)));
    }

    pub fn stop(&mut self) {
        self.pending = None;
        self.target = None;
        self.verifying = None;
    }

    fn resolve_with(&self, fallback: T, valid: impl FnOnce(T) -> bool) -> T {
        self.target
            .filter(|target| valid(*target))
            .unwrap_or(fallback)
    }

    fn take_due(&mut self, now: Instant) -> Option<(Instant, Option<String>)> {
        if self.pending.as_ref().is_some_and(|(at, _)| now >= *at) {
            self.pending.take()
        } else {
            None
        }
    }

    #[cfg(test)]
    fn poll_with(
        &mut self,
        now: Instant,
        busy: bool,
        foreground: impl FnOnce() -> Option<(T, Option<u64>)>,
    ) -> Vec<Event<T>> {
        let Some((_, question)) = self.take_due(now) else {
            return Vec::new();
        };
        self.finish_selection(busy, question, foreground())
    }

    fn finish_selection(
        &mut self,
        busy: bool,
        question: Option<String>,
        verified: Option<(T, Option<u64>)>,
    ) -> Vec<Event<T>> {
        let Some((target, build_id)) = verified else {
            return vec![Event::NotActive];
        };
        self.target = Some(target);
        let mut events = vec![Event::Selected { build_id }];
        if let Some(question) = question {
            events.push(if busy {
                Event::Busy
            } else {
                Event::Request { target, question }
            });
        }
        events
    }
}

impl Service<Target> {
    pub(crate) fn is_selected_foreground(&self, captured: Target) -> bool {
        self.target == Some(captured) && captured.check().is_ok()
    }

    pub fn selected_pid(&self) -> Option<u32> {
        self.target.and_then(Target::live_owner_pid)
    }

    pub fn poll(&mut self, now: Instant, busy: bool) -> Vec<Event> {
        if let Some(verification) = &mut self.verifying {
            let verified = match verification.result.try_recv() {
                Ok(result) => result.filter(|(target, _)| target.check().is_ok()),
                Err(oneshot::error::TryRecvError::Empty) if now < verification.deadline => {
                    return Vec::new()
                }
                Err(_) => None,
            };
            let question = verification.question.take();
            self.verifying = None;
            return self.finish_selection(busy, question, verified);
        }
        let Some((_, question)) = self.take_due(now) else {
            return Vec::new();
        };
        let Some(target) = Target::foreground() else {
            return self.finish_selection(busy, question, None);
        };
        let Ok(permit) = GAME_CHECK.try_acquire() else {
            return vec![Event::Busy];
        };
        let (sender, result) = oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let verified = target
                .deadlock_identity()
                .map(|identity| (target, identity.build_id));
            drop(permit);
            let _ = sender.send(verified);
        });
        self.verifying = Some(Verification {
            result,
            worker,
            question,
            deadline: now + DELAY,
        });
        Vec::new()
    }

    pub fn resolve(&self, fallback: Target) -> Target {
        self.resolve_with(fallback, |selected| selected.check().is_ok())
    }
}

#[cfg(test)]
mod tests;

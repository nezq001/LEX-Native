//! Owns screen-request execution; routing, presentation and game selection stay outside.
use crate::{
    local_models, perception, screen_accessibility::NumberedAction, screen_capture::GAME_CHECK,
};
use std::{
    future::Future,
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;

const GAME_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kind {
    pub gaming: bool,
    pub image_model: bool,
}

impl Kind {
    fn of(request: &perception::Request) -> Self {
        Self {
            gaming: matches!(
                request,
                perception::Request::Game(_) | perception::Request::Hud
            ),
            image_model: matches!(
                request,
                perception::Request::Screen(_) | perception::Request::Game(_)
            ),
        }
    }
}

pub(crate) struct Completion {
    pub kind: Kind,
    pub gaming_target: Option<perception::Target>,
    pub result: lex_llm::Result<perception::Answer>,
}

// Drop must cancel work, not detach it (including an unpolled model release).
struct Task<T>(JoinHandle<T>);

impl<T> Task<T> {
    async fn finish(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }

    async fn cancel(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Job {
    kind: Kind,
    gaming_target: Option<perception::Target>,
    task: Task<lex_llm::Result<perception::Answer>>,
}

struct Preflight {
    kind: Kind,
    target: perception::Target,
    request: perception::Request,
    deadline: Instant,
    task: Task<bool>,
}

pub(crate) struct Service {
    resources: perception::Resources,
    job: Option<Job>,
    preflight: Option<Preflight>,
    numbered: Option<Arc<perception::NumberedSnapshot>>,
}

impl Service {
    pub fn new(resources: perception::Resources) -> Self {
        Self {
            resources,
            job: None,
            preflight: None,
            numbered: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.job.is_some() || self.preflight.is_some()
    }

    pub fn gaming(&self) -> bool {
        self.preflight.is_some() || self.job.as_ref().is_some_and(|job| job.kind.gaming)
    }

    pub fn start(
        &mut self,
        local: &mut local_models::Service,
        target: perception::Target,
        request: perception::Request,
    ) -> io::Result<Kind> {
        let kind = Kind::of(&request);
        if self.busy() {
            return Err(already_active());
        }
        if kind.gaming {
            if let Ok(permit) = GAME_CHECK.try_acquire() {
                self.preflight = Some(Preflight {
                    kind,
                    target,
                    request,
                    deadline: Instant::now() + GAME_CHECK_TIMEOUT,
                    task: Task(tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        target.is_deadlock()
                    })),
                });
            } else {
                self.begin(kind, None, || async {
                    Err(io::Error::other(
                        "Проверка библиотеки Steam ещё не завершилась. Повторите запрос позже.",
                    )
                    .into())
                })?;
            }
        } else {
            self.start_execution(local, target, request, kind)?;
        }
        Ok(kind)
    }

    fn start_execution(
        &mut self,
        local: &mut local_models::Service,
        target: perception::Target,
        request: perception::Request,
        kind: Kind,
    ) -> io::Result<()> {
        self.expire_numbered();
        // A numbered activation consumes the displayed list. A duplicate
        // transcript or an uncertain provider result cannot repeat the action.
        let replace_numbered = matches!(
            request,
            perception::Request::NumberedControls | perception::Request::InvokeNumber(_)
        );
        let snapshot = self.numbered.clone();
        let resources = self.resources.clone();
        self.begin(kind, kind.gaming.then_some(target), || {
            let release = local.prepare_vision(kind.image_model);
            async move {
                release.finish().await?;
                match request {
                    perception::Request::FocusNumber(number) => {
                        perception::act_on_number(target, snapshot, number, NumberedAction::Focus)
                            .await
                    }
                    perception::Request::InvokeNumber(number) => {
                        perception::act_on_number(target, snapshot, number, NumberedAction::Invoke)
                            .await
                    }
                    _ => perception::run_on_verified_target(resources, target, request).await,
                }
            }
        })?;
        if replace_numbered {
            self.numbered = None;
        }
        Ok(())
    }

    fn begin<F: Future<Output = lex_llm::Result<perception::Answer>> + Send + 'static>(
        &mut self,
        kind: Kind,
        gaming_target: Option<perception::Target>,
        prepare: impl FnOnce() -> F,
    ) -> io::Result<()> {
        if self.busy() {
            return Err(already_active());
        }
        self.job = Some(Job {
            kind,
            gaming_target,
            task: Task(tokio::spawn(prepare())),
        });
        Ok(())
    }

    fn expire_numbered(&mut self) {
        if self
            .numbered
            .as_ref()
            .is_some_and(|list| Instant::now() >= list.expires || list.target.check().is_err())
        {
            self.numbered = None;
        }
    }

    pub async fn poll(
        &mut self,
        local: &mut local_models::Service,
    ) -> Result<Option<Completion>, tokio::task::JoinError> {
        if let Some(check) = &self.preflight {
            if Instant::now() < check.deadline && !check.task.0.is_finished() {
                return Ok(None);
            }
            let Preflight {
                kind,
                target,
                request,
                deadline,
                task,
            } = self.preflight.take().expect("pending game check");
            let result = if Instant::now() >= deadline {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Библиотека Steam не ответила вовремя. Повторите запрос чуть позже.",
                ))
            } else {
                match task.finish().await {
                    Ok(true) => target.check(),
                    Ok(false) => target.check().and_then(|()| {
                        Err(io::Error::other(
                            "Откройте установленный Deadlock через Steam и повторите запрос в его окне.",
                        ))
                    }),
                    Err(error) => Err(io::Error::other(format!(
                        "Не удалось проверить установку Deadlock: {error}"
                    ))),
                }
            };
            if let Err(error) =
                result.and_then(|()| self.start_execution(local, target, request, kind))
            {
                return Ok(Some(Completion {
                    kind,
                    gaming_target: None,
                    result: Err(error.into()),
                }));
            }
        }
        self.poll_result().await
    }

    async fn poll_result(&mut self) -> Result<Option<Completion>, tokio::task::JoinError> {
        self.expire_numbered();
        if !self
            .job
            .as_ref()
            .is_some_and(|job| job.task.0.is_finished())
        {
            return Ok(None);
        }
        let Job {
            kind,
            gaming_target,
            task,
        } = self.job.take().expect("finished screen task");
        let mut result = task.finish().await?;
        if let Ok(answer) = &mut result {
            if let Some(list) = answer.numbered.take() {
                if list.target.check().is_ok() {
                    self.numbered = Some(list);
                }
            }
        }
        Ok(Some(Completion {
            kind,
            gaming_target: gaming_target.filter(|target| result.is_ok() && target.check().is_ok()),
            result,
        }))
    }

    pub async fn cancel(&mut self) {
        // Dropping the task prevents delivery even if a blocking read has begun.
        drop(self.preflight.take());
        if let Some(job) = self.job.take() {
            job.task.cancel().await;
        }
    }
}

fn already_active() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "screen request already active")
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod windows_tests;

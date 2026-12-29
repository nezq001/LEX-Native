//! Owns a web request's tasks and transitions, independent of windows and history.
use crate::web_search;
use lex_llm::{Backend, Engine};
use std::{io, path::Path};
use tokio::task::JoinHandle;

pub(crate) enum Event {
    Sources {
        provider: &'static str,
        count: usize,
    },
    Generating {
        backend: Backend,
        offloaded_layers: u32,
    },
    Answer(web_search::Answer),
    Failed(io::Error),
}

// JoinHandle::drop detaches. The session must retain ownership through cancellation.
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

enum Job {
    Search {
        question: String,
        task: Task<io::Result<web_search::Search>>,
    },
    Answer(Task<web_search::Answer>),
}

#[derive(Default)]
pub(crate) struct Session {
    job: Option<Job>,
}

fn bounded_question(question: &str) -> String {
    question.chars().take(350).collect()
}

impl Session {
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn start(&mut self, profile: &Path, question: &str) -> io::Result<()> {
        if self.busy() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "web request already active",
            ));
        }
        let question = bounded_question(question);
        let lookup = question.clone();
        let profile = profile.to_path_buf();
        self.job = Some(Job::Search {
            question,
            task: Task(tokio::task::spawn_blocking(move || {
                web_search::search(&profile, &lookup)
            })),
        });
        Ok(())
    }

    pub async fn poll(
        &mut self,
        engine: Option<&Engine>,
    ) -> Result<Vec<Event>, tokio::task::JoinError> {
        let mut events = Vec::new();
        match self.job.take() {
            Some(Job::Search { question, task }) if task.0.is_finished() && engine.is_some() => {
                match task.finish().await? {
                    Ok(search) => {
                        events.push(Event::Sources {
                            provider: search.provider,
                            count: search.sources.len(),
                        });
                        let engine = engine.expect("checked web engine");
                        let ready = engine.ready();
                        events.push(Event::Generating {
                            backend: ready.backend,
                            offloaded_layers: ready.offloaded_layers,
                        });
                        match engine
                            .grounded_answer(&question, &web_search::snippets(&search.sources))
                        {
                            Ok(generation) => {
                                self.job = Some(Job::Answer(Task(tokio::spawn(
                                    web_search::complete(generation, search.sources),
                                ))))
                            }
                            Err(_) => {
                                events.push(Event::Answer(web_search::finish("", search.sources)))
                            }
                        }
                    }
                    Err(error) => events.push(Event::Failed(error)),
                }
            }
            Some(Job::Answer(task)) if task.0.is_finished() => {
                events.push(Event::Answer(task.finish().await?))
            }
            other => self.job = other,
        }
        Ok(events)
    }

    pub async fn cancel(&mut self) {
        match self.job.take() {
            // A started blocking HTTP call cannot be forcibly aborted. Discard its result;
            // the existing transport timeout bounds the remaining request lifetime.
            Some(Job::Search { task, .. }) => task.0.abort(),
            Some(Job::Answer(task)) => task.cancel().await,
            None => {}
        }
    }
}

#[cfg(test)]
mod tests;

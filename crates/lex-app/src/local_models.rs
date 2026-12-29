//! Local inference lifecycle; no windows, tray, conversations or profile files.
use crate::performance::Profile;
use lex_audio::parakeet::Worker;
use lex_llm::{Backend, Engine};
use std::{io, path::PathBuf};
use tokio::{sync::watch, task::JoinHandle};

#[derive(Clone)]
pub(crate) struct Config {
    pub assets: PathBuf,
    pub runtime: PathBuf,
    pub backend: Option<Backend>,
}

impl Config {
    async fn load(&self, profile: Profile) -> lex_llm::Result<Engine> {
        let model = self.assets.join("models/llm/Qwen3.5-4B-Q4_K_M.gguf");
        let cuda = self.assets.join("runtime/llama-cuda/llama-server.exe");
        let cpu = self.assets.join("runtime/llama/llama-server.exe");
        let settings = profile.engine();
        if profile != Profile::Eco && self.backend != Some(Backend::Cpu) && cuda.is_file() {
            match Engine::start_with(&cuda, &model, Backend::Cuda, settings).await {
                Ok(engine) => return Ok(engine),
                Err(error) if self.backend == Some(Backend::Cuda) => return Err(error),
                Err(_) => {}
            }
        } else if profile != Profile::Eco && self.backend == Some(Backend::Cuda) {
            return Err(io::Error::other("CUDA llama-server is missing").into());
        }
        Engine::start_with(&cpu, &model, Backend::Cpu, settings).await
    }
}

pub(crate) enum Event {
    Ready {
        profile: Profile,
        first: bool,
    },
    Retrying {
        failed: Option<Profile>,
        profile: Profile,
        error: String,
    },
    Failed {
        profile: Option<Profile>,
        error: String,
    },
}

// Dropping a coordinator or cancelling a screen request must not detach a load.
struct Loading(JoinHandle<lex_llm::Result<Engine>>);

impl Loading {
    async fn finish(mut self) -> lex_llm::Result<Engine> {
        (&mut self.0).await?
    }

    async fn cancel(mut self) -> Option<Engine> {
        self.0.abort();
        (&mut self.0).await.ok().and_then(Result::ok)
    }
}

impl Drop for Loading {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Unloading {
    task: JoinHandle<(Profile, u32)>,
    finished: watch::Receiver<()>,
}

/// Transfer of resource cleanup to the existing asynchronous screen job.
/// Cancellation owns/aborts the load even if it happens before `finish` is polled.
pub(crate) struct Release {
    engine: Option<Engine>,
    loading: Option<Loading>,
    unloading: Option<watch::Receiver<()>>,
}

impl Release {
    pub async fn finish(mut self) -> lex_llm::Result<()> {
        let cancelled = match self.loading.take() {
            Some(loading) => loading.cancel().await,
            None => None,
        };
        let engine = self.engine.take();
        if engine.is_some() || cancelled.is_some() {
            tokio::task::spawn_blocking(move || {
                drop(engine);
                drop(cancelled);
            })
            .await?;
        }
        if let Some(mut unloading) = self.unloading.take() {
            // Only the service owns the join handle. Cancelling this screen
            // request drops the observer while the resident model still drains.
            let _ = unloading.changed().await;
        }
        Ok(())
    }
}

pub(crate) struct Service {
    config: Config,
    engine: Option<Engine>,
    profile: Option<Profile>,
    loading: Option<Loading>,
    unloading: Option<Unloading>,
    last_good: Option<Profile>,
    rejected: Option<Profile>,
    failure: Option<String>,
    parakeet: Option<Worker>,
    closed: bool,
}

impl Service {
    #[cfg(test)]
    pub fn new(config: Config) -> Self {
        let speech_assets = config.assets.clone();
        Self::with_speech(config, &speech_assets, None)
    }

    pub fn with_speech(
        config: Config,
        fallback_assets: &std::path::Path,
        speech: Option<&std::path::Path>,
    ) -> Self {
        let runtime = speech.map(|root| root.join("runtime"));
        let speech_runtime = runtime.as_deref().unwrap_or(&config.runtime);
        let speech_assets = speech.unwrap_or(fallback_assets);
        let parakeet = lex_audio::asr::Engine::Parakeet
            .available(speech_assets, speech_runtime)
            .then(|| Worker::start(speech_runtime, speech_assets))
            .and_then(Result::ok);
        Self {
            config,
            engine: None,
            profile: None,
            loading: None,
            unloading: None,
            last_good: None,
            rejected: None,
            failure: None,
            parakeet,
            closed: false,
        }
    }

    pub fn engine(&self) -> Option<&Engine> {
        self.engine.as_ref()
    }
    pub fn profile(&self) -> Option<Profile> {
        self.profile
    }
    pub fn loading(&self) -> bool {
        self.loading.is_some()
    }
    pub fn parakeet(&self) -> Option<&Worker> {
        self.parakeet.as_ref()
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Explicit user retry, not automatic policy churn or a five-millisecond tick.
    pub fn retry(&mut self) {
        self.failure = None;
        self.rejected = None;
    }

    /// Stop an unusable inference runtime without stopping ASR or desktop commands.
    pub async fn unavailable(&mut self, error: String) {
        self.failure = Some(error);
        self.profile = None;
        Release {
            engine: self.engine.take(),
            loading: self.loading.take(),
            unloading: None,
        }
        .finish()
        .await
        .ok();
        self.join_idle_release().await;
    }

    /// The caller decides when residency and active consumers permit switching.
    pub fn ensure(&mut self, desired: Profile, may_switch: bool, pending: bool) -> bool {
        if self.rejected != Some(desired) {
            self.rejected = None;
        }
        let target = if self.rejected == Some(desired) {
            // A previously successful fallback can be evicted with the idle
            // model. Reload it for demand without retrying the rejected profile.
            let Some(fallback) = self.last_good.filter(|_| self.engine.is_none()) else {
                return false;
            };
            fallback
        } else {
            desired
        };
        if self.closed
            || self.failure.is_some()
            || !may_switch
            || self.loading.is_some()
            || self.unloading.is_some()
            || self.profile == Some(target)
            || (pending && self.engine.is_some())
        {
            return false;
        }
        self.load(target);
        true
    }

    fn load(&mut self, profile: Profile) {
        self.profile = Some(profile);
        let previous = self.engine.take();
        let config = self.config.clone();
        self.loading = Some(Loading(tokio::spawn(async move {
            if previous.is_some() {
                tokio::task::spawn_blocking(move || drop(previous)).await?;
            }
            config.load(profile).await
        })));
    }

    pub async fn poll(&mut self) -> Option<Event> {
        if !self
            .loading
            .as_ref()
            .is_some_and(|loading| loading.0.is_finished())
        {
            return None;
        }
        let loaded = self
            .loading
            .take()
            .expect("completed model load")
            .finish()
            .await;
        Some(match loaded {
            Ok(engine) => {
                self.failure = None;
                let first = self.last_good.is_none();
                self.last_good = self.profile;
                self.engine = Some(engine);
                Event::Ready {
                    profile: self.profile.expect("loaded profile"),
                    first,
                }
            }
            Err(error) => {
                let failed = self.profile;
                if let Some(previous) = self.last_good.filter(|previous| Some(*previous) != failed)
                {
                    self.rejected = failed;
                    self.load(previous);
                    Event::Retrying {
                        failed,
                        profile: previous,
                        error: error.to_string(),
                    }
                } else {
                    self.profile = None;
                    self.failure = Some(error.to_string());
                    Event::Failed {
                        profile: failed,
                        error: error.to_string(),
                    }
                }
            }
        })
    }

    pub fn release_idle(&mut self) -> Option<(Profile, u32)> {
        if self.loading.is_some() || self.unloading.is_some() {
            return None;
        }
        let profile = self.profile?;
        let engine = self.engine.take()?;
        let pid = engine.ready().pid;
        self.profile = None;
        let (signal, finished) = watch::channel(());
        let task = tokio::task::spawn_blocking(move || {
            drop(engine);
            drop(signal);
            (profile, pid)
        });
        self.unloading = Some(Unloading { task, finished });
        Some((profile, pid))
    }

    pub async fn poll_idle_release(&mut self) -> Option<(Profile, u32)> {
        if self
            .unloading
            .as_ref()
            .is_some_and(|unloading| unloading.task.is_finished())
        {
            self.join_idle_release().await
        } else {
            None
        }
    }

    async fn join_idle_release(&mut self) -> Option<(Profile, u32)> {
        self.unloading.take()?.task.await.ok()
    }

    pub fn prepare_vision(&mut self, image_model: bool) -> Release {
        let release_gpu = image_model
            && self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.ready().backend == Backend::Cuda);
        let engine = if release_gpu {
            self.profile = None;
            self.engine.take()
        } else {
            None
        };
        let loading = if image_model {
            self.loading.take()
        } else {
            None
        };
        if let Some(loading) = &loading {
            loading.0.abort();
            self.profile = None;
        }
        let unloading = if image_model {
            self.unloading
                .as_ref()
                .map(|unloading| unloading.finished.clone())
        } else {
            None
        };
        Release {
            engine,
            loading,
            unloading,
        }
    }

    pub async fn shutdown(&mut self) {
        self.closed = true;
        self.profile = None;
        self.parakeet.take();
        Release {
            engine: self.engine.take(),
            loading: self.loading.take(),
            unloading: None,
        }
        .finish()
        .await
        .ok();
        self.join_idle_release().await;
    }
}

#[cfg(test)]
mod tests;

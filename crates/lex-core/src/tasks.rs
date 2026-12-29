use std::{future::Future, time::Duration};
use thiserror::Error;
use tokio::task::{JoinError, JoinSet};
pub use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

const TASK_LIMIT: usize = 32;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SpawnError {
    #[error("task supervisor is shutting down")]
    Closed,
    #[error("task supervisor has reached capacity")]
    AtCapacity,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskOutcome {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TaskReport {
    pub completed: usize,
    pub cancelled: usize,
    pub failed: usize,
    pub aborted: usize,
}

impl TaskReport {
    fn record(&mut self, result: Result<TaskOutcome, JoinError>) {
        match result {
            Ok(TaskOutcome::Completed) => self.completed += 1,
            Ok(TaskOutcome::Cancelled) => self.cancelled += 1,
            Ok(TaskOutcome::Failed) => self.failed += 1,
            Err(error) if error.is_cancelled() => self.aborted += 1,
            Err(_) => {
                self.failed += 1;
                error!("supervised task panicked");
            }
        }
    }
}

#[derive(Default)]
pub struct TaskSupervisor {
    cancellation: CancellationToken,
    tasks: JoinSet<TaskOutcome>,
    report: TaskReport,
}

impl TaskSupervisor {
    pub fn spawn<F, T>(&mut self, name: &'static str, operation: F) -> Result<(), SpawnError>
    where
        F: FnOnce(CancellationToken) -> T + Send + 'static,
        T: Future<Output = TaskOutcome> + Send + 'static,
    {
        if self.cancellation.is_cancelled() {
            return Err(SpawnError::Closed);
        }
        self.reap_finished();
        if self.tasks.len() >= TASK_LIMIT {
            return Err(SpawnError::AtCapacity);
        }
        let token = self.cancellation.child_token();
        self.tasks.spawn(async move {
            debug!(task = name, "task started");
            let outcome = operation(token).await;
            debug!(task = name, ?outcome, "task finished");
            outcome
        });
        Ok(())
    }

    pub fn cancel_all(&self) {
        self.cancellation.cancel();
    }

    fn reap_finished(&mut self) {
        while let Some(result) = self.tasks.try_join_next() {
            self.report.record(result);
        }
    }

    /// Tasks must yield to the runtime. Blocking native work needs an interruptible
    /// adapter or a supervised process before it can be added here.
    pub async fn shutdown(mut self, grace: Duration) -> TaskReport {
        self.cancel_all();
        if tokio::time::timeout(grace, self.drain()).await.is_err() {
            self.tasks.abort_all();
            self.drain().await;
        }
        std::mem::take(&mut self.report)
    }

    async fn drain(&mut self) {
        while let Some(result) = self.tasks.join_next().await {
            self.report.record(result);
        }
    }
}

impl Drop for TaskSupervisor {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

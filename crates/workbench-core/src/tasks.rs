//! Long-running work shown in the task panel: scans, attacks and crawls.
//!
//! A tool calls [`TaskRegistry::start`] and gives the [`TaskHandle`] to its
//! worker. The worker awaits [`TaskHandle::checkpoint`] before each unit of
//! work, which waits while the task is paused and fails once it is
//! cancelled, and reports progress. The UI lists [`TaskRegistry::snapshot`]
//! and pauses, resumes or cancels by [`TaskId`]. A handle dropped without
//! [`TaskHandle::finish`] marks its task as failed, so a panicking worker
//! never looks as if it were still running.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// Finished tasks kept for the panel; older ones are forgotten first.
const MAX_FINISHED: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

/// Which tool runs the task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskKind {
    Fuzzer,
    ActiveScan,
    PassiveScan,
    Crawler,
    ContentDiscovery,
    ParameterDiscovery,
    Authorization,
    ApiScan,
    Sequencer,
    Minimizer,
    DomTesting,
    Other,
}

impl TaskKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fuzzer => "Fuzzer",
            Self::ActiveScan => "Active scan",
            Self::PassiveScan => "Passive scan",
            Self::Crawler => "Crawler",
            Self::ContentDiscovery => "Content discovery",
            Self::ParameterDiscovery => "Parameter discovery",
            Self::Authorization => "Authorization",
            Self::ApiScan => "API scan",
            Self::Sequencer => "Sequencer",
            Self::Minimizer => "Minimizer",
            Self::DomTesting => "DOM testing",
            Self::Other => "Task",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskState {
    Running,
    Paused,
    Completed,
    Cancelled,
    Failed(String),
}

impl TaskState {
    pub fn is_finished(&self) -> bool {
        !matches!(self, Self::Running | Self::Paused)
    }
}

/// One task as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: TaskId,
    pub kind: TaskKind,
    pub title: String,
    pub state: TaskState,
    pub done: u64,
    /// `None` when the amount of work is not known.
    pub total: Option<u64>,
    /// Latest detail, such as the URL being requested.
    pub detail: String,
    /// Time since the start, or the whole duration of a finished task.
    pub elapsed: Duration,
}

impl TaskInfo {
    /// Completed percentage, when the total is known.
    pub fn percent(&self) -> Option<f32> {
        let total = self.total.filter(|total| *total > 0)?;
        Some((self.done as f32 / total as f32 * 100.).min(100.))
    }
}

/// The task was cancelled; the worker should stop and finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the task was cancelled")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Run,
    Pause,
    Cancel,
}

struct Entry {
    info: TaskInfo,
    started: Instant,
    control: watch::Sender<Control>,
}

struct Shared {
    entries: Mutex<(u64, Vec<Entry>)>,
    changed: watch::Sender<u64>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, (u64, Vec<Entry>)> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, id: TaskId, f: impl FnOnce(&mut Entry)) {
        if let Some(entry) = self.lock().1.iter_mut().find(|e| e.info.id == id) {
            f(entry);
        }
        self.notify();
    }

    fn notify(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn finish(&self, id: TaskId, state: TaskState) {
        {
            let mut guard = self.lock();
            let entries = &mut guard.1;
            if let Some(entry) = entries.iter_mut().find(|e| e.info.id == id)
                && !entry.info.state.is_finished()
            {
                entry.info.state = state;
                entry.info.elapsed = entry.started.elapsed();
            }
            let finished = entries
                .iter()
                .filter(|e| e.info.state.is_finished())
                .count();
            let mut excess = finished.saturating_sub(MAX_FINISHED);
            entries.retain(|e| {
                let drop = excess > 0 && e.info.state.is_finished();
                excess -= usize::from(drop);
                !drop
            });
        }
        self.notify();
    }
}

/// Every task of the open project. Clones share the same list.
#[derive(Clone)]
pub struct TaskRegistry(Arc<Shared>);

impl Default for TaskRegistry {
    fn default() -> Self {
        Self(Arc::new(Shared {
            entries: Mutex::new((0, Vec::new())),
            changed: watch::Sender::new(0),
        }))
    }
}

impl TaskRegistry {
    /// Registers a running task. `total` is the amount of work, if known.
    pub fn start(
        &self,
        kind: TaskKind,
        title: impl Into<String>,
        total: Option<u64>,
    ) -> TaskHandle {
        let control = watch::Sender::new(Control::Run);
        let receiver = control.subscribe();
        let id = {
            let mut guard = self.0.lock();
            guard.0 += 1;
            let id = TaskId(guard.0);
            guard.1.push(Entry {
                info: TaskInfo {
                    id,
                    kind,
                    title: title.into(),
                    state: TaskState::Running,
                    done: 0,
                    total,
                    detail: String::new(),
                    elapsed: Duration::ZERO,
                },
                started: Instant::now(),
                control,
            });
            id
        };
        self.0.notify();
        TaskHandle {
            id,
            shared: self.0.clone(),
            control: receiver,
        }
    }

    /// All tasks, newest first.
    pub fn snapshot(&self) -> Vec<TaskInfo> {
        self.0
            .lock()
            .1
            .iter()
            .rev()
            .map(|entry| {
                let mut info = entry.info.clone();
                if !info.state.is_finished() {
                    info.elapsed = entry.started.elapsed();
                }
                info
            })
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.0
            .lock()
            .1
            .iter()
            .filter(|e| !e.info.state.is_finished())
            .count()
    }

    /// Changes whenever any task does.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }

    pub fn pause(&self, id: TaskId) {
        self.control(id, Control::Pause);
    }

    pub fn resume(&self, id: TaskId) {
        self.control(id, Control::Run);
    }

    /// Asks the task to stop. It is listed as cancelled at once; its worker
    /// ends at the next checkpoint.
    pub fn cancel(&self, id: TaskId) {
        self.control(id, Control::Cancel);
    }

    pub fn cancel_all(&self) {
        let ids: Vec<_> = self.0.lock().1.iter().map(|e| e.info.id).collect();
        for id in ids {
            self.cancel(id);
        }
    }

    pub fn clear_finished(&self) {
        self.0.lock().1.retain(|e| !e.info.state.is_finished());
        self.0.notify();
    }

    fn control(&self, id: TaskId, control: Control) {
        self.0.update(id, |entry| {
            if entry.info.state.is_finished() {
                return;
            }
            entry.info.state = match control {
                Control::Run => TaskState::Running,
                Control::Pause => TaskState::Paused,
                Control::Cancel => {
                    entry.info.elapsed = entry.started.elapsed();
                    TaskState::Cancelled
                }
            };
            entry.control.send_replace(control);
        });
    }
}

/// The worker's side of one task.
pub struct TaskHandle {
    id: TaskId,
    shared: Arc<Shared>,
    control: watch::Receiver<Control>,
}

impl TaskHandle {
    pub fn id(&self) -> TaskId {
        self.id
    }

    /// Waits while the task is paused. Fails once it is cancelled.
    pub async fn checkpoint(&self) -> Result<(), Cancelled> {
        let mut control = self.control.clone();
        match control.wait_for(|c| *c != Control::Pause).await.as_deref() {
            Ok(Control::Run) => Ok(()),
            // The registry entry is gone only after the task ended.
            Ok(_) | Err(_) => Err(Cancelled),
        }
    }

    /// Resolves when the task is cancelled, to abandon a send in flight.
    pub async fn cancelled(&self) {
        let mut control = self.control.clone();
        let _ = control.wait_for(|c| *c == Control::Cancel).await;
    }

    pub fn is_cancelled(&self) -> bool {
        *self.control.borrow() == Control::Cancel
    }

    pub fn set_total(&self, total: Option<u64>) {
        self.shared.update(self.id, |e| e.info.total = total);
    }

    pub fn set_done(&self, done: u64) {
        self.shared.update(self.id, |e| e.info.done = done);
    }

    pub fn advance(&self, by: u64) {
        self.shared.update(self.id, |e| e.info.done += by);
    }

    pub fn set_detail(&self, detail: impl Into<String>) {
        let detail = detail.into();
        self.shared.update(self.id, |e| e.info.detail = detail);
    }

    /// Ends the task. A cancelled task stays cancelled.
    pub fn finish(self, result: Result<(), String>) {
        let state = match result {
            Ok(()) => TaskState::Completed,
            Err(error) => TaskState::Failed(error),
        };
        self.shared.finish(self.id, state);
    }
}

impl Drop for TaskHandle {
    fn drop(&mut self) {
        // No effect after `finish`.
        self.shared.finish(
            self.id,
            TaskState::Failed("The task stopped unexpectedly.".into()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pausing_blocks_the_worker_until_it_resumes() {
        let tasks = TaskRegistry::default();
        let handle = tasks.start(TaskKind::Fuzzer, "Attack", Some(2));
        let id = handle.id();
        handle.checkpoint().await.unwrap();
        handle.advance(1);
        assert_eq!(tasks.snapshot()[0].percent(), Some(50.));

        tasks.pause(id);
        assert_eq!(tasks.snapshot()[0].state, TaskState::Paused);
        let blocked = tokio::time::timeout(Duration::from_millis(20), handle.checkpoint()).await;
        assert!(blocked.is_err());
        tasks.resume(id);
        handle.checkpoint().await.unwrap();
        handle.finish(Ok(()));
        assert_eq!(tasks.snapshot()[0].state, TaskState::Completed);
        assert_eq!(tasks.active_count(), 0);
    }

    #[tokio::test]
    async fn cancelling_a_paused_task_releases_and_keeps_it_cancelled() {
        let tasks = TaskRegistry::default();
        let handle = tasks.start(TaskKind::Crawler, "Crawl", None);
        tasks.pause(handle.id());
        tasks.cancel(handle.id());
        assert_eq!(handle.checkpoint().await, Err(Cancelled));
        handle.cancelled().await;
        tasks.resume(handle.id());
        handle.finish(Ok(()));
        assert_eq!(tasks.snapshot()[0].state, TaskState::Cancelled);
    }

    #[test]
    fn a_dropped_handle_fails_and_old_finished_tasks_are_forgotten() {
        let tasks = TaskRegistry::default();
        let running = tasks.start(TaskKind::Other, "running", None);
        for i in 0..MAX_FINISHED + 5 {
            drop(tasks.start(TaskKind::Other, format!("{i}"), None));
        }
        let list = tasks.snapshot();
        assert_eq!(list.len(), MAX_FINISHED + 1);
        assert!(matches!(list[0].state, TaskState::Failed(_)));
        assert_eq!(list.last().unwrap().id, running.id());
        tasks.clear_finished();
        assert_eq!(tasks.snapshot().len(), 1);
    }
}

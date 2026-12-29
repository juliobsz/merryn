//! Long-running work of the open project ([`workbench_core::tasks`]) and the
//! runtime it runs on.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gpui_kit::*;
use workbench_core::net::RequestSender;
use workbench_core::tasks::{TaskHandle, TaskId, TaskInfo, TaskKind, TaskRegistry};

use super::AppState;

/// Shortest time between two redraws caused by task progress.
const REFRESH: Duration = Duration::from_millis(100);

/// Tokio runtime for tool workers. Sends still run on the engine.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("wb-tasks")
            .build()
            .expect("start the task runtime")
    })
}

#[derive(Default)]
pub(crate) struct TasksState {
    registry: TaskRegistry,
    watcher: Option<Task<()>>,
}

impl AppState {
    /// Starts a task listed on the Tasks page. `work` runs on a Tokio
    /// runtime: it awaits `checkpoint` between units of work and calls
    /// `finish` at the end. Results go back through a channel or shared
    /// state that the page reads; every progress change re-renders pages
    /// that observe the state. Closing the project cancels the task.
    #[allow(dead_code)] // Callers arrive with the tool pages.
    pub(crate) fn spawn_task<F>(
        &mut self,
        kind: TaskKind,
        title: impl Into<String>,
        total: Option<u64>,
        work: impl FnOnce(TaskHandle) -> F,
        cx: &mut Context<Self>,
    ) -> TaskId
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.watch_tasks(cx);
        let handle = self.tasks.registry.start(kind, title, total);
        let id = handle.id();
        runtime().spawn(work(handle));
        cx.notify();
        id
    }

    /// Sends requests for the testing tools and records them in the open
    /// project. Session handling wraps the engine here, so tools take their
    /// sender from this method. `None` with no open project.
    #[allow(dead_code)] // Callers arrive with the tool pages.
    pub(crate) fn tool_sender(&mut self) -> Option<Arc<dyn RequestSender>> {
        self.engine()
            .map(|engine| Arc::new(engine) as Arc<dyn RequestSender>)
    }

    #[cfg(not(test))]
    fn watch_tasks(&mut self, cx: &mut Context<Self>) {
        if self.tasks.watcher.is_some() {
            return;
        }
        let mut changes = self.tasks.registry.subscribe();
        self.tasks.watcher = Some(cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
                cx.background_executor().timer(REFRESH).await;
            }
        }));
    }

    /// Under the single-threaded test scheduler, a task worker on the Tokio
    /// runtime must not wake a foreground task, so poll the registry version
    /// with a GPUI timer instead of awaiting the watch channel.
    #[cfg(test)]
    fn watch_tasks(&mut self, cx: &mut Context<Self>) {
        if self.tasks.watcher.is_some() {
            return;
        }
        let mut changes = self.tasks.registry.subscribe();
        self.tasks.watcher = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                match changes.has_changed() {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(_) => break,
                }
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
                let _ = changes.borrow_and_update();
            }
        }));
    }

    /// Tasks of the open project, newest first.
    pub fn task_list(&self) -> Vec<TaskInfo> {
        self.tasks.registry.snapshot()
    }

    pub fn active_task_count(&self) -> usize {
        self.tasks.registry.active_count()
    }

    pub fn pause_task(&mut self, id: TaskId, cx: &mut Context<Self>) {
        self.tasks.registry.pause(id);
        cx.notify();
    }

    pub fn resume_task(&mut self, id: TaskId, cx: &mut Context<Self>) {
        self.tasks.registry.resume(id);
        cx.notify();
    }

    pub fn cancel_task(&mut self, id: TaskId, cx: &mut Context<Self>) {
        self.tasks.registry.cancel(id);
        cx.notify();
    }

    pub fn clear_finished_tasks(&mut self, cx: &mut Context<Self>) {
        self.tasks.registry.clear_finished();
        cx.notify();
    }

    /// Cancels every task and forgets the list before a project change.
    pub(super) fn reset_tasks(&mut self) {
        self.tasks.registry.cancel_all();
        self.tasks = TasksState::default();
    }
}

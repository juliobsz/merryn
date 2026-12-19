//! Project backup and restore with native path selection.

use std::path::PathBuf;

use gpui_kit::*;
use workbench_core::{ProjectError, project::PROJECT_FILE_EXTENSION, restore_backup};

use super::{AppState, ToastLevel};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum BackupState {
    #[default]
    Idle,
    Running(&'static str),
    Complete(String),
    Failed(String),
}

impl BackupState {
    pub(crate) fn busy(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

pub(crate) enum BackupOperation {
    Backup,
    Restore(PathBuf),
}

impl BackupOperation {
    fn label(&self) -> &'static str {
        match self {
            Self::Backup => "Backup",
            Self::Restore(_) => "Restore",
        }
    }
}

impl AppState {
    pub fn can_back_up(&self) -> bool {
        self.can_pick_project_file() && self.core.project_info().is_some()
    }

    pub fn prompt_backup(&mut self, cx: &mut Context<Self>) {
        if self.can_back_up() {
            self.prompt_backup_destination(BackupOperation::Backup, cx);
        }
    }

    pub fn prompt_restore(&mut self, cx: &mut Context<Self>) {
        if !self.can_pick_project_file() {
            return;
        }
        self.project_picker_open = true;
        cx.notify();
        let source_picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose backup to restore".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = source_picker.await;
            let _ = this.update(cx, |this, cx| {
                this.project_picker_open = false;
                match choice {
                    Ok(Ok(Some(paths))) if !this.quit_requested => {
                        if let Some(source) = paths.into_iter().next() {
                            this.prompt_backup_destination(BackupOperation::Restore(source), cx);
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        this.backup =
                            BackupState::Failed(format!("Could not choose a backup: {err}"));
                    }
                    _ => {}
                }
                cx.notify();
                this.continue_quit(cx);
            });
        })
        .detach();
    }

    fn prompt_backup_destination(&mut self, operation: BackupOperation, cx: &mut Context<Self>) {
        let stem = match operation {
            BackupOperation::Backup => "backup",
            BackupOperation::Restore(_) => "restored",
        };
        let suggested = format!("{stem}.{PROJECT_FILE_EXTENSION}");
        self.project_picker_open = true;
        cx.notify();
        let destination_picker = cx.prompt_for_new_path(&self.dialog_directory(), Some(&suggested));
        cx.spawn(async move |this, cx| {
            let choice = destination_picker.await;
            let _ = this.update(cx, |this, cx| {
                this.project_picker_open = false;
                match choice {
                    Ok(Ok(Some(path))) => this.start_backup_operation(operation, path, cx),
                    Ok(Err(err)) => {
                        this.backup =
                            BackupState::Failed(format!("Could not choose a destination: {err}"));
                    }
                    Ok(Ok(None)) | Err(_) => {}
                }
                cx.notify();
                this.continue_quit(cx);
            });
        })
        .detach();
    }

    /// Backs up the open project to, or restores a backup into, a new file.
    pub(crate) fn start_backup_operation(
        &mut self,
        operation: BackupOperation,
        destination: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if !self.can_pick_project_file() {
            return;
        }
        let label = operation.label();
        let work = match operation {
            BackupOperation::Backup => match self.core.open_reader() {
                Ok(reader) => cx.background_executor().spawn(async move {
                    let result = reader.backup_to(&destination);
                    (destination, result)
                }),
                Err(err) => {
                    self.finish_backup_operation(label, destination, Err(err), cx);
                    return;
                }
            },
            BackupOperation::Restore(source) => cx.background_executor().spawn(async move {
                let result = restore_backup(&source, &destination);
                (destination, result)
            }),
        };
        self.backup = BackupState::Running(label);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (destination, result) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_backup_operation(label, destination, result, cx);
                this.continue_quit(cx);
            });
        })
        .detach();
    }

    fn finish_backup_operation(
        &mut self,
        label: &str,
        destination: PathBuf,
        result: Result<(), ProjectError>,
        cx: &mut Context<Self>,
    ) {
        let (state, level) = match result {
            Ok(()) => (
                BackupState::Complete(format!("{label} saved to {}", destination.display())),
                ToastLevel::Success,
            ),
            Err(err) => (
                BackupState::Failed(format!("{label} failed: {err}")),
                ToastLevel::Error,
            ),
        };
        let message = match &state {
            BackupState::Complete(m) | BackupState::Failed(m) => m.clone(),
            _ => String::new(),
        };
        self.backup = state;
        self.toast(level, message, cx);
    }
}

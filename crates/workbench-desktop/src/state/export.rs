//! Export marks, options, preview and write (M4.2).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use gpui_kit::*;
use workbench_core::{
    ExchangeId, ExportOptions, ExportPlan, ExportReceipt, ExportRequest, ExportSelection,
    TrafficExportFormat,
};

use super::{AppState, ToastLevel};

/// Bytes of the prepared output shown in the preview.
pub(crate) const OUTPUT_PREVIEW_BYTES: usize = 64 * 1024;

/// Export marks, options and the prepared plan of the open project.
#[derive(Default)]
pub(crate) struct ExportState {
    /// Exchanges marked for export, by ID; independent of the selection.
    pub(crate) marks: BTreeSet<ExchangeId>,
    pub(crate) options: ExportOptions,
    /// Bumped when the project changes; older results are discarded.
    epoch: u64,
    /// Bumped on every Preview; only the latest request's result is shown.
    preview_seq: u64,
    pub(crate) preparing: bool,
    pub(crate) plan: Option<Arc<ExportPlan>>,
    pub(crate) prepare_error: Option<String>,
    pub(crate) writing: bool,
    pub(crate) receipt: Option<ExportReceipt>,
    pub(crate) write_error: Option<String>,
}

impl ExportState {
    pub(crate) fn reset(&mut self) {
        let epoch = self.epoch + 1;
        *self = Self::default();
        self.epoch = epoch;
    }

    /// The first [`OUTPUT_PREVIEW_BYTES`] of the plan's output, cut at a
    /// character boundary, and whether more follows.
    pub(crate) fn preview_text(&self) -> Option<(&str, bool)> {
        let text = self.plan.as_ref()?.text();
        if text.len() <= OUTPUT_PREVIEW_BYTES {
            return Some((text, false));
        }
        let end = text.floor_char_boundary(OUTPUT_PREVIEW_BYTES);
        Some((&text[..end], true))
    }
}

pub(crate) fn receipt_text(receipt: &ExportReceipt) -> String {
    format!(
        "Exported {} exchange{} ({}, {} bytes, SHA-256 {}) to {}",
        receipt.exchange_count,
        if receipt.exchange_count == 1 { "" } else { "s" },
        receipt.format.label(),
        receipt.byte_len,
        receipt.sha256,
        receipt.path.display()
    )
}

impl AppState {
    pub(crate) fn export_selection(&self) -> Option<ExportSelection> {
        let info = self.core.project_info()?;
        Some(ExportSelection::new(
            info.id.clone(),
            self.export.marks.iter().copied(),
        ))
    }

    /// Whether the prepared plan still describes the current marks and options.
    pub fn export_plan_current(&self) -> bool {
        match (&self.export.plan, self.export_selection()) {
            (Some(plan), Some(selection)) => plan.matches(&selection, self.export.options),
            _ => false,
        }
    }

    pub fn is_export_marked(&self, id: ExchangeId) -> bool {
        self.export.marks.contains(&id)
    }

    pub fn toggle_export_mark(&mut self, id: ExchangeId, cx: &mut Context<Self>) {
        if !self.export.marks.remove(&id) {
            self.export.marks.insert(id);
        }
        self.export.receipt = None;
        cx.notify();
    }

    /// Toggles the mark of the selected row.
    pub fn toggle_selected_export_mark(&mut self, cx: &mut Context<Self>) {
        match self.selected_exchange() {
            Some(id) => self.toggle_export_mark(id, cx),
            None => self.report("Select an exchange before marking it for export.", cx),
        }
    }

    pub fn clear_export_marks(&mut self, cx: &mut Context<Self>) {
        self.export.marks.clear();
        self.export.receipt = None;
        cx.notify();
    }

    pub fn set_export_format(&mut self, format: TrafficExportFormat, cx: &mut Context<Self>) {
        if self.export.options.format == format {
            return;
        }
        // Opt-ins stay explicit: switching format starts with both off.
        self.export.options = ExportOptions {
            format,
            ..ExportOptions::default()
        };
        cx.notify();
    }

    pub fn set_export_bodies(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.export.options.format.carries_messages() {
            self.export.options.include_bodies = on;
            cx.notify();
        }
    }

    pub fn set_export_sensitive(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.export.options.format.carries_messages() {
            self.export.options.include_sensitive_headers = on;
            cx.notify();
        }
    }

    /// Prepares a plan for the current marks and options on a fresh read
    /// connection off the UI thread.
    pub fn preview_export(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = self.export_selection() else {
            self.report("Open a project to export exchanges.", cx);
            return;
        };
        if selection.is_empty() {
            self.export.prepare_error = Some(
                "Mark at least one exchange first: right-click a row or press Space in the history."
                    .into(),
            );
            cx.notify();
            return;
        }
        let reader = match self.core.open_reader() {
            Ok(reader) => reader,
            Err(err) => {
                self.export.prepare_error = Some(format!("Could not read the project: {err}"));
                cx.notify();
                return;
            }
        };
        self.export.preview_seq += 1;
        let (epoch, seq) = (self.export.epoch, self.export.preview_seq);
        self.export.preparing = true;
        self.export.prepare_error = None;
        let request = ExportRequest {
            selection,
            options: self.export.options,
        };
        let work = cx.background_executor().spawn(async move {
            let result = request.run(&reader);
            let _ = reader.close();
            result
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                let ui = &mut this.export;
                if ui.epoch != epoch || ui.preview_seq != seq {
                    return;
                }
                ui.preparing = false;
                ui.receipt = None;
                ui.write_error = None;
                match result {
                    Ok(plan) => {
                        ui.prepare_error = None;
                        ui.plan = Some(Arc::new(plan));
                    }
                    Err(err) => {
                        ui.plan = None;
                        ui.prepare_error = Some(format!("Could not prepare the export: {err}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Why Export is unavailable, if it is.
    pub fn export_blocked_reason(&self) -> Option<&'static str> {
        if self.export.writing {
            Some("An export is being written.")
        } else if self.export.preparing {
            Some("The preview is being prepared.")
        } else if self.export.plan.is_none() {
            Some("Preview the export first.")
        } else if !self.export_plan_current() {
            Some("The marks or options changed since the preview. Preview again before exporting.")
        } else {
            None
        }
    }

    pub fn prompt_export_traffic(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        if let Some(reason) = self.export_blocked_reason() {
            self.report(format!("Export is not available: {reason}"), cx);
            return;
        }
        let Some(plan) = self.export.plan.clone() else {
            return;
        };
        let rx =
            cx.prompt_for_new_path(&self.dialog_directory(), Some(&plan.suggested_file_name()));
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| match choice {
                Ok(Ok(Some(path))) => this.export_traffic_to(&path, cx),
                Ok(Ok(None)) | Err(_) => {}
                Ok(Err(err)) => {
                    this.export.write_error =
                        Some(format!("Could not show the save dialog: {err}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Writes the current plan to `path` off the UI thread.
    pub fn export_traffic_to(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(reason) = self.export_blocked_reason() {
            self.report(format!("Export is not available: {reason}"), cx);
            return;
        }
        let Some(plan) = self.export.plan.clone() else {
            return;
        };
        let epoch = self.export.epoch;
        self.export.writing = true;
        self.export.receipt = None;
        self.export.write_error = None;
        let target = path.to_path_buf();
        let work = cx
            .background_executor()
            .spawn(async move { plan.write_to(&target) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                if this.export.epoch != epoch {
                    return;
                }
                this.export.writing = false;
                match result {
                    Ok(receipt) => {
                        let message = receipt_text(&receipt);
                        this.export.receipt = Some(receipt);
                        this.toast(ToastLevel::Success, message, cx);
                    }
                    Err(err) => {
                        let message = format!(
                            "Export failed: {err}. The preview is kept; choose another destination and export again."
                        );
                        this.export.write_error = Some(message.clone());
                        this.toast(ToastLevel::Error, message, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

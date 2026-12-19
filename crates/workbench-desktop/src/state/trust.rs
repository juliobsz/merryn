//! The project's local CA: create, regenerate, refresh, export and copy.

use std::path::{Path, PathBuf};

use gpui_kit::*;
use workbench_core::{ExportFormat, TrustStatus};

use super::{AppState, ToastLevel};

/// Mode of the M3.1 desktop trust smoke run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrustSmoke {
    #[default]
    Off,
    /// Create CA #1, export public PEM, regenerate to CA #2, optionally write
    /// CA #2 public PEM to `export_path`, verify persistence, and clean up.
    Full {
        export_path: Option<PathBuf>,
        cleanup: bool,
    },
    /// Verify a reopened project's CA is `Ready` with its persisted fingerprint.
    ReopenReady { cleanup: bool },
    /// Verify a reopened project whose credential is absent reports an
    /// actionable `MissingPrivateKey` state while preserving its fingerprint.
    ReopenMissing,
}

impl AppState {
    /// Shows the CA section of the Proxy page.
    pub(crate) fn open_trust_panel(&mut self, cx: &mut Context<Self>) {
        if self.project_open() {
            self.navigate(crate::pages::PageId::Proxy, cx);
        }
    }

    pub(crate) fn create_project_ca(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        self.trust_confirm_regen = false;
        let job = self.core.begin_create_ca();
        self.refresh(cx);
        let Ok(job) = job else {
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let _ = this.core.finish_trust_job(outcome);
                // CA creation can replace the engine. Re-register hooks with
                // the new engine while retaining the persisted rule set.
                this.match_replace.hook = None;
                this.match_replace.hook_id = None;
                let _ = this.ensure_match_replace();
                this.refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn request_regenerate_ca(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        if matches!(self.snapshot.trust, TrustStatus::Ready { .. }) && !self.trust_confirm_regen {
            self.trust_confirm_regen = true;
            cx.notify();
            return;
        }
        self.confirm_regenerate_ca(cx);
    }

    pub(crate) fn cancel_regenerate_ca(&mut self, cx: &mut Context<Self>) {
        self.trust_confirm_regen = false;
        cx.notify();
    }

    pub(crate) fn confirm_regenerate_ca(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        self.trust_confirm_regen = false;
        let job = self.core.begin_regenerate_ca();
        self.refresh(cx);
        let Ok(job) = job else {
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let _ = this.core.finish_trust_job(outcome);
                this.match_replace.hook = None;
                this.match_replace.hook_id = None;
                let _ = this.ensure_match_replace();
                this.refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn refresh_trust_status(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let job = match self.core.begin_refresh_trust() {
            Ok(job) => job,
            Err(err) => {
                self.core.record_trust_error(err.to_string());
                self.refresh(cx);
                return;
            }
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                this.finish_trust_refresh(outcome, cx);
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn finish_trust_refresh(
        &mut self,
        outcome: workbench_core::TrustRefreshOutcome,
        cx: &mut Context<Self>,
    ) {
        self.core.finish_trust_refresh(outcome);
        self.refresh(cx);
    }

    pub(crate) fn prompt_export_ca_cert(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let suggested = match self.snapshot.trust.identity() {
            Some(id) => format!(
                "workbench-local-ca-gen{}.{}",
                id.generation,
                ExportFormat::Pem.default_extension()
            ),
            None => {
                self.core.record_trust_error(
                    "Create a local project CA before exporting its public certificate.",
                );
                self.refresh(cx);
                return;
            }
        };
        let rx = cx.prompt_for_new_path(&self.dialog_directory(), Some(&suggested));
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| match choice {
                Ok(Ok(Some(path))) => this.export_ca_cert_to(&path, ExportFormat::Pem, cx),
                Ok(Ok(None)) | Err(_) => {}
                Ok(Err(err)) => {
                    this.core
                        .record_trust_error(format!("Could not show the export dialog: {err}"));
                    this.refresh(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn export_ca_cert_to(
        &mut self,
        path: &Path,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) {
        if self.quit_requested {
            return;
        }
        let identity = match self.core.project_ca_identity() {
            Ok(Some(id)) => id,
            Ok(None) => {
                self.core.record_trust_error(
                    "This project does not have a local CA yet. Create one first.",
                );
                self.refresh(cx);
                return;
            }
            Err(err) => {
                self.core
                    .record_trust_error(format!("Could not read project CA metadata: {err}"));
                self.refresh(cx);
                return;
            }
        };
        let target = path.to_path_buf();
        let work = cx.background_executor().spawn(async move {
            workbench_core::trust::write_public_certificate(&identity, &target, format)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| match result {
                Ok(receipt) => {
                    this.core.clear_trust_error();
                    let short = workbench_core::trust::format_fingerprint_colons(
                        &receipt.fingerprint_sha256[..16],
                    );
                    this.toast(
                        ToastLevel::Success,
                        format!(
                            "Exported public CA certificate ({} bytes, SHA-256 {short}) to {}",
                            receipt.byte_len,
                            receipt.path.display()
                        ),
                        cx,
                    );
                }
                Err(err) => {
                    this.core.record_trust_error(err.to_string());
                    this.refresh(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn copy_ca_fingerprint(&mut self, cx: &mut Context<Self>) {
        let Some(identity) = self.snapshot.trust.identity() else {
            return;
        };
        let fp = identity.formatted_fingerprint.clone();
        cx.write_to_clipboard(ClipboardItem::new_string(fp.clone()));
        self.toast(
            ToastLevel::Info,
            format!("Copied CA SHA-256 fingerprint: {fp}"),
            cx,
        );
    }
}

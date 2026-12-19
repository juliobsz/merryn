//! M3.1 project CA trust smoke.

use std::time::Duration;

use gpui_kit::{AsyncApp, WeakEntity};
use workbench_core::trust::{decode_public_certificate_pem, verify_public_export_bytes};
use workbench_core::{ExportFormat, TrustStatus};

use crate::state::AppState;
use crate::state::trust::TrustSmoke;

// --- M3.1 normal-window desktop trust smoke ---------------------------------

pub(crate) async fn smoke_trust(
    view: WeakEntity<AppState>,
    mode: TrustSmoke,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(20);
    let mut lines = Vec::new();
    match mode {
        TrustSmoke::Off => (lines, true),
        TrustSmoke::Full {
            export_path,
            cleanup,
        } => {
            let mut created_refs: Vec<String> = Vec::new();
            let _ = view.update(cx, |this, cx| {
                this.open_trust_panel(cx);
                this.create_project_ca(cx);
            });
            if !super::wait_until(&view, cx, limit, |this| !this.core.trust_busy()).await {
                lines.push("CHECK FAILED: create CA job timed out".into());
                return (lines, false);
            }
            let first = view
                .read_with(cx, |this, _| {
                    (
                        this.core.trust_status().clone(),
                        this.core.trust_error().map(str::to_string),
                    )
                })
                .ok();
            let (fp1, ref1) = match first {
                Some((TrustStatus::Ready { identity, backend }, _)) => {
                    lines.push(format!(
                        "trust: created gen={} backend={} ref={} sha256={}",
                        identity.generation,
                        backend,
                        identity.credential_ref,
                        identity.formatted_fingerprint
                    ));
                    created_refs.push(identity.credential_ref.clone());
                    (identity.fingerprint_sha256, identity.credential_ref)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: create CA did not become Ready: {other:?}"
                    ));
                    return (lines, false);
                }
            };

            // Export public cert for gen 1 into a temp file and verify contents.
            let gen1_path =
                std::env::temp_dir().join(format!("wb-smoke-ca-gen1-{}.crt", std::process::id()));
            let export1 = view
                .read_with(cx, |this, _| {
                    this.core
                        .export_project_ca_certificate(&gen1_path, ExportFormat::Pem)
                })
                .ok();
            match export1 {
                Some(Ok(receipt)) => {
                    let bytes = std::fs::read(&gen1_path).unwrap_or_default();
                    let _ = std::fs::remove_file(&gen1_path);
                    if let Err(err) = verify_public_export_bytes(&bytes, ExportFormat::Pem, &fp1) {
                        lines.push(format!(
                            "CHECK FAILED: gen1 export verification failed: {err}"
                        ));
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                    if decode_public_certificate_pem(&bytes).is_err() {
                        lines.push("CHECK FAILED: gen1 export PEM decode failed".into());
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                    lines.push(format!(
                        "trust: exported gen=1 public PEM ({} bytes, verified no private key)",
                        receipt.byte_len
                    ));
                }
                other => {
                    let _ = std::fs::remove_file(&gen1_path);
                    lines.push(format!("CHECK FAILED: gen1 export failed: {other:?}"));
                    cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                    return (lines, false);
                }
            }

            // Explicit two-step regeneration in the desktop view.
            let _ = view.update(cx, |this, cx| this.request_regenerate_ca(cx));
            let awaiting_confirm = view
                .read_with(cx, |this, _| this.trust_confirm_regen)
                .unwrap_or(false);
            if !awaiting_confirm {
                lines.push(
                    "CHECK FAILED: Regenerate CA did not require explicit confirmation".into(),
                );
                cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                return (lines, false);
            }
            let _ = view.update(cx, |this, cx| this.confirm_regenerate_ca(cx));
            if !super::wait_until(&view, cx, limit, |this| !this.core.trust_busy()).await {
                lines.push("CHECK FAILED: regenerate CA job timed out".into());
                cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                return (lines, false);
            }
            let second = view
                .read_with(cx, |this, _| {
                    (
                        this.core.trust_status().clone(),
                        this.core.trust_error().map(str::to_string),
                    )
                })
                .ok();
            let (fp2, ref2) = match second {
                Some((TrustStatus::Ready { identity, backend }, _)) => {
                    if identity.generation != 2
                        || identity.fingerprint_sha256 == fp1
                        || identity.credential_ref == ref1
                    {
                        lines.push(format!(
                            "CHECK FAILED: regenerate did not produce distinct gen=2 CA: {identity:?}"
                        ));
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                    lines.push(format!(
                        "trust: regenerated gen={} backend={} ref={} sha256={}",
                        identity.generation,
                        backend,
                        identity.credential_ref,
                        identity.formatted_fingerprint
                    ));
                    created_refs.push(identity.credential_ref.clone());
                    (identity.fingerprint_sha256, identity.credential_ref)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: regenerate CA did not become Ready: {other:?}"
                    ));
                    cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                    return (lines, false);
                }
            };

            // Verify prior ref1 is still present in the store (copy-safety invariant).
            let ref1_preserved = view
                .read_with(cx, |this, _| {
                    this.core.credential_store().get(&ref1).is_ok()
                })
                .unwrap_or(false);
            if !ref1_preserved {
                lines.push(
                    "CHECK FAILED: regenerating deleted previous credential reference".into(),
                );
                cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                return (lines, false);
            }
            lines.push(format!(
                "trust: check: previous credential ref {ref1} preserved alongside {ref2}"
            ));
            // `ref1` has already been verified preserved; always delete `ref1`
            // from the smoke namespace so a `--smoke-trust-keep-creds` run
            // leaves only the active `ref2` for `--smoke-trust-reopen` to verify
            // and clean up.
            cleanup_smoke_refs(&view, cx, std::slice::from_ref(&ref1), true);
            created_refs.retain(|r| r != &ref1);

            if let Some(out_path) = export_path {
                let res = view
                    .read_with(cx, |this, _| {
                        this.core
                            .export_project_ca_certificate(&out_path, ExportFormat::Pem)
                    })
                    .ok();
                match res {
                    Some(Ok(receipt)) => {
                        let bytes = std::fs::read(&out_path).unwrap_or_default();
                        if let Err(err) =
                            verify_public_export_bytes(&bytes, ExportFormat::Pem, &fp2)
                        {
                            lines.push(format!(
                                "CHECK FAILED: gen2 export verification failed: {err}"
                            ));
                            cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                            return (lines, false);
                        }
                        lines.push(format!(
                            "trust: exported gen=2 public PEM to {} ({} bytes)",
                            receipt.path.display(),
                            receipt.byte_len
                        ));
                    }
                    other => {
                        lines.push(format!("CHECK FAILED: gen2 export failed: {other:?}"));
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                }
            }

            cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
            (lines, true)
        }
        TrustSmoke::ReopenReady { cleanup } => {
            let status = view
                .read_with(cx, |this, _| this.core.trust_status().clone())
                .ok();
            match status {
                Some(TrustStatus::Ready { identity, backend }) => {
                    lines.push(format!(
                        "trust: reopen ready gen={} backend={} ref={} sha256={}",
                        identity.generation,
                        backend,
                        identity.credential_ref,
                        identity.formatted_fingerprint
                    ));
                    let refs = vec![identity.credential_ref];
                    cleanup_smoke_refs(&view, cx, &refs, cleanup);
                    (lines, true)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: reopened project CA was not Ready: {other:?}"
                    ));
                    (lines, false)
                }
            }
        }
        TrustSmoke::ReopenMissing => {
            let status = view
                .read_with(cx, |this, _| this.core.trust_status().clone())
                .ok();
            match status {
                Some(TrustStatus::MissingPrivateKey {
                    identity,
                    backend,
                    message,
                }) => {
                    lines.push(format!(
                        "trust: reopen missing-key actionable gen={} backend={} sha256={} msg={message}",
                        identity.generation, backend, identity.formatted_fingerprint
                    ));
                    (lines, true)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: expected MissingPrivateKey on empty store, got: {other:?}"
                    ));
                    (lines, false)
                }
            }
        }
    }
}

fn cleanup_smoke_refs(
    view: &WeakEntity<AppState>,
    cx: &mut AsyncApp,
    refs: &[String],
    cleanup: bool,
) {
    if !cleanup {
        return;
    }
    let _ = view.read_with(cx, |this, _| {
        for r in refs {
            let _ = this.core.credential_store().delete(r);
        }
    });
}

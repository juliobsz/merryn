# M4.3 selection identity fix

The Windows packaged interaction run on 2026-12-17 found that row-index click
handlers could select a different exchange after live rows prepended. The fix
captures the exchange ID in each row's click handler and resolves that ID back to
its current row before loading detail. This keeps selection identity stable while
history indices move.

The fix is covered by the desktop browse selection path and must be re-run on the
Windows packaged artifact before release approval. The prior Windows result is a
release-blocking defect report, not a pass for the pre-fix artifact.

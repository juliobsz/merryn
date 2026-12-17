# M4.3 check 4 — packaged export qualification

Run target: `4b5e5f1` shared worktree, Linux x86_64, debug qualification build.

Command used:

```sh
source ~/.cargo/env
CARGO_TARGET_DIR=/home/julio/.t3/projects/new-caido/target \
  cargo test --locked -p workbench-desktop --features qualification app::export
```

Result: **12 passed, 0 failed**. The focused source suite covers marked selection,
redaction of mixed-case `Authorization`/`Cookie`/`Set-Cookie`, binary body export,
truncated-body labels, exact output retry, stale plans, CSV opt-ins, backup/restore
guards, and keyboard Tab/Shift-Tab/Enter navigation.

The export UI now gives the exact output document an accessible value, exposes each
rendered output row as a labelled semantic node, and marks unavailable controls as
disabled for assistive technology. Escape restores focus to history.

`packaging/export_check.py` is present and validates a fresh output directory,
selection, SHA-256 preview evidence, redaction, binary base64 bytes, committed
ranges/completeness, partial-prefix labels, diagnostic secret/binary leakage, and
keyboard/accessibility smoke output.

## Limitation

The shared app wiring references `export::smoke_export`, but the requested scoped
files do not include the owner-side smoke fixture wiring. The scoped compatibility
entry point reports this as not wired and returns failure; therefore no packaged
binary qualification claim is made from `export_check.py` yet. The maintainer should
replace that entry point with the real fixture runner before release.

No platform screen-reader verdict was obtained in this run. GPUI semantic snapshots
and keyboard tests passed; Linux AT-SPI/VoiceOver/Narrator verification remains
unverified.

## Paths

- `crates/workbench-desktop/src/app/export.rs`
- `packaging/export_check.py`
- `packaging/export-results.md`

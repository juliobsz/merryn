# M4.3 check 3 — Linux recovery

Passed on 2026-12-17, Ubuntu 24.04.5 x86_64, Xvfb with llvmpipe.
Tested the extracted release binary (format 4) from CI run `50122344151`,
artifact `internal-test-package-ubuntu-24.04`, clean source
`4b5e5f1174a65f712349a6cebc00f277385e0936`. Archive SHA-256 verified:
`cfded1b4bbcd595eb8e9c98bbdee33f00c1fac91b817646140814705a3f2a878`.

## Reproduce

From the repository root with authenticated `gh`, the desktop runtime,
`xvfb-run`, `xauth`, `xdotool`, `dbus-run-session`, `python3-dbus` and
`python3-gi` available (the test host used locally extracted `xdotool` and
`libxdo3` on `PATH` and `LD_LIBRARY_PATH`):

```bash
set -e
package=$(mktemp -d)
gh run download 50122344151 -n internal-test-package-ubuntu-24.04 -D "$package"
(cd "$package" && sha256sum -c *.sha256 && tar xzf *.tar.gz)
/usr/bin/python3 packaging/recovery_check.py "$package"/*/bin/workbench-desktop
source ~/.cargo/env
CARGO_TARGET_DIR=$(mktemp -d) cargo test --locked -p workbench-core --test project_lifecycle
```

## Observations

- Sent SIGKILL to the packaged `--smoke-interrupt` writer after SQLite showed
  an active GET, response in progress, 4,096 of 1,048,576 bytes committed.
  Rechecked immediately after death, before reopening: still active, contiguous
  chunks exactly matching byte `index % 251`. A missed kill window fails the test.
- Packaged reopen reported one recovered exchange. Exchange and body were
  interrupted with the original exchange/revision/body IDs (1/2/1), unchanged
  lengths and bytes, and body reason `writer_interrupted_on_reopen`.
- `--smoke-capture` on that same project completed POST #2 (201, 34 request
  bytes, response bytes 0 through 255). The interrupted prefix remained intact.
- With the source open in the desktop, Ctrl+Shift+B made a backup and
  Ctrl+Shift+R restored it to a new path. A private D-Bus picker supplied paths
  only. After packaged reopen of the restore, SQLite integrity checks passed
  and all columns matched the pre-backup evidence in source, backup and restore:
  2 connections, 2 exchanges, 4 message revisions, 14 headers, 3 bodies,
  3 chunks and 0 annotations.
- Separate source-level lifecycle suite: 38 passed, 0 failed, including v1,
  v2 and v3 upgrade fixtures and failed-migration rollback snapshots.

This checks process death during a stalled partial response, not power loss.
The backup was live but quiescent, not concurrent with additional appends.
Native file dialogs, packaged migrations, Windows and macOS were not tested here.

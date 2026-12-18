# Agent guide

Read this before changing code. It replaces the builder/reviewer/fixer automation in `pr-automation.md`.

## Setup

```sh
source ~/.cargo/env          # Rust 1.100.1 (pinned); sccache is configured globally
export CARGO_BUILD_JOBS=4    # several agents build at once on a 16 GB machine
```

- `cargo test -p workbench-core --lib tools::<module>` runs one module's unit tests quickly; the core crate doesn't link GPUI.
- `cargo test -p workbench-desktop` builds the GUI crate (slow the first time).
- Before opening a PR, run `cargo fmt --all`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and the tests for the crates you touched. Fix every warning you introduced.
- New crates: add them with `cargo add -p <crate> <dep>` and commit `Cargo.lock`. Prefer crates already in `Cargo.lock` (`grep '^name = "<crate>"' Cargo.lock`). Common ones are already dependencies of `workbench-core`: `serde`, `serde_json`, `regex`, `rand`, `sha1`, `sha2`, `md-5`, `flate2`, `url`, `base64`, `tokio`, `hyper`, `rustls`, `rcgen`.

## Ownership and conflicts

Several agents work in parallel, each in its own git worktree and branch. Stay inside the files your workstream owns (`docs/roadmap.md` lists them). Module declarations for every workstream already exist (`tools/mod.rs`, `automation/mod.rs`, `oast.rs`), so you fill in your file and may add a sibling directory for submodules (`tools/fuzz.rs` + `tools/fuzz/*.rs`). If you must touch a shared file (`lib.rs`, `Cargo.toml`, `project/mod.rs`, the desktop page registry), keep the change to the smallest number of added lines and say so in the PR.

## Shared contracts

- `workbench_core::net` holds `ParsedRequest`/`ParsedResponse`/`HeaderList` (lenient HTTP/1.x parse and serialize) and the `RequestSender` trait. Any tool that sends traffic takes `Arc<dyn RequestSender>`, so it can be tested with a fake sender before the engine exists. Don't invent another HTTP message model; extend `net::message` if something is missing (small, additive changes only).
- Tool state that must persist (rules, findings, sessions…) gets serde `Serialize`/`Deserialize` types. Storage tables are added by the engine workstream; until then, keep tools storage-agnostic.
- Keep core code UI-free. Long-running tools (attacks, scans, crawls) expose a handle with progress, pause/resume where it makes sense, and cancellation, so the desktop task panel can drive them.

## UI rules (desktop pages)

- Build every widget with `gpui_kit::component` (gpui-component 0.12): `Table`, `Input` (with `code_editor` mode for messages), `Tabs`, `Sidebar`, `Resizable`, `Dialog`, `Notification`, `Popover`/`Menu`, `Select`, `Switch`, `Checkbox`, `Tree`, `Tag`, `Badge`. Never hand-roll a text field or a table. Read the component's source in `~/.cargo/registry/src/*/gpui-component-0.12.0/src/` to learn its API.
- Use theme colors (`cx.theme()`), never hard-coded RGB. Both light and dark themes must look right.
- A page owns its state. It talks to the core through the shared app state, not through other pages.
- Empty, loading and error states are part of every page.

## Screenshots

Every page is rendered headlessly with real Metal rendering and text, which needs no screen-recording permission. Before opening a PR that changes UI, render your page, open the PNG with your image-reading tool, and fix anything that looks broken, misaligned, clipped or ugly. Attach your judgment of the screenshot in the PR description. The shell workstream provides the harness; until it lands, the recipe is:

```rust
let text_system: Arc<dyn gpui_kit::PlatformTextSystem> = Arc::new(gpui_apple::AppleTextSystem::new());
let mut cx = gpui_kit::HeadlessAppContext::with_platform(text_system, Arc::new(()), || {
    gpui_kit::platform::current_headless_renderer()
});
// open a window with your view via cx.update(|cx| cx.open_window(..)), then:
cx.run_until_parked();
cx.capture_screenshot(window.into())?.save("target/shots/name.png")?;
```

(`gpui-pre-apple` is a macOS dev-dependency of `workbench-desktop` with `test-support`. Don't use `use gpui_kit::*` in a test module: its `test` macro shadows `#[test]`.)

## Pull requests

- Branch from the commit you were given and open one PR to `main` when your scope is done. Title: `<workstream>: <summary>`. The body lists what works, how you tested it, screenshots reviewed (for UI) and known gaps.
- Don't merge. The orchestrator reviews and merges, and may ask you to rebase.
- Don't write evidence logs, trial reports or multi-OS qualification artifacts.

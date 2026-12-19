# Project identity

**Product name:** Merryn. **Repository:** `juliobsz/merryn`. Merryn is a desktop-first HTTP inspection workbench. Julio chose the name on 2026-12-19, replacing the placeholder `new-caido`.

Use "Merryn" (from `workbench_core::APP_TITLE`) wherever the product is named to users: window title, app menu, sidebar, CA certificate subjects and packages. The executables are `merryn` and `merryn-server`.

Crate and module names stay descriptive (`workbench-core`, `workbench-desktop`, `workbench-server`). Stable data identifiers are independent of branding, so the settings directory (`workbench-desktop`), keychain namespaces, the macOS bundle identifier and the project file format are unchanged and saved projects need no migration. Automation should identify the GitHub repository and T3 project by their IDs and read the current remote URL from Git.

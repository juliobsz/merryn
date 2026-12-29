# Full-product roadmap

This roadmap supersedes the narrow M0–M4 [implementation plan](implementation-plan.md) and the [MVP PR automation](pr-automation.md). The goal is the whole [feature inventory](features.md), delivered as a native GPUI desktop app with a polished UI. The ADRs still hold where they don't conflict with this document.

## Principles

- **Working features over proofs.** Every feature ships with core unit tests, a headless GPUI view test that drives it through the real UI, and a screenshot reviewed for visual quality. Don't produce evidence logs, multi-OS screen-reader evidence or byte-identity WAL proofs unless a feature truly needs them.
- **gpui-component for every widget.** Use its Table, Input (code editor mode with syntax highlighting), Tabs, Sidebar, Dock/Resizable, Dialog, Notification, Popover/Menu, Select, Switch, Checkbox, Tree, Badge/Tag and Theme. Never hand-roll a text input or a table.
- **One page per tool.** Each tool is a page module under `crates/workbench-desktop/src/pages/`. Each core capability is a module under `crates/workbench-core/src/`. Pages talk to the core only through the shared `AppState` entity, never by reaching into each other.
- **Screens are reviewed as screenshots.** `cargo test -p workbench-desktop --features screenshots shots -- --ignored` renders every page to `target/shots/<page>.png` with real Metal rendering on macOS, so anyone can review the UI without screen-recording permission.

## Waves

- **Wave 0 — foundation:** a new shell, shared widgets and the proxy engine. Two parallel workstreams.
- **Wave 1 — feature workstreams:** run in parallel. Each workstream owns one core module and one or more pages, and opens its own PR.
- **Wave 2 — integration QA:** end-to-end flows across tools, visual polish and packaging.

See the workstream table at the end of this file for owners and status.

## Workstreams

Paths are relative to `crates/workbench-core/src` (core) and `crates/workbench-desktop/src` (desktop).

### Wave 0 — foundation

| ID | Scope | Owns |
| --- | --- | --- |
| F-shell | New desktop shell on gpui-component: app state, page registry, sidebar navigation, theme (dark/light), command palette, status bar, notifications, shared HTTP message editor (raw/pretty/hex, headers), exchange table, screenshot harness. Ports projects (new/open/close/backup/restore), HTTP history with detail, capture start/stop, CA trust, scope, notes/colors, saved filters and export into pages. Retires the monolithic `WorkbenchView`. | desktop crate |
| F-engine | Shared engine (one runtime, one writer, event bus) replacing per-session ownership; v5 migration (exchange source, scheme, derived revisions); inspect every CONNECT host with a pass-through list; system roots and ignore-errors; multiple listeners and non-loopback binds; dialer with DNS overrides and HTTP/SOCKS5 upstream proxy; invisible mode; client certificates; outbound sender implementing `net::RequestSender` with single-transaction recording; intercept and match & replace hook points; generic tool storage tables. See [engine design](engine-design.md). | `engine/`, `capture/`, `project/`, `outbound/`, `lib.rs` |

### Wave 1a — core tools (parallel with wave 0)

| ID | Features | Owns |
| --- | --- | --- |
| W-codec | Decoder, JWT editor, Comparer, Content-Type converter, Sequencer | `tools/{codec,jwt,diff,convert,sequencer}` |
| W-fuzz | Fuzzer, attack modes, payload generators and processors, result extractors, rate control, file manager | `tools/{fuzz,files}` |
| W-query | Query language, global search, saved-filter expressions, custom columns | `tools/query` |
| W-passive | Passive scanner, JavaScript analyzer, vulnerable library detector, custom checks, findings and reports | `tools/{passive,findings}` |
| W-active | Active scanner, crawler, content discovery, parameter discovery, target analyzer | `tools/{active,discovery}` |
| W-http | cURL import/copy, environment variables, cookie jar, inspector model, request minimizer | `tools/{curl,env,cookies,inspector,minimizer}` |
| W-api | API scanner imports (OpenAPI, Postman, WSDL), GraphQL analyzer, CSRF and clickjacking PoC generators | `tools/{apidoc,graphql,poc}` |
| W-oast | Callback server: DNS, HTTP and SMTP interactions with unique payload domains | `oast.rs`, `oast/` |
| W-script | Scripts, workflows, plugins and the local plugin catalog | `automation/` |

### Wave 1b — after the engine lands

| ID | Features |
| --- | --- |
| W-intercept | Intercept (requests and responses), match & replace, original vs modified |
| W-protocols | HTTP/2, WebSocket history, WebSocket intercept and replay |
| W-auth | Authorization testing and matrix, session switcher, session rules, macros |
| W-ai | Local API, MCP server, AI assistant and permissions |
| W-app | Configuration profiles, server mode, collaboration, custom shortcuts, layouts |

### Wave 2 — pages and integration

Each workstream builds its pages on the shell, then end-to-end QA covers the cross-tool flows: proxy → history → replay/fuzzer/scanner → findings → report.

### Wave 3 — the rest of the inventory

Each row is one branch and one PR. Core paths are relative to `crates/workbench-core/src`, desktop paths to `crates/workbench-desktop/src`. A tool's `state/<tool>.rs`, `pages/<tool>.rs` and registry entry already exist as stubs.

| ID | Features | Owns |
| --- | --- | --- |
| X-automate | Fuzzer attack runner, the four attack modes, payload generators and processors, extractors, rate control | `tools/fuzz/`, `pages/automate.rs`, `state/automate.rs` |
| X-active | Active scanner with insertion points, checks, custom active checks, scope limits | `tools/active/`, `state/active_scan.rs`, the active tab of `pages/scanner.rs` |
| X-discovery | Crawler, content discovery, parameter discovery, target analyzer | `tools/discovery/`, `pages/discovery.rs`, `state/discovery.rs` |
| X-auth | Authorization testing and matrix, session switcher, session rules, macros, recorded login, sitemap comparison | `tools/authz/`, `pages/authorization.rs`, `state/authorization.rs`, `tool_sender` in `state/tasks.rs`, the comparison view of `pages/sitemap.rs` |
| X-api | OpenAPI, Postman and WSDL import, endpoint tests, GraphQL analyzer, CSRF and clickjacking PoCs | `tools/{apidoc,graphql,poc}/`, `pages/{api_testing,poc}.rs`, `state/{api_testing,poc}.rs` |
| X-oast | Callback server for DNS, HTTP and SMTP, unique payload domains, interaction log | `oast/`, `pages/oast.rs`, `state/oast.rs`, an `oast` subcommand of `workbench-server` |
| X-utilities | Sequencer page and live capture, JWT editing and signing, content-type converter, request minimizer UI | `pages/{sequencer,jwt,converter}.rs`, `state/{sequencer,jwt,converter}.rs`, `tools/{sequencer,minimizer}/` |
| X-replay | Replay groups, race conditions (last-byte sync, single-packet), WebSocket replay, HTTP/2 editing | `outbound/`, `websocket/replay.rs`, `pages/replay/`, `state/replay.rs` |
| X-network | Basic and NTLM platform authentication, CA import, WebSocket match & replace | `engine/`, `trust/`, `rules.rs`, `pages/proxy/`, `pages/match_replace.rs` and their state |
| X-passive | JavaScript endpoints, URLs and secrets; vulnerable library detection in captured traffic | `tools/passive/`, the passive tab of `pages/scanner.rs` |
| X-dom | DOM XSS, prototype pollution, DOM clobbering and web-message tests in a real browser; rendered response view | `tools/dom/`, `pages/dom_testing.rs`, `state/dom_testing.rs`, the Rendered tab of `widgets/message_editor.rs` |
| X-server | Browser UI for server mode, sign-in, Docker image | `crates/workbench-server/`, `packaging/docker/` |
| X-collab | Shared requests and findings between team members in real time | `collab/`, `crates/workbench-server/src/collab.rs`, `pages/collaboration.rs`, `state/collaboration.rs` |
| X-plugins | Plugin store with a remote catalog and updates, plugin panels | `automation/plugin/`, `pages/plugins.rs`, `state/automation/plugins.rs` |
| X-layout | Column order, widths and sorting, sidebar arrangement, resizable panels, custom theme files | `shell/`, `widgets/exchange_table.rs`, `pages/settings.rs`, `settings.rs` |

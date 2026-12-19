//! Native GPUI desktop executable for the HTTP inspection workbench.
//!
//! Launches the workbench shell. Pass `--smoke-launch` to open the real
//! window, wait for the first painted frame, print runtime diagnostics to
//! stderr and exit cleanly. `--create <path>` and `--open <path>` run the
//! same project actions as the Projects page at startup.

mod assets;
mod pages;
mod settings;
mod shell;
#[cfg(all(test, target_os = "macos"))]
mod shots;
mod smoke;
mod state;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod widgets;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::*;
use workbench_core::{CredentialStore, MemoryCredentialStore, PlatformCredentialStore};

use crate::settings::Settings;
use crate::shell::Shell;
use crate::smoke::SmokePlan;
pub use crate::state::StartupProject;

/// Credential store selection for smoke runs (normal launches always use the
/// native OS credential store with its default namespace).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum SmokeTrustStore {
    #[default]
    PlatformDefault,
    PlatformNamespace(String),
    Memory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchAction {
    Run {
        smoke_launch: bool,
        smoke_capture: crate::smoke::CaptureSmoke,
        smoke_trust: crate::state::trust::TrustSmoke,
        smoke_trust_store: SmokeTrustStore,
        smoke_row: usize,
        project: Option<StartupProject>,
    },
    Help,
}

fn parse_args<I, S>(args: I) -> Result<LaunchAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut smoke_launch = false;
    let mut smoke_capture = crate::smoke::CaptureSmoke::Off;
    let mut smoke_trust_mode: Option<&'static str> = None;
    let mut smoke_export: Option<PathBuf> = None;
    let mut smoke_trust_keep_creds = false;
    let mut smoke_trust_store = SmokeTrustStore::PlatformDefault;
    let mut smoke_row = 0;
    let mut browser_dir = None;
    let mut browser_conflict = false;
    let mut project = None;
    let mut args = args.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        let flag = arg.to_string_lossy().into_owned();
        if !matches!(
            flag.as_str(),
            "--create" | "--smoke-launch" | "--smoke-external-browser" | "--smoke-trust-memory"
        ) {
            browser_conflict = true;
        }
        match flag.as_str() {
            "--smoke-launch" => smoke_launch = true,
            "--smoke-browser-reopen" => {
                smoke_launch = true;
                smoke_capture = crate::smoke::CaptureSmoke::BrowserReopen;
            }
            "--smoke-capture" => {
                smoke_launch = true;
                smoke_capture = crate::smoke::CaptureSmoke::Exchange;
            }
            "--smoke-interrupt" => {
                smoke_launch = true;
                smoke_capture = crate::smoke::CaptureSmoke::Interrupt;
            }
            "--smoke-inspect" => {
                smoke_launch = true;
                smoke_capture = crate::smoke::CaptureSmoke::Inspect;
            }
            "--smoke-external-browser" => {
                smoke_launch = true;
                let dir = args
                    .next()
                    .filter(|value| !value.is_empty() && !value.to_string_lossy().starts_with("--"))
                    .ok_or("--smoke-external-browser requires a new directory")?;
                if browser_dir.replace(PathBuf::from(dir)).is_some() {
                    return Err("duplicate browser smoke".into());
                }
            }
            "--smoke-trust" => {
                smoke_launch = true;
                smoke_trust_mode = Some("full");
            }
            "--smoke-trust-reopen" => {
                smoke_launch = true;
                smoke_trust_mode = Some("reopen");
            }
            "--smoke-trust-missing" => {
                smoke_launch = true;
                smoke_trust_mode = Some("missing");
            }
            "--smoke-export" => {
                let path = PathBuf::from(args.next().ok_or_else(|| {
                    "--smoke-export requires a certificate output path".to_string()
                })?);
                smoke_export = Some(path);
            }
            "--smoke-trust-namespace" => {
                let ns = args
                    .next()
                    .map(|v| v.to_string_lossy().into_owned())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        "--smoke-trust-namespace requires a non-empty namespace".to_string()
                    })?;
                smoke_trust_store = SmokeTrustStore::PlatformNamespace(ns);
            }
            "--smoke-trust-memory" => {
                smoke_trust_store = SmokeTrustStore::Memory;
            }
            "--smoke-trust-keep-creds" => {
                smoke_trust_keep_creds = true;
            }
            "--help" | "-h" => return Ok(LaunchAction::Help),
            "--smoke-row" => {
                smoke_row = args
                    .next()
                    .and_then(|v| v.to_string_lossy().parse().ok())
                    .ok_or_else(|| "--smoke-row requires a row number".to_string())?;
            }
            "--create" | "--open" => {
                if project.is_some() {
                    return Err("pass at most one of --create or --open".to_string());
                }
                let path = PathBuf::from(
                    args.next()
                        .ok_or_else(|| format!("{flag} requires a project path"))?,
                );
                project = Some(if flag == "--create" {
                    StartupProject::Create(path)
                } else {
                    StartupProject::Open(path)
                });
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if let Some(dir) = browser_dir {
        if browser_conflict || !matches!(project, Some(StartupProject::Create(_))) {
            return Err("browser smoke requires --create and no other smoke mode".into());
        }
        smoke_capture = crate::smoke::CaptureSmoke::ExternalBrowser(dir);
        smoke_trust_store = SmokeTrustStore::Memory;
    }
    if smoke_capture == crate::smoke::CaptureSmoke::BrowserReopen {
        if !matches!(project, Some(StartupProject::Open(_))) || smoke_trust_mode.is_some() {
            return Err("browser reopen requires --open without trust operations".into());
        }
        smoke_trust_store = SmokeTrustStore::Memory;
    }
    let smoke_trust = match smoke_trust_mode {
        None => crate::state::trust::TrustSmoke::Off,
        Some("full") => crate::state::trust::TrustSmoke::Full {
            export_path: smoke_export,
            cleanup: !smoke_trust_keep_creds,
        },
        Some("reopen") => crate::state::trust::TrustSmoke::ReopenReady {
            cleanup: !smoke_trust_keep_creds,
        },
        Some("missing") => crate::state::trust::TrustSmoke::ReopenMissing,
        Some(_) => unreachable!(),
    };
    Ok(LaunchAction::Run {
        smoke_launch,
        smoke_capture,
        smoke_trust,
        smoke_trust_store,
        smoke_row,
        project,
    })
}

fn usage() -> &'static str {
    "Usage: merryn [--create <path> | --open <path>] [--smoke-launch [--smoke-row <n>] [--smoke-capture | --smoke-interrupt | --smoke-inspect | --smoke-trust | --smoke-trust-reopen | --smoke-trust-missing]] [--help]\n\n\
     Options:\n  \
     --create <path>           Create a new project at <path> and open it.\n  \
     --open <path>             Open the existing project at <path>.\n  \
     --smoke-launch            Open the real window, render the first frame, log window info and quit.\n                            \
     Exits 1 if a requested --create or --open failed. With a project, pages\n                            \
     the whole history, selects a row, reads its detail and logs read counts.\n  \
     --smoke-capture           With --create or --open, start an explicit loopback HTTP/1.1 listener,\n                            \
     capture one local origin/client exchange live, verify Stop releases the port, and quit.\n  \
     --smoke-interrupt         With --create or --open, Stop the listener while a local exchange is\n                            \
     streaming; verify the row turns interrupted, the unclean drain is shown and the port\n                            \
     is released, and quit.\n  \
     --smoke-inspect           With --create and --smoke-trust-memory, create the project CA, select\n                            \
     one owned local HTTPS host in the inspection form, capture it through an explicitly\n                            \
     proxied client, pass another origin through opaquely, show an unknown_issuer\n                            \
     upstream rejection, and quit. Uses only loopback origins.\n  \
     --smoke-trust             With --create or --open, create a local project CA, export and verify\n                            \
     its public PEM, regenerate explicitly, and quit.\n  \
     --smoke-trust-reopen      With --open, verify the reopened project CA loads Ready.\n  \
     --smoke-trust-missing     With --open, verify missing OS credential reports actionable rebind.\n  \
     --smoke-export <path>     With --smoke-trust, write the regenerated public CA PEM to <path>.\n  \
     --smoke-trust-namespace <ns>  Scope smoke OS credential entries to test namespace <ns>.\n  \
     --smoke-trust-memory      Use an in-memory credential store for smoke testing.\n  \
     --smoke-trust-keep-creds  Keep the active smoke credential entry for a follow-up reopen check.\n  \
     --smoke-row <n>           History row (0 = newest) the smoke launch selects.\n  \
     --smoke-external-browser <new-dir>  With --create, publish ready and ca.der in a new directory,\n                            \
     wait up to 180 seconds for done, then check fixture requests. Uses memory-only credentials.\n  \
     --smoke-browser-reopen    With --open and --smoke-row, check a browser fixture body and note.\n  \
     -h, --help                Print this help message."
}

/// Initializes components, theme and key bindings for a window of the shell.
pub(crate) fn init_app(settings: &Settings, cx: &mut App) {
    gpui_kit::init(cx);
    shell::theme::apply_settings(&settings.data, None, cx);
    shell::bind_keys(&settings.data.shortcuts, cx);
}

fn main() {
    let (smoke_launch, smoke_capture, smoke_trust, smoke_trust_store, smoke_row, project) =
        match parse_args(std::env::args_os().skip(1)) {
            Ok(LaunchAction::Run {
                smoke_launch,
                smoke_capture,
                smoke_trust,
                smoke_trust_store,
                smoke_row,
                project,
            }) => (
                smoke_launch,
                smoke_capture,
                smoke_trust,
                smoke_trust_store,
                smoke_row,
                project,
            ),
            Ok(LaunchAction::Help) => {
                println!("{}", usage());
                return;
            }
            Err(err) => {
                eprintln!("{err}\n{}", usage());
                std::process::exit(2);
            }
        };

    // Smoke launches never read or write the user's preferences.
    let settings = if smoke_launch {
        Settings::ephemeral()
    } else {
        Settings::load(Settings::default_path())
    };
    let store: Option<Arc<dyn CredentialStore>> = match smoke_trust_store {
        SmokeTrustStore::PlatformDefault => None,
        SmokeTrustStore::PlatformNamespace(ns) => {
            Some(Arc::new(PlatformCredentialStore::with_namespace(ns)))
        }
        SmokeTrustStore::Memory => Some(Arc::new(MemoryCredentialStore::new())),
    };
    let smoke = smoke_launch.then_some(SmokePlan {
        capture: smoke_capture,
        trust: smoke_trust,
        row: smoke_row,
    });

    application()
        .with_assets(assets::AppAssets)
        .run(move |cx: &mut App| {
            init_app(&settings, cx);
            shell::install_app_menu(cx);
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            state::AppState::install(store, settings, project, cx);

            let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(960.), px(600.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some(workbench_core::APP_TITLE.into()),
                        ..Default::default()
                    }),
                    focus: true,
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| Shell::new(window, cx).with_smoke(smoke)),
            )
            .expect("failed to open the workbench window");
            cx.activate(true);
        });
}

#[cfg(test)]
mod args_tests {
    use super::{LaunchAction, SmokeTrustStore, StartupProject, parse_args};
    use crate::state::trust::TrustSmoke;
    use std::path::PathBuf;

    #[test]
    fn browser_smoke_requires_an_isolated_new_project() {
        let flag = "--smoke-external-browser";
        assert!(parse_args(["--smoke-browser-reopen", "--create", "new"]).is_err());
        assert!(matches!(
            parse_args([flag, "control", "--create", "test.wbproj"]),
            Ok(LaunchAction::Run {
                smoke_capture: crate::smoke::CaptureSmoke::ExternalBrowser(dir),
                smoke_trust_store: SmokeTrustStore::Memory,
                smoke_launch: true,
                ..
            }) if dir == std::path::Path::new("control")
        ));
        assert!(parse_args([flag]).is_err());
        assert!(parse_args([flag, "dir"]).is_err());
        assert!(parse_args([flag, "dir", "--open", "existing"]).is_err());
        for conflict in ["--smoke-inspect", "--smoke-trust", "--smoke-capture"] {
            assert!(parse_args([flag, "dir", "--create", "new", conflict]).is_err());
            assert!(parse_args([conflict, flag, "dir", "--create", "new"]).is_err());
        }
    }

    #[test]
    fn parse_args_defaults_to_interactive_run() {
        assert_eq!(
            parse_args(Vec::<&str>::new()),
            Ok(LaunchAction::Run {
                smoke_launch: false,
                smoke_capture: crate::smoke::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: None,
            })
        );
    }

    #[test]
    fn parse_args_accepts_smoke_launch_and_help() {
        assert_eq!(
            parse_args(["--smoke-launch"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::smoke::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: None,
            })
        );
        assert_eq!(
            parse_args(["--smoke-capture"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::smoke::CaptureSmoke::Exchange,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: None,
            })
        );
        assert_eq!(
            parse_args([
                "--smoke-trust",
                "--smoke-export",
                "ca.crt",
                "--smoke-trust-namespace",
                "workbench.test",
                "--smoke-trust-keep-creds",
            ]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::smoke::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Full {
                    export_path: Some(PathBuf::from("ca.crt")),
                    cleanup: false,
                },
                smoke_trust_store: SmokeTrustStore::PlatformNamespace("workbench.test".into()),
                smoke_row: 0,
                project: None,
            })
        );
        assert_eq!(parse_args(["--help"]), Ok(LaunchAction::Help));
        assert_eq!(parse_args(["-h"]), Ok(LaunchAction::Help));
    }

    #[test]
    fn parse_args_accepts_one_project_action() {
        assert_eq!(
            parse_args(["--create", "a.wbproj", "--smoke-launch"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::smoke::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: Some(StartupProject::Create(PathBuf::from("a.wbproj"))),
            })
        );
        assert_eq!(
            parse_args(["--open", "b.wbproj"]),
            Ok(LaunchAction::Run {
                smoke_launch: false,
                smoke_capture: crate::smoke::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: Some(StartupProject::Open(PathBuf::from("b.wbproj"))),
            })
        );
        assert_eq!(
            parse_args(["--open", "c.wbproj", "--smoke-launch", "--smoke-row", "7"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::smoke::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 7,
                project: Some(StartupProject::Open(PathBuf::from("c.wbproj"))),
            })
        );
        assert!(parse_args(["--smoke-row", "x"]).is_err());
        assert!(parse_args(["--open"]).is_err());
        assert!(parse_args(["--open", "a", "--create", "b"]).is_err());
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        let err = parse_args(["--unknown"]).unwrap_err();
        assert!(err.contains("--unknown"));
    }
}

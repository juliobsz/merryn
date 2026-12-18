//! Embedded SVG icons: the component defaults plus the Lucide icons the
//! shell uses. Only the icons named here are embedded.

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    pub(crate) ShellIcons,
    [
        Activity,
        Archive,
        ArchiveRestore,
        ArrowRightLeft,
        Binary,
        Braces,
        Bug,
        Cable,
        CircleCheck,
        CircleDot,
        CircleStop,
        Clock,
        Command,
        Copy,
        Crosshair,
        Dices,
        FileCode,
        FileDown,
        FileText,
        FingerprintPattern,
        FolderKanban,
        FolderOpen,
        Gauge,
        GitCompare,
        Globe,
        Hand,
        Inbox,
        KeyRound,
        Keyboard,
        Layers,
        LayoutDashboard,
        ListFilter,
        Lock,
        LockOpen,
        Logs,
        NotebookPen,
        Palette,
        PanelLeft,
        Play,
        Plus,
        Puzzle,
        Radar,
        Radio,
        RefreshCw,
        Repeat,
        Replace,
        Rows3,
        Satellite,
        Save,
        ScanSearch,
        ScrollText,
        Search,
        Send,
        Server,
        Settings,
        ShieldAlert,
        ShieldCheck,
        Sparkles,
        SquareTerminal,
        Table,
        Trash,
        TriangleAlert,
        Variable,
        Waypoints,
        Workflow,
        X,
        Zap,
    ]
);

/// The app's asset source: shell icons first, then the component defaults.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ShellIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ShellIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

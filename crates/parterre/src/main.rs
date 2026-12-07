#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod about;
mod app;
mod automation;
mod browser;
mod console;
mod context_key;
mod dialogs;
mod export;
mod file_dialog;
mod file_manager;
mod focus;
mod frame_pacing;
mod icon;
mod keys;
#[cfg(target_os = "macos")]
mod macos;
mod menu;
mod merged_branches;
mod notice;
mod raster;
mod record;
mod render;
mod restart;
mod reveal;
mod scene;
mod script;
mod self_update;
mod settings;
mod settings_file;
#[cfg_attr(not(test), allow(dead_code))]
mod slot;
mod startup;
mod system_theme;
mod text_size;
mod theme;
mod upstreams;
mod usage;
mod view;
mod widgets;
mod worker;

// Run in build.rs; compiled here only for their tests.
#[cfg(test)]
mod version;
#[cfg(test)]
mod win_resource;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context as _;
use clap::{Parser, ValueEnum};
use eframe::egui;
use parterre_core::file_diff::{Whitespace, WordMode};
use parterre_core::layout::{Direction, Trunk};
use parterre_core::log_layout::LogLayout;
use parterre_core::physics::DragModel;
use parterre_core::revgraph::Simplification;

use crate::automation::Automation;
use crate::settings::{DiffForm, Look, Settings};
use crate::theme::ThemeChoice;

/// The version `build.rs` computed, until the pipeline writes the one it publishes this build
/// under (`slot.rs`). Read only through [`this_build`].
#[used]
static VERSION_SLOT: [u8; slot::LEN] = slot::new(env!("PARTERRE_VERSION"));

/// This build's version, `1.2.3-nightly.20261016+a1b2c3d`, and whether the pipeline wrote it
/// (that is, it was published).
fn this_build() -> &'static (String, bool) {
    static THIS: std::sync::LazyLock<(String, bool)> = std::sync::LazyLock::new(|| {
        // Volatile, so that the compiler can't fold the read into the slot as built (#400).
        #[allow(unsafe_code)]
        // SAFETY: a valid, aligned static of plain bytes.
        let slot = unsafe { std::ptr::read_volatile(&raw const VERSION_SLOT) };
        slot::read(&slot)
    });
    &THIS
}

/// As `--version` prints it after `parterre `.
fn version() -> &'static str {
    &this_build().0
}

/// Show the revision graph of a git repository: how its branches and tags relate.
#[derive(Debug, Parser)]
#[command(version = version())]
struct Cli {
    /// Repository to show (any directory inside it). Without one, the repository of the current
    /// directory, or none: the window then asks for one.
    path: Option<PathBuf>,

    /// Which commits to show.
    #[arg(long, value_enum)]
    mode: Option<ModeArg>,

    /// Where the newest commits go.
    #[arg(long, value_enum)]
    direction: Option<DirectionArg>,

    /// Overall look: "modern" (curved, bundled edges) or "classic" (straight, separate edges).
    #[arg(long, value_enum)]
    look: Option<LookArg>,

    /// Maximum row width before siblings stack up (0 = unlimited).
    #[arg(long)]
    max_row_width: Option<f32>,

    /// Where the default branch's first-parent line goes: straight down the middle with the
    /// branches on the side that stays narrowest ("centred"), the same with branches taking
    /// turns ("alternating"), or leftmost, bending towards its branches ("leftmost").
    #[arg(long, value_enum)]
    trunk: Option<TrunkArg>,

    /// Show only the history of HEAD.
    #[arg(long)]
    current_branch: bool,

    /// Only branches and tags whose names contain one of these comma-separated words.
    #[arg(long, value_name = "WORDS")]
    filter: Option<String>,

    /// Hide branches matching these comma-separated wildcards, e.g. 'pipeline/*,release/*',
    /// unless a shown branch's history contains them.
    #[arg(long, value_name = "PATTERNS")]
    hide: Option<String>,

    /// Colour branches matching PATTERNS, e.g. 'feature/*=#9b59b6'. Repeat for more rules;
    /// the first match wins. Replaces the saved colour rules.
    #[arg(long, value_name = "PATTERNS=COLOR", value_parser = theme::BranchColor::parse)]
    branch_color: Vec<theme::BranchColor>,

    /// Hide remote-tracking branches.
    #[arg(long)]
    no_remotes: bool,

    /// Hide tags.
    #[arg(long)]
    no_tags: bool,

    /// Show open pull requests from GitHub or Azure DevOps on the commits they propose, even if
    /// turned off in the settings (needs a signed-in gh for GitHub, a sign-in git has for Azure
    /// DevOps; not with --export).
    #[arg(long)]
    pull_requests: bool,

    /// Show the pull requests in FILE instead of asking the forge, for screenshots and demos:
    /// a JSON array of {"number", "title", "author", "draft", "head", "base"}, head and base
    /// being branches of origin (see docs/automation.md). Implies --pull-requests.
    #[arg(long, value_name = "FILE", hide = true)]
    pull_requests_from: Option<PathBuf>,

    /// List the GitHub repositories in FILE to clone from instead of asking GitHub (or Azure
    /// DevOps), for screenshots and demos: a JSON array of {"name", "description", "private",
    /// "fork", "archived"}, name being owner/name (see docs/automation.md).
    #[arg(long, value_name = "FILE", hide = true)]
    github_repositories_from: Option<PathBuf>,

    /// Offer VERSION as a newer release instead of asking GitHub: the menu's update marker and
    /// its Download or Update to entry, for screenshots and tests (see docs/automation.md).
    #[arg(long, value_name = "VERSION", hide = true)]
    newer_release: Option<String>,

    /// Show the other worktrees, even if turned off in the settings.
    #[arg(long)]
    worktrees: bool,

    /// Colour theme.
    #[arg(long, value_enum)]
    theme: Option<ThemeArg>,

    /// Text size of every window (1 = 100%, 0.5 to 3); the graph keeps its own zoom.
    #[arg(long, value_name = "SIZE")]
    text_size: Option<f32>,

    /// Initial window size, e.g. 1600x1000.
    #[arg(long, value_parser = parse_size)]
    window_size: Option<(f32, f32)>,

    /// Write the graph to FILE and exit, without opening a window: SVG, or PNG or WebP if FILE
    /// ends in .png or .webp (at 100%, or --zoom).
    #[arg(long, value_name = "FILE")]
    export: Option<PathBuf>,

    /// Save the window as a PNG and exit, once the graph is in (after --script, if given).
    #[arg(long, value_name = "FILE")]
    screenshot: Option<PathBuf>,

    /// Run a workflow script (FILE, or - for standard input): click, type and take screenshots
    /// of any window, dialog or menu, one step per line (see docs/automation.md), then exit.
    #[arg(long, value_name = "FILE")]
    script: Option<PathBuf>,

    /// Record the window to FILE: a .gif, a .mp4, .webm, .mkv or .mov (made by ffmpeg), or a
    /// folder of PNG frames. Without --script, until the window is closed.
    #[arg(long, value_name = "FILE")]
    record: Option<PathBuf>,

    /// Start with the whole graph in view instead of at HEAD.
    #[arg(long)]
    fit: bool,

    /// Show the overview map.
    #[arg(long, hide = true)]
    overview: bool,

    /// Zoom (1 = 100%) of a PNG or WebP --export, or of a scripted run around the centre of its
    /// initial view.
    #[arg(long)]
    zoom: Option<f32>,

    /// The diff window's form (a setting).
    #[arg(long, value_enum, hide = true)]
    diff_form: Option<DiffFormArg>,

    /// How the diff window finds changed words (a setting).
    #[arg(long, value_enum, hide = true)]
    diff_words: Option<DiffWordsArg>,

    /// What whitespace counts in the diff window (a setting).
    #[arg(long, value_enum, hide = true)]
    diff_whitespace: Option<DiffWhitespaceArg>,

    /// Show the whole file in the diff window instead of folding unchanged stretches.
    #[arg(long, hide = true)]
    diff_unfolded: bool,

    /// Plain text in the diff and blame windows: no syntax colour (a setting).
    #[arg(long, hide = true)]
    no_syntax_colour: bool,

    /// The child process of the syntax colour (#209): highlights stdin as this language and
    /// writes the spans to stdout.
    #[arg(long, hide = true, value_name = "LANG")]
    highlight: Option<String>,

    /// The log window's layout: stacked, side-by-side, details-below or
    /// files-right, or a, b, c or d.
    #[arg(long, value_enum, hide = true)]
    log_layout: Option<LogLayoutArg>,

    /// What moves when dragging a node.
    #[arg(long, value_enum, hide = true)]
    drag_mode: Option<DragModeArg>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DiffFormArg {
    Side,
    Unified,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DiffWordsArg {
    Similar,
    Position,
    Block,
    Off,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DiffWhitespaceArg {
    Compare,
    IgnoreChanges,
    IgnoreAll,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DragModeArg {
    Adapt,
    Free,
    Subtree,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum LogLayoutArg {
    #[value(alias = "a")]
    Stacked,
    #[value(alias = "b")]
    SideBySide,
    #[value(alias = "c")]
    DetailsBelow,
    #[value(alias = "d")]
    FilesRight,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ModeArg {
    /// Commits with refs, and merges joining them (the default).
    Labelled,
    /// Also where labelled commits' histories fork apart.
    Forks,
    /// Also every fork point and merge.
    Branches,
    /// Every commit.
    All,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum TrunkArg {
    Centred,
    Alternating,
    Leftmost,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum LookArg {
    Modern,
    Classic,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DirectionArg {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ThemeArg {
    System,
    Light,
    Dark,
}

fn parse_size(s: &str) -> Result<(f32, f32), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WIDTHxHEIGHT")?;
    Ok((
        w.parse().map_err(|_| "bad width")?,
        h.parse().map_err(|_| "bad height")?,
    ))
}

fn main() -> ExitCode {
    // The emptier of a repository's trash (#464), started detached by a parterre that deleted
    // a worktree: before the console, whose closing would end it, and anything else.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == "--empty-trash")
        && let Some(common_dir) = args.next()
    {
        parterre_core::trash::empty_now(std::path::Path::new(&common_dir));
        return ExitCode::SUCCESS;
    }
    startup::begin();
    parterre_telemetry::set_published(this_build().1);
    console::attach_parent();
    let cli = Cli::parse();
    if let Some(language) = cli.highlight.as_deref() {
        return ExitCode::from(parterre_highlight::serve(language));
    }
    match run(cli) {
        Ok(()) if automation::failed() => ExitCode::FAILURE,
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("parterre: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(mut cli: Cli) -> Result<(), String> {
    cli.path = cli.path.take().map(repair_quoted_root);
    // Started from the Dock, the shell's PATH is read while the window comes up (#326).
    parterre_core::shell_path::start();
    // A deleted worktree's files go in a process of their own, which outlives the window.
    if let Ok(exe) = std::env::current_exe() {
        parterre_core::trash::empty_with(exe);
    }
    let script = cli.script.as_deref().map(read_script).transpose()?;
    let record = match &cli.record {
        Some(path) => Some((path.clone(), record::Format::of(path)?)),
        None => None,
    };
    let canned_pull_requests = cli
        .pull_requests_from
        .as_deref()
        .map(read_file)
        .transpose()?;
    let canned_repositories = cli
        .github_repositories_from
        .as_deref()
        .map(read_canned_repositories)
        .transpose()?;
    if let Some(version) = &cli.newer_release
        && parterre_telemetry::Version::parse(version).is_none()
    {
        return Err(format!("--newer-release {version}: not a version"));
    }
    let scripted = cli.screenshot.is_some() || script.is_some();
    // Loading while the window comes up hides most of the load behind the window's own start
    // (#309).
    let opening = app::Opening::start(cli.path.clone());
    // An export has no window to wait in, and a scripted run fails before opening one.
    if let Some(path) = &cli.export {
        return export_headless(&cli, opening.wait()?, path);
    }
    let (repo, opening) = if scripted {
        (opening.wait()?, None)
    } else {
        (None, Some(opening))
    };

    let interactive = !scripted && record.is_none();
    // Scripted and recorded runs report to the terminal; an interactive window must outlive it.
    if interactive && !startup::enabled() {
        console::detach();
    }
    if interactive {
        self_update::clean_up();
    }

    let (width, height) = cli.window_size.unwrap_or((1400.0, 900.0));
    // On Wayland a vsync'ed swap of a hidden window blocks the whole app (egui#5145); see
    // `frame_pacing`. eframe reads this once, when it creates the GL context.
    let vsync = !frame_pacing::wayland_session();
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(
                opening
                    .as_ref()
                    .map_or_else(|| app::window_title(repo.as_ref()), app::Opening::title),
            )
            .with_app_id(settings::APP_ID)
            .with_inner_size([width, height])
            .with_min_inner_size([400.0, 300.0])
            .with_icon(Arc::new(icon::icon())),
        persistence_path: settings::storage_file(),
        ..Default::default()
    };
    options.glow_options.vsync = vsync;
    // An interactive window on Windows comes up cloaked, and unmaximized until it is: see
    // `reveal`. The builder hook runs after eframe has restored the saved window state.
    // Scripted and recorded runs paint from their first frame on and are left to eframe.
    #[cfg(windows)]
    let maximized = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(windows)]
    if interactive {
        let maximized = maximized.clone();
        options.window_builder = Some(Box::new(move |builder: egui::ViewportBuilder| {
            if builder.maximized == Some(true) {
                maximized.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            builder.with_maximized(false)
        }));
    }
    let mut automation = Automation::default();
    automation.start_fitted = cli.fit;
    automation.start_zoom = cli.zoom;
    automation.canned_pull_requests = canned_pull_requests;
    automation.canned_github_repositories = canned_repositories;
    automation.canned_newer_release = cli
        .newer_release
        .as_deref()
        .and_then(parterre_telemetry::Update::to);
    if scripted {
        let mut runner = automation::Runner::new(script.unwrap_or_default());
        if let Some(path) = cli.screenshot.clone() {
            runner.push_screenshot(path);
        }
        automation.script = Some(runner);
    }
    automation.record = record.map(|(path, format)| record::Recorder::new(path, format));
    let overrides = move |s: &mut Settings| apply_cli(&cli, s);
    // Before the window: Finder's request to open a folder comes as parterre starts (#336).
    #[cfg(target_os = "macos")]
    macos::listen();
    eframe::run_native(
        settings::APP_ID,
        options,
        Box::new(move |cc| {
            #[cfg(windows)]
            let reveal = interactive
                .then(|| {
                    reveal::Reveal::start(cc, maximized.load(std::sync::atomic::Ordering::Relaxed))
                })
                .flatten();
            #[cfg(not(windows))]
            let reveal = None;
            Ok(Box::new(app::ParterreApp::new(
                cc, repo, opening, overrides, automation, vsync, reveal,
            )))
        }),
    )
    .map_err(|e| e.to_string())
}

fn read_script(path: &Path) -> Result<Vec<script::Line>, String> {
    let text = if path.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(path)
    }
    .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    script::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_file(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("could not read {}: {e}", path.display()))
}

fn read_canned_repositories(path: &Path) -> Result<String, String> {
    let json = read_file(path)?;
    parterre_forge::github::repositories_canned(&json)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(json)
}

fn apply_cli(cli: &Cli, s: &mut Settings) {
    if let Some(mode) = cli.mode {
        s.graph.simplification = match mode {
            ModeArg::Labelled => Simplification::Decorated,
            ModeArg::Forks => Simplification::Forks,
            ModeArg::Branches => Simplification::BranchesAndMerges,
            ModeArg::All => Simplification::AllCommits,
        };
    }
    if let Some(direction) = cli.direction {
        s.layout.direction = match direction {
            DirectionArg::Top => Direction::NewestTop,
            DirectionArg::Bottom => Direction::NewestBottom,
            DirectionArg::Left => Direction::NewestLeft,
            DirectionArg::Right => Direction::NewestRight,
        };
    }
    if let Some(look) = cli.look {
        match look {
            LookArg::Modern => Look::Modern,
            LookArg::Classic => Look::Classic,
        }
        .apply(s);
    }
    if let Some(width) = cli.max_row_width {
        s.layout.max_layer_width = width;
    }
    if let Some(trunk) = cli.trunk {
        s.layout.trunk = match trunk {
            TrunkArg::Centred => Trunk::Centred,
            TrunkArg::Alternating => Trunk::Alternating,
            TrunkArg::Leftmost => Trunk::Leftmost,
        };
    }
    if cli.overview {
        s.show_overview = true;
    }
    if cli.current_branch {
        s.graph.current_branch_only = true;
    }
    if let Some(filter) = &cli.filter {
        s.graph.ref_filter = filter.clone();
    }
    if let Some(hide) = &cli.hide {
        s.graph.hide_branches = hide.clone();
    }
    if !cli.branch_color.is_empty() {
        s.branch_colors = cli.branch_color.clone();
    }
    if cli.no_remotes {
        s.graph.show_remote_branches = false;
    }
    if cli.no_tags {
        s.graph.show_tags = false;
    }
    if cli.pull_requests || cli.pull_requests_from.is_some() {
        s.graph.show_pull_requests = true;
    }
    if cli.worktrees {
        s.graph.show_worktrees = true;
    }
    if let Some(mode) = cli.drag_mode {
        s.net.model = match mode {
            DragModeArg::Adapt => DragModel::Adapt,
            DragModeArg::Free => DragModel::Free,
            DragModeArg::Subtree => DragModel::Subtree,
        };
    }
    if let Some(layout) = cli.log_layout {
        s.log_window.layout = match layout {
            LogLayoutArg::Stacked => LogLayout::Stacked,
            LogLayoutArg::SideBySide => LogLayout::SideBySide,
            LogLayoutArg::DetailsBelow => LogLayout::DetailsBelow,
            LogLayoutArg::FilesRight => LogLayout::FilesRight,
        };
    }
    if let Some(form) = cli.diff_form {
        s.diff_window.form = match form {
            DiffFormArg::Side => DiffForm::SideBySide,
            DiffFormArg::Unified => DiffForm::Unified,
        };
    }
    if let Some(words) = cli.diff_words {
        s.diff_window.words = match words {
            DiffWordsArg::Similar => WordMode::Similar,
            DiffWordsArg::Position => WordMode::Position,
            DiffWordsArg::Block => WordMode::Block,
            DiffWordsArg::Off => WordMode::Off,
        };
    }
    if let Some(whitespace) = cli.diff_whitespace {
        s.diff_window.whitespace = match whitespace {
            DiffWhitespaceArg::Compare => Whitespace::Compare,
            DiffWhitespaceArg::IgnoreChanges => Whitespace::IgnoreChanges,
            DiffWhitespaceArg::IgnoreAll => Whitespace::IgnoreAll,
        };
    }
    if cli.diff_unfolded {
        s.diff_window.fold = false;
    }
    if cli.no_syntax_colour {
        s.syntax_colour = false;
    }
    if let Some(size) = cli.text_size {
        s.text_size = size;
    }
    if let Some(theme) = cli.theme {
        s.theme = match theme {
            ThemeArg::System => ThemeChoice::System,
            ThemeArg::Light => ThemeChoice::Light,
            ThemeArg::Dark => ThemeChoice::Dark,
        };
    }
}

/// Windows passes a quoted path ending in a backslash, such as Explorer's `"C:\"` for a drive's
/// root, with the backslash escaping the closing quote: `C:"`. No Windows path can hold a
/// quote, so a trailing one stands for the backslash. Elsewhere a quote is a valid character.
fn repair_quoted_root(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    match path.to_str().and_then(|s| s.strip_suffix('"')) {
        Some(root) => PathBuf::from(format!("{root}\\")),
        None => path,
    }
}

fn export_headless(
    cli: &Cli,
    repo: Option<parterre_core::Repo>,
    path: &Path,
) -> Result<(), String> {
    let repo = repo.ok_or("not in a git repository; name one to export")?;
    let mut settings = Settings::default();
    apply_cli(cli, &mut settings);
    let zoom = cli.zoom.unwrap_or(1.0);
    write_export(&Arc::new(repo), &settings, path, zoom)
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

fn write_export(
    repo: &Arc<parterre_core::Repo>,
    settings: &Settings,
    path: &Path,
    zoom: f32,
) -> anyhow::Result<()> {
    // Checked before the layout, which can take seconds.
    let format = export::Format::from_path(path)
        .context("unknown format: name the file .svg, .png or .webp")?;
    let scene = scene::Scene::headless(repo, settings);
    let palette = theme::Palette::new(settings.theme == ThemeChoice::Dark, &settings.branch_colors);
    let what = export::write(path, format, &scene, settings, &palette, zoom, 1.0)?;
    eprintln!(
        "wrote {} ({} nodes; {what})",
        path.display(),
        scene.node_count()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn repairs_a_quoted_drive_root() {
        assert_eq!(
            repair_quoted_root(PathBuf::from("C:\"")),
            PathBuf::from("C:\\")
        );
        assert_eq!(
            repair_quoted_root(PathBuf::from("C:\\src\\repo")),
            PathBuf::from("C:\\src\\repo")
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn keeps_quotes_where_names_may_have_them() {
        assert_eq!(
            repair_quoted_root(PathBuf::from("a\"")),
            PathBuf::from("a\"")
        );
    }
}

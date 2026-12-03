//! Pemia - Smart Build System in Rust.
//! Compiles img and vid release binaries incrementally based on source file
//! modifications.

use anyhow::{Context, Result};
use clap::Parser;
use dev::infra::logger::setup_logger;
use dev::infra::ui_tokens::pick_symbol;
use foundation::tracing::{debug, error, info};
use std::ffi::OsString;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

// Media / conversion tools aligned with foundation tools.rs.
const BREW_MEDIA_FORMULAE: &[&str] = &[
    "ffmpeg",
    "jpeg-xl",
    "exiftool",
    "imagemagick",
    "webp",
    "libheif",
    "libvmaf",
    "chromaprint",
    "pgvector",
];

const RUST_TOOLCHAIN_FILE: &str = "rust-toolchain.toml";
const APP_BUNDLE_CODESIGN_IDENTITY: &str = "MFB-Dev-Signing";
const APP_BUNDLE_RESOURCE_BINARIES: &[&str] = &[
    "img",
    "vid",
    "verify",
    "cache_cleaner",
    "database_manager",
    "collect_optimized",
    "merge_xmp",
    "icloud_import",
    "drag_and_drop_processor",
];
const NATIVE_APP_BUNDLE_RESOURCES: &[(&str, &str)] = &[
    ("docs/LICENSES.json", "LICENSES.json"),
    ("docs/THIRD_PARTY_NOTICES.txt", "THIRD_PARTY_NOTICES.txt"),
    ("LICENSE", "LICENSE"),
    ("crates/gui/src-macos/icon.svg", "icon.svg"),
    ("crates/gui/src-macos/icon-img.svg", "icon-img.svg"),
    ("crates/gui/src-macos/icon-vid.svg", "icon-vid.svg"),
];
const NATIVE_HOST_SWIFT_SOURCES: &[&str] = &[
    "main.swift",
    "ApplicationSession.swift",
    "ProcessingHistory.swift",
    "ProcessingIgnored.swift",
    "PreflightInspector.swift",
    "ProcessingGuide.swift",
];
const RUST_SOURCE_EXTENSIONS: &[&str] = &["rs", "sql", "c", "h", "cpp", "cc", "proto", "py", "sh"];
const IGNORED_SOURCE_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "coverage",
    "__pycache__",
];

// ANSI Colors
const RED: &str = "\x1b[38;5;196m";
const GREEN: &str = "\x1b[38;5;46m";
const YELLOW: &str = "\x1b[38;5;226m";
const CYAN: &str = "\x1b[38;5;51m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const NC: &str = "\x1b[0m";

#[derive(Debug, Clone, Copy)]
struct Style {
    red: &'static str,
    green: &'static str,
    yellow: &'static str,
    cyan: &'static str,
    bold: &'static str,
    dim: &'static str,
    reset: &'static str,
}

impl Style {
    fn current() -> Self {
        if std::io::stdout().is_terminal() {
            Self {
                red: RED,
                green: GREEN,
                yellow: YELLOW,
                cyan: CYAN,
                bold: BOLD,
                dim: DIM,
                reset: NC,
            }
        } else {
            Self {
                red: "",
                green: "",
                yellow: "",
                cyan: "",
                bold: "",
                dim: "",
                reset: "",
            }
        }
    }
}

/// Smart Build — builds img / vid plus the packaged terminal launcher and
/// verification tool, and optionally the native macOS GUI.
///
/// Default (no flags): build img + vid + verify + drag_and_drop_processor if
/// sources are newer than binaries.
#[derive(Parser, Debug)]
#[command(about = "Smart Build System — incremental Rust + native macOS builder")]
struct Args {
    /// Force rebuild even when binaries are up-to-date
    #[arg(long, short = 'f')]
    force: bool,

    /// Clean stale deps and run kondo before building
    #[arg(long, short = 'c')]
    clean: bool,

    /// Show binary size and mtime after build
    #[arg(long, short = 'v')]
    verbose: bool,

    /// Build every Rust binary packaged inside the app, then refresh the native GUI only when its inputs changed
    #[arg(long, short = 'a')]
    all: bool,

    /// Build image tools only (img binary)
    #[arg(long)]
    img: bool,

    /// Build video tools only (vid binary)
    #[arg(long)]
    vid: bool,

    /// Build the integrity verification tool
    #[arg(long)]
    verify: bool,

    /// No output when all binaries are already up-to-date
    #[arg(long, short = 'q')]
    quiet: bool,

    /// Update dependencies first (brew, cargo, pip, rustup)
    #[arg(long, short = 'u')]
    update: bool,

    /// Incrementally refresh all App binaries and the native macOS host
    #[arg(long)]
    gui: bool,

    /// Build Rust binaries only — skip the native macOS GUI step
    #[arg(long, short = 'r')]
    rust_only: bool,

    /// Patch-cycle shortcut: incremental Rust-only build with verbose verification.
    /// Use after small source edits without forcing unrelated targets to rebuild.
    #[arg(long, short = 'p')]
    patch: bool,

    /// Build a single named binary only (e.g. img, vid, drag_and_drop_processor).
    /// Resolves to the owning crate automatically.
    #[arg(
        long,
        value_name = "BINARY",
        conflicts_with_all = ["all", "img", "vid", "verify"]
    )]
    bin: Option<String>,

    /// Skip compilation — just sync existing target/release binaries to the .app bundle.
    /// Fast path after a manual cargo build.
    #[arg(long, short = 's', conflicts_with_all = ["gui", "all"])]
    sync: bool,
}

impl Args {
    fn wants_app_build(&self) -> bool {
        (self.gui || self.all) && !self.rust_only
    }

    fn quiet_app_check(&self) -> bool {
        self.wants_app_build()
            && self.quiet
            && !(self.force || self.clean || self.verbose || self.update)
    }
}

fn command_exists(cmd: &str) -> bool {
    if let Some(path_var) = std::env::var_os("PATH") {
        for path in std::env::split_paths(&path_var) {
            let candidate = path.join(cmd);
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

fn native_gui_dir(project_root: &Path) -> PathBuf {
    project_root.join("crates").join("gui").join("src-macos")
}

fn native_app_bundle_path(project_root: &Path) -> PathBuf {
    project_root
        .join("target")
        .join("release")
        .join("bundle")
        .join("macos")
        .join("Pemia.app")
}

fn get_project_root() -> Result<PathBuf> {
    let exe_path = std::env::current_exe()?;
    let mut dir = exe_path.parent();
    while let Some(d) = dir {
        if d.join("Cargo.toml").is_file() && d.join("crates").is_dir() {
            return Ok(d.to_path_buf());
        }
        dir = d.parent();
    }
    let cwd = std::env::current_dir()?;
    Ok(cwd)
}

fn get_binary_path(project_root: &Path, binary_name: &str) -> PathBuf {
    project_root.join("target/release").join(binary_name)
}

fn get_mtime(path: &Path) -> f64 {
    match fs::metadata(path).and_then(|m| m.modified()) {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64(),
            Err(_err) => 0.0,
        },
        Err(_err) => 0.0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustToolchain {
    cargo: PathBuf,
    bin_dir: PathBuf,
    name: Option<String>,
}

#[derive(Debug, Clone)]
struct RustToolchainInput {
    rustup_home: PathBuf,
    rustup_toolchain: Option<String>,
    rustup_which_cargo: Option<PathBuf>,
    path_cargo: Option<PathBuf>,
    prefer: &'static str,
}

fn toolchain_name_from_cargo_path(cargo_path: &Path) -> Option<String> {
    let parts = cargo_path.components().collect::<Vec<_>>();
    let idx = parts
        .iter()
        .position(|part| part.as_os_str() == "toolchains")?;
    if idx + 3 >= parts.len() {
        return None;
    }
    if parts[idx + 2].as_os_str() != "bin" || parts[idx + 3].as_os_str() != "cargo" {
        return None;
    }
    parts[idx + 1].as_os_str().to_str().map(ToOwned::to_owned)
}

fn default_host_triple() -> String {
    let arch = std::env::consts::ARCH;
    let os = if std::env::consts::OS == "macos" {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    format!("{arch}-{os}")
}

fn toolchain_globs(prefer: &str) -> Vec<String> {
    let host = default_host_triple();
    if prefer == "nightly" {
        vec![
            format!("nightly-{host}"),
            "nightly-*".to_string(),
            format!("stable-{host}"),
            "stable-*".to_string(),
        ]
    } else {
        vec![
            format!("stable-{host}"),
            "stable-*".to_string(),
            format!("nightly-{host}"),
            "nightly-*".to_string(),
        ]
    }
}

fn toolchain_from_cargo(cargo: PathBuf) -> RustToolchain {
    let bin_dir = cargo.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    RustToolchain {
        name: toolchain_name_from_cargo_path(&cargo),
        cargo,
        bin_dir,
    }
}

fn resolve_rust_toolchain_from(input: &RustToolchainInput) -> RustToolchain {
    if let Some(explicit) = input
        .rustup_toolchain
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let candidate = input
            .rustup_home
            .join("toolchains")
            .join(explicit)
            .join("bin")
            .join("cargo");
        if candidate.is_file() {
            return toolchain_from_cargo(candidate);
        }
    }

    if let Some(cargo) = input.rustup_which_cargo.as_ref().filter(|p| p.is_file()) {
        return toolchain_from_cargo(cargo.clone());
    }

    let toolchains_root = input.rustup_home.join("toolchains");
    if toolchains_root.is_dir() {
        for pattern in toolchain_globs(input.prefer) {
            let prefix = pattern.trim_end_matches('*');
            let mut dirs = match fs::read_dir(&toolchains_root) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name == pattern || name.starts_with(prefix))
                    })
                    .collect::<Vec<_>>(),
                Err(_) => Vec::new(),
            };
            dirs.sort();
            dirs.reverse();
            for dir in dirs {
                let candidate = dir.join("bin").join("cargo");
                if candidate.is_file() {
                    return toolchain_from_cargo(candidate);
                }
            }
        }
    }

    if let Some(cargo) = input.path_cargo.as_ref() {
        return toolchain_from_cargo(cargo.clone());
    }

    RustToolchain {
        cargo: PathBuf::from("cargo"),
        bin_dir: PathBuf::from("."),
        name: None,
    }
}

fn command_stdout(args: &[&str]) -> Option<String> {
    let output = match Command::new(args[0]).args(&args[1..]).output() {
        Ok(o) => o,
        Err(err) => {
            eprintln!("[SMART-BUILD] command {:?} failed: {err}", args);
            return None;
        }
    };
    if !output.status.success() {
        return None;
    }
    match String::from_utf8(output.stdout) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(err) => {
            eprintln!("[SMART-BUILD] stdout decode failed: {err}");
            None
        }
    }
}

fn current_toolchain_input() -> RustToolchainInput {
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    RustToolchainInput {
        rustup_home: std::env::var_os("RUSTUP_HOME")
            .map_or_else(|| home.join(".rustup"), PathBuf::from),
        rustup_toolchain: dev::infra::hardening::optional_env("RUSTUP_TOOLCHAIN"),
        rustup_which_cargo: command_stdout(&["rustup", "which", "cargo"])
            .map(PathBuf::from)
            .filter(|p| p.is_file()),
        path_cargo: find_on_path("cargo"),
        prefer: "nightly",
    }
}

fn find_on_path(cmd: &str) -> Option<PathBuf> {
    let path_var: OsString = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(cmd))
        .find(|path| path.is_file())
}

fn toolchain_env(toolchain: &RustToolchain) -> Vec<(&'static str, OsString)> {
    let mut env = Vec::new();
    if toolchain.bin_dir != Path::new(".") {
        let mut path = OsString::from(toolchain.bin_dir.as_os_str());
        path.push(if cfg!(windows) { ";" } else { ":" });
        path.push(std::env::var_os("PATH").unwrap_or_default());
        env.push(("PATH", path));
    }
    if let Some(name) = &toolchain.name {
        env.push(("RUSTUP_TOOLCHAIN", OsString::from(name)));
    }
    env
}

fn is_ignored_source_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| IGNORED_SOURCE_DIRECTORIES.contains(&name))
}

fn newest_source_mtime_in_dir(dir: &Path, extensions: &[&str]) -> f64 {
    if !dir.is_dir() {
        return 0.0;
    }

    let manifest = dir.join("Cargo.toml");
    let is_crate = manifest.is_file();
    let mut newest = get_mtime(&manifest);
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_entry(|entry| {
            // Cargo builds top-level integration tests separately from the packaged binaries.
            let integration_tests = is_crate && entry.depth() == 1 && entry.file_name() == "tests";
            !entry.file_type().is_dir()
                || (!integration_tests && !is_ignored_source_directory(entry.path()))
        })
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extensions.contains(&extension))
        {
            newest = newest.max(get_mtime(path));
        }
    }
    newest
}

fn direct_workspace_dependencies(project_dir: &str) -> &'static [&'static str] {
    match project_dir {
        "crates/img" => &["crates/foundation"],
        "crates/vid" => &["crates/foundation"],
        "crates/dev" => &["crates/img", "crates/vid", "crates/foundation"],
        _ => &[],
    }
}

fn newest_dev_binary_source_mtime(project_root: &Path, binary_name: &str) -> f64 {
    let dev_dir = project_root.join("crates/dev");
    if !dev_dir.is_dir() {
        return 0.0;
    }

    let source_dir = dev_dir.join("src");
    let bin_dir = source_dir.join("bin");
    let bin_file = bin_dir.join(format!("{binary_name}.rs"));
    let bin_module_dir = bin_dir.join(binary_name);
    let mut newest =
        get_mtime(&dev_dir.join("Cargo.toml")).max(get_mtime(&dev_dir.join("build.rs")));

    for entry in walkdir::WalkDir::new(&source_dir)
        .into_iter()
        .filter_entry(|entry| {
            !entry.file_type().is_dir() || !is_ignored_source_directory(entry.path())
        })
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !path.is_file()
            || !path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| RUST_SOURCE_EXTENSIONS.contains(&extension))
        {
            continue;
        }
        if path.starts_with(&bin_dir) && path != bin_file && !path.starts_with(&bin_module_dir) {
            continue;
        }
        newest = newest.max(get_mtime(path));
    }

    newest
}

fn get_newest_binary_source_mtime(
    project_root: &Path,
    project_dir: &str,
    binary_name: &str,
) -> f64 {
    let mut newest = if project_dir == "crates/dev" {
        newest_dev_binary_source_mtime(project_root, binary_name)
    } else {
        newest_source_mtime_in_dir(&project_root.join(project_dir), RUST_SOURCE_EXTENSIONS)
    };
    for dependency in direct_workspace_dependencies(project_dir) {
        newest = newest.max(newest_source_mtime_in_dir(
            &project_root.join(dependency),
            RUST_SOURCE_EXTENSIONS,
        ));
    }
    newest = newest.max(newest_source_mtime_in_dir(
        &project_root.join("vendor/jxl-jbr"),
        RUST_SOURCE_EXTENSIONS,
    ));
    for config in [
        "Cargo.toml",
        "Cargo.lock",
        RUST_TOOLCHAIN_FILE,
        ".cargo/config.toml",
        ".cargo/config",
    ] {
        newest = newest.max(get_mtime(&project_root.join(config)));
    }
    newest
}

fn native_inputs_fingerprint(project_root: &Path) -> Result<String> {
    let native = native_gui_dir(project_root);
    let mut paths: Vec<_> = [
        "PhotosImportHelper.swift",
        "PhotosImportHelper-Info.plist",
        "Info.plist",
        "entitlements.plist",
    ]
    .into_iter()
    .map(|name| native.join(name))
    .collect();
    paths.extend(
        NATIVE_HOST_SWIFT_SOURCES
            .iter()
            .map(|name| native.join(name)),
    );
    paths.extend(
        NATIVE_LOCALES
            .iter()
            .map(|locale| native.join("Locales").join(format!("{locale}.json"))),
    );
    let info = native.join("Info.plist");
    if info.is_file() {
        let result = Command::new("plutil")
            .args(["-extract", "CFBundleIconFile", "raw", "-o", "-"])
            .arg(&info)
            .output()
            .context("read native icon name")?;
        anyhow::ensure!(result.status.success(), "cannot read native icon name");
        let icon = String::from_utf8(result.stdout)?;
        let icon = Path::new(icon.trim());
        anyhow::ensure!(
            icon.file_name() == Some(icon.as_os_str()),
            "invalid native icon name"
        );
        paths.push(native.join(if icon.extension().is_some() {
            icon.to_path_buf()
        } else {
            icon.with_extension("icns")
        }));
    }
    let resource_root = native.join("Resources");
    paths.push(resource_root.clone());
    if resource_root.exists() {
        for entry in walkdir::WalkDir::new(&resource_root).follow_links(false) {
            let entry = entry?;
            paths.push(entry.into_path());
        }
    }
    paths.push(project_root.join("Cargo.toml"));
    paths.extend(
        NATIVE_APP_BUNDLE_RESOURCES
            .iter()
            .map(|(source, _)| project_root.join(source)),
    );
    paths.sort();
    paths.dedup();
    let mut hash = blake3::Hasher::new_derive_key("Pemia native build inputs v1");
    hash.update(env!("CARGO_PKG_VERSION").as_bytes());
    hash.update(macos_deployment_target().as_bytes());
    for path in paths {
        let relative = path.strip_prefix(project_root)?;
        let name = relative.as_os_str().as_encoded_bytes();
        hash.update(&u64::try_from(name.len())?.to_le_bytes());
        hash.update(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hash.update(&[0]);
                continue;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect native input {}", path.display()));
            }
        };
        if path.starts_with(&resource_root) && metadata.is_symlink() {
            let target = fs::read_link(&path)?;
            let bytes = target.as_os_str().as_encoded_bytes();
            hash.update(&[2]);
            hash.update(&u64::try_from(bytes.len())?.to_le_bytes());
            hash.update(bytes);
            continue;
        }
        if path.starts_with(&resource_root) && metadata.is_dir() {
            hash.update(&[4]);
            continue;
        }
        if path.starts_with(&resource_root) && !metadata.is_file() {
            hash.update(&[3]);
            continue;
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("open native input {}", path.display()))?;
        let before = file.metadata()?;
        anyhow::ensure!(
            before.is_file(),
            "native input is not a regular file: {}",
            path.display()
        );
        hash.update(&[1]);
        hash.update(&before.len().to_le_bytes());
        std::io::copy(&mut file, &mut hash)?;
        let after = file.metadata()?;
        anyhow::ensure!(
            before.len() == after.len() && before.modified()? == after.modified()?,
            "native input changed while reading: {}",
            path.display()
        );
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn native_bundle_needs_rebuild(project_root: &Path, bundle: &Path) -> bool {
    let contents = bundle.join("Contents");
    let completed = contents.join("Resources/native-build-complete.txt");
    !contents.join("MacOS/Pemia").is_file()
        || !completed.is_file()
        || match (
            native_inputs_fingerprint(project_root),
            fs::read_to_string(&completed),
        ) {
            (Ok(current), Ok(saved)) => current != saved.trim(),
            _ => true,
        }
}

fn gui_needs_rebuild(project_root: &Path) -> bool {
    native_bundle_needs_rebuild(project_root, &native_app_bundle_path(project_root))
}

fn record_native_build_completion(
    project_root: &Path,
    expected: &str,
    marker: &Path,
) -> Result<()> {
    anyhow::ensure!(
        native_inputs_fingerprint(project_root)? == expected,
        "native GUI inputs changed during compilation; rebuild required"
    );
    fs::write(marker, format!("{expected}\n"))
        .context("record successful native bundle assembly and self-test")?;
    Ok(())
}

fn gui_needs_publication(project_root: &Path) -> bool {
    let assembled =
        native_app_bundle_path(project_root).join("Contents/Resources/native-build-complete.txt");
    let published = project_root.join("Pemia.app/Contents");
    !published.join("MacOS/Pemia").is_file()
        || fs::read(&assembled).ok()
            != fs::read(published.join("Resources/native-build-complete.txt")).ok()
        || bundle_file_needs_sync(
            &assembled,
            &published.join("Resources/native-build-complete.txt"),
        )
}

fn quiet_can_skip(args: &Args, project_root: &Path, targets: &[(&str, String, bool)]) -> bool {
    let resources = project_root.join("Pemia.app/Contents/Resources");
    args.quiet
        && !args.force
        && !args.wants_app_build()
        && (!resources.is_dir()
            || app_bundle_changed_bins(project_root, &resources, false).is_empty())
        && targets.iter().all(|(project_dir, binary_name, _)| {
            decide_build_action(project_root, project_dir, binary_name, false).0 == "skip"
        })
}

fn clean_old_binaries(project_root: &Path, targets: &[&str], style: Style) -> Result<i32> {
    println!("{}Cleaning old binaries...{}", style.yellow, style.reset);
    let mut cleaned = 0;

    for entry in walkdir::WalkDir::new(project_root) {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path.is_file()
                    && let Some(name) = path.file_name().and_then(|f| f.to_str())
                    && targets.contains(&name)
                    && !path.components().any(|c| c.as_os_str() == "target")
                {
                    println!(
                        "   {}Removing: {}{}",
                        style.red,
                        path.display(),
                        style.reset
                    );
                    if fs::remove_file(path).is_ok() {
                        cleaned += 1;
                    }
                }
            }
            Err(_err) => {}
        }
    }

    if cleaned == 0 {
        println!("   [OK] {}No old binaries found{}", style.dim, style.reset);
    } else {
        println!(
            "   [OK] Cleaned {} old binary file(s){}",
            cleaned, style.reset
        );
    }
    println!();
    Ok(cleaned)
}

fn clean_with_kondo(project_root: &Path, style: Style) -> Result<()> {
    if !command_exists("kondo") {
        println!(
            "{}kondo not found; skipping deep cleanup.{}",
            style.dim, style.reset
        );
        return Ok(());
    }
    println!(
        "{}Project Deep Cleanup (kondo)...{}",
        style.yellow, style.reset
    );
    let library_path = match std::env::var("HOME") {
        Ok(home) if !home.trim().is_empty() => format!("{home}/Library"),
        Ok(_) | Err(_) => String::from("/Library"),
    };
    Command::new("kondo")
        .arg("-n")
        .arg("-I")
        .arg("/Volumes")
        .arg("-I")
        .arg(&library_path)
        .arg(".")
        .current_dir(project_root)
        .status()?;
    println!();
    Ok(())
}

fn decide_build_action(
    project_root: &Path,
    project_dir: &str,
    binary_name: &str,
    force: bool,
) -> (&'static str, &'static str) {
    let binary_path = get_binary_path(project_root, binary_name);
    if force {
        return ("rebuild", "force");
    }
    if !binary_path.is_file() {
        return ("rebuild", "binary-missing");
    }

    let source_mtime = get_newest_binary_source_mtime(project_root, project_dir, binary_name);
    let binary_mtime = get_mtime(&binary_path);

    if source_mtime > binary_mtime {
        return ("rebuild", "source-newer");
    }

    ("skip", "")
}

fn selected_build_action(
    project_root: &Path,
    project_dir: &str,
    binary_name: &str,
    args: &Args,
) -> (&'static str, &'static str) {
    let action = decide_build_action(project_root, project_dir, binary_name, args.force);
    if action.0 == "skip" && args.wants_app_build() {
        // A successful link can postdate an edit rustc did not see. Ask Cargo which units are fresh.
        return ("check", "cargo-fingerprint");
    }
    action
}

fn set_artifact_target(command: &mut Command, project_root: &Path) {
    // Packaging reads this directory; a shared Cargo cache must not redirect builds.
    command.arg("--target-dir").arg(project_root.join("target"));
}

fn build_project(
    project_root: &Path,
    project_dir: &str,
    binary_name: &str,
    build_all_bins: bool,
    args: &Args,
    style: Style,
) -> Result<bool> {
    let compile_start_time = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(_err) => 0.0,
    };

    let manifest = project_root.join(project_dir).join("Cargo.toml");
    let toolchain = resolve_rust_toolchain_from(&current_toolchain_input());
    info!("Executing cargo build for {project_dir}");
    debug!(
        "Cargo command: {} build --release --manifest-path {}",
        toolchain.cargo.display(),
        manifest.display()
    );
    if let Some(name) = &toolchain.name {
        debug!("Using rustup toolchain: {name}");
    }
    let mut command = if matches!(
        std::process::Command::new("which")
            .arg("rtk")
            .output()
            .map(|o| o.status.success()),
        Ok(true)
    ) {
        let mut c = Command::new("rtk");
        c.arg(&toolchain.cargo);
        c
    } else {
        Command::new(&toolchain.cargo)
    };
    for (key, value) in toolchain_env(&toolchain) {
        command.env(key, value);
    }
    command
        .arg("build")
        .arg("--release")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(&manifest);
    if !build_all_bins {
        command.arg("--bin").arg(binary_name);
    }
    set_artifact_target(&mut command, project_root);
    let status = command.current_dir(project_root).status()?;

    if !status.success() {
        error!("Cargo compilation failed for {project_dir} with status {status}");
        println!(
            "{}FAILURE: compilation failed for {}{}",
            style.red, project_dir, style.reset
        );
        return Ok(false);
    }

    // For non-forced builds, an unchanged output after a source-triggered build
    // is suspicious. A forced build is also allowed to reuse Cargo's cache.
    {
        let expected_binaries = if build_all_bins {
            match project_dir {
                "crates/img" => vec!["img"],
                "crates/vid" => vec!["vid"],
                _ => vec![
                    "verify",
                    "cache_cleaner",
                    "database_manager",
                    "collect_optimized",
                    "merge_xmp",
                    "icloud_import",
                    "drag_and_drop_processor",
                ],
            }
        } else {
            vec![binary_name]
        };

        let mut any_updated = false;
        let mut newest_mtime = 0.0;
        let mut missing_binary = false;

        for bin in &expected_binaries {
            let p = get_binary_path(project_root, bin);
            if !p.is_file() {
                missing_binary = true;
                break;
            }
            let mtime = get_mtime(&p);
            if mtime > newest_mtime {
                newest_mtime = mtime;
            }
            if mtime >= (compile_start_time - 2.0) {
                any_updated = true;
            }
        }

        if missing_binary {
            println!(
                "{}ERROR: TIMESTAMP VERIFICATION FAILED: Binary not found{}",
                style.red, style.reset
            );
            return Ok(false);
        }

        if !any_updated && !args.force {
            println!(
                "{}FAILURE: Cargo returned success but did not refresh an expected binary{}",
                style.red, style.reset
            );
            return Ok(false);
        }

        let datetime: chrono::DateTime<chrono::Local> = std::time::SystemTime::UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs_f64(newest_mtime))
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
            .into();
        let mtime_str = datetime.format("%Y-%m-%d %H:%M:%S").to_string();
        println!(
            "   {}\u{2713} outputs ready{}  {}{}{}",
            style.green, style.reset, style.dim, mtime_str, style.reset
        );
    }

    Ok(true)
}

/// Ask Cargo to resolve and build the selected single-binary targets together.
/// Returns the release artifacts that changed, or None on a failed build.
fn build_workspace_projects(
    project_root: &Path,
    projects: &[(&str, String, bool)],
    args: &Args,
    style: Style,
) -> Result<Option<Vec<String>>> {
    if projects.len() < 2
        || projects
            .iter()
            .any(|(_, _, build_all_bins)| *build_all_bins)
    {
        anyhow::bail!("workspace batching requires two or more single-binary targets");
    }

    let compile_start_time = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(_err) => 0.0,
    };
    let before: Vec<_> = projects
        .iter()
        .map(|(_, name, _)| release_artifact_observation(&get_binary_path(project_root, name)))
        .collect();
    let toolchain = resolve_rust_toolchain_from(&current_toolchain_input());
    let manifest = project_root.join("Cargo.toml");
    let mut packages = Vec::new();
    for (project_dir, _, _) in projects {
        let package = project_dir.strip_prefix("crates/").unwrap_or(project_dir);
        if !packages.contains(&package) {
            packages.push(package);
        }
    }

    info!(
        "Executing one batched cargo build for {} targets",
        projects.len()
    );
    debug!(
        "Cargo batch command: {} build --release --manifest-path {}",
        toolchain.cargo.display(),
        manifest.display()
    );
    if let Some(name) = &toolchain.name {
        debug!("Using rustup toolchain: {name}");
    }
    let mut command = if matches!(
        std::process::Command::new("which")
            .arg("rtk")
            .output()
            .map(|o| o.status.success()),
        Ok(true)
    ) {
        let mut c = Command::new("rtk");
        c.arg(&toolchain.cargo);
        c
    } else {
        Command::new(&toolchain.cargo)
    };
    for (key, value) in toolchain_env(&toolchain) {
        command.env(key, value);
    }
    command
        .arg("build")
        .arg("--release")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(&manifest);
    if args.quiet_app_check() {
        command.arg("--quiet");
    }
    for package in packages {
        command.arg("-p").arg(package);
    }
    for (_, binary_name, _) in projects {
        command.arg("--bin").arg(binary_name);
    }
    set_artifact_target(&mut command, project_root);
    let status = command.current_dir(project_root).status()?;
    if !status.success() {
        println!(
            "{}FAILURE: batched compilation failed for {} targets{}",
            style.red,
            projects.len(),
            style.reset
        );
        return Ok(None);
    }

    let mut changed = Vec::new();
    let mut any_updated = false;
    let mut newest_mtime = 0.0_f64;
    for ((_, binary_name, _), previous) in projects.iter().zip(before) {
        let path = get_binary_path(project_root, binary_name);
        if !path.is_file() {
            println!(
                "{}ERROR: TIMESTAMP VERIFICATION FAILED: Binary not found{}",
                style.red, style.reset
            );
            return Ok(None);
        }
        if release_artifact_observation(&path) != previous {
            changed.push(binary_name.clone());
        }
        let mtime = get_mtime(&path);
        newest_mtime = newest_mtime.max(mtime);
        any_updated |= mtime >= (compile_start_time - 2.0);
    }
    if !any_updated && !args.force && !args.wants_app_build() {
        println!(
            "{}FAILURE: Cargo returned success but did not refresh an expected binary{}",
            style.red, style.reset
        );
        return Ok(None);
    }
    if !args.quiet_app_check() || !changed.is_empty() {
        let datetime: chrono::DateTime<chrono::Local> = std::time::SystemTime::UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs_f64(newest_mtime))
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
            .into();
        println!(
            "   {}\u{2713} batched outputs ready{}  {}{}{}",
            style.green,
            style.reset,
            style.dim,
            datetime.format("%Y-%m-%d %H:%M:%S"),
            style.reset
        );
    }
    Ok(Some(changed))
}

fn release_artifact_observation(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

fn run_update_step(label: &str, cmd: &mut Command, style: &Style, required: bool) -> bool {
    println!("{}   · {}…{}", style.dim, label, style.reset);
    let result = cmd.status();
    match result {
        Err(e) => {
            if required {
                eprintln!("{}   ! {} failed: {}{}", style.red, label, e, style.reset);
            }
            false
        }
        Ok(status) => {
            if status.success() {
                true
            } else {
                eprintln!(
                    "{}   ! {} exited with status {}{}",
                    style.yellow, label, status, style.reset
                );
                false
            }
        }
    }
}

fn pinned_rust_channel(project_root: &Path) -> Option<String> {
    let toml_path = project_root.join(RUST_TOOLCHAIN_FILE);
    let text = match std::fs::read_to_string(&toml_path) {
        Ok(text) => text,
        Err(err) => {
            debug!("Failed to read {}: {err}", toml_path.display());
            return None;
        }
    };
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("channel") {
            let rest = rest.trim_start_matches([' ', '=']).trim();
            let channel = rest.trim_matches('"').to_string();
            if !channel.is_empty() {
                return Some(channel);
            }
        }
    }
    None
}

fn rust_toolchain_components(project_root: &Path) -> Vec<String> {
    let toml_path = project_root.join(RUST_TOOLCHAIN_FILE);
    let text = match std::fs::read_to_string(toml_path) {
        Ok(t) => t,
        Err(_) => {
            return vec![
                "rustfmt".to_string(),
                "clippy".to_string(),
                "llvm-tools".to_string(),
            ];
        }
    };
    let mut in_components = false;
    let mut components = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("components") && line.contains('=') {
            in_components = true;
        }
        if in_components {
            for part in line.split('"') {
                let part = part.trim();
                if !part.is_empty()
                    && !part.starts_with('[')
                    && !part.starts_with(']')
                    && !part.contains('=')
                    && part != ","
                    && part != "]"
                {
                    components.push(part.to_string());
                }
            }
            if line.contains(']') {
                break;
            }
        }
    }
    if components.is_empty() {
        vec![
            "rustfmt".to_string(),
            "clippy".to_string(),
            "llvm-tools".to_string(),
        ]
    } else {
        components
    }
}

fn bootstrap_macos_path() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let extra = [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ];
    let current = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<&str> = current.split(':').collect();
    for p in extra.iter().rev() {
        if std::path::Path::new(p).is_dir() && !parts.contains(p) {
            parts.insert(0, p);
        }
    }
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("PATH", parts.join(":"));
    }
}

fn perform_updates(project_root: &Path, style: &Style, force: bool) -> Result<()> {
    let home_root = foundation::process_lock::get_mfb_root().context("resolve MFB state root")?;
    let cache_file = home_root.join(".last_tool_refresh");
    if !force {
        match std::fs::metadata(&cache_file)
            .and_then(|meta| meta.modified())
            .and_then(|mtime| {
                std::time::SystemTime::now()
                    .duration_since(mtime)
                    .map_err(std::io::Error::other)
            }) {
            Ok(dur) if dur.as_secs() < 12 * 3600 => {
                println!(
                    "{}   · Updates checked within 12h. Skipping network pre-checks.{}",
                    style.dim, style.reset
                );
                return Ok(());
            }
            Ok(_) => {}
            Err(err) => debug!(
                "Update cache check skipped for {}: {err}",
                cache_file.display()
            ),
        }
    }

    println!(
        "\n{}{} Running Dependency Updates (cargo update, brew, pip, etc.)…{}\n",
        style.bold, style.cyan, style.reset
    );
    bootstrap_macos_path();

    if command_exists("brew") {
        run_update_step(
            "brew update",
            Command::new("brew").arg("update").current_dir(project_root),
            style,
            false,
        );
        let outdated_output = match Command::new("brew").arg("outdated").arg("-q").output() {
            Ok(output) => String::from_utf8_lossy(&output.stdout).to_string(),
            Err(_) => String::new(),
        };
        let outdated_list: std::collections::HashSet<&str> =
            outdated_output.lines().map(|s| s.trim()).collect();

        for formula in BREW_MEDIA_FORMULAE {
            if outdated_list.contains(*formula) {
                run_update_step(
                    &format!("brew upgrade {formula}"),
                    Command::new("brew")
                        .arg("upgrade")
                        .arg(formula)
                        .current_dir(project_root),
                    style,
                    false,
                );
            }
        }
    }

    let req_path = project_root.join("crates/dev/scripts/requirements.txt");
    if req_path.is_file() {
        let venv_py = home_root.join(".venv/bin/python");
        let python = if venv_py.is_file() {
            venv_py.to_string_lossy().to_string()
        } else {
            "python3".to_string()
        };
        run_update_step(
            "pip requirements",
            Command::new(&python)
                .args(["-m", "pip", "install", "-U", "-q", "-r"])
                .arg(&req_path)
                .current_dir(project_root),
            style,
            false,
        );
    }

    if let Some(channel) = pinned_rust_channel(project_root)
        && command_exists("rustup")
    {
        let ok = run_update_step(
            &format!("rustup toolchain install {channel}"),
            Command::new("rustup")
                .args(["toolchain", "install", &channel])
                .current_dir(project_root),
            style,
            true,
        );
        if ok {
            for component in rust_toolchain_components(project_root) {
                run_update_step(
                    &format!("rustup component add {component}"),
                    Command::new("rustup")
                        .args(["component", "add", &component, "--toolchain", &channel])
                        .current_dir(project_root),
                    style,
                    false,
                );
            }
        }
    }

    if command_exists("cargo") {
        let use_rtk = command_exists("rtk");
        run_update_step(
            "cargo update",
            &mut if use_rtk {
                let mut c = Command::new("rtk");
                c.arg("cargo").arg("update").current_dir(project_root);
                c
            } else {
                let mut c = Command::new("cargo");
                c.arg("update").current_dir(project_root);
                c
            },
            style,
            false,
        );
        run_update_step(
            "cargo install kondo",
            &mut if use_rtk {
                let mut c = Command::new("rtk");
                c.arg("cargo")
                    .args(["install", "kondo", "--locked", "-q"])
                    .current_dir(project_root);
                c
            } else {
                let mut c = Command::new("cargo");
                c.args(["install", "kondo", "--locked", "-q"])
                    .current_dir(project_root);
                c
            },
            style,
            false,
        );
    }

    println!(
        "\n{}{} Dependency updates finished.{}\n",
        style.bold, style.green, style.reset
    );
    Ok(())
}

fn bundle_file_needs_sync(src: &Path, dest: &Path) -> bool {
    let Ok(src_meta) = fs::metadata(src) else {
        return false;
    };
    let Ok(dest_meta) = fs::metadata(dest) else {
        return true;
    };

    match (src_meta.modified(), dest_meta.modified()) {
        (Ok(src_modified), Ok(dest_modified)) => src_modified > dest_modified,
        _ => true,
    }
}

fn app_bundle_changed_bins(
    project_root: &Path,
    resources: &Path,
    compare_images: bool,
) -> Vec<&'static str> {
    let release = project_root.join("target/release");
    APP_BUNDLE_RESOURCE_BINARIES
        .iter()
        .copied()
        .filter(|bin| {
            let source = release.join(bin);
            let destination = resources.join(bin);
            source.is_file()
                && if compare_images {
                    app_binary_needs_sync(&source, &destination)
                } else {
                    bundle_file_needs_sync(&source, &destination)
                }
        })
        .collect()
}

fn app_artifacts_current(project_root: &Path) -> Result<bool> {
    let app = project_root.join("Pemia.app");
    let resources = app.join("Contents/Resources");
    let dylib_name = if cfg!(target_os = "macos") {
        "libfoundation.dylib"
    } else if cfg!(target_os = "windows") {
        "foundation.dll"
    } else {
        "libfoundation.so"
    };
    let dylib = project_root.join("target/release").join(dylib_name);
    let shared = foundation::process_lock::get_mfb_root()?
        .join("artifacts")
        .join(dylib_name);
    Ok(dylib.is_file()
        && [
            shared,
            resources.join(dylib_name),
            app.join("Contents/Frameworks").join(dylib_name),
        ]
        .iter()
        .all(|path| !bundle_file_needs_sync(&dylib, path))
        && NATIVE_APP_BUNDLE_RESOURCES.iter().all(|(source, name)| {
            let source = project_root.join(source);
            source.is_file() && !bundle_file_needs_sync(&source, &resources.join(name))
        })
        && app_bundle_changed_bins(project_root, &resources, true).is_empty())
}

fn app_binary_needs_sync(source: &Path, destination: &Path) -> bool {
    if bundle_file_needs_sync(source, destination) {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        // Signing changes bytes but preserves the Mach-O image UUID.
        match (macho_image_ids(source), macho_image_ids(destination)) {
            (Some(source), Some(destination)) => source != destination,
            _ => true,
        }
    }
    #[cfg(not(target_os = "macos"))]
    false
}

#[cfg(target_os = "macos")]
fn macho_image_ids(path: &Path) -> Option<Vec<String>> {
    let output = Command::new("/usr/bin/dwarfdump")
        .arg("--uuid")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut identities = String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .map(|line| {
            let parts = line.strip_prefix("UUID: ")?;
            let (uuid, rest) = parts.split_once(" (")?;
            let (architecture, _) = rest.split_once(") ")?;
            Some(format!("{uuid} {architecture}"))
        })
        .collect::<Option<Vec<_>>>()?;
    identities.sort_unstable();
    (!identities.is_empty()).then_some(identities)
}

fn sync_foundation_dylib_artifact(
    project_root: &Path,
    style: &Style,
    force: bool,
) -> Result<PathBuf> {
    let dylib_name = if cfg!(target_os = "macos") {
        "libfoundation.dylib"
    } else if cfg!(target_os = "windows") {
        "foundation.dll"
    } else {
        "libfoundation.so"
    };

    let target_dylib = project_root.join("target").join("release").join(dylib_name);
    let home_root = foundation::process_lock::get_mfb_root().context("resolve MFB state root")?;
    let artifact_dir = home_root.join("artifacts");
    fs::create_dir_all(&artifact_dir)
        .with_context(|| format!("create artifact dir {}", artifact_dir.display()))?;
    let artifact_dylib = artifact_dir.join(dylib_name);

    if force || !target_dylib.is_file() {
        println!(
            "{}Building foundation dylib (cdylib)...{}",
            style.cyan, style.reset
        );
        let mut command = Command::new("cargo");
        command.args([
            "rustc",
            "--release",
            "--locked",
            "-p",
            "foundation",
            "--lib",
            "--crate-type",
            "cdylib",
        ]);
        set_artifact_target(&mut command, project_root);
        let status = command
            .current_dir(project_root)
            .status()
            .context("cargo rustc foundation cdylib failed")?;
        if !status.success() {
            anyhow::bail!(
                "cargo rustc cdylib failed with exit status {:?}",
                status.code()
            );
        }
    }
    if !target_dylib.is_file() {
        anyhow::bail!(
            "cargo build succeeded but foundation dylib is missing: {}",
            target_dylib.display()
        );
    }

    if force || bundle_file_needs_sync(&target_dylib, &artifact_dylib) {
        fs::copy(&target_dylib, &artifact_dylib).with_context(|| {
            format!(
                "copy {} to {}",
                target_dylib.display(),
                artifact_dylib.display()
            )
        })?;
        println!(
            "{}Synced foundation dylib to artifact: {}{}",
            style.green,
            artifact_dylib.display(),
            style.reset
        );
    }

    Ok(target_dylib)
}

fn sync_app_bundle(
    project_root: &Path,
    style: &Style,
    force: bool,
    native_build: bool,
    source_baseline: Option<&[f64]>,
    quiet: bool,
) -> Result<()> {
    if quiet && !native_build && app_artifacts_current(project_root)? {
        return Ok(());
    }
    let _production_lease = foundation::production_lock::acquire_production_lease()
        .context("cannot refresh app artifacts while a production task is active")?;
    let native_bundle = if native_build {
        if force || gui_needs_rebuild(project_root) {
            println!(
                "\n{}{} Building native macOS GUI...{}",
                style.bold, style.cyan, style.reset
            );
            compile_swift_native_host(project_root, style)?;
        }
        Some(native_app_bundle_path(project_root))
    } else {
        None
    };
    let foundation = sync_foundation_dylib_artifact(project_root, style, force)?;

    let app_bundle = project_root.join("Pemia.app");
    let source_bundle = native_bundle.as_deref().unwrap_or(&app_bundle);
    let app_res_dir = source_bundle.join("Contents/Resources");
    if !app_res_dir.is_dir() {
        anyhow::ensure!(!native_build, "built app bundle is missing its Resources");
        return Ok(());
    }
    for directory in [source_bundle, &source_bundle.join("Contents"), &app_res_dir] {
        anyhow::ensure!(
            directory.symlink_metadata()?.is_dir(),
            "App bundle directory must be real: {}",
            directory.display()
        );
    }

    let target_release = project_root.join("target/release");
    let changed_bins =
        app_bundle_changed_bins(project_root, &app_res_dir, source_baseline.is_some());
    let dylib_name = foundation
        .file_name()
        .context("foundation dylib has no filename")?;
    let foundation_paths =
        ["Contents/Resources", "Contents/Frameworks"].map(|dir| Path::new(dir).join(dylib_name));
    let foundation_changed = force
        || foundation_paths
            .iter()
            .any(|path| bundle_file_needs_sync(&foundation, &source_bundle.join(path)));
    let mut resources_changed = false;
    for (source, name) in NATIVE_APP_BUNDLE_RESOURCES {
        let source = project_root.join(source);
        anyhow::ensure!(
            source.is_file(),
            "required App bundle resource is missing: {}",
            source.display()
        );
        resources_changed |= bundle_file_needs_sync(&source, &app_res_dir.join(name));
    }
    if !native_build && changed_bins.is_empty() && !foundation_changed && !resources_changed {
        if !quiet {
            println!("{}App Bundle already current.{}", style.dim, style.reset);
        }
        return Ok(());
    }

    println!(
        "\n{}Syncing binaries to App Bundle...{}",
        style.dim, style.reset
    );
    let staging = tempfile::Builder::new()
        .prefix("mfb-app-staging-")
        .tempdir_in(project_root.join("target"))
        .context("create private App bundle staging directory")?;
    let staged = staging.path().join("Pemia.app");
    let status = Command::new("ditto")
        .arg(source_bundle)
        .arg(&staged)
        .status()?;
    anyhow::ensure!(status.success(), "copy App bundle into staging failed");

    let staged_resources = staged.join("Contents/Resources");
    for bin in &changed_bins {
        let source = target_release.join(bin);
        copy_bundle_file(&source, &staged_resources.join(bin))?;
    }
    if foundation_changed {
        let frameworks = staged.join("Contents/Frameworks");
        fs::create_dir_all(&frameworks)?;
        anyhow::ensure!(
            frameworks.symlink_metadata()?.is_dir(),
            "App Frameworks must be a real directory"
        );
        for path in foundation_paths {
            let destination = staged.join(path);
            copy_bundle_file(&foundation, &destination)?;
            if cfg!(target_os = "macos") {
                let status = Command::new("codesign")
                    .args(["--force", "--sign"])
                    .arg(app_bundle_codesign_identity()?)
                    .arg(&destination)
                    .status()?;
                anyhow::ensure!(
                    status.success(),
                    "codesign failed for {}",
                    destination.display()
                );
            }
        }
    }
    sync_native_app_bundle_resources(project_root, &staged_resources)?;
    sign_app_bundle(project_root, &staged, style, &changed_bins)?;
    verify_app_bundle_signature(&staged)?;
    if let Some(source_baseline) = source_baseline {
        require_current_app_bundle_targets(project_root, source_baseline)?;
    }
    ensure_app_bundle_idle(project_root, &app_bundle)?;
    if native_build {
        anyhow::ensure!(
            !native_bundle_needs_rebuild(project_root, &staged),
            "native GUI inputs changed before publication; rebuild required"
        );
    }

    if let Err(error) = publish_app_bundle(&staged, &app_bundle, verify_app_bundle_signature) {
        let retained = staging.keep();
        return Err(error)
            .with_context(|| format!("App bundle staging retained at {}", retained.display()));
    }

    if foundation_changed {
        println!(
            "{}App Bundle foundation dylib updated.{}",
            style.green, style.reset
        );
    }
    if !changed_bins.is_empty() {
        println!(
            "{}App Bundle updated ({} binary file(s)).{}",
            style.green,
            changed_bins.len(),
            style.reset
        );
    }
    Ok(())
}

fn copy_bundle_file(source: &Path, destination: &Path) -> Result<()> {
    match destination.symlink_metadata() {
        Ok(metadata) => anyhow::ensure!(
            metadata.is_file(),
            "App bundle file must be regular: {}",
            destination.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", destination.display()));
        }
    }
    fs::copy(source, destination)
        .with_context(|| format!("sync {} to {}", source.display(), destination.display()))?;
    Ok(())
}

fn sync_native_app_bundle_resources(project_root: &Path, resources_dir: &Path) -> Result<bool> {
    let mut changed = false;
    for (source, name) in NATIVE_APP_BUNDLE_RESOURCES {
        let src = project_root.join(source);
        let dest = resources_dir.join(name);
        if !src.is_file() {
            anyhow::bail!("required App bundle resource is missing: {}", src.display());
        }
        if bundle_file_needs_sync(&src, &dest) {
            copy_bundle_file(&src, &dest)?;
            changed = true;
        }
    }
    Ok(changed)
}

fn ensure_app_bundle_idle(project_root: &Path, app_bundle: &Path) -> Result<()> {
    let app_bundle = app_bundle
        .canonicalize()
        .unwrap_or_else(|_| app_bundle.to_path_buf());
    let gui = app_bundle.join("Contents/MacOS/Pemia");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let mut requested = std::collections::HashSet::new();
    loop {
        let system = sysinfo::System::new_all().context("inspect running App and helpers")?;
        let mut running = false;
        for (pid, process) in system.processes() {
            if process.exe() == Some(gui.as_path()) {
                running = true;
                if requested.insert(*pid) {
                    let status = Command::new("/usr/bin/notifyutil")
                        .args(["-p", &format!("org.pemia.smart-build.quit-if-idle.{pid}")])
                        .status()
                        .context("request idle App exit")?;
                    anyhow::ensure!(status.success(), "could not request idle App exit");
                }
            } else if process_path_is_under_project(process.exe(), &app_bundle)
                || (process.name() == "mfb-photos-import"
                    && process_belongs_to_project(
                        process,
                        project_root,
                        &process_cmd_joined_lower(process),
                    ))
            {
                anyhow::bail!(
                    "App helper still active; refresh deferred: {}",
                    process.name().to_string_lossy()
                );
            }
        }
        if !running {
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "App is busy or does not support idle exit; refresh deferred"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn verify_app_bundle_signature(bundle: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let status = Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(bundle)
            .status()
            .with_context(|| format!("verify signature of {}", bundle.display()))?;
        anyhow::ensure!(
            status.success(),
            "signature verification failed for {}",
            bundle.display()
        );
    }
    Ok(())
}

fn publish_app_bundle(
    staged: &Path,
    destination: &Path,
    verify_published: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    match destination.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::rename(staged, destination)
                .with_context(|| format!("publish signed App bundle {}", destination.display()))?;
            if let Err(error) = verify_published(destination) {
                fs::rename(destination, staged).with_context(|| {
                    format!("withdraw App bundle after publication failure: {error:#}")
                })?;
                return Err(error);
            }
        }
        Err(error) => return Err(error).context("inspect current App bundle"),
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir(),
                "App destination is not a real directory: {}",
                destination.display()
            );
            swap_app_bundles(staged, destination)
                .context("exchange staged and current App bundles")?;
            // The private staging directory owns the previous bundle until post-publication verification succeeds.
            if let Err(error) = verify_published(destination) {
                swap_app_bundles(staged, destination).with_context(|| {
                    format!("restore previous App bundle after publication failure: {error:#}")
                })?;
                return Err(error);
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn swap_app_bundles(left: &Path, right: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let left = std::ffi::CString::new(left.as_os_str().as_bytes())?;
    let right = std::ffi::CString::new(right.as_os_str().as_bytes())?;
    // Both paths remain occupied, even if publication is interrupted mid-exchange.
    let result = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            left.as_ptr(),
            libc::AT_FDCWD,
            right.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn swap_app_bundles(_left: &Path, _right: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic replacement of an existing macOS App bundle requires macOS",
    ))
}

fn sign_app_bundle(
    project_root: &Path,
    app_bundle: &Path,
    style: &Style,
    changed_bins: &[&str],
) -> Result<()> {
    if !app_bundle.is_dir() {
        return Ok(());
    }

    if !cfg!(target_os = "macos") {
        return Ok(());
    }

    if !command_exists("codesign") {
        anyhow::bail!("codesign not found; cannot seal Pemia.app");
    }

    let entitlements = native_gui_dir(project_root).join("entitlements.plist");
    let app_resources = app_bundle.join("Contents").join("Resources");
    let signing_identity = app_bundle_codesign_identity()?;
    for bin in changed_bins {
        let bundled = app_resources.join(bin);
        if bundled.is_file() {
            let mut command = Command::new("codesign");
            command.arg("--force").arg("--sign").arg(&signing_identity);
            if entitlements.is_file() {
                command.arg("--entitlements").arg(&entitlements);
            }
            let status = command.arg(&bundled).status()?;
            if !status.success() {
                anyhow::bail!("codesign failed for {}", bundled.display());
            }
        }
    }

    let mut command = Command::new("codesign");
    command.arg("--force").arg("--sign").arg(&signing_identity);
    if entitlements.is_file() {
        command.arg("--entitlements").arg(&entitlements);
    }
    let status = command.arg(app_bundle).status()?;

    if !status.success() {
        anyhow::bail!("codesign failed for {}", app_bundle.display());
    }

    println!(
        "{}App Bundle signed with {}.{}",
        style.green, signing_identity, style.reset
    );
    Ok(())
}

/// Resolve the codesign identity to use for the app bundle.
///
/// Priority:
///   1. `CODESIGN_IDENTITY` environment variable (CI / release override)
///   2. `MFB-Dev-Signing` if the certificate is present in the local keychain
fn app_bundle_codesign_identity() -> Result<String> {
    // 1. Explicit env override
    match std::env::var("CODESIGN_IDENTITY") {
        Ok(id) => {
            let id = id.trim().to_owned();
            if !id.is_empty() {
                return Ok(id);
            }
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => anyhow::bail!("CODESIGN_IDENTITY is not valid Unicode: {error}"),
    }
    // 2. MFB-Dev-Signing if the certificate exists in the keychain
    let available = Command::new("/usr/bin/security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("MFB-Dev-Signing"))
        .unwrap_or(false);
    if available {
        return Ok(APP_BUNDLE_CODESIGN_IDENTITY.to_owned());
    }
    anyhow::bail!(concat!(
        "No stable code-signing identity found. Install MFB-Dev-Signing or set ",
        "CODESIGN_IDENTITY explicitly; refusing ad-hoc signing because it invalidates ",
        "persistent Photos Automation grants."
    ))
}

fn macos_deployment_target() -> &'static str {
    option_env!("MACOSX_DEPLOYMENT_TARGET").unwrap_or("15.0")
}

fn stamp_bundle_version(info_path: &Path) -> Result<()> {
    for (key, value) in [
        ("CFBundleShortVersionString", env!("CARGO_PKG_VERSION")),
        ("CFBundleVersion", env!("CARGO_PKG_VERSION")),
        ("LSMinimumSystemVersion", macos_deployment_target()),
    ] {
        let status = Command::new("plutil")
            .args(["-replace", key, "-string", value])
            .arg(info_path)
            .status()
            .with_context(|| format!("set {key} in {}", info_path.display()))?;
        if !status.success() {
            anyhow::bail!("plutil failed setting {key} in {}", info_path.display());
        }
    }
    Ok(())
}

fn sync_bundle_branding(
    native_dir: &Path,
    resources_dir: &Path,
    helper_contents: &Path,
) -> Result<()> {
    let app_info = native_dir.join("Info.plist");
    let output = Command::new("plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&app_info)
        .output()
        .with_context(|| format!("read app branding from {}", app_info.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "plutil failed reading app branding: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let info: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("decode app branding plist")?;
    let string = |key: &str| -> Result<&str> {
        info.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .with_context(|| format!("missing or invalid {key} in {}", app_info.display()))
    };
    let name = string("CFBundleName")?;
    let display_name = if info.get("CFBundleDisplayName").is_some() {
        string("CFBundleDisplayName")?
    } else {
        name
    };
    let icon = string("CFBundleIconFile")?;
    let icon_path = Path::new(icon);
    anyhow::ensure!(
        icon_path
            .file_name()
            .is_some_and(|file| file == icon_path.as_os_str()),
        "CFBundleIconFile must name a resource file"
    );
    let icon_file = if icon_path.extension().is_some() {
        icon_path.to_path_buf()
    } else {
        icon_path.with_extension("icns")
    };
    let helper_resources = helper_contents.join("Resources");
    fs::create_dir_all(&helper_resources).context("create Photos helper Resources dir")?;
    for destination in [
        resources_dir.join(&icon_file),
        helper_resources.join(&icon_file),
    ] {
        fs::copy(native_dir.join(&icon_file), &destination)
            .with_context(|| format!("copy app icon to {}", destination.display()))?;
    }
    let helper_info = helper_contents.join("Info.plist");
    for (key, value) in [
        ("CFBundleName", name),
        ("CFBundleDisplayName", display_name),
        ("CFBundleIconFile", icon),
    ] {
        let status = Command::new("plutil")
            .args(["-replace", key, "-string", value])
            .arg(&helper_info)
            .status()
            .with_context(|| format!("set {key} in {}", helper_info.display()))?;
        if !status.success() {
            anyhow::bail!("plutil failed setting {key} in {}", helper_info.display());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn prepare_native_self_test_bundle(bundle: &Path, root: &Path) -> Result<PathBuf> {
    let contents = root.join("MFB Native Self Test.app/Contents");
    fs::create_dir_all(contents.join("MacOS")).context("create background self-test bundle")?;
    let executable = contents.join("MacOS/Pemia");
    fs::copy(bundle.join("Contents/MacOS/Pemia"), &executable)
        .context("copy native host for background validation")?;
    std::os::unix::fs::symlink(
        fs::canonicalize(bundle.join("Contents/Resources"))?,
        contents.join("Resources"),
    )
    .context("link real bundle resources for background validation")?;
    let info = contents.join("Info.plist");
    fs::copy(bundle.join("Contents/Info.plist"), &info)?;
    // LaunchServices reads this before Swift can change activationPolicy. The production plist stays untouched.
    for args in [
        ["-replace", "LSBackgroundOnly", "-bool", "true"],
        [
            "-replace",
            "CFBundleIdentifier",
            "-string",
            "com.modernformatboost.self-test",
        ],
    ] {
        let status = Command::new("plutil").args(args).arg(&info).status()?;
        anyhow::ensure!(
            status.success(),
            "configure background native self-test bundle"
        );
    }
    Ok(executable)
}

fn run_native_host_self_test(bundle: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        // Preserve the existing build-bundle worker lookup boundary without copying large Rust binaries.
        let root = tempfile::Builder::new()
            .prefix(".native-self-test-")
            .tempdir_in(bundle.parent().context("native bundle has no parent")?)
            .context("create isolated native validation directory")?;
        let executable = prepare_native_self_test_bundle(bundle, root.path())?;
        let qa_bundle = root.path().join("MFB Native Self Test.app");
        let status = Command::new("codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(&qa_bundle)
            .status()
            .context("sign background validation copy")?;
        anyhow::ensure!(
            status.success(),
            "background validation copy signing failed"
        );
        let state = root.path().join("state");
        fs::create_dir(&state)?;
        let status = Command::new(executable)
            .arg("--self-test")
            .env("MFB_HOME_ROOT", &state)
            .env("TMPDIR", &state)
            .env("MFB_LOG_DIR", &state)
            .env("MFB_LOG_DIRECTORY", &state)
            .status()
            .context("background native host --self-test")?;
        anyhow::ensure!(status.success(), "Native host self-test failed");
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bundle;
        anyhow::bail!("Native AppKit validation requires macOS")
    }
}

const NATIVE_LOCALES: [&str; 3] = ["en", "zh-Hans", "ja"];

fn compile_localized_catalogs(native_dir: &Path, resources_dir: &Path) -> Result<()> {
    let mut english_keys = None;
    for locale in NATIVE_LOCALES {
        let source = native_dir.join("Locales").join(format!("{locale}.json"));
        let bytes = fs::read(&source)
            .with_context(|| format!("read localization catalog {}", source.display()))?;
        let catalog: std::collections::BTreeMap<String, String> = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse localization catalog {}", source.display()))?;
        let keys = catalog.into_keys().collect::<Vec<_>>();
        if let Some(english_keys) = &english_keys {
            anyhow::ensure!(
                keys == *english_keys,
                "{locale} localization keys differ from en"
            );
        } else {
            anyhow::ensure!(!keys.is_empty(), "English localization catalog is empty");
            english_keys = Some(keys);
        }

        let output = resources_dir.join(format!("{locale}.lproj/Localizable.strings"));
        let status = Command::new("/usr/bin/plutil")
            .args(["-convert", "binary1", "-o"])
            .arg(&output)
            .arg("--")
            .arg(&source)
            .status()
            .with_context(|| format!("compile localization catalog {}", source.display()))?;
        anyhow::ensure!(status.success(), "plutil failed for {}", source.display());
    }
    Ok(())
}

/// Compile the Swift native host and assemble the macOS .app bundle at
/// `target/release/bundle/macos/Pemia.app`.
///
/// This replaces the former `crates/gui/src-macos/build.sh` shell script.
fn compile_swift_native_host(project_root: &Path, style: &Style) -> Result<()> {
    let input_fingerprint = native_inputs_fingerprint(project_root)?;
    let native_dir = native_gui_dir(project_root);
    let bundle = native_app_bundle_path(project_root);
    let macos_dir = bundle.join("Contents").join("MacOS");
    let resources_dir = bundle.join("Contents").join("Resources");

    // Detect host architecture (arm64 or x86_64)
    let arch_out = Command::new("uname")
        .arg("-m")
        .output()
        .context("uname -m")?;
    let arch = String::from_utf8_lossy(&arch_out.stdout).trim().to_owned();
    match arch.as_str() {
        "arm64" | "x86_64" => {}
        other => anyhow::bail!("Unsupported macOS architecture: {other}"),
    }

    // (Re-)create the bundle skeleton
    if bundle.exists() {
        fs::remove_dir_all(&bundle)
            .with_context(|| format!("remove stale app bundle {}", bundle.display()))?;
    }
    fs::create_dir_all(&macos_dir).context("create bundle MacOS dir")?;
    fs::create_dir_all(&resources_dir).context("create bundle Resources dir")?;

    println!(
        "{}  Compiling Swift native host ({arch})...{}",
        style.cyan, style.reset
    );
    let host_binary = macos_dir.join("Pemia");
    let target_triple = format!("{arch}-apple-macos{}", macos_deployment_target());
    let status = Command::new("xcrun")
        .args([
            "swiftc",
            "-swift-version",
            "5",
            "-O",
            "-target",
            &target_triple,
            "-framework",
            "AppKit",
            "-framework",
            "CoreServices",
            "-framework",
            "UserNotifications",
        ])
        .args(
            NATIVE_HOST_SWIFT_SOURCES
                .iter()
                .map(|name| native_dir.join(name)),
        )
        .arg("-o")
        .arg(&host_binary)
        .status()
        .context("xcrun swiftc")?;
    if !status.success() {
        anyhow::bail!("Swift native host compilation failed");
    }

    let photos_helper = bundle.join("Contents/Helpers/MFB Photos Import.app");
    let helper_macos = photos_helper.join("Contents/MacOS");
    fs::create_dir_all(&helper_macos)?;
    let status = Command::new("xcrun")
        .args([
            "swiftc",
            "-parse-as-library",
            "-swift-version",
            "5",
            "-warnings-as-errors",
            "-O",
            "-target",
            &target_triple,
            "-framework",
            "Photos",
        ])
        .arg(native_dir.join("PhotosImportHelper.swift"))
        .arg("-o")
        .arg(helper_macos.join("mfb-photos-import"))
        .status()
        .context("compile PhotoKit helper")?;
    if !status.success() {
        anyhow::bail!("PhotoKit helper compilation failed");
    }
    let helper_info = photos_helper.join("Contents/Info.plist");
    fs::copy(
        native_dir.join("PhotosImportHelper-Info.plist"),
        &helper_info,
    )?;
    stamp_bundle_version(&helper_info)?;
    sync_bundle_branding(&native_dir, &resources_dir, &photos_helper.join("Contents"))?;
    let status = Command::new("codesign")
        .args(["--force", "--sign"])
        .arg(app_bundle_codesign_identity()?)
        .arg(&photos_helper)
        .status()?;
    if !status.success() {
        anyhow::bail!("PhotoKit helper signing failed");
    }

    // Copy bundle resources
    let info_src = native_dir.join("Info.plist");
    let info_dst = bundle.join("Contents").join("Info.plist");
    fs::copy(&info_src, &info_dst)
        .with_context(|| format!("copy Info.plist to {}", info_dst.display()))?;
    stamp_bundle_version(&info_dst)?;

    let localized_resources = native_dir.join("Resources");
    let status = Command::new("ditto")
        .arg(&localized_resources)
        .arg(&resources_dir)
        .status()
        .with_context(|| {
            format!(
                "copy localized resources from {}",
                localized_resources.display()
            )
        })?;
    if !status.success() {
        anyhow::bail!(
            "ditto failed copying localized resources from {}",
            localized_resources.display()
        );
    }

    compile_localized_catalogs(&native_dir, &resources_dir)?;
    sync_native_app_bundle_resources(project_root, &resources_dir)?;

    // Validate plists
    for plist in [&info_dst, &native_dir.join("entitlements.plist")] {
        if plist.is_file() {
            let s = Command::new("plutil")
                .arg("-lint")
                .arg(plist)
                .status()
                .with_context(|| format!("plutil -lint {}", plist.display()))?;
            if !s.success() {
                anyhow::bail!("plutil -lint failed for {}", plist.display());
            }
        }
    }
    for locale in NATIVE_LOCALES {
        for resource in ["Localizable.strings", "InfoPlist.strings"] {
            let strings = resources_dir.join(format!("{locale}.lproj/{resource}"));
            let status = Command::new("plutil")
                .arg("-lint")
                .arg(&strings)
                .status()
                .with_context(|| format!("plutil -lint {}", strings.display()))?;
            if !status.success() {
                anyhow::bail!("plutil -lint failed for {}", strings.display());
            }
        }
    }

    // Run the real native host under a separate background identity before production signing.
    println!(
        "{}  Running background native host self-test...{}",
        style.cyan, style.reset
    );
    run_native_host_self_test(&bundle)?;
    record_native_build_completion(
        project_root,
        &input_fingerprint,
        &resources_dir.join("native-build-complete.txt"),
    )?;

    println!(
        "{}  Swift native host compiled and assembled.{}",
        style.green, style.reset
    );
    Ok(())
}

/// Map a binary name to its owning crate directory (relative to workspace root).
///
/// # Errors
/// Returns an error when the binary name is not known.
fn bin_name_to_crate_dir(name: &str) -> Result<&'static str> {
    match name {
        "img" => Ok("crates/img"),
        "vid" => Ok("crates/vid"),
        // All dev-crate binaries map to crates/dev.
        "verify"
        | "cache_cleaner"
        | "database_manager"
        | "collect_optimized"
        | "merge_xmp"
        | "icloud_import"
        | "drag_and_drop_processor"
        | "smart_build"
        | "check_all"
        | "install_deps"
        | "ingest_audit"
        | "index_gallery"
        | "session_audit" => Ok("crates/dev"),
        other => anyhow::bail!(
            "unknown binary '{other}'; valid: img, vid, or any dev binary \
             (verify, cache_cleaner, database_manager, collect_optimized, \
             merge_xmp, icloud_import, drag_and_drop_processor, ...)"
        ),
    }
}

fn include_app_bundle_targets(targets: &mut Vec<(&str, String, bool)>) -> Result<()> {
    for &binary in APP_BUNDLE_RESOURCE_BINARIES {
        if !targets.iter().any(|(_, name, _)| name == binary) {
            targets.push((bin_name_to_crate_dir(binary)?, binary.to_owned(), false));
        }
    }
    Ok(())
}

fn app_bundle_source_baseline(project_root: &Path) -> Result<Vec<f64>> {
    APP_BUNDLE_RESOURCE_BINARIES
        .iter()
        .map(|binary| {
            let project = bin_name_to_crate_dir(binary)?;
            Ok(get_newest_binary_source_mtime(
                project_root,
                project,
                binary,
            ))
        })
        .collect()
}

// Cargo's top-level .d is a single Make rule for this exact output. Cargo
// escapes spaces in prerequisites. An unexpected rule format yields no proof.
fn cargo_rule_paths(rule: &str, artifact: &Path) -> Option<Vec<PathBuf>> {
    let target = artifact.to_str()?;
    let rule = rule
        .strip_suffix('\n')
        .unwrap_or(rule)
        .trim_end_matches('\r');
    if rule.contains(['\r', '\n']) {
        return None;
    }
    let rhs = rule
        .strip_prefix(&format!("{target}: "))
        .or_else(|| rule.strip_prefix(&format!("{}: ", target.replace(' ', "\\ "))))?;
    let mut paths = Vec::new();
    let mut word = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                chars.next();
                word.push(' ');
            }
            ' ' | '\t' if !word.is_empty() => paths.push(PathBuf::from(std::mem::take(&mut word))),
            ' ' | '\t' => {}
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        paths.push(PathBuf::from(word));
    }
    Some(paths)
}

// The broad scan includes other executables in path dependencies. For GUI
// publication Cargo has just checked every bundled target. Its freshly emitted
// .d can identify the actual inputs without waiving any source or manifest check.
fn cargo_inputs_current(root: &Path, project: &str, binary: &str) -> Option<bool> {
    let root = root.canonicalize().ok()?;
    let artifact = get_binary_path(&root, binary);
    let binary_meta = artifact.symlink_metadata().ok()?;
    let built = binary_meta.modified().ok()?;
    let depfile = artifact.with_extension("d");
    let dep_meta = depfile.symlink_metadata().ok()?;
    if !binary_meta.is_file() || !dep_meta.is_file() || dep_meta.modified().ok()? < built {
        return None;
    }
    let rule = fs::read_to_string(depfile).ok()?;
    let mut paths = cargo_rule_paths(&rule, &artifact)?;
    let entry = if project == "crates/dev" {
        root.join(project)
            .join("src/bin")
            .join(format!("{binary}.rs"))
    } else {
        root.join(project).join("src/main.rs")
    };
    if !paths.contains(&entry) {
        return None;
    }
    // Cargo omits manifests and configuration files from exported dep-info.
    paths.extend([root.join("Cargo.toml"), root.join("Cargo.lock")]);
    for dir in std::iter::once(project)
        .chain(direct_workspace_dependencies(project).iter().copied())
        .chain(std::iter::once("vendor/jxl-jbr"))
    {
        paths.push(root.join(dir).join("Cargo.toml"));
        let script = root.join(dir).join("build.rs");
        if script.try_exists().ok()? {
            paths.push(script);
        }
    }
    for config in [RUST_TOOLCHAIN_FILE, ".cargo/config.toml", ".cargo/config"] {
        let config = root.join(config);
        if config.try_exists().ok()? {
            paths.push(config);
        }
    }
    for input in paths {
        // Never accept a different checkout's same-name target or a missing
        // prerequisite; only make a narrower claim for files in this workspace.
        if !input.is_absolute() {
            return None;
        }
        let input = input.canonicalize().ok()?;
        if !input.starts_with(&root) {
            return None;
        }
        let meta = fs::metadata(input).ok()?;
        if !meta.is_file() || meta.modified().ok()? > built {
            return Some(false);
        }
    }
    Some(true)
}

fn require_current_app_bundle_targets(project_root: &Path, baseline: &[f64]) -> Result<()> {
    let current = app_bundle_source_baseline(project_root)?;
    anyhow::ensure!(
        current == baseline,
        "App sources changed during this build; run Smart Build again"
    );
    for (&binary, source_mtime) in APP_BUNDLE_RESOURCE_BINARIES.iter().zip(current) {
        let artifact = get_binary_path(project_root, binary);
        anyhow::ensure!(
            artifact.is_file()
                && (get_mtime(&artifact) >= source_mtime
                    || cargo_inputs_current(project_root, bin_name_to_crate_dir(binary)?, binary)
                        == Some(true)),
            "App publication requires a current {binary} binary; run Smart Build again"
        );
    }
    Ok(())
}

fn process_cmd_joined_lower(process: &sysinfo::Process) -> String {
    process
        .cmd()
        .iter()
        .map(|arg| arg.to_string_lossy().to_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

fn process_path_is_under_project(path: Option<&Path>, project_root: &Path) -> bool {
    path.is_some_and(|path| path.starts_with(project_root))
}

fn command_mentions_project(cmd_joined: &str, project_root: &Path) -> bool {
    let root = project_root.to_string_lossy().to_lowercase();
    cmd_joined.contains(root.as_str())
}

fn process_belongs_to_project(
    process: &sysinfo::Process,
    project_root: &Path,
    cmd_joined: &str,
) -> bool {
    process_path_is_under_project(process.exe(), project_root)
        || process_path_is_under_project(process.cwd(), project_root)
        || command_mentions_project(cmd_joined, project_root)
}

fn main() -> Result<()> {
    let mut args = Args::parse();
    let _ = setup_logger("mfb.smart_build");
    let project_root = get_project_root()?;
    let style = Style::current();

    // Keep patch cycles incremental; callers who need a clean rebuild opt into --force.
    if args.patch {
        args.rust_only = true;
        args.verbose = true;
        println!(
            "{}{}[patch mode]{} incremental + rust-only + verbose",
            style.cyan, style.bold, style.reset
        );
    }

    if args.update {
        perform_updates(&project_root, &style, args.force)?;
        let home_root =
            foundation::process_lock::get_mfb_root().context("resolve MFB state root")?;
        let cache_file = home_root.join(".last_tool_refresh");
        if let Some(parent) = cache_file.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create update cache directory {}", parent.display()))?;
        }
        std::fs::write(&cache_file, "done")
            .with_context(|| format!("write update cache marker {}", cache_file.display()))?;
    }

    // --sync: skip compilation entirely, just push current target/release binaries into .app.
    if args.sync {
        println!(
            "{}{}[sync mode]{} Syncing binaries to app bundle (no build).",
            style.cyan, style.bold, style.reset
        );
        sync_app_bundle(&project_root, &style, args.force, false, None, false)?;
        return Ok(());
    }

    let mut targets_to_build: Vec<(&str, String, bool)> = Vec::new();
    if args.all {
        // Select every bundled tool. For App publication Cargo checks the whole selection incrementally.
        for binary_name in APP_BUNDLE_RESOURCE_BINARIES {
            let crate_dir = bin_name_to_crate_dir(binary_name)?;
            targets_to_build.push((crate_dir, (*binary_name).to_string(), false));
        }
    } else if let Some(ref bin_name) = args.bin {
        // --bin <name>: resolve the binary to its owning crate.
        let crate_dir = bin_name_to_crate_dir(bin_name).with_context(|| {
            format!("unknown binary '{bin_name}'; valid values: img, vid, or any dev binary")
        })?;
        targets_to_build.push((crate_dir, bin_name.clone(), false));
    } else {
        if args.img {
            targets_to_build.push(("crates/img", "img".to_string(), false));
        }
        if args.vid {
            targets_to_build.push(("crates/vid", "vid".to_string(), false));
        }
        if args.verify {
            targets_to_build.push(("crates/dev", "verify".to_string(), false));
        }
    }

    if targets_to_build.is_empty() {
        targets_to_build.push(("crates/img", "img".to_string(), false));
        targets_to_build.push(("crates/vid", "vid".to_string(), false));
        targets_to_build.push(("crates/dev", "verify".to_string(), false));
        targets_to_build.push(("crates/dev", "drag_and_drop_processor".to_string(), false));
    }

    let wants_gui = args.wants_app_build();
    if wants_gui {
        include_app_bundle_targets(&mut targets_to_build)?;
    }

    if quiet_can_skip(&args, &project_root, &targets_to_build) {
        return Ok(());
    }
    let app_sources = wants_gui
        .then(|| app_bundle_source_baseline(&project_root))
        .transpose()?;

    let quiet_app_check = args.quiet_app_check();
    if !quiet_app_check {
        println!();
        println!(
            "{}{}{} Smart Build System v{} (Rust Edition){}",
            style.cyan,
            style.bold,
            pick_symbol("📦", "[BUILD]"),
            env!("CARGO_PKG_VERSION"),
            style.reset
        );
        println!(
            "{}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━{}",
            style.dim, style.reset
        );
        println!(
            "{}Building:{} {}{}{}\n",
            style.cyan,
            style.reset,
            style.bold,
            targets_to_build
                .iter()
                .map(|(_, binary_name, _)| binary_name.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            style.reset
        );
    }

    if args.clean {
        println!("{}Cleaning build artifacts...{}", style.yellow, style.reset);
        let targets = APP_BUNDLE_RESOURCE_BINARIES.to_vec();
        clean_old_binaries(&project_root, &targets, style)?;
        for (project_dir, _, _) in &targets_to_build {
            let pkg = project_dir.strip_prefix("crates/").unwrap_or(project_dir);
            let _ = Command::new("cargo")
                .args(["clean", "-p", pkg, "--release"])
                .current_dir(&project_root)
                .status();
        }
        let _ = Command::new("cargo")
            .args(["clean", "-p", "foundation", "--release"])
            .current_dir(&project_root)
            .status();
        println!();
        clean_with_kondo(&project_root, style)?;
    }

    let mut rebuilt = 0;
    let mut skipped = 0;
    let mut failed = 0;

    let mut pending_projects = Vec::new();
    for (project_dir, binary_name, build_all_bins) in &targets_to_build {
        let (action, reason) =
            selected_build_action(&project_root, project_dir, binary_name, &args);

        if action == "skip" {
            println!(
                "[OK] {}{}{} {}(up-to-date){}",
                style.bold, binary_name, style.reset, style.dim, style.reset
            );
            skipped += 1;
        } else {
            if !quiet_app_check {
                let label = if action == "check" {
                    "[CHECK]"
                } else {
                    "[BUILD]"
                };
                println!(
                    "{label} {}{}{} {}({}){}",
                    style.bold, binary_name, style.reset, style.dim, reason, style.reset
                );
            }
            pending_projects.push((*project_dir, binary_name.clone(), *build_all_bins));
        }
    }

    if pending_projects.len() > 1
        && pending_projects
            .iter()
            .all(|(_, _, build_all_bins)| !build_all_bins)
    {
        if let Some(changed) =
            build_workspace_projects(&project_root, &pending_projects, &args, style)?
        {
            for (_, binary_name, _) in &pending_projects {
                if !wants_gui || changed.contains(binary_name) {
                    println!(
                        "[OK] {}{}{} - compiled",
                        style.bold, binary_name, style.reset
                    );
                    rebuilt += 1;
                } else {
                    if !quiet_app_check {
                        println!(
                            "[OK] {}{}{} (Cargo up-to-date)",
                            style.bold, binary_name, style.reset
                        );
                    }
                    skipped += 1;
                }
            }
        } else {
            failed += pending_projects.len();
        }
    } else {
        for (project_dir, binary_name, build_all_bins) in &pending_projects {
            if build_project(
                &project_root,
                project_dir,
                binary_name,
                *build_all_bins,
                &args,
                style,
            )? {
                println!(
                    "[OK] {}{}{} - compiled",
                    style.bold, binary_name, style.reset
                );
                rebuilt += 1;
            } else {
                failed += 1;
            }
        }
    }

    if !quiet_app_check || failed > 0 || rebuilt > 0 {
        println!(
            "\n{}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━{}",
            style.dim, style.reset
        );
    }

    if failed > 0 {
        println!(
            "{}Build failed: {} project(s){}",
            style.red, failed, style.reset
        );
        std::process::exit(1);
    }

    // Build the GUI only when its own native inputs changed. Running it after
    // native compilation ensures the generated app receives the current bundled
    // binaries during the following sync step.
    if let Some(source_baseline) = app_sources.as_deref() {
        require_current_app_bundle_targets(&project_root, source_baseline)?;
    }
    let publish_gui = wants_gui
        && (args.force || gui_needs_rebuild(&project_root) || gui_needs_publication(&project_root));
    if publish_gui {
        sync_app_bundle(
            &project_root,
            &style,
            args.force,
            true,
            app_sources.as_deref(),
            false,
        )?;
    } else if wants_gui && !quiet_app_check {
        println!("[OK] native GUI host up-to-date");
    }

    if rebuilt == 0 && !quiet_app_check {
        println!(
            "{}OK: All binaries up-to-date (skipped {}){}",
            style.green, skipped, style.reset
        );
    } else if rebuilt > 0 {
        println!(
            "{}OK: Built {}, skipped {}{}",
            style.green, rebuilt, skipped, style.reset
        );
    }

    if args.verbose || rebuilt > 0 {
        println!("\n{}Binary info:{}", style.bold, style.reset);
        for bin in APP_BUNDLE_RESOURCE_BINARIES {
            let p = get_binary_path(&project_root, bin);
            if p.is_file() {
                match fs::metadata(&p) {
                    Ok(meta) => {
                        let sz_mb = (meta.len() as f64) / (1024.0 * 1024.0);
                        match meta.modified() {
                            Ok(modified) => {
                                let datetime: chrono::DateTime<chrono::Local> = modified.into();
                                let mtime_str = datetime.format("%Y-%m-%d %H:%M").to_string();
                                println!(
                                    "  {}{}{}: {:.1}M, {}",
                                    style.bold, bin, style.reset, sz_mb, mtime_str
                                );
                            }
                            Err(_err) => {}
                        }
                    }
                    Err(_err) => {}
                }
            }
        }
    }

    if !publish_gui {
        sync_app_bundle(
            &project_root,
            &style,
            args.force,
            false,
            app_sources.as_deref(),
            args.quiet_app_check(),
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_native_fixture(root: &Path) -> Result<()> {
        let marker =
            native_app_bundle_path(root).join("Contents/Resources/native-build-complete.txt");
        fs::write(marker, native_inputs_fingerprint(root)?)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_catalogs_compile_to_strings_and_reject_missing_keys() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("Locales"))?;
        for locale in NATIVE_LOCALES {
            fs::create_dir(root.join(format!("{locale}.lproj")))?;
            fs::write(
                root.join(format!("Locales/{locale}.json")),
                serde_json::to_vec(&serde_json::json!({"status": format!("{locale} 中文 %@")}))?,
            )?;
        }
        compile_localized_catalogs(root, root)?;
        let output = Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-", "--"])
            .arg(root.join("zh-Hans.lproj/Localizable.strings"))
            .output()?;
        assert!(output.status.success());
        let catalog: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(catalog["status"], "zh-Hans 中文 %@");

        fs::write(root.join("Locales/zh-Hans.json"), r#"{"unknown": "value"}"#)?;
        let error = compile_localized_catalogs(root, root).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("zh-Hans localization keys differ")
        );
        Ok(())
    }

    #[test]
    fn sync_rejects_native_build_requests() {
        assert!(Args::try_parse_from(["smart_build", "--sync"]).is_ok());
        for flag in ["--gui", "--all"] {
            let error = Args::try_parse_from(["smart_build", "--sync", flag]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn gui_build_refreshes_every_bundled_tool_before_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let release = root.join("target/release");
        fs::create_dir_all(&release)?;
        let mut targets = vec![("crates/dev", "verify".to_owned(), false)];
        include_app_bundle_targets(&mut targets)?;
        assert_eq!(targets.len(), APP_BUNDLE_RESOURCE_BINARIES.len());
        assert_eq!(
            targets
                .iter()
                .filter(|(_, name, _)| name == "verify")
                .count(),
            1
        );

        let set_mtime = |path: &Path, seconds| {
            fs::OpenOptions::new().write(true).open(path)?.set_times(
                fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
            )
        };
        for (_, name, _) in &targets {
            let binary = release.join(name);
            fs::write(&binary, b"synthetic binary")?;
            set_mtime(&binary, 1_600_000_100)?;
        }
        let source = root.join("crates/foundation/src/lib.rs");
        fs::create_dir_all(source.parent().context("fixture source parent")?)?;
        fs::write(&source, b"// shared state changed")?;
        set_mtime(&source, 1_600_000_000)?;
        let img = root.join("crates/img");
        fs::create_dir_all(img.join("tests"))?;
        fs::write(img.join("Cargo.toml"), b"")?;
        set_mtime(&img.join("Cargo.toml"), 1_600_000_000)?;
        let baseline = app_bundle_source_baseline(root)?;
        let test = img.join("tests/production_matrix.rs");
        fs::write(&test, b"// newer integration test")?;
        set_mtime(&test, 1_600_000_200)?;
        require_current_app_bundle_targets(root, &baseline)?;

        let cache_cleaner = release.join("cache_cleaner");
        set_mtime(&cache_cleaner, 1_599_999_999)?;
        let error = require_current_app_bundle_targets(root, &baseline).unwrap_err();
        assert!(error.to_string().contains("cache_cleaner binary"));
        set_mtime(&cache_cleaner, 1_600_000_100)?;
        require_current_app_bundle_targets(root, &baseline)?;

        fs::remove_file(release.join("merge_xmp"))?;
        let error = require_current_app_bundle_targets(root, &baseline).unwrap_err();
        assert!(error.to_string().contains("merge_xmp binary"));

        fs::write(release.join("merge_xmp"), b"replacement binary")?;
        set_mtime(&source, 1_600_000_001)?;
        let error = require_current_app_bundle_targets(root, &baseline).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("sources changed during this build")
        );
        Ok(())
    }

    #[test]
    fn app_dep_info_distinguishes_sibling_binary_from_actual_release_inputs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?.join("synthetic workspace");
        let write = |rel: &str, contents: &str, age: u64| -> Result<PathBuf> {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().context("fixture directory")?)?;
            fs::write(&path, contents)?;
            fs::File::options().write(true).open(&path)?.set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(age)),
            )?;
            Ok(path)
        };
        for manifest in [
            "Cargo.toml",
            "Cargo.lock",
            "crates/dev/Cargo.toml",
            "crates/foundation/Cargo.toml",
            "crates/img/Cargo.toml",
            "crates/vid/Cargo.toml",
            "vendor/jxl-jbr/Cargo.toml",
        ] {
            write(manifest, "", 100)?;
        }
        let entry = write("crates/dev/src/bin/cache_cleaner.rs", "fn main() {}", 100)?;
        let shared = write("crates/img/src/shared file.rs", "", 100)?;
        write("crates/img/src/fast_img_result.rs", "", 300)?;
        let artifact = write("target/release/cache_cleaner", "binary", 200)?;
        let dep = "target/release/cache_cleaner.d";
        let escape = |path: &Path| path.display().to_string().replace(' ', "\\ ");
        let rule = format!(
            "{}: {} {}\n",
            escape(&artifact),
            escape(&entry),
            escape(&shared)
        );
        let current = || cargo_inputs_current(&root, "crates/dev", "cache_cleaner") == Some(true);
        assert!(!current(), "missing dep-info");
        write(dep, &rule, 199)?;
        assert!(!current(), "old dep-info");
        write(dep, &rule, 400)?;
        assert!(
            get_newest_binary_source_mtime(&root, "crates/dev", "cache_cleaner")
                > get_mtime(&artifact)
        );
        assert!(
            current(),
            "the newer source belongs only to a sibling binary"
        );
        write("Cargo.lock", "", 301)?;
        assert!(!current(), "lockfile newer than executable");
        write("Cargo.lock", "", 100)?;
        write("crates/img/src/shared file.rs", "", 302)?;
        assert!(!current(), "true compiled input is newer");
        fs::remove_file(&shared)?;
        assert!(!current(), "a prerequisite disappeared");
        write("crates/img/src/shared file.rs", "", 100)?;
        write(
            dep,
            &rule.replace(
                &escape(&artifact),
                "/another/workspace/target/release/cache_cleaner",
            ),
            400,
        )?;
        assert!(
            !current(),
            "dep-info for another checkout with the same binary name"
        );
        write(
            dep,
            &format!("{}: {}\n", escape(&artifact), escape(&shared)),
            400,
        )?;
        assert!(!current(), "missing the target's own source");
        Ok(())
    }

    #[test]
    fn incomplete_native_build_cannot_be_reused() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path();
        let binary = root.join("target/release/img");
        fs::create_dir_all(binary.parent().unwrap())?;
        fs::write(binary, b"current")?;
        let targets = [("crates/img", "img".to_owned(), false)];
        let quiet_gui = Args::try_parse_from(["smart_build", "--quiet", "--gui"])?;
        let quiet_all = Args::try_parse_from(["smart_build", "--quiet", "--all"])?;
        let contents = native_app_bundle_path(root).join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::write(contents.join("MacOS/Pemia"), b"partial")?;
        assert!(gui_needs_rebuild(root));
        assert!(!quiet_can_skip(&quiet_gui, root, &targets));
        assert!(!quiet_can_skip(&quiet_all, root, &targets));
        fs::create_dir_all(contents.join("Resources"))?;
        complete_native_fixture(root)?;
        assert!(!gui_needs_rebuild(root));
        assert!(!quiet_can_skip(&quiet_gui, root, &targets));
        assert!(!quiet_can_skip(&quiet_all, root, &targets));
        let published = root.join("Pemia.app/Contents");
        for file in ["MacOS/Pemia", "Resources/native-build-complete.txt"] {
            let destination = published.join(file);
            fs::create_dir_all(destination.parent().unwrap())?;
            fs::copy(contents.join(file), destination)?;
        }
        assert!(!quiet_can_skip(&quiet_gui, root, &targets));
        fs::copy(
            root.join("target/release/img"),
            published.join("Resources/img"),
        )?;
        assert!(!quiet_can_skip(&quiet_gui, root, &targets));
        assert!(!quiet_can_skip(&quiet_all, root, &targets));
        for args in [&quiet_gui, &quiet_all] {
            assert_eq!(
                selected_build_action(root, "crates/img", "img", args),
                ("check", "cargo-fingerprint")
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let input = native_gui_dir(root).join("main.swift");
        fs::create_dir_all(input.parent().unwrap())?;
        fs::write(input, "changed")?;
        assert!(gui_needs_rebuild(root));
        assert!(!quiet_can_skip(&quiet_gui, root, &targets));
        assert!(!quiet_can_skip(&quiet_all, root, &targets));
        let rust_only = Args::try_parse_from(["smart_build", "--quiet", "--all", "--rust-only"])?;
        assert!(quiet_can_skip(&rust_only, root, &targets));
        Ok(())
    }

    #[test]
    fn native_marker_binds_inputs_across_compilation_and_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let input = native_gui_dir(root).join("main.swift");
        fs::create_dir_all(input.parent().unwrap())?;
        fs::write(&input, "version A")?;
        let contents = native_app_bundle_path(root).join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::create_dir_all(contents.join("Resources"))?;
        fs::write(contents.join("MacOS/Pemia"), "host A")?;
        let marker = contents.join("Resources/native-build-complete.txt");
        let before = native_inputs_fingerprint(root)?;
        fs::write(&input, "version B")?;
        assert!(record_native_build_completion(root, &before, &marker).is_err());
        assert!(!marker.exists());
        // Simulate the old completion marker being written after the source changed.
        fs::write(&marker, "1\n")?;
        assert!(gui_needs_rebuild(root));
        fs::write(&marker, &before)?;
        assert!(gui_needs_rebuild(root));
        let current = native_inputs_fingerprint(root)?;
        record_native_build_completion(root, &current, &marker)?;
        assert!(!gui_needs_rebuild(root));
        fs::write(native_gui_dir(root).join("unrelated.tmp"), "not an input")?;
        assert!(!gui_needs_rebuild(root));
        let staged = root.join("staged.app");
        fs::create_dir_all(staged.join("Contents/MacOS"))?;
        fs::create_dir_all(staged.join("Contents/Resources"))?;
        fs::write(staged.join("Contents/MacOS/Pemia"), "host A")?;
        fs::write(
            staged.join("Contents/Resources/native-build-complete.txt"),
            &before,
        )?;
        assert!(
            native_bundle_needs_rebuild(root, &staged),
            "staged marker must match inputs"
        );
        fs::write(&input, "version C")?;
        assert!(
            gui_needs_rebuild(root),
            "publication must reject a stale host"
        );
        Ok(())
    }

    #[test]
    fn completed_native_assembly_can_retry_publication_without_rebuild() -> Result<()> {
        let root = tempfile::tempdir()?;
        let assembled = native_app_bundle_path(root.path()).join("Contents");
        let published = root.path().join("Pemia.app/Contents");
        for dir in [&assembled, &published] {
            fs::create_dir_all(dir.join("MacOS"))?;
            fs::create_dir_all(dir.join("Resources"))?;
            fs::write(dir.join("MacOS/Pemia"), b"host")?;
        }
        let marker = "Resources/native-build-complete.txt";
        complete_native_fixture(root.path())?;
        assert!(!gui_needs_rebuild(root.path()));
        assert!(gui_needs_publication(root.path()));
        fs::copy(assembled.join(marker), published.join(marker))?;
        assert!(!gui_needs_publication(root.path()));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn app_binary_changes_publish_with_an_unchanged_native_host() -> Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path();
        let assembled = native_app_bundle_path(project).join("Contents");
        let published = project.join("Pemia.app/Contents");
        for directory in [&assembled, &published] {
            fs::create_dir_all(directory.join("MacOS"))?;
            fs::create_dir_all(directory.join("Resources"))?;
            fs::write(directory.join("MacOS/Pemia"), b"same native host")?;
        }
        let marker = "Resources/native-build-complete.txt";
        complete_native_fixture(project)?;
        fs::copy(assembled.join(marker), published.join(marker))?;
        let release = project.join("target/release/img");
        let resources = published.join("Resources");
        let bundled = resources.join("img");
        fs::copy("/usr/bin/true", &release)?;
        fs::copy("/usr/bin/false", &bundled)?;
        assert!(!gui_needs_rebuild(project));
        assert!(!gui_needs_publication(project));
        assert!(!bundle_file_needs_sync(&release, &bundled));
        assert_eq!(app_bundle_changed_bins(project, &resources, true), ["img"]);
        fs::copy(&release, &bundled)?;
        assert!(app_bundle_changed_bins(project, &resources, true).is_empty());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn app_publication_rolls_back_and_releases_its_private_staging_copy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let staged = root.path().join("staged.app");
        let live = root.path().join("live.app");
        for (path, content) in [(&staged, "new"), (&live, "old")] {
            fs::create_dir(path)?;
            fs::write(path.join("fixture"), content)?;
        }

        let failed = publish_app_bundle(&staged, &live, |bundle| {
            assert_eq!(fs::read_to_string(bundle.join("fixture"))?, "new");
            anyhow::bail!("synthetic signature rejection")
        });
        assert!(
            failed
                .unwrap_err()
                .to_string()
                .contains("synthetic signature rejection")
        );
        assert_eq!(fs::read_to_string(live.join("fixture"))?, "old");
        assert_eq!(fs::read_to_string(staged.join("fixture"))?, "new");
        assert_eq!(fs::read_dir(root.path())?.count(), 2);

        publish_app_bundle(&staged, &live, |_| Ok(()))?;
        assert_eq!(fs::read_to_string(live.join("fixture"))?, "new");
        assert_eq!(fs::read_to_string(staged.join("fixture"))?, "old");
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn app_bundle_sync_does_not_follow_destination_symlinks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("new");
        let original = root.path().join("outside");
        let destination = root.path().join("destination");
        fs::write(&source, b"new")?;
        fs::write(&original, b"preserve")?;
        std::os::unix::fs::symlink(&original, &destination)?;
        assert!(copy_bundle_file(&source, &destination).is_err());
        assert_eq!(fs::read(&original)?, b"preserve");
        Ok(())
    }

    #[test]
    fn test_decide_build_action_force() {
        let tempdir = tempfile::tempdir().unwrap();
        // Since we pass force = true, decide_build_action should always return
        // ("rebuild", "force")
        let (action, reason) = decide_build_action(tempdir.path(), "crates/img", "img", true);
        assert_eq!(action, "rebuild");
        assert_eq!(reason, "force");
    }

    #[test]
    fn test_decide_build_action_missing() {
        let tempdir = tempfile::tempdir().unwrap();
        // The binary doesn't exist, so decide_build_action should return ("rebuild",
        // "binary-missing")
        let (action, reason) = decide_build_action(tempdir.path(), "crates/img", "img", false);
        assert_eq!(action, "rebuild");
        assert_eq!(reason, "binary-missing");
    }

    #[test]
    fn test_img_source_inputs_include_foundation_dependency() -> Result<()> {
        for source in [
            "crates/foundation/src/lib.rs",
            "vendor/jxl-jbr/src/reconstruct.rs",
        ] {
            let tempdir = tempfile::tempdir()?;
            let root = tempdir.path();
            let binary = root.join("target/release/img");
            fs::create_dir_all(binary.parent().unwrap())?;
            fs::write(&binary, b"img")?;

            std::thread::sleep(std::time::Duration::from_millis(20));
            let dependency = root.join(source);
            fs::create_dir_all(dependency.parent().unwrap())?;
            fs::write(dependency, "pub fn changed() {}")?;

            let (action, reason) = decide_build_action(root, "crates/img", "img", false);
            assert_eq!((action, reason), ("rebuild", "source-newer"));
        }
        Ok(())
    }

    #[test]
    fn test_img_source_inputs_exclude_dev_only_vid_dependency() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path();
        let binary = root.join("target/release/img");
        fs::create_dir_all(binary.parent().unwrap())?;
        fs::write(&binary, b"img")?;

        std::thread::sleep(std::time::Duration::from_millis(20));
        let dev_dependency = root.join("crates/vid/src/lib.rs");
        fs::create_dir_all(dev_dependency.parent().unwrap())?;
        fs::write(dev_dependency, "pub fn changed() {}")?;

        let (action, reason) = decide_build_action(root, "crates/img", "img", false);
        assert_eq!((action, reason), ("skip", ""));
        Ok(())
    }

    #[test]
    fn test_source_scan_skips_node_modules() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path();
        let binary = root.join("target/release/verify");
        fs::create_dir_all(binary.parent().unwrap())?;
        fs::write(&binary, b"verify")?;

        std::thread::sleep(std::time::Duration::from_millis(20));
        let ignored = root.join("crates/gui/node_modules/pkg/index.js");
        fs::create_dir_all(ignored.parent().unwrap())?;
        fs::write(ignored, "export default 'ignored';")?;

        let (action, reason) = decide_build_action(root, "crates/dev", "verify", false);
        assert_eq!((action, reason), ("skip", ""));
        Ok(())
    }

    #[test]
    fn test_dev_binary_source_scan_ignores_unrelated_bins() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path();
        let binary = root.join("target/release/drag_and_drop_processor");
        fs::create_dir_all(binary.parent().unwrap())?;
        fs::write(&binary, b"launcher")?;

        std::thread::sleep(std::time::Duration::from_millis(20));
        let unrelated_bin = root.join("crates/dev/src/bin/verify.rs");
        fs::create_dir_all(unrelated_bin.parent().unwrap())?;
        fs::write(unrelated_bin, "fn main() {}")?;

        let (action, reason) =
            decide_build_action(root, "crates/dev", "drag_and_drop_processor", false);
        assert_eq!((action, reason), ("skip", ""));
        Ok(())
    }

    #[test]
    fn test_toolchain_name_from_cargo_path_matches_python_helper() {
        let cargo = Path::new("/tmp/rustup/toolchains/nightly-test/bin/cargo");
        assert_eq!(
            toolchain_name_from_cargo_path(cargo),
            Some("nightly-test".to_string())
        );
        assert_eq!(
            toolchain_name_from_cargo_path(Path::new("/usr/bin/cargo")),
            None
        );
    }

    #[test]
    fn test_default_app_bundle_codesign_identity_is_stable() {
        assert_eq!(APP_BUNDLE_CODESIGN_IDENTITY, "MFB-Dev-Signing");
        assert_ne!(APP_BUNDLE_CODESIGN_IDENTITY, "-");
    }

    #[test]
    fn test_app_bundle_resource_binaries_include_terminal_processor() {
        assert!(APP_BUNDLE_RESOURCE_BINARIES.contains(&"drag_and_drop_processor"));
    }

    #[test]
    fn test_bundle_file_needs_sync_detects_missing_and_current_files() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let src = tempdir.path().join("source");
        let dest = tempdir.path().join("dest");
        fs::write(&src, b"compiled binary")?;

        assert!(bundle_file_needs_sync(&src, &dest));
        fs::copy(&src, &dest)?;
        assert!(!bundle_file_needs_sync(&src, &dest));

        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&src, b"new compiled binary")?;
        assert!(bundle_file_needs_sync(&src, &dest));
        Ok(())
    }

    #[test]
    fn test_bundle_file_needs_sync_ignores_code_signature_size_delta() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let src = tempdir.path().join("source");
        let dest = tempdir.path().join("dest");
        fs::write(&src, b"compiled binary")?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&dest, b"compiled binary plus code signature")?;

        assert!(!bundle_file_needs_sync(&src, &dest));
        Ok(())
    }

    #[test]
    fn parent_and_nested_helper_declare_photos_usage() {
        for plist in [
            include_str!("../../../gui/src-macos/Info.plist"),
            include_str!("../../../gui/src-macos/PhotosImportHelper-Info.plist"),
        ] {
            assert!(plist.contains("<key>NSPhotoLibraryUsageDescription</key>"));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_validation_uses_private_background_identity_and_shared_resources() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("production.app");
        let contents = source.join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::create_dir(contents.join("Resources"))?;
        fs::write(contents.join("MacOS/Pemia"), b"native host fixture")?;
        fs::write(contents.join("Resources/img"), b"shared worker fixture")?;
        let production_info = include_bytes!("../../../gui/src-macos/Info.plist");
        fs::write(contents.join("Info.plist"), production_info)?;
        let executable = prepare_native_self_test_bundle(&source, &temp.path().join("qa"))?;
        let qa_contents = executable.parent().unwrap().parent().unwrap();
        assert_eq!(fs::read(&executable)?, b"native host fixture");
        assert_eq!(
            fs::canonicalize(qa_contents.join("Resources"))?,
            fs::canonicalize(contents.join("Resources"))?
        );
        assert!(fs::symlink_metadata(qa_contents.join("Resources"))?.is_symlink());
        let output = Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(qa_contents.join("Info.plist"))
            .output()?;
        assert!(output.status.success());
        let info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(info["LSBackgroundOnly"], true);
        assert_eq!(
            info["CFBundleIdentifier"],
            "com.modernformatboost.self-test"
        );
        assert_eq!(fs::read(contents.join("Info.plist"))?, production_info);
        assert_eq!(
            fs::read(contents.join("Resources/img"))?,
            b"shared worker fixture"
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stamp_bundle_version_updates_main_and_helper_templates() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for (name, template) in [
            (
                "main.plist",
                include_str!("../../../gui/src-macos/Info.plist"),
            ),
            (
                "helper.plist",
                include_str!("../../../gui/src-macos/PhotosImportHelper-Info.plist"),
            ),
        ] {
            let path = temp.path().join(name);
            fs::write(&path, template)?;
            stamp_bundle_version(&path)?;
            for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
                let output = Command::new("plutil")
                    .args(["-extract", key, "raw"])
                    .arg(&path)
                    .output()?;
                assert!(output.status.success());
                assert_eq!(
                    String::from_utf8(output.stdout)?.trim(),
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn photos_helper_inherits_parent_name_and_icon_without_changing_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let native_dir = temp.path().join("native");
        let resources = temp.path().join("app/Contents/Resources");
        let helper = temp.path().join("helper/Contents");
        for directory in [&native_dir, &resources, &helper] {
            fs::create_dir_all(directory)?;
        }
        let helper_info = helper.join("Info.plist");
        fs::write(
            &helper_info,
            include_str!("../../../gui/src-macos/PhotosImportHelper-Info.plist"),
        )?;
        for (name, display_name, icon) in [
            ("Pemia", None, "icon"),
            ("MFB & <Next>", Some("MFB Next"), "next.icns"),
        ] {
            let mut parent = serde_json::json!({
                "CFBundleName": name,
                "CFBundleIconFile": icon,
                "CFBundleIdentifier": "com.modernformatboost.app",
            });
            if let Some(display_name) = display_name {
                parent["CFBundleDisplayName"] = display_name.into();
            }
            let parent_bytes = serde_json::to_vec(&parent)?;
            fs::write(native_dir.join("Info.plist"), &parent_bytes)?;
            let icon_file = if icon.ends_with(".icns") {
                icon.to_owned()
            } else {
                format!("{icon}.icns")
            };
            fs::write(native_dir.join(&icon_file), name.as_bytes())?;
            sync_bundle_branding(&native_dir, &resources, &helper)?;
            let output = Command::new("plutil")
                .args(["-convert", "json", "-o", "-"])
                .arg(&helper_info)
                .output()?;
            assert!(output.status.success());
            let helper_info: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(helper_info["CFBundleName"], name);
            assert_eq!(
                helper_info["CFBundleDisplayName"],
                display_name.unwrap_or(name)
            );
            assert_eq!(helper_info["CFBundleIconFile"], icon);
            assert_eq!(
                helper_info["CFBundleIdentifier"],
                "com.modernformatboost.photos-import"
            );
            assert_eq!(helper_info["CFBundleExecutable"], "mfb-photos-import");
            assert_eq!(fs::read(native_dir.join("Info.plist"))?, parent_bytes);
            for directory in [&resources, &helper.join("Resources")] {
                assert_eq!(fs::read(directory.join(&icon_file))?, name.as_bytes());
            }
        }
        fs::write(
            native_dir.join("Info.plist"),
            br#"{"CFBundleName":"MFB","CFBundleIconFile":"../outside.icns"}"#,
        )?;
        assert!(sync_bundle_branding(&native_dir, &resources, &helper).is_err());
        Ok(())
    }

    #[test]
    fn artifact_builds_override_inherited_cargo_target_directory() {
        let root = Path::new("/tmp/mfb");
        for operation in ["build", "rustc"] {
            let mut command = Command::new("cargo");
            command
                .arg(operation)
                .env("CARGO_TARGET_DIR", "/tmp/shared-cache");
            set_artifact_target(&mut command, root);
            let args = command.get_args().collect::<Vec<_>>();
            assert_eq!(args[args.len() - 2], "--target-dir");
            assert_eq!(args[args.len() - 1], root.join("target"));
        }
    }

    #[test]
    fn test_native_app_bundle_path_matches_workspace_root_target() {
        let project_root = Path::new("/tmp/mfb");
        assert_eq!(
            native_app_bundle_path(project_root),
            Path::new("/tmp/mfb")
                .join("target")
                .join("release")
                .join("bundle")
                .join("macos")
                .join("Pemia.app")
        );
    }

    #[test]
    fn native_app_bundle_copies_required_resources() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path();
        let resources = root.join("Resources");
        fs::create_dir(&resources)?;
        for &(source, name) in NATIVE_APP_BUNDLE_RESOURCES {
            let path = root.join(source);
            fs::create_dir_all(path.parent().context("fixture resource parent")?)?;
            fs::write(path, name)?;
        }

        assert!(sync_native_app_bundle_resources(root, &resources)?);
        for &(_, name) in NATIVE_APP_BUNDLE_RESOURCES {
            assert_eq!(fs::read_to_string(resources.join(name))?, name);
        }
        assert!(!sync_native_app_bundle_resources(root, &resources)?);
        Ok(())
    }

    #[test]
    fn gui_rebuild_ignores_unrelated_dev_binary_sources() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let root = tempdir.path();
        let native_source = root.join("crates/gui/src-macos/main.swift");
        fs::create_dir_all(native_source.parent().unwrap())?;
        fs::write(&native_source, "import AppKit")?;

        std::thread::sleep(std::time::Duration::from_millis(20));
        let bundle_binary = native_app_bundle_path(root)
            .join("Contents")
            .join("MacOS")
            .join("Pemia");
        fs::create_dir_all(bundle_binary.parent().unwrap())?;
        fs::write(&bundle_binary, "app")?;
        let resources = native_app_bundle_path(root).join("Contents/Resources");
        fs::create_dir_all(&resources)?;
        complete_native_fixture(root)?;
        assert!(!gui_needs_rebuild(root));

        std::thread::sleep(std::time::Duration::from_millis(20));
        let dev_binary = root.join("crates/dev/src/bin/icloud_import.rs");
        fs::create_dir_all(dev_binary.parent().unwrap())?;
        fs::write(&dev_binary, "fn main() {}")?;
        assert!(!gui_needs_rebuild(root));

        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            root.join("crates/gui/src-macos/PreflightInspector.swift"),
            "import AppKit\n// updated routing inspector",
        )?;
        assert!(gui_needs_rebuild(root));
        Ok(())
    }

    #[test]
    fn test_resolve_rust_toolchain_prefers_explicit_env_toolchain() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let cargo = tempdir.path().join("toolchains/nightly-explicit/bin/cargo");
        fs::create_dir_all(cargo.parent().unwrap())?;
        fs::write(&cargo, "")?;

        let resolved = resolve_rust_toolchain_from(&RustToolchainInput {
            rustup_home: tempdir.path().to_path_buf(),
            rustup_toolchain: Some("nightly-explicit".to_string()),
            rustup_which_cargo: None,
            path_cargo: Some(PathBuf::from("/usr/bin/cargo")),
            prefer: "nightly",
        });

        assert_eq!(resolved.cargo, cargo);
        assert_eq!(resolved.name, Some("nightly-explicit".to_string()));
        Ok(())
    }

    #[test]
    fn test_resolve_rust_toolchain_uses_rustup_which_before_path() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let cargo = tempdir.path().join("toolchains/nightly-rustup/bin/cargo");
        fs::create_dir_all(cargo.parent().unwrap())?;
        fs::write(&cargo, "")?;

        let resolved = resolve_rust_toolchain_from(&RustToolchainInput {
            rustup_home: tempdir.path().join("missing"),
            rustup_toolchain: None,
            rustup_which_cargo: Some(cargo.clone()),
            path_cargo: Some(PathBuf::from("/usr/bin/cargo")),
            prefer: "nightly",
        });

        assert_eq!(resolved.cargo, cargo);
        assert_eq!(resolved.name, Some("nightly-rustup".to_string()));
        Ok(())
    }

    #[test]
    fn test_toolchain_env_prepends_bin_and_sets_rustup_toolchain() {
        let tc = RustToolchain {
            cargo: PathBuf::from("/tmp/rustup/toolchains/nightly-test/bin/cargo"),
            bin_dir: PathBuf::from("/tmp/rustup/toolchains/nightly-test/bin"),
            name: Some("nightly-test".to_string()),
        };
        let env = toolchain_env(&tc);
        assert!(env.iter().any(|(key, value)| {
            *key == "PATH"
                && value
                    .to_string_lossy()
                    .starts_with("/tmp/rustup/toolchains/nightly-test/bin:")
        }));
        assert!(
            env.iter()
                .any(|(key, value)| { *key == "RUSTUP_TOOLCHAIN" && value == "nightly-test" })
        );
    }

    #[test]
    fn test_bin_flag_maps_img_to_crates_img() {
        assert_eq!(bin_name_to_crate_dir("img").unwrap(), "crates/img");
    }

    #[test]
    fn test_bin_flag_maps_vid_to_crates_vid() {
        assert_eq!(bin_name_to_crate_dir("vid").unwrap(), "crates/vid");
    }

    #[test]
    fn test_bin_flag_maps_dev_binaries_to_crates_dev() {
        for bin in &[
            "verify",
            "cache_cleaner",
            "database_manager",
            "drag_and_drop_processor",
        ] {
            assert_eq!(
                bin_name_to_crate_dir(bin).unwrap(),
                "crates/dev",
                "binary '{bin}' should map to crates/dev"
            );
        }
    }

    #[test]
    fn test_bin_flag_rejects_unknown_binary() {
        assert!(
            bin_name_to_crate_dir("not_a_real_binary").is_err(),
            "unknown binary should return Err"
        );
    }
}

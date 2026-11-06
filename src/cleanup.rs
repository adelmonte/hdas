use anyhow::Result;
use owo_colors::OwoColorize;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::Path;

use crate::db::{Database, FileRecord};
use crate::query::format_size;

fn use_color() -> bool {
    std::io::stdout().is_terminal()
}

fn get_path_size(path: &Path) -> u64 {
    if path.is_file() {
        path.metadata().map(|m| m.len()).unwrap_or(0)
    } else if path.is_dir() {
        walkdir::WalkDir::new(path)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    } else {
        0
    }
}

/// Paths that must never be deletion targets: the home directory, every
/// monitored root (e.g. ~/.cache, /etc), the XDG roots under ~/.local, and
/// hdas's own data. A stray database record for one of these would otherwise
/// let clean/clean-orphans remove it wholesale.
pub struct Protected {
    roots: std::collections::HashSet<String>,
    data_dir: String,
}

impl Protected {
    pub fn load() -> Self {
        let mut roots = std::collections::HashSet::new();
        let home = crate::db::get_user_home();
        let home_str = crate::monitor::normalize_path(&home.to_string_lossy());
        roots.insert(home_str.clone());

        if let Ok(config) = crate::config::Config::load() {
            for dir in &config.monitored_dirs {
                let path = if dir.path.starts_with('/') {
                    crate::monitor::normalize_path(&dir.path)
                } else {
                    crate::monitor::normalize_path(&format!("{}/{}", home_str, dir.path))
                };
                if path.ends_with("/.local") {
                    for sub in ["share", "state", "lib"] {
                        roots.insert(format!("{}/{}", path, sub));
                    }
                }
                roots.insert(path);
            }
        }
        let data_dir = crate::monitor::normalize_path(&crate::db::data_dir().to_string_lossy());
        Protected { roots, data_dir }
    }

    /// Why `path` must not be deleted, if it mustn't. Records not in
    /// normalized form ("~/.config/.", "/etc/foo/") came from older monitors
    /// and may name a monitored root or something other than what was written.
    pub fn reason(&self, path: &str) -> Option<&'static str> {
        if crate::monitor::normalize_path(path) != path {
            return Some("malformed record");
        }
        let is_under = |base: &str| path == base || path.starts_with(&format!("{}/", base));
        if self.roots.iter().any(|root| root == path || root.starts_with(&format!("{}/", path))) {
            return Some("monitored root");
        }
        if is_under(&self.data_dir) {
            return Some("hdas data");
        }
        None
    }

    pub fn contains(&self, path: &str) -> bool {
        self.reason(path).is_some()
    }
}

/// Drop records that must not be deleted: protected paths, and paths outside
/// $HOME that an installed package owns (pacman removes those itself, and
/// deleting them would break the package).
pub fn filter_protected(records: Vec<FileRecord>, quiet: bool) -> Vec<FileRecord> {
    let protected = Protected::load();
    let home = crate::db::get_user_home();
    let pm = crate::config::Config::load()
        .ok()
        .and_then(|c| crate::pkgmgr::PkgMgr::resolve_optional(&c).ok().flatten());
    records
        .into_iter()
        .filter(|r| {
            if let Some(reason) = protected.reason(&r.path) {
                if !quiet {
                    eprintln!("Refusing to delete {}: {}", reason, r.path);
                }
                return false;
            }
            if !Path::new(&r.path).starts_with(&home) && Path::new(&r.path).exists() {
                if let Some(owner) = pm.as_ref().and_then(|pm| pm.query_owner(&r.path)) {
                    if !quiet {
                        eprintln!("Refusing to delete {}: owned by installed package {}", r.path, owner);
                    }
                    return false;
                }
            }
            true
        })
        .collect()
}

struct CleanTarget {
    record: FileRecord,
    size: u64,
    is_dir: bool,
    is_symlink: bool,
}

impl CleanTarget {
    fn from_record(record: FileRecord) -> Option<Self> {
        let path = Path::new(&record.path);
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(_) => return None,
        };
        let is_symlink = meta.file_type().is_symlink();
        let is_dir = !is_symlink && path.is_dir();
        let size = if is_symlink { 0 } else { get_path_size(path) };
        Some(CleanTarget { record, size, is_dir, is_symlink })
    }
}

fn display_target(target: &CleanTarget) {
    let color = use_color();
    let type_indicator = if target.is_symlink {
        "link"
    } else if target.is_dir {
        "dir "
    } else {
        "file"
    };
    let size = format_size(target.size);

    if color {
        let type_colored = if target.is_symlink {
            format!("{}", type_indicator.bold())
        } else if target.is_dir {
            format!("{}", type_indicator.yellow())
        } else {
            type_indicator.to_string()
        };
        println!("  [{:>6}] [{}] {}", size.dimmed(), type_colored, target.record.path);
    } else {
        println!("  [{:>6}] [{}] {}", size, type_indicator, target.record.path);
    }
}

fn confirm_prompt() -> Result<bool> {
    let color = use_color();
    if color {
        print!("{}", "Proceed? [y/N]: ".bold());
    } else {
        print!("Proceed? [y/N]: ");
    }
    use std::io::{self, BufRead, Write};
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let response = line.trim().to_lowercase();
    Ok(response == "y" || response == "yes")
}

fn run_deletions<'a>(
    targets: impl Iterator<Item = &'a CleanTarget>,
    json: bool,
) -> (Vec<String>, Vec<CleanError>) {
    let mut deleted_paths = Vec::new();
    let mut errors = Vec::new();

    for target in targets {
        let path = Path::new(&target.record.path);
        let result = if target.is_symlink {
            std::fs::remove_file(path)
        } else if target.is_dir {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };

        match result {
            Ok(_) => {
                if !json {
                    if target.is_symlink {
                        println!("Deleted symlink: {}", target.record.path);
                    } else {
                        println!("Deleted: {}", target.record.path);
                    }
                }
                deleted_paths.push(target.record.path.clone());
            }
            Err(e) => {
                if !json {
                    eprintln!("Error deleting {}: {}", target.record.path, e);
                }
                errors.push(CleanError {
                    path: target.record.path.clone(),
                    error: e.to_string(),
                });
            }
        }
    }

    (deleted_paths, errors)
}

fn print_summary(deleted_count: usize, error_count: usize, records_removed: usize) {
    let color = use_color();
    println!();
    if color {
        let errors_str = if error_count > 0 {
            error_count.to_string().red().to_string()
        } else {
            error_count.to_string()
        };
        println!("Summary: {} deleted, {} errors", deleted_count.to_string().green(), errors_str);
    } else {
        println!("Summary: {} deleted, {} errors", deleted_count, error_count);
    }
    if records_removed > 0 {
        println!("Removed {} database record(s)", records_removed);
    }
}

#[derive(Serialize)]
struct CleanPreview {
    package: Option<String>,
    targets: Vec<CleanTargetInfo>,
    total_size: u64,
    file_count: usize,
    dir_count: usize,
    symlink_count: usize,
}

#[derive(Serialize)]
struct CleanTargetInfo {
    path: String,
    size: u64,
    is_dir: bool,
    is_symlink: bool,
}

#[derive(Serialize)]
struct CleanResult {
    deleted: Vec<String>,
    errors: Vec<CleanError>,
    records_removed: usize,
}

#[derive(Serialize)]
struct CleanError {
    path: String,
    error: String,
}

pub fn clean_package(package: &str, force: bool, dry_run: bool, json: bool) -> Result<()> {
    let db = Database::new()?;
    let records = filter_protected(db.query_package(package)?, json);

    let targets: Vec<_> = records
        .into_iter()
        .filter_map(CleanTarget::from_record)
        .collect();

    if targets.is_empty() {
        if json {
            let result = CleanPreview {
                package: Some(package.to_string()),
                targets: vec![],
                total_size: 0,
                file_count: 0,
                dir_count: 0,
                symlink_count: 0,
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            println!("No existing files found for package: {}", package);
        }
        return Ok(());
    }

    let total_size: u64 = targets.iter().map(|t| t.size).sum();
    let dir_count = targets.iter().filter(|t| t.is_dir).count();
    let symlink_count = targets.iter().filter(|t| t.is_symlink).count();
    let file_count = targets.len() - dir_count - symlink_count;

    if json && dry_run {
        let preview = CleanPreview {
            package: Some(package.to_string()),
            targets: targets.iter().map(|t| CleanTargetInfo {
                path: t.record.path.clone(),
                size: t.size,
                is_dir: t.is_dir,
                is_symlink: t.is_symlink,
            }).collect(),
            total_size,
            file_count,
            dir_count,
            symlink_count,
        };
        println!("{}", serde_json::to_string_pretty(&preview)?);
        return Ok(());
    }

    if !json {
        if dry_run {
            println!("Would delete {} file(s), {} director(ies), {} symlink(s) [{}]:",
                file_count, dir_count, symlink_count, format_size(total_size));
        } else {
            println!("Will delete {} file(s), {} director(ies), {} symlink(s) [{}]:",
                file_count, dir_count, symlink_count, format_size(total_size));
        }

        for target in &targets {
            display_target(target);
        }

        if dry_run {
            println!("\n(dry run - no files were deleted)");
            return Ok(());
        }

        println!();
        if !force && !confirm_prompt()? {
            println!("Aborted.");
            return Ok(());
        }
    }

    let (deleted_paths, errors) = run_deletions(targets.iter(), json);

    let records_removed = if !deleted_paths.is_empty() {
        db.delete_file_records(&deleted_paths)?
    } else {
        0
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&CleanResult {
            deleted: deleted_paths,
            errors,
            records_removed,
        })?);
    } else {
        print_summary(deleted_paths.len(), errors.len(), records_removed);
    }

    Ok(())
}

pub fn clean_orphans(force: bool, dry_run: bool, json: bool) -> Result<()> {
    let db = Database::new()?;
    let orphan_packages = db.get_orphans()?;

    if orphan_packages.is_empty() {
        if json {
            println!("{}", serde_json::to_string_pretty(&CleanResult {
                deleted: vec![],
                errors: vec![],
                records_removed: 0,
            })?);
        } else {
            println!("No orphaned packages found!");
        }
        return Ok(());
    }

    let mut all_targets: Vec<(String, CleanTarget)> = Vec::new();
    let mut pkg_record_counts: Vec<(String, usize)> = Vec::new();
    let mut total_orphan_records: usize = 0;

    for pkg in &orphan_packages {
        let records = filter_protected(db.query_package(pkg)?, json);
        let count = records.len();
        for record in records {
            if let Some(target) = CleanTarget::from_record(record) {
                all_targets.push((pkg.clone(), target));
            }
        }
        if count > 0 {
            pkg_record_counts.push((pkg.clone(), count));
            total_orphan_records += count;
        }
    }

    if all_targets.is_empty() {
        if json {
            let mut records_removed = 0;
            if !dry_run {
                records_removed = db.prune_deleted()?;
            }
            println!("{}", serde_json::to_string_pretty(&CleanResult {
                deleted: vec![],
                errors: vec![],
                records_removed,
            })?);
        } else {
            let color = use_color();
            if pkg_record_counts.is_empty() {
                println!("No existing files from orphaned packages.");
            } else {
                println!("No existing files to delete — all orphan files already removed from disk:");
                for (pkg, count) in &pkg_record_counts {
                    if color {
                        println!("  {} ({} stale record(s))", pkg.yellow(), count);
                    } else {
                        println!("  {} ({} stale record(s))", pkg, count);
                    }
                }
                println!();
            }
            if !dry_run {
                let pruned = db.prune_deleted()?;
                if pruned > 0 {
                    let other = pruned.saturating_sub(total_orphan_records.min(pruned));
                    if total_orphan_records > 0 && other > 0 {
                        println!("Pruned {} stale record(s): {} orphan + {} from installed packages",
                            pruned, total_orphan_records.min(pruned), other);
                    } else {
                        println!("Pruned {} stale record(s)", pruned);
                    }
                }
            }
        }
        return Ok(());
    }

    let total_size: u64 = all_targets.iter().map(|(_, t)| t.size).sum();
    let dir_count = all_targets.iter().filter(|(_, t)| t.is_dir).count();
    let symlink_count = all_targets.iter().filter(|(_, t)| t.is_symlink).count();
    let file_count = all_targets.len() - dir_count - symlink_count;

    if json && dry_run {
        let preview = CleanPreview {
            package: None,
            targets: all_targets.iter().map(|(_, t)| CleanTargetInfo {
                path: t.record.path.clone(),
                size: t.size,
                is_dir: t.is_dir,
                is_symlink: t.is_symlink,
            }).collect(),
            total_size,
            file_count,
            dir_count,
            symlink_count,
        };
        println!("{}", serde_json::to_string_pretty(&preview)?);
        return Ok(());
    }

    if !json {
        if dry_run {
            println!("Would delete {} file(s), {} director(ies), {} symlink(s) from {} orphaned package(s) [{}]:\n",
                file_count, dir_count, symlink_count, orphan_packages.len(), format_size(total_size));
        } else {
            println!("Will delete {} file(s), {} director(ies), {} symlink(s) from {} orphaned package(s) [{}]:\n",
                file_count, dir_count, symlink_count, orphan_packages.len(), format_size(total_size));
        }

        let mut current_pkg = String::new();
        for (pkg, target) in &all_targets {
            if pkg != &current_pkg {
                if !current_pkg.is_empty() {
                    println!();
                }
                println!("{}:", pkg);
                current_pkg = pkg.clone();
            }
            display_target(target);
        }

        if dry_run {
            println!("\n(dry run - no files were deleted)");
            return Ok(());
        }

        println!();
        if !force && !confirm_prompt()? {
            println!("Aborted.");
            return Ok(());
        }
    }

    let (deleted_paths, errors) = run_deletions(all_targets.iter().map(|(_, t)| t), json);

    let records_removed = if !deleted_paths.is_empty() {
        db.delete_file_records(&deleted_paths)?
    } else {
        0
    };

    let also_pruned = db.prune_deleted()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&CleanResult {
            deleted: deleted_paths,
            errors,
            records_removed: records_removed + also_pruned,
        })?);
    } else {
        print_summary(deleted_paths.len(), errors.len(), records_removed);
        if also_pruned > 0 {
            println!("Also pruned {} stale record(s) from installed packages", also_pruned);
        }
    }

    Ok(())
}

#[derive(Serialize)]
struct PruneResult {
    deleted_files: usize,
    excluded_paths: Vec<String>,
    ignored_packages: usize,
    unsafe_paths: Vec<String>,
}

pub fn prune(json: bool) -> Result<()> {
    let db = Database::new()?;
    let config = crate::config::Config::load()?;

    let pruned = db.prune_deleted()?;
    let protected = Protected::load();
    let unsafe_paths = db.prune_unsafe(|p| protected.contains(p))?;
    let excluded = db.prune_excluded(&config.excluded_paths)?;
    let ignored = db.prune_ignored_packages(&config.ignored_packages)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&PruneResult {
            deleted_files: pruned,
            excluded_paths: excluded,
            ignored_packages: ignored,
            unsafe_paths,
        })?);
        return Ok(());
    }

    let color = use_color();

    if pruned > 0 {
        println!("Pruned {} deleted file(s) from database", pruned);
    }

    if !excluded.is_empty() {
        println!("Pruned {} record(s) under excluded paths:", excluded.len());
        for path in &excluded {
            if color {
                println!("  {}", path.dimmed());
            } else {
                println!("  {}", path);
            }
        }
    }

    if ignored > 0 {
        println!("Pruned {} record(s) from ignored packages", ignored);
    }

    if !unsafe_paths.is_empty() {
        println!("Pruned {} record(s) for monitored roots or malformed paths:", unsafe_paths.len());
        for path in &unsafe_paths {
            if color {
                println!("  {}", path.dimmed());
            } else {
                println!("  {}", path);
            }
        }
    }

    if pruned == 0 && excluded.is_empty() && ignored == 0 && unsafe_paths.is_empty() {
        println!("Nothing to prune");
    }

    Ok(())
}

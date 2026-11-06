use anyhow::Result;
use std::fs;
use std::mem::MaybeUninit;
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use libbpf_rs::skel::{SkelBuilder, OpenSkel};
use libbpf_rs::{MapCore, MapFlags, OpenObject};

mod monitor_skel {
    include!(concat!(env!("OUT_DIR"), "/monitor.skel.rs"));
}

use monitor_skel::*;
use crate::sources::Resolved;

const MAX_PATTERNS: usize = 16;
const PATTERN_LEN: usize = 64;
const AT_FDCWD: i32 = -100;

/// Set by the BPF side for successful mkdir and rename targets
const EVENT_CREATED: u32 = 1 << 31;

/// Whether an event could create or modify its path. Read-only opens
/// (file browsers listing directories, previews, `cat`) say nothing about
/// who created a path, so they never claim one.
fn open_writes(flags: u32) -> bool {
    if flags & EVENT_CREATED != 0 {
        return true;
    }
    let flags = flags as i32;
    flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_CREAT != 0
}
// Negative lookups are retried after this long, so a package installed while
// the monitor is running stops resolving as "unknown" without a restart.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);

type PackageCache = RefCell<HashMap<String, (Option<String>, Instant)>>;

fn get_ppid(pid: u32) -> Option<u32> {
    let stat_path = format!("/proc/{}/stat", pid);
    let content = fs::read_to_string(&stat_path).ok()?;
    let last_paren = content.rfind(')')?;
    let after_comm = &content[last_paren + 2..];
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    fields.get(1)?.parse().ok()
}

fn get_exe_path(pid: u32) -> Option<String> {
    let exe_path = format!("/proc/{}/exe", pid);
    fs::read_link(&exe_path).ok().map(|p| {
        let path_str = p.to_string_lossy();
        path_str.trim_end_matches(" (deleted)").to_string()
    })
}

fn query_owner_cached(path: &str, pm: &crate::pkgmgr::PkgMgr, cache: &PackageCache) -> Option<String> {
    if let Some((result, at)) = cache.borrow().get(path) {
        if result.is_some() || at.elapsed() < NEGATIVE_CACHE_TTL {
            return result.clone();
        }
    }

    let result = pm.query_owner(path);

    cache.borrow_mut().insert(path.to_string(), (result.clone(), Instant::now()));
    result
}


#[derive(Clone)]
pub struct PackageInfo {
    pub package: String,
    pub process: String,
    pub via_parent: bool,
    /// Binary path backing the package, for sources that need it to detect removal
    pub path: Option<String>,
}

/// Interpreters whose own package says nothing about which program is running.
/// Matched on the exe basename with any trailing version stripped
/// (python3.12, lua5.4, electron30).
const INTERPRETERS: &[&str] = &[
    "python", "pypy", "perl", "ruby", "node", "nodejs", "bun", "deno",
    "bash", "sh", "dash", "zsh", "ksh", "mksh", "fish",
    "lua", "luajit", "php", "java", "electron", "gjs", "guile", "tclsh", "wish", "Rscript",
];

fn is_interpreter(exe: &str) -> bool {
    let base = exe.rsplit('/').next().unwrap_or(exe);
    let base = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    INTERPRETERS.contains(&base)
}

/// Find the script an interpreter is running from its argv: the first
/// non-option argument. Options that take code inline (-c, -e, -m, --eval)
/// mean there is no script file. Relative paths are resolved against cwd.
fn script_from_argv(args: &[String], cwd: Option<&std::path::Path>) -> Option<String> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-c" | "-e" | "-m" | "-E" | "--eval" | "--print" | "-p" | "-r" => return None,
            "-jar" | "--" => return iter.next().and_then(|a| resolve_script(a, cwd)),
            a if a.starts_with('-') => continue,
            a => return resolve_script(a, cwd),
        }
    }
    None
}

fn resolve_script(arg: &str, cwd: Option<&std::path::Path>) -> Option<String> {
    let path = std::path::Path::new(arg);
    let full = if path.is_absolute() { path.to_path_buf() } else { cwd?.join(path) };
    full.is_file().then(|| full.to_string_lossy().into_owned())
}

fn get_script_path(pid: u32) -> Option<String> {
    let cmdline = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    let args: Vec<String> = cmdline
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    let cwd = fs::read_link(format!("/proc/{}/cwd", pid)).ok();
    script_from_argv(&args, cwd.as_deref())
}

fn resolve_path(path: &str, pm: Option<&crate::pkgmgr::PkgMgr>, cache: &PackageCache, home: &std::path::Path) -> Option<Resolved> {
    if let Some(r) = crate::sources::path_package(path) {
        return Some(r);
    }
    // Nothing under $HOME is packaged (local_package_for_tree covers it), so
    // skip a slow owner query that can only fail
    if std::path::Path::new(path).starts_with(home) {
        return None;
    }
    let package = query_owner_cached(path, pm?, cache)?;
    Some(Resolved { package, path: None })
}

/// Resolve the package for a single process: its sandbox if it runs in one,
/// then the script it runs if its exe is an interpreter and the script is
/// packaged, otherwise the exe itself.
fn package_for_pid(pid: u32, pm: Option<&crate::pkgmgr::PkgMgr>, cache: &PackageCache, home: &std::path::Path) -> Option<Resolved> {
    let exe = get_exe_path(pid)?;
    if let Some(r) = crate::sources::sandbox_package(pid, &exe) {
        return Some(r);
    }
    if is_interpreter(&exe) {
        if let Some(r) = get_script_path(pid).and_then(|s| resolve_path(&s, pm, cache, home)) {
            return Some(r);
        }
    }
    resolve_path(&exe, pm, cache, home)
}

/// Fallback for an unresolved process tree: the first process (starting
/// from `pid`) whose exe, or interpreted script, lives under $HOME.
fn local_package_for_tree(pid: u32, home: &std::path::Path) -> Option<Resolved> {
    let mut current = pid;
    for _ in 0..=10 {
        if let Some(exe) = get_exe_path(current) {
            let target = if is_interpreter(&exe) { get_script_path(current) } else { Some(exe) };
            if let Some(r) = target.and_then(|t| crate::sources::local_package(&t, home)) {
                return Some(r);
            }
        }
        current = match get_ppid(current) {
            Some(p) if p > 1 => p,
            _ => break,
        };
    }
    None
}

fn get_package_for_pid_tree(pid: u32, comm: &str, pm: Option<&crate::pkgmgr::PkgMgr>, cache: &PackageCache, home: &std::path::Path) -> PackageInfo {
    let mut current_pid = pid;
    let mut depth = 0;
    const MAX_DEPTH: u32 = 10;

    if let Some(r) = package_for_pid(pid, pm, cache, home) {
        return PackageInfo {
            package: r.package,
            process: comm.to_string(),
            via_parent: false,
            path: r.path,
        };
    }

    while depth < MAX_DEPTH {
        let ppid = match get_ppid(current_pid) {
            Some(p) if p > 1 => p,
            _ => break,
        };

        if let Some(r) = package_for_pid(ppid, pm, cache, home) {
            let parent_comm = get_comm(ppid).unwrap_or_else(|| "unknown".to_string());
            return PackageInfo {
                package: r.package,
                process: parent_comm,
                via_parent: true,
                path: r.path,
            };
        }

        current_pid = ppid;
        depth += 1;
    }

    PackageInfo {
        package: "unknown".to_string(),
        process: comm.to_string(),
        via_parent: false,
        path: None,
    }
}

fn get_comm(pid: u32) -> Option<String> {
    let comm_path = format!("/proc/{}/comm", pid);
    fs::read_to_string(&comm_path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Lexically normalize an absolute path: drop empty and "." components,
/// resolve "..", and strip any trailing slash. "/home/u/.config/." and
/// "/home/u/.config/" both name ~/.config itself, and must not be recorded
/// as something inside it.
pub fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

pub fn get_tracked_path(
    full_path: &str,
    home: &std::path::Path,
    monitored_dirs: &[crate::config::MonitoredDir],
    default_depth: u32,
) -> Option<String> {
    let normalized = normalize_path(full_path);
    let full_path = normalized.as_str();

    for dir in monitored_dirs {
        if !dir.path.starts_with('/') {
            continue;
        }
        let base = dir.path.trim_end_matches('/');
        let is_under = full_path.len() > base.len()
            && full_path.starts_with(base)
            && full_path[base.len()..].starts_with('/');
        if !is_under {
            continue;
        }
        let depth = dir.depth.unwrap_or(default_depth);
        if depth == 0 {
            return Some(full_path.to_string());
        }
        let after_base = &full_path[base.len()..];
        let tracked_parts: Vec<&str> = after_base
            .split('/')
            .filter(|s| !s.is_empty())
            .take(depth as usize)
            .collect();
        if tracked_parts.is_empty() {
            // The monitored root itself — never attribute (or delete) it
            return None;
        }
        return Some(format!("{}/{}", base, tracked_parts.join("/")));
    }

    let home_str = home.to_string_lossy();
    let relative = std::path::Path::new(full_path)
        .strip_prefix(home)
        .ok()?
        .to_string_lossy()
        .into_owned();

    for dir in monitored_dirs {
        if dir.path.starts_with('/') {
            continue;
        }
        let base = dir.path.trim_matches('/');
        let prefix = format!("{}/", base);
        if !relative.starts_with(&prefix) {
            continue;
        }
        let depth = dir.depth.unwrap_or(default_depth);
        if depth == 0 {
            return Some(full_path.to_string());
        }
        let after_base = &relative[prefix.len()..];
        let parts: Vec<&str> = after_base.split('/').filter(|s| !s.is_empty()).collect();

        let is_xdg_base = base == ".local"
            && parts.first().is_some_and(|s| matches!(*s, "share" | "state" | "lib"));
        if is_xdg_base && parts.len() < 2 {
            // ~/.local/share itself is a shared root, not an app dir
            return None;
        }
        let effective_depth = if is_xdg_base { depth + 1 } else { depth };

        let tracked_parts: Vec<&str> = parts.into_iter().take(effective_depth as usize).collect();
        if tracked_parts.is_empty() {
            // The monitored root itself — never attribute (or delete) it
            return None;
        }
        return Some(format!("{}/{}/{}", home_str, base, tracked_parts.join("/")));
    }
    None
}

/// Build the kernel-side prefix filters from the configured monitored dirs.
/// Home-relative dirs get two patterns: the absolute form (for absolute
/// opens) and the bare relative form (for cwd-relative opens). The match is
/// only a coarse prefix filter — precise filtering happens in userspace.
fn build_kernel_patterns(home: &std::path::Path, monitored_dirs: &[crate::config::MonitoredDir]) -> Vec<String> {
    let home_str = home.to_string_lossy();
    let home_str = home_str.trim_end_matches('/');
    let mut patterns = Vec::new();

    for dir in monitored_dirs {
        if dir.path.starts_with('/') {
            patterns.push(dir.path.trim_end_matches('/').to_string());
        } else {
            let base = dir.path.trim_matches('/');
            patterns.push(format!("{}/{}", home_str, base));
            patterns.push(base.to_string());
        }
    }

    patterns.sort();
    patterns.dedup();
    patterns
}

/// Tracepoint attachment needs tracefs. systemd mounts it at boot, but
/// other init systems often don't, so mount it if no instance is visible.
fn ensure_tracefs() {
    let mounted = ["/sys/kernel/tracing/events", "/sys/kernel/debug/tracing/events"]
        .iter()
        .any(|p| std::path::Path::new(p).is_dir());
    if mounted {
        return;
    }
    match nix::mount::mount(
        Some("tracefs"),
        "/sys/kernel/tracing",
        Some("tracefs"),
        nix::mount::MsFlags::empty(),
        None::<&str>,
    ) {
        Ok(()) => println!("Mounted tracefs at /sys/kernel/tracing"),
        Err(e) => eprintln!("Warning: tracefs is not mounted and mounting it failed: {}", e),
    }
}

pub fn run_monitor(quiet: bool) -> Result<()> {
    let user = crate::db::target_user().ok_or_else(|| {
        anyhow::anyhow!(
            "No user to monitor: pass --user <name> or set HDAS_USER (SUDO_USER also works)"
        )
    })?;
    let config = crate::config::Config::load()?;

    let pm = crate::pkgmgr::PkgMgr::resolve_optional(&config)?;

    println!("HDAS Monitor starting...");
    println!("User: {} ({})", user.name, user.dir.display());
    match &pm {
        Some(pm) => println!("Package manager: {}", pm.name()),
        None => println!("Package manager: none (Nix/Guix store attribution only)"),
    }
    print!("Monitored directories: ");
    for (i, dir) in config.monitored_dirs.iter().enumerate() {
        if i > 0 {
            print!(", ");
        }
        match dir.depth {
            Some(d) => print!("{}(depth={})", dir.path, d),
            None => print!("{}", dir.path),
        }
    }
    println!();
    println!("Ignored processes: {} configured", config.ignored_processes.len());
    println!("Ignored packages: {} configured", config.ignored_packages.len());
    println!("Default tracking depth: {}", config.tracking_depth);
    println!("Process tree walking: enabled");
    println!();

    ensure_tracefs();

    let skel_builder = MonitorSkelBuilder::default();
    let mut open_object = MaybeUninit::<OpenObject>::uninit();
    let open_skel = skel_builder.open(&mut open_object)?;
    let skel = open_skel.load()?;

    let db = crate::db::Database::new()?;
    let home = crate::db::get_user_home();

    // Populate the kernel prefix filter before attaching, so no events
    // arrive while the map is empty.
    let patterns = build_kernel_patterns(&home, &config.monitored_dirs);
    if patterns.len() > MAX_PATTERNS {
        eprintln!(
            "Warning: more than {} kernel filter patterns; these monitored dirs will not be captured: {:?}",
            MAX_PATTERNS,
            &patterns[MAX_PATTERNS..]
        );
    }
    for (i, pattern) in patterns.iter().take(MAX_PATTERNS).enumerate() {
        let mut value = [0u8; PATTERN_LEN];
        let bytes = pattern.as_bytes();
        // Truncation keeps a valid (just less selective) prefix filter
        let n = bytes.len().min(PATTERN_LEN - 1);
        value[..n].copy_from_slice(&bytes[..n]);
        skel.maps.patterns.update(&(i as u32).to_ne_bytes(), &value, MapFlags::ANY)?;
    }

    let _link_openat = skel
        .progs
        .trace_openat
        .attach_tracepoint("syscalls", "sys_enter_openat")
        .map_err(|e| anyhow::anyhow!("attaching to sys_enter_openat failed (is tracefs mounted?): {}", e))?;
    let _link_openat2 = skel
        .progs
        .trace_openat2
        .attach_tracepoint("syscalls", "sys_enter_openat2")?;

    // Legacy mkdir and rename syscalls don't exist on every architecture
    // (arm64 has only the *at forms). Each enter/exit pair attaches together
    // or not at all, so no event is left waiting for an exit never traced.
    let create_progs = [
        ("mkdir", &skel.progs.trace_mkdir, &skel.progs.trace_mkdir_exit),
        ("mkdirat", &skel.progs.trace_mkdirat, &skel.progs.trace_mkdirat_exit),
        ("rename", &skel.progs.trace_rename, &skel.progs.trace_rename_exit),
        ("renameat", &skel.progs.trace_renameat, &skel.progs.trace_renameat_exit),
        ("renameat2", &skel.progs.trace_renameat2, &skel.progs.trace_renameat2_exit),
    ];
    let mut _create_links = Vec::new();
    for (name, enter, exit) in create_progs {
        // Exit first: an enter with no exit would strand pending events
        let attached = exit
            .attach_tracepoint("syscalls", format!("sys_exit_{}", name))
            .and_then(|x| Ok((enter.attach_tracepoint("syscalls", format!("sys_enter_{}", name))?, x)));
        match attached {
            Ok(links) => _create_links.push(links),
            Err(_) => println!("Not tracing {} (no tracepoint on this kernel)", name),
        }
    }

    println!("Monitor running. Press Ctrl+C to stop.");
    println!();

    let monitored_dirs = config.monitored_dirs.clone();
    let tracking_depth = config.tracking_depth;
    let excluded_paths = config.excluded_paths.clone();
    let ignored_processes: std::collections::HashSet<String> = config
        .ignored_processes
        .iter()
        .cloned()
        .collect();
    let ignored_packages = config.ignored_packages.clone();
    let recorded_paths: RefCell<HashMap<String, String>> = RefCell::new(db.get_package_paths().unwrap_or_default());

    let package_cache: PackageCache = RefCell::new(HashMap::new());
    let data_dir = crate::db::data_dir();
    let monitor_pid = std::process::id();

    let perf = libbpf_rs::PerfBufferBuilder::new(&skel.maps.events)
        .sample_cb(move |_cpu, data: &[u8]| {
            if data.len() < std::mem::size_of::<Event>() || data.as_ptr().align_offset(std::mem::align_of::<Event>()) != 0 {
                return;
            }

            let event = unsafe { &*(data.as_ptr() as *const Event) };

            if event.pid == monitor_pid {
                return;
            }

            let comm_len = event.comm.iter().position(|&b| b == 0).unwrap_or(event.comm.len());
            let comm = std::str::from_utf8(&event.comm[..comm_len]).unwrap_or("unknown");

            let name_len = event.filename.iter().position(|&b| b == 0).unwrap_or(event.filename.len());
            let filename = match std::str::from_utf8(&event.filename[..name_len]) {
                Ok(f) if !f.is_empty() => f,
                _ => return,
            };

            let full_path = if filename.starts_with('/') {
                std::path::PathBuf::from(normalize_path(filename))
            } else {
                // Resolve relative opens against the process's actual cwd;
                // dirfd-relative opens can't be resolved, so drop them.
                if event.dfd != AT_FDCWD {
                    return;
                }
                match fs::read_link(format!("/proc/{}/cwd", event.pid)) {
                    Ok(cwd) => std::path::PathBuf::from(normalize_path(&cwd.join(filename).to_string_lossy())),
                    Err(_) => return,
                }
            };

            let full_path_str = full_path.to_string_lossy();

            if full_path.starts_with(&data_dir) || excluded_paths.iter().any(|ex| {
                let base = ex.trim_end_matches('/');
                full_path_str.starts_with(base)
                    && (full_path_str.len() == base.len() || full_path_str[base.len()..].starts_with('/'))
            }) {
                return;
            }

            let tracked_path = match get_tracked_path(&full_path_str, &home, &monitored_dirs, tracking_depth) {
                Some(p) => p,
                None => return,
            };

            // Check DB early — if we already have a known creator, skip entirely.
            // This avoids expensive package manager queries for files we've already seen.
            let path_exists = db.path_exists(&tracked_path);
            if path_exists && db.path_has_known_creator(&tracked_path) {
                return;
            }

            // Also skip early if this open can't set a creator and the path is
            // already tracked (even with unknown creator — read-only opens and
            // ignored procs only update last_accessed)
            let writes = open_writes(event.flags);
            if path_exists && (!writes || ignored_processes.contains(comm)) {
                return;
            }

            // Skip events from our own descendants (package manager queries we
            // spawn open files under /etc). Checked only after path filtering
            // since it costs up to 5 /proc reads.
            let mut ancestor = event.pid;
            for _ in 0..5 {
                match get_ppid(ancestor) {
                    Some(p) if p > 1 => {
                        if p == monitor_pid {
                            return;
                        }
                        ancestor = p;
                    }
                    _ => break,
                }
            }

            // Only now do the expensive package resolution
            let mut pkg_info = get_package_for_pid_tree(event.pid, comm, pm.as_ref(), &package_cache, &home);

            // Package managers never own files under $HOME, and each owner
            // query can take hundreds of milliseconds (pacman -Qo loads its
            // whole database) while events back up in the kernel buffer.
            let owner_pm = pm.as_ref().filter(|_| !full_path.starts_with(&home));

            if let Some(pm) = owner_pm {
                if pm.is_self_package(&pkg_info.package) || pkg_info.package == "unknown" {
                    if let Some(owner) = query_owner_cached(&full_path_str, pm, &package_cache) {
                        pkg_info.package = owner;
                    }
                }
            }

            // A file the package manager owns belongs to that package however
            // it's opened, so even a read-only open may claim it.
            let mut claims = writes;
            if !writes && full_path_str == tracked_path {
                if let Some(owner) = owner_pm.and_then(|pm| query_owner_cached(&full_path_str, pm, &package_cache)) {
                    pkg_info.package = owner;
                    claims = true;
                }
            }

            if pkg_info.package == "unknown" {
                if let Some(r) = local_package_for_tree(event.pid, &home) {
                    pkg_info.package = r.package;
                    pkg_info.path = r.path;
                }
            }

            if ignored_packages.iter().any(|p| crate::config::package_matches(p, &pkg_info.package)) {
                return;
            }

            if let Some(bin) = &pkg_info.path {
                let changed = recorded_paths.borrow().get(&pkg_info.package) != Some(bin);
                if changed {
                    match db.record_package_path(&pkg_info.package, bin) {
                        Ok(()) => {
                            recorded_paths.borrow_mut().insert(pkg_info.package.clone(), bin.clone());
                        }
                        Err(e) => eprintln!("DB error: {}", e),
                    }
                }
            }

            let is_ignored_proc = ignored_processes.contains(&pkg_info.process);

            // For parent-resolved ignored processes on existing paths, skip
            if path_exists && is_ignored_proc {
                return;
            }

            if let Err(e) = db.record_access(
                &tracked_path,
                &pkg_info.package,
                &pkg_info.process,
                is_ignored_proc || !claims
            ) {
                eprintln!("DB error: {}", e);
            }

            let indicator = if is_ignored_proc {
                "~"
            } else if !claims {
                "."
            } else if pkg_info.via_parent {
                "^"
            } else {
                "+"
            };

            let via = if pkg_info.via_parent {
                format!(" via {}", pkg_info.process)
            } else {
                String::new()
            };

            if !quiet {
                println!("[{}] {} ({}){} -> {}",
                    indicator,
                    pkg_info.package,
                    comm,
                    via,
                    tracked_path
                );
            }
        })
        .lost_cb(|cpu, count| {
            eprintln!("Warning: lost {} event(s) on CPU {}", count, cpu);
        })
        .build()?;

    loop {
        match perf.poll(std::time::Duration::from_millis(100)) {
            Ok(()) => {}
            Err(e) if e.kind() == libbpf_rs::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

#[repr(C)]
struct Event {
    pid: u32,
    dfd: i32,
    flags: u32,
    comm: [u8; 16],
    filename: [u8; 256],
}

#[cfg(test)]
mod tests {
    use super::{get_tracked_path, is_interpreter, normalize_path, open_writes, script_from_argv};
    use crate::config::MonitoredDir;
    use std::path::Path;

    fn dirs(spec: &[(&str, Option<u32>)]) -> Vec<MonitoredDir> {
        spec.iter()
            .map(|(p, d)| MonitoredDir { path: p.to_string(), depth: *d })
            .collect()
    }

    #[test]
    fn depth_truncates_to_app_dir() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".cache", None)]);
        assert_eq!(
            get_tracked_path("/home/u/.cache/mozilla/firefox/x", home, &d, 1),
            Some("/home/u/.cache/mozilla".to_string())
        );
    }

    #[test]
    fn depth_zero_keeps_leading_dot() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".cache", Some(0))]);
        assert_eq!(
            get_tracked_path("/home/u/.cache/mozilla/firefox/x", home, &d, 1),
            Some("/home/u/.cache/mozilla/firefox/x".to_string())
        );
    }

    #[test]
    fn monitored_root_itself_is_not_tracked() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".cache", None)]);
        assert_eq!(get_tracked_path("/home/u/.cache/", home, &d, 1), None);
        assert_eq!(get_tracked_path("/home/u/.cache", home, &d, 1), None);
    }

    #[test]
    fn local_share_gets_extra_depth() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".local", None)]);
        assert_eq!(
            get_tracked_path("/home/u/.local/share/app/data/f", home, &d, 1),
            Some("/home/u/.local/share/app".to_string())
        );
        assert_eq!(
            get_tracked_path("/home/u/.local/bin/tool", home, &d, 1),
            Some("/home/u/.local/bin".to_string())
        );
    }

    #[test]
    fn local_xdg_roots_are_not_tracked() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".local", None)]);
        assert_eq!(get_tracked_path("/home/u/.local/share", home, &d, 1), None);
        assert_eq!(get_tracked_path("/home/u/.local/share/", home, &d, 1), None);
        assert_eq!(get_tracked_path("/home/u/.local/state", home, &d, 1), None);
        assert_eq!(get_tracked_path("/home/u/.local/share/.", home, &d, 1), None);
    }

    #[test]
    fn dot_components_are_normalized() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".config", None), ("/etc/", Some(0))]);
        assert_eq!(get_tracked_path("/home/u/.config/.", home, &d, 1), None);
        assert_eq!(get_tracked_path("/home/u/.config/./foo/bar", home, &d, 1), Some("/home/u/.config/foo".to_string()));
        assert_eq!(get_tracked_path("/home/u/.config/foo/../..", home, &d, 1), None);
        assert_eq!(get_tracked_path("/etc/pacman.d/scripts/.", home, &d, 1), Some("/etc/pacman.d/scripts".to_string()));
        assert_eq!(get_tracked_path("/etc/request-key.d/", home, &d, 1), Some("/etc/request-key.d".to_string()));
        assert_eq!(normalize_path("//a/./b//c/"), "/a/b/c");
        assert_eq!(normalize_path("/.."), "/");
    }

    #[test]
    fn absolute_dir_tracking() {
        let home = Path::new("/home/u");
        let d = dirs(&[("/etc/", Some(0))]);
        assert_eq!(
            get_tracked_path("/etc/pacman.conf", home, &d, 1),
            Some("/etc/pacman.conf".to_string())
        );
        // The root itself and lookalike prefixes don't match
        assert_eq!(get_tracked_path("/etc/", home, &d, 1), None);
        assert_eq!(get_tracked_path("/etcetera/x", home, &d, 1), None);
    }

    #[test]
    fn absolute_dir_depth_truncation() {
        let home = Path::new("/home/u");
        let d = dirs(&[("/etc/", Some(1))]);
        assert_eq!(
            get_tracked_path("/etc/ssl/certs/ca.pem", home, &d, 1),
            Some("/etc/ssl".to_string())
        );
    }

    #[test]
    fn non_dot_home_dir() {
        let home = Path::new("/home/u");
        let d = dirs(&[("Downloads", None)]);
        assert_eq!(
            get_tracked_path("/home/u/Downloads/app/file", home, &d, 1),
            Some("/home/u/Downloads/app".to_string())
        );
    }

    #[test]
    fn other_users_home_does_not_match() {
        let home = Path::new("/home/u");
        let d = dirs(&[(".cache", None)]);
        assert_eq!(get_tracked_path("/home/u2/.cache/foo/x", home, &d, 1), None);
    }

    #[test]
    fn read_only_opens_do_not_write() {
        assert!(!open_writes(libc::O_RDONLY as u32));
        assert!(!open_writes((libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u32));
        assert!(open_writes(libc::O_WRONLY as u32));
        assert!(open_writes(libc::O_RDWR as u32));
        assert!(open_writes((libc::O_RDONLY | libc::O_CREAT) as u32));
        assert!(open_writes((libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC) as u32));
        assert!(open_writes(super::EVENT_CREATED));
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn interpreter_names() {
        assert!(is_interpreter("/usr/bin/python3.12"));
        assert!(is_interpreter("/usr/bin/python3"));
        assert!(is_interpreter("/usr/lib/electron30/electron"));
        assert!(is_interpreter("/bin/sh"));
        assert!(!is_interpreter("/usr/lib/firefox/firefox"));
        assert!(!is_interpreter("/usr/bin/shotwell"));
    }

    #[test]
    fn script_detection() {
        let dir = std::env::temp_dir().join(format!("hdas-argv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("app.py");
        std::fs::write(&script, "").unwrap();
        let script_str = script.to_string_lossy().into_owned();

        assert_eq!(
            script_from_argv(&argv(&["python3", "-u", &script_str, "--flag"]), None),
            Some(script_str.clone())
        );
        assert_eq!(
            script_from_argv(&argv(&["python3", "app.py"]), Some(&dir)),
            Some(script_str.clone())
        );
        assert_eq!(
            script_from_argv(&argv(&["java", "-Xmx1g", "-jar", &script_str]), None),
            Some(script_str.clone())
        );
        assert_eq!(script_from_argv(&argv(&["python3", "-m", "http.server"]), None), None);
        assert_eq!(script_from_argv(&argv(&["bash", "-c", &script_str]), None), None);
        assert_eq!(script_from_argv(&argv(&["bash"]), None), None);
        assert_eq!(script_from_argv(&argv(&["python3", "missing.py"]), Some(&dir)), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sandbox_data_dirs() {
        let home = Path::new("/home/u");
        let d = vec![MonitoredDir::new(".var/app"), MonitoredDir::new("snap")];
        assert_eq!(
            get_tracked_path("/home/u/.var/app/org.mozilla.firefox/cache/x", home, &d, 1),
            Some("/home/u/.var/app/org.mozilla.firefox".to_string())
        );
        assert_eq!(
            get_tracked_path("/home/u/snap/firefox/common/.mozilla/x", home, &d, 1),
            Some("/home/u/snap/firefox".to_string())
        );
    }
}

//! Attribution for software the system package manager doesn't know about:
//! Flatpak, Snap, Nix, Guix, AppImage, and binaries living under $HOME.
//! Packages from these sources are recorded with a prefix ("flatpak:<id>")
//! so they can't collide with native package names, and each source answers
//! for itself whether a package is still installed.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Flatpak,
    Snap,
    Nix,
    Guix,
    AppImage,
    Local,
}

impl Source {
    const ALL: [Source; 6] = [
        Self::Flatpak, Self::Snap, Self::Nix, Self::Guix, Self::AppImage, Self::Local,
    ];

    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Flatpak  => "flatpak",
            Self::Snap     => "snap",
            Self::Nix      => "nix",
            Self::Guix     => "guix",
            Self::AppImage => "appimage",
            Self::Local    => "local",
        }
    }

    fn tag(&self, name: &str) -> String {
        format!("{}:{}", self.prefix(), name)
    }

    /// Split "flatpak:org.foo.Bar" into (Flatpak, "org.foo.Bar").
    pub fn parse(package: &str) -> Option<(Source, &str)> {
        let (prefix, name) = package.split_once(':')?;
        let source = Self::ALL.into_iter().find(|s| s.prefix() == prefix)?;
        (!name.is_empty()).then_some((source, name))
    }
}

/// A resolved package, plus the on-disk path that proves it is installed
/// for sources where nothing else can (AppImage, local binaries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub package: String,
    pub path: Option<String>,
}

impl Resolved {
    fn new(package: String) -> Self {
        Self { package, path: None }
    }
}

/// Identify a sandboxed or self-contained process from /proc alone.
/// Authoritative when it matches: an app inside a Flatpak sandbox is that
/// Flatpak no matter which runtime binary is executing.
pub fn sandbox_package(pid: u32, exe: &str) -> Option<Resolved> {
    // Flatpak and strict snaps always run in their own mount namespace, so
    // the extra file reads are skipped for ordinary host processes.
    if in_private_mount_ns(pid) {
        if let Ok(info) = fs::read_to_string(format!("/proc/{}/root/.flatpak-info", pid)) {
            if let Some(id) = parse_flatpak_info(&info) {
                return Some(Resolved::new(Source::Flatpak.tag(&id)));
            }
        }
        if let Ok(cgroup) = fs::read_to_string(format!("/proc/{}/cgroup", pid)) {
            if let Some(name) = parse_snap_cgroup(&cgroup) {
                return Some(Resolved::new(Source::Snap.tag(&name)));
            }
        }
    }

    // AppImages execute from a FUSE mount like /tmp/.mount_ObsidiXXXX; the
    // runtime exports the image's real path as $APPIMAGE.
    if exe.contains("/.mount_") {
        if let Some(image) = read_environ_var(pid, "APPIMAGE") {
            let file = image.rsplit('/').next().unwrap_or(&image);
            return Some(Resolved {
                package: Source::AppImage.tag(&appimage_name(file)),
                path: Some(image.clone()),
            });
        }
    }

    None
}

/// Identify a binary by where it lives: /snap/<name>/ (classic snaps share
/// the host mount namespace), /nix/store and /gnu/store paths.
pub fn path_package(path: &str) -> Option<Resolved> {
    if let Some(rest) = path.strip_prefix("/snap/") {
        let name = rest.split('/').next()?;
        if !name.is_empty() && name != "bin" {
            return Some(Resolved::new(Source::Snap.tag(name)));
        }
    }
    if let Some(name) = store_package_name(path, "/nix/store/") {
        return Some(Resolved::new(Source::Nix.tag(&name)));
    }
    if let Some(name) = store_package_name(path, "/gnu/store/") {
        return Some(Resolved::new(Source::Guix.tag(&name)));
    }
    None
}

/// Last resort for binaries under the user's home (~/.cargo/bin,
/// ~/.local/bin, pip and npm installs). Only consulted after the whole
/// process tree failed to resolve, since packaged apps like Steam also run
/// helpers out of $HOME.
pub fn local_package(path: &str, home: &Path) -> Option<Resolved> {
    let rest = Path::new(path).strip_prefix(home).ok()?;
    if rest.as_os_str().is_empty() {
        return None;
    }
    let name = rest.file_name()?.to_string_lossy().into_owned();
    Some(Resolved {
        package: Source::Local.tag(&name),
        path: Some(path.to_string()),
    })
}

fn in_private_mount_ns(pid: u32) -> bool {
    match (fs::read_link("/proc/1/ns/mnt"), fs::read_link(format!("/proc/{}/ns/mnt", pid))) {
        (Ok(init), Ok(own)) => init != own,
        _ => false,
    }
}

fn read_environ_var(pid: u32, key: &str) -> Option<String> {
    let environ = fs::read(format!("/proc/{}/environ", pid)).ok()?;
    environ.split(|&b| b == 0).find_map(|entry| {
        let entry = std::str::from_utf8(entry).ok()?;
        let value = entry.strip_prefix(key)?.strip_prefix('=')?;
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// The app id from a .flatpak-info keyfile: `name=` under [Application].
/// Runtime-only sandboxes have [Runtime] instead and are not apps.
fn parse_flatpak_info(info: &str) -> Option<String> {
    let mut in_app = false;
    for line in info.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_app = line == "[Application]";
        } else if in_app {
            if let Some(name) = line.strip_prefix("name=") {
                let name = name.trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

/// Snap apps run in cgroups named snap.<name>.<app>-<uuid>.scope (or
/// snap.<name>.<app>.service for daemons).
fn parse_snap_cgroup(cgroup: &str) -> Option<String> {
    cgroup.lines().find_map(|line| {
        let path = line.rsplit(':').next()?;
        path.split('/').find_map(|seg| {
            let rest = seg.strip_prefix("snap.")?;
            let name = rest.split('.').next()?;
            (!name.is_empty()).then(|| name.to_string())
        })
    })
}

/// "/nix/store/<32-char hash>-firefox-128.0/bin/firefox" -> "firefox".
fn store_package_name(path: &str, store: &str) -> Option<String> {
    let entry = path.strip_prefix(store)?.split('/').next()?;
    store_entry_name(entry)
}

/// Package name from a store entry "<hash>-<name>-<version>[-<output>]".
/// Follows Nix's parseDrvName: the name ends at the first hyphen followed
/// by a digit. Wrapper derivations wrap "<name>-unwrapped", so that suffix
/// is folded into the user-facing name.
fn store_entry_name(entry: &str) -> Option<String> {
    let (hash, rest) = entry.split_once('-')?;
    if hash.len() != 32 || rest.is_empty() {
        return None;
    }
    let end = rest
        .match_indices('-')
        .find(|(i, _)| rest[i + 1..].starts_with(|c: char| c.is_ascii_digit()))
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    let name = &rest[..end];
    let name = name.strip_suffix("-unwrapped").unwrap_or(name);
    (!name.is_empty()).then(|| name.to_string())
}

/// "Obsidian-1.6.7.AppImage" -> "Obsidian", "Cursor-0.42.3-x86_64.AppImage"
/// -> "Cursor". Versions and architectures are dropped so an updated image
/// keeps the same package name.
fn appimage_name(file: &str) -> String {
    let lower = file.to_ascii_lowercase();
    let stem = if lower.ends_with(".appimage") { &file[..file.len() - 9] } else { file };

    const ARCH: &[&str] = &["x86_64", "x86-64", "amd64", "x64", "aarch64", "arm64", "armhf", "i386", "i686", "linux"];
    let mut end = stem.len();
    for (i, c) in stem.char_indices() {
        if c != '-' && c != '_' && c != '.' {
            continue;
        }
        let rest = &stem[i + 1..];
        let is_version = rest.starts_with(|c: char| c.is_ascii_digit())
            || (rest.starts_with(['v', 'V']) && rest[1..].starts_with(|c: char| c.is_ascii_digit()));
        let is_arch = ARCH.iter().any(|a| rest.to_ascii_lowercase().starts_with(a));
        if is_version || is_arch {
            end = i;
            break;
        }
    }
    let name = &stem[..end];
    if name.is_empty() { stem.to_string() } else { name.to_string() }
}

/// Answers "is this prefixed package still installed?" for get_orphans.
/// Each source's installed set is computed at most once, on first use.
/// `None` means the source can't tell (tool or install dir missing), and
/// callers must then treat the package as installed: orphans get deleted
/// by clean-orphans, so only a positive "gone" may mark one.
pub struct InstalledCheck<'a> {
    home: &'a Path,
    user: Option<String>,
    paths: &'a HashMap<String, String>,
    nix: OnceCell<Option<HashSet<String>>>,
    guix: OnceCell<Option<HashSet<String>>>,
}

impl<'a> InstalledCheck<'a> {
    pub fn new(home: &'a Path, user: Option<String>, paths: &'a HashMap<String, String>) -> Self {
        Self { home, user, paths, nix: OnceCell::new(), guix: OnceCell::new() }
    }

    pub fn is_installed(&self, package: &str) -> Option<bool> {
        let (source, name) = Source::parse(package)?;
        match source {
            Source::Flatpak => {
                let dirs = [
                    Path::new("/var/lib/flatpak/app").to_path_buf(),
                    self.home.join(".local/share/flatpak/app"),
                ];
                if !dirs.iter().any(|d| d.is_dir()) {
                    return None;
                }
                Some(dirs.iter().any(|d| d.join(name).is_dir()))
            }
            Source::Snap => {
                if !Path::new("/snap").is_dir() {
                    return None;
                }
                Some(Path::new("/snap").join(name).exists())
            }
            Source::Nix => self.nix.get_or_init(|| self.store_closure_names("nix")).as_ref().map(|s| s.contains(name)),
            Source::Guix => self.guix.get_or_init(|| self.store_closure_names("guix")).as_ref().map(|s| s.contains(name)),
            Source::AppImage | Source::Local => {
                self.paths.get(package).map(|p| Path::new(p).exists())
            }
        }
    }

    /// Names of every store path reachable from the system and user
    /// profiles. A store path can outlive its removal from a profile until
    /// garbage collection, so presence in /nix/store proves nothing.
    fn store_closure_names(&self, which: &str) -> Option<HashSet<String>> {
        let user = self.user.as_deref().unwrap_or("");
        let (store, roots, mut cmd): (&str, Vec<std::path::PathBuf>, Command) = if which == "nix" {
            let roots = vec![
                "/run/current-system".into(),
                "/nix/var/nix/profiles/default".into(),
                format!("/etc/profiles/per-user/{}", user).into(),
                format!("/nix/var/nix/profiles/per-user/{}/profile", user).into(),
                format!("/nix/var/nix/profiles/per-user/{}/home-manager", user).into(),
                self.home.join(".nix-profile"),
                self.home.join(".local/state/nix/profile"),
                self.home.join(".local/state/nix/profiles/home-manager"),
            ];
            let mut cmd = Command::new("nix-store");
            cmd.arg("--query").arg("--requisites");
            ("/nix/store/", roots, cmd)
        } else {
            let roots = vec![
                "/run/current-system".into(),
                self.home.join(".guix-profile"),
                self.home.join(".guix-home"),
                format!("/var/guix/profiles/per-user/{}/guix-profile", user).into(),
            ];
            let mut cmd = Command::new("guix");
            cmd.arg("gc").arg("--requisites");
            ("/gnu/store/", roots, cmd)
        };

        let roots: Vec<_> = roots.into_iter().filter(|r| r.exists()).collect();
        if roots.is_empty() {
            return None;
        }
        let output = cmd.args(&roots).env("LC_ALL", "C").output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Some(text.lines().filter_map(|l| store_package_name(l.trim(), store)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatpak_info() {
        let info = "[Application]\nname=org.mozilla.firefox\nruntime=runtime/org.freedesktop.Platform/x86_64/23.08\n\n[Instance]\ninstance-id=123\n";
        assert_eq!(parse_flatpak_info(info).as_deref(), Some("org.mozilla.firefox"));
        let runtime_only = "[Runtime]\nname=org.freedesktop.Platform\n";
        assert_eq!(parse_flatpak_info(runtime_only), None);
    }

    #[test]
    fn snap_cgroup() {
        let v2 = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/snap.firefox.firefox-1a2b3c.scope\n";
        assert_eq!(parse_snap_cgroup(v2).as_deref(), Some("firefox"));
        let daemon = "0::/system.slice/snap.lxd.daemon.service\n";
        assert_eq!(parse_snap_cgroup(daemon).as_deref(), Some("lxd"));
        assert_eq!(parse_snap_cgroup("0::/user.slice/app.slice/app-firefox.scope\n"), None);
    }

    #[test]
    fn store_names() {
        let h = "a".repeat(32);
        let p = |rest: &str| format!("/nix/store/{}-{}", h, rest);
        assert_eq!(store_package_name(&p("firefox-128.0/bin/firefox"), "/nix/store/").as_deref(), Some("firefox"));
        assert_eq!(
            store_package_name(&p("firefox-unwrapped-128.0/lib/firefox/firefox"), "/nix/store/").as_deref(),
            Some("firefox")
        );
        assert_eq!(store_package_name(&p("python3-3.12.4/bin/python3.12"), "/nix/store/").as_deref(), Some("python3"));
        assert_eq!(store_package_name(&p("hello-2.12.1-man"), "/nix/store/").as_deref(), Some("hello"));
        assert_eq!(store_package_name(&p("source"), "/nix/store/").as_deref(), Some("source"));
        assert_eq!(store_package_name("/nix/store/short-foo-1.0/bin/foo", "/nix/store/"), None);
        assert_eq!(store_package_name("/usr/bin/firefox", "/nix/store/"), None);
    }

    #[test]
    fn path_sources() {
        assert_eq!(path_package("/snap/firefox/4793/usr/lib/firefox/firefox").unwrap().package, "snap:firefox");
        assert_eq!(path_package("/snap/bin/firefox"), None);
        let guix = format!("/gnu/store/{}-emacs-29.4/bin/emacs", "b".repeat(32));
        assert_eq!(path_package(&guix).unwrap().package, "guix:emacs");
        assert_eq!(path_package("/usr/bin/emacs"), None);
    }

    #[test]
    fn appimage_names() {
        assert_eq!(appimage_name("Obsidian-1.6.7.AppImage"), "Obsidian");
        assert_eq!(appimage_name("Cursor-0.42.3-x86_64.AppImage"), "Cursor");
        assert_eq!(appimage_name("LM-Studio-0.3.5-x64.AppImage"), "LM-Studio");
        assert_eq!(appimage_name("nvim.appimage"), "nvim");
        assert_eq!(appimage_name("krita-5.2.6-x86_64.appimage"), "krita");
        assert_eq!(appimage_name("Joplin-v3.0.15.AppImage"), "Joplin");
        assert_eq!(appimage_name("Heroic_2.15.2_x86_64.AppImage"), "Heroic");
    }

    #[test]
    fn local_binaries() {
        let home = Path::new("/home/u");
        let r = local_package("/home/u/.cargo/bin/rg", home).unwrap();
        assert_eq!(r.package, "local:rg");
        assert_eq!(r.path.as_deref(), Some("/home/u/.cargo/bin/rg"));
        assert_eq!(local_package("/usr/bin/rg", home), None);
        assert_eq!(local_package("/home/u2/bin/rg", home), None);
    }

    #[test]
    fn prefix_parsing() {
        assert_eq!(Source::parse("flatpak:org.foo.Bar"), Some((Source::Flatpak, "org.foo.Bar")));
        assert_eq!(Source::parse("nix:hello"), Some((Source::Nix, "hello")));
        assert_eq!(Source::parse("firefox"), None);
        assert_eq!(Source::parse("dev-libs/foo"), None);
        assert_eq!(Source::parse("flatpak:"), None);
        assert_eq!(Source::parse("perl:Foo"), None);
    }

    #[test]
    fn installed_checks_by_path() {
        let dir = std::env::temp_dir().join(format!("hdas-sources-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let present = dir.join("Obsidian-1.6.7.AppImage");
        fs::write(&present, "").unwrap();

        let mut paths = HashMap::new();
        paths.insert("appimage:Obsidian".to_string(), present.to_string_lossy().into_owned());
        paths.insert("local:gone".to_string(), dir.join("gone").to_string_lossy().into_owned());
        let check = InstalledCheck::new(&dir, None, &paths);

        assert_eq!(check.is_installed("appimage:Obsidian"), Some(true));
        assert_eq!(check.is_installed("local:gone"), Some(false));
        assert_eq!(check.is_installed("local:never-recorded"), None);
        assert_eq!(check.is_installed("firefox"), None);

        fs::remove_dir_all(&dir).unwrap();
    }
}

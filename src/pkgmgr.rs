use std::collections::HashSet;
use std::process::Command;
use std::time::Duration;

/// Detected system package manager
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PkgMgr {
    Pacman,
    Portage,
    Dpkg,
    Rpm,
    Xbps,
    Apk,
    Native,
}

impl PkgMgr {
    /// Pick the package manager: the config override if set, otherwise
    /// auto-detection.
    pub fn resolve(config: &crate::config::Config) -> anyhow::Result<Self> {
        match config.package_manager.as_deref() {
            None | Some("auto") => Self::detect().ok_or_else(|| {
                anyhow::anyhow!(
                    "No supported package manager found (need {}); set package_manager in the config to override",
                    Self::ALL_NAMES.join(", ")
                )
            }),
            Some(name) => Self::from_name(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unknown package_manager '{}' in config (expected auto, {})",
                    name,
                    Self::ALL_NAMES.join(", ")
                )
            }),
        }
    }

    /// Like resolve, but a system with no native manager is not an error
    /// when Nix or Guix can attribute everything (NixOS, Guix System).
    pub fn resolve_optional(config: &crate::config::Config) -> anyhow::Result<Option<Self>> {
        match Self::resolve(config) {
            Ok(pm) => Ok(Some(pm)),
            Err(_) if config.package_manager.is_none() || config.package_manager.as_deref() == Some("auto") => {
                if Self::has_store() {
                    Ok(None)
                } else {
                    Self::resolve(config).map(Some)
                }
            }
            Err(e) => Err(e),
        }
    }

    pub fn has_store() -> bool {
        std::path::Path::new("/nix/store").is_dir() || std::path::Path::new("/gnu/store").is_dir()
    }

    pub const ALL_NAMES: &'static [&'static str] = &["pacman", "portage", "dpkg", "rpm", "xbps", "apk", "native"];

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "pacman" => Some(Self::Pacman),
            "portage" | "emerge" => Some(Self::Portage),
            "dpkg" | "apt" => Some(Self::Dpkg),
            "rpm" | "dnf" | "zypper" => Some(Self::Rpm),
            "xbps" => Some(Self::Xbps),
            "apk" => Some(Self::Apk),
            "native" => Some(Self::Native),
            _ => None,
        }
    }

    /// Auto-detect the system package manager. /etc/os-release names the
    /// native one, which matters when foreign managers are also installed
    /// (dpkg/rpm on Arch or Gentoo for unpacking packages); probing for
    /// binaries is the fallback.
    pub fn detect() -> Option<Self> {
        let os_release = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .unwrap_or_default();
        if let Some(pm) = Self::from_os_release(&os_release) {
            if pm.is_available() {
                return Some(pm);
            }
        }

        [Self::Pacman, Self::Portage, Self::Dpkg, Self::Rpm, Self::Xbps, Self::Apk, Self::Native]
            .into_iter()
            .find(|pm| pm.is_available())
    }

    fn from_os_release(content: &str) -> Option<Self> {
        let field = |key: &str| {
            content.lines().find_map(|line| {
                let value = line.strip_prefix(key)?.strip_prefix('=')?;
                Some(value.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
            })
        };
        let ids = [field("ID"), field("ID_LIKE")];
        ids.iter()
            .flatten()
            .flat_map(|v| v.split_whitespace())
            .find_map(|id| match id {
                "arch" | "archlinux" => Some(Self::Pacman),
                "gentoo" => Some(Self::Portage),
                "debian" | "ubuntu" => Some(Self::Dpkg),
                "fedora" | "rhel" | "centos" | "suse" | "opensuse" | "mageia" => Some(Self::Rpm),
                "void" => Some(Self::Xbps),
                "alpine" => Some(Self::Apk),
                "native" => Some(Self::Native),
                _ => None,
            })
    }

    fn is_available(&self) -> bool {
        match self {
            Self::Pacman  => which("pacman"),
            Self::Portage => which("emerge") || std::path::Path::new("/var/db/pkg").is_dir(),
            Self::Dpkg    => which("dpkg"),
            Self::Rpm     => which("rpm"),
            Self::Xbps    => which("xbps-query"),
            Self::Apk     => which("apk"),
            Self::Native  => which("native"),
        }
    }

    /// The name of this package manager's own binary (used for the
    /// "is the package manager itself doing the writing?" heuristic).
    pub fn manager_package_names(&self) -> &[&str] {
        match self {
            Self::Pacman => &["pacman"],
            // emerge runs under python; interpreter-aware attribution in the
            // monitor resolves it to its script, which sys-apps/portage owns
            Self::Portage => &["sys-apps/portage"],
            Self::Dpkg   => &["dpkg", "apt"],
            Self::Rpm    => &["rpm", "dnf", "yum"],
            Self::Xbps   => &["xbps-install"],
            Self::Apk    => &["apk"],
            Self::Native => &["native"],
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Pacman  => "pacman",
            Self::Portage => "portage",
            Self::Dpkg    => "dpkg",
            Self::Rpm     => "rpm",
            Self::Xbps    => "xbps",
            Self::Apk     => "apk",
            Self::Native  => "native",
        }
    }

    /// List every installed package name, plus the names installed packages
    /// provide where the package manager reports them, so a package replaced
    /// by a renamed one (booster -> booster-git) still counts as installed.
    pub fn list_installed(&self) -> Result<HashSet<String>, std::io::Error> {
        if matches!(self, Self::Portage) {
            // /var/db/pkg/<category>/<package-version>/ is Portage's
            // installed-package database — world-readable, always current,
            // and no subprocess needed. Slots (python-3.11, python-3.12)
            // collapse to the same name and dedupe via the set.
            let mut set = HashSet::new();
            let cats = std::fs::read_dir("/var/db/pkg")?;
            for cat in cats.flatten() {
                let Ok(pkgs) = std::fs::read_dir(cat.path()) else { continue };
                let cat_name = cat.file_name().to_string_lossy().into_owned();
                for pkg in pkgs.flatten() {
                    if !pkg.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let pkg_ver = pkg.file_name().to_string_lossy().into_owned();
                    set.insert(format!("{}/{}", cat_name, strip_package_version(&pkg_ver)));
                }
            }
            return Ok(set);
        }

        let output = match self {
            Self::Pacman => Command::new("pacman").args(["-Qi"]).env("LC_ALL", "C").output()?,
            // Handled by the VDB scan above; kept exhaustive for the match
            Self::Portage => unreachable!("Portage returned before spawning"),
            Self::Dpkg   => Command::new("dpkg-query")
                .args(["-W", "-f", "${Package}\\n${Provides}\\n"])
                .env("LC_ALL", "C")
                .output()?,
            Self::Rpm => Command::new("rpm")
                .args(["-qa", "--qf", "%{NAME}\\n[%{PROVIDES}\\n]"])
                .env("LC_ALL", "C")
                .output()?,
            Self::Xbps => Command::new("xbps-query").arg("-l").env("LC_ALL", "C").output()?,
            Self::Apk => Command::new("apk")
                .args(["list", "--installed", "-q"])
                .env("LC_ALL", "C")
                .output()?,
            Self::Native => Command::new("native").arg("list").env("LC_ALL", "C").output()?,
        };

        let text = String::from_utf8_lossy(&output.stdout);
        let set = match self {
            Self::Pacman => parse_pacman_info(&text),
            // dpkg Provides is a comma-separated list on the line after the name
            Self::Dpkg => text.lines()
                .flat_map(|line| line.split(','))
                .map(provided_name)
                .filter(|s| !s.is_empty())
                .collect(),
            // xbps-query -l outputs "ii <pkg>-<ver>  <desc>" — we need column 2 minus the version
            Self::Xbps => text.lines().filter_map(|line| {
                let pkg_ver = line.split_whitespace().nth(1)?;
                // package name is everything before the last hyphen-version segment
                let last_dash = pkg_ver.rfind('-')?;
                Some(pkg_ver[..last_dash].to_string())
            }).collect(),
            // apk list -q outputs "pkg-ver" — strip trailing -ver
            Self::Apk => text.lines().filter_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() { return None; }
                Some(strip_package_version(trimmed))
            }).collect(),
            // native list outputs "<pkg> <ver>"
            Self::Native => text.lines()
                .filter_map(|line| line.split_whitespace().next())
                .map(str::to_string)
                .collect(),
            // rpm gives names and provides one per line, provides with versions
            _ => text.lines()
                .map(provided_name)
                .filter(|s| !s.is_empty())
                .collect(),
        };

        Ok(set)
    }

    /// Query which package owns a given filesystem path.
    pub fn query_owner(&self, path: &str) -> Option<String> {
        const TIMEOUT: Duration = Duration::from_secs(10);
        match self {
            Self::Pacman => {
                let output = run_with_timeout(
                    Command::new("pacman").args(["-Qo", path]).env("LC_ALL", "C"),
                    TIMEOUT,
                )?;
                if !output.status.success() { return None; }
                let text = String::from_utf8_lossy(&output.stdout);
                // "/<path> is owned by <package> <version>" — count from the
                // end so paths containing spaces don't shift the fields
                let mut fields = text.split_whitespace().rev();
                let _version = fields.next();
                fields.next().map(|s| s.to_string())
            }
            Self::Portage => {
                // Prefer helper tools in order of speed; the first one found
                // is trusted, and only a missing binary falls through to the
                // next. All of them answer from the VDB.
                if which("qfile") {
                    let output = run_with_timeout(
                        Command::new("qfile").args([path]).env("LC_ALL", "C"),
                        TIMEOUT,
                    )?;
                    if !output.status.success() { return None; }
                    let text = String::from_utf8_lossy(&output.stdout);
                    // "category/package: /matched/path" — qfile prints no
                    // version, so keep the name as-is (stripping would
                    // corrupt names like dev-libs/libx86-1)
                    let pkg = text.split(':').next()?.trim();
                    if pkg.is_empty() { None } else { Some(pkg.to_string()) }
                } else if which("equery") {
                    let output = run_with_timeout(
                        Command::new("equery").args(["b", path]).env("LC_ALL", "C"),
                        TIMEOUT,
                    )?;
                    if !output.status.success() { return None; }
                    let text = String::from_utf8_lossy(&output.stdout);
                    // "* Searching for <path> ..." header, then one
                    // "category/package-version" line per owner. Symlink
                    // targets come first; the last line owns the path itself.
                    let line = text.lines().rfind(|l| !l.starts_with('*'))?;
                    Some(strip_package_version(line.split_whitespace().next()?))
                } else if which("portageq") {
                    let output = run_with_timeout(
                        Command::new("portageq").args(["owners", "/", path]).env("LC_ALL", "C"),
                        TIMEOUT,
                    )?;
                    if !output.status.success() { return None; }
                    let text = String::from_utf8_lossy(&output.stdout);
                    // "category/package-version\n\t<path>" — newer portage
                    // prints the version here
                    let pkg_ver = text.lines().next()?.split_whitespace().next()?;
                    Some(strip_package_version(pkg_ver))
                } else {
                    // No helper tools at all: scan the VDB directly.
                    find_owner_in_vdb(std::path::Path::new("/var/db/pkg"), path)
                }
            }
            Self::Dpkg => {
                let output = run_with_timeout(
                    Command::new("dpkg").args(["-S", path]).env("LC_ALL", "C"),
                    TIMEOUT,
                )?;
                if !output.status.success() { return None; }
                let text = String::from_utf8_lossy(&output.stdout);
                // "package: /path" or "package:arch: /path"
                let first_line = text.lines().next()?;
                let pkg = first_line.split(':').next()?.trim();
                if pkg.is_empty() { None } else { Some(pkg.to_string()) }
            }
            Self::Rpm => {
                let output = run_with_timeout(
                    Command::new("rpm").args(["-qf", "--qf", "%{NAME}", path]).env("LC_ALL", "C"),
                    TIMEOUT,
                )?;
                if !output.status.success() { return None; }
                let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if text.is_empty() || text.contains("not owned") { None } else { Some(text) }
            }
            Self::Xbps => {
                let output = run_with_timeout(
                    Command::new("xbps-query").args(["-o", path]).env("LC_ALL", "C"),
                    TIMEOUT,
                )?;
                if !output.status.success() { return None; }
                let text = String::from_utf8_lossy(&output.stdout);
                // "<pkg>-<ver>: /path"
                let first_line = text.lines().next()?;
                let pkg_ver = first_line.split(':').next()?.trim();
                let last_dash = pkg_ver.rfind('-')?;
                let name = &pkg_ver[..last_dash];
                if name.is_empty() { None } else { Some(name.to_string()) }
            }
            Self::Apk => {
                let output = run_with_timeout(
                    Command::new("apk").args(["info", "--who-owns", path]).env("LC_ALL", "C"),
                    TIMEOUT,
                )?;
                if !output.status.success() { return None; }
                let text = String::from_utf8_lossy(&output.stdout);
                // "<path> is owned by <package>-<version>"
                let owned_by = text.find("is owned by ")?;
                let after = &text[owned_by + 12..];
                Some(strip_package_version(after.trim()))
            }
            Self::Native => {
                let output = run_with_timeout(
                    Command::new("native").args(["owns", path]).env("LC_ALL", "C"),
                    TIMEOUT,
                )?;
                if !output.status.success() { return None; }
                let text = String::from_utf8_lossy(&output.stdout);
                // "<path> is owned by <package>"
                let owned_by = text.find("is owned by ")?;
                Some(text[owned_by + 12..].trim().to_string())
            }
        }
    }

    /// Returns true if the given package name is the package manager itself.
    pub fn is_self_package(&self, pkg: &str) -> bool {
        self.manager_package_names().contains(&pkg)
    }
}

fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<std::process::Output> {
    use std::time::Instant;

    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return None,
        }
    }
}

/// Package names from `pacman -Qi`: each Name, and every entry of its
/// Provides line with any version constraint dropped.
fn parse_pacman_info(text: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        match key.trim() {
            "Name" => {
                set.insert(value.trim().to_string());
            }
            "Provides" if value.trim() != "None" => {
                set.extend(value.split_whitespace().map(provided_name).filter(|s| !s.is_empty()));
            }
            _ => {}
        }
    }
    set
}

/// The bare name of a provides entry: "photocraft=0.20.1" and
/// "libfoo (= 1.2)" become "photocraft" and "libfoo".
fn provided_name(entry: &str) -> String {
    let entry = entry.trim();
    let end = entry.find(['=', '<', '>', ' ', '(']).unwrap_or(entry.len());
    entry[..end].to_string()
}

/// Strip a trailing "-version" from a "category/package-version" name by
/// cutting at the LAST hyphen followed by a digit, so package names that
/// themselves end in "-<digit>" (e.g. dev-libs/libx86-1) survive.
fn strip_package_version(pkg_ver: &str) -> String {
    let mut split_at = None;
    for (i, _) in pkg_ver.match_indices('-') {
        if pkg_ver[i + 1..].starts_with(|c: char| c.is_ascii_digit()) {
            split_at = Some(i);
        }
    }
    match split_at {
        Some(i) => pkg_ver[..i].to_string(),
        None => pkg_ver.to_string(),
    }
}

/// Scan the VDB (/var/db/pkg/<category>/<package-version>/CONTENTS) for the
/// package owning a path. Last-resort fallback when no portage helper tools
/// are installed: slower than qfile (no cache), but dependency-free and
/// works unprivileged. A file or symlink entry wins over a "dir" entry, since
/// directories like /usr/bin are listed by many packages.
fn find_owner_in_vdb(vdb: &std::path::Path, path: &str) -> Option<String> {
    let mut dir_owner = None;
    let cats = std::fs::read_dir(vdb).ok()?;
    for cat in cats.flatten() {
        let Ok(pkgs) = std::fs::read_dir(cat.path()) else { continue };
        let cat_name = cat.file_name().to_string_lossy().into_owned();
        for pkg in pkgs.flatten() {
            if !pkg.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Ok(contents) = std::fs::read_to_string(pkg.path().join("CONTENTS")) else {
                continue;
            };
            let pkg_ver = pkg.file_name().to_string_lossy().into_owned();
            for line in contents.lines() {
                match parse_contents_line(line) {
                    Some((file, is_dir)) if file == path => {
                        let name = format!("{}/{}", cat_name, strip_package_version(&pkg_ver));
                        if !is_dir {
                            return Some(name);
                        }
                        dir_owner.get_or_insert(name);
                    }
                    _ => {}
                }
            }
        }
    }
    dir_owner
}

/// Parse one CONTENTS line into (path, is_dir). Formats:
/// "obj <path> <md5> <mtime>", "sym <path> -> <target> <mtime>", "dir <path>".
/// Paths may contain spaces, so the trailing fields are stripped from the right.
fn parse_contents_line(line: &str) -> Option<(&str, bool)> {
    if let Some(rest) = line.strip_prefix("obj ") {
        let (rest, _mtime) = rest.rsplit_once(' ')?;
        let (file, _md5) = rest.rsplit_once(' ')?;
        Some((file, false))
    } else if let Some(rest) = line.strip_prefix("sym ") {
        let (file, _target) = rest.split_once(" -> ")?;
        Some((file, false))
    } else {
        line.strip_prefix("dir ").map(|file| (file, true))
    }
}

fn which(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                dir.join(name)
                    .metadata()
                    .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{find_owner_in_vdb, parse_contents_line, parse_pacman_info, provided_name, strip_package_version, PkgMgr};

    #[test]
    fn pacman_provides_count_as_installed() {
        let info = "Name            : booster-git\nVersion         : 0.13-1\nProvides        : booster  initramfs\n\n\
                    Name            : photocraft-bin\nProvides        : photocraft=0.20.1\n\n\
                    Name            : zlib\nProvides        : None\n";
        let set = parse_pacman_info(info);
        for name in ["booster-git", "booster", "initramfs", "photocraft-bin", "photocraft", "zlib"] {
            assert!(set.contains(name), "{name}");
        }
        assert!(!set.contains("None"));
    }

    #[test]
    fn provided_names_drop_versions() {
        assert_eq!(provided_name("photocraft=0.20.1"), "photocraft");
        assert_eq!(provided_name(" libfoo (= 1.2)"), "libfoo");
        assert_eq!(provided_name("sh>=5"), "sh");
        assert_eq!(provided_name("plain"), "plain");
    }

    #[test]
    fn os_release_detection() {
        let cachy = "NAME=\"CachyOS Linux\"\nID=cachyos\nID_LIKE=arch\n";
        assert_eq!(PkgMgr::from_os_release(cachy), Some(PkgMgr::Pacman));
        let mint = "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n";
        assert_eq!(PkgMgr::from_os_release(mint), Some(PkgMgr::Dpkg));
        let leap = "ID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n";
        assert_eq!(PkgMgr::from_os_release(leap), Some(PkgMgr::Rpm));
        assert_eq!(PkgMgr::from_os_release("ID=gentoo\n"), Some(PkgMgr::Portage));
        assert_eq!(PkgMgr::from_os_release("ID=nixos\n"), None);
        assert_eq!(PkgMgr::from_os_release(""), None);
    }

    #[test]
    fn strips_version_suffix() {
        assert_eq!(
            strip_package_version("sys-apps/portage-3.0.81.3"),
            "sys-apps/portage"
        );
        assert_eq!(strip_package_version("acl-2.4.0-r2"), "acl");
        assert_eq!(strip_package_version("python-3.14.6_p1"), "python");
    }

    #[test]
    fn keeps_names_ending_in_digit() {
        // PN is literally "libx86-1", the version is "0.2.1"
        assert_eq!(
            strip_package_version("dev-libs/libx86-1-0.2.1"),
            "dev-libs/libx86-1"
        );
    }

    #[test]
    fn versionless_name_is_unchanged() {
        assert_eq!(
            strip_package_version("sys-apps/portage"),
            "sys-apps/portage"
        );
    }

    #[test]
    fn strips_apk_versions() {
        assert_eq!(strip_package_version("py3-foo-1.2-r0"), "py3-foo");
        assert_eq!(strip_package_version("lib-2fa-1.0.3-r1"), "lib-2fa");
        assert_eq!(strip_package_version("musl-1.2.5-r0"), "musl");
    }

    #[test]
    fn parses_contents_with_spaces() {
        assert_eq!(
            parse_contents_line("obj /usr/share/a b/c d41d8cd98f00b204e9800998ecf8427e 1787128254"),
            Some(("/usr/share/a b/c", false))
        );
        assert_eq!(
            parse_contents_line("sym /usr/share/x y -> ../z w 1787128217"),
            Some(("/usr/share/x y", false))
        );
        assert_eq!(parse_contents_line("dir /usr/share/a b"), Some(("/usr/share/a b", true)));
        assert_eq!(parse_contents_line("dev /dev/null"), None);
    }

    #[test]
    fn vdb_file_entry_beats_dir_entry() {
        let dir = std::env::temp_dir().join(format!("hdas-vdb-dir-test-{}", std::process::id()));
        let a = dir.join("app-misc").join("aaa-1.0");
        let b = dir.join("app-misc").join("bbb-1.0");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("CONTENTS"), "dir /etc/thing\n").unwrap();
        std::fs::write(b.join("CONTENTS"), "dir /etc\nobj /etc/thing 00 1\n").unwrap();

        assert_eq!(find_owner_in_vdb(&dir, "/etc/thing").as_deref(), Some("app-misc/bbb"));
        assert!(find_owner_in_vdb(&dir, "/etc").is_some());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn vdb_scan_finds_owner() {
        let dir = std::env::temp_dir().join(format!("hdas-vdb-test-{}", std::process::id()));
        let pkg_dir = dir.join("sys-apps").join("portage-3.0.81.3");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("CONTENTS"),
            "obj /usr/bin/emerge d41d8cd98f00b204e9800998ecf8427e 1787128254\n\
             dir /usr/bin\n\
             sym /usr/sbin/fixpackages -> ../lib/python-exec/python-exec2 1787128217\n",
        )
        .unwrap();

        assert_eq!(
            find_owner_in_vdb(&dir, "/usr/bin/emerge").as_deref(),
            Some("sys-apps/portage")
        );
        assert_eq!(
            find_owner_in_vdb(&dir, "/usr/bin").as_deref(),
            Some("sys-apps/portage")
        );
        assert_eq!(
            find_owner_in_vdb(&dir, "/usr/sbin/fixpackages").as_deref(),
            Some("sys-apps/portage")
        );
        assert_eq!(find_owner_in_vdb(&dir, "/usr/bin/other"), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

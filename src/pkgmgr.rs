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
}

impl PkgMgr {
    /// Auto-detect the system package manager by checking which binaries exist.
    pub fn detect() -> Option<Self> {
        // Order matters: the distro-native manager comes before the alien
        // helpers (dpkg/rpm) that Gentoo users often have installed for
        // extracting foreign packages.
        if which("pacman") { return Some(Self::Pacman); }
        if which("emerge") { return Some(Self::Portage); }
        if which("dpkg")   { return Some(Self::Dpkg); }
        if which("rpm")    { return Some(Self::Rpm); }
        if which("xbps-query") { return Some(Self::Xbps); }
        if which("apk")    { return Some(Self::Apk); }
        None
    }

    /// The name of this package manager's own binary (used for the
    /// "is the package manager itself doing the writing?" heuristic).
    pub fn manager_package_names(&self) -> &[&str] {
        match self {
            Self::Pacman => &["pacman"],
            Self::Portage => &[
                // emerge is python running portage scripts: the process exe
                // resolves through the python-exec wrapper to dev-lang/python*,
                // not sys-apps/portage. All three count as "the package
                // manager writing files" so installs fall back to attributing
                // by the file's own owner.
                "sys-apps/portage",
                "dev-lang/python-exec",
                "dev-lang/python",
            ],
            Self::Dpkg   => &["dpkg", "apt"],
            Self::Rpm    => &["rpm", "dnf", "yum"],
            Self::Xbps   => &["xbps-install"],
            Self::Apk    => &["apk"],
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
        }
    }

    /// List every installed package name.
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
            Self::Pacman => Command::new("pacman").args(["-Qq"]).env("LC_ALL", "C").output()?,
            // Handled by the VDB scan above; kept exhaustive for the match
            Self::Portage => unreachable!("Portage returned before spawning"),
            Self::Dpkg   => Command::new("dpkg-query")
                .args(["-W", "-f", "${Package}\\n"])
                .env("LC_ALL", "C")
                .output()?,
            Self::Rpm => Command::new("rpm")
                .args(["-qa", "--qf", "%{NAME}\\n"])
                .env("LC_ALL", "C")
                .output()?,
            Self::Xbps => Command::new("xbps-query").arg("-l").env("LC_ALL", "C").output()?,
            Self::Apk => Command::new("apk")
                .args(["list", "--installed", "-q"])
                .env("LC_ALL", "C")
                .output()?,
        };

        let text = String::from_utf8_lossy(&output.stdout);
        let set = match self {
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
            // pacman, dpkg, rpm give clean package-per-line
            _ => text.lines()
                .map(|s| s.trim().to_string())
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
        }
    }

    /// Returns true if the given package name is the package manager itself.
    pub fn is_self_package(&self, pkg: &str) -> bool {
        self.manager_package_names().iter().any(|&n| n == pkg)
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
/// works unprivileged. CONTENTS lines: "obj <path> <md5> <mtime>",
/// "dir <path>", "sym <path> -> <target> <mtime>".
fn find_owner_in_vdb(vdb: &std::path::Path, path: &str) -> Option<String> {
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
                let rest = ["obj ", "dir ", "sym "].iter().find_map(|p| line.strip_prefix(p));
                let Some(rest) = rest else { continue };
                let Some(file) = rest.split_whitespace().next() else { continue };
                if file == path {
                    return Some(format!("{}/{}", cat_name, strip_package_version(&pkg_ver)));
                }
            }
        }
    }
    None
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
    use super::{find_owner_in_vdb, strip_package_version};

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

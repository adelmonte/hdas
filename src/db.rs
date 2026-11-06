use anyhow::Result;
use nix::unistd::User;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::path::PathBuf;
use std::os::unix::fs::chown;

pub struct Database {
    conn: Connection,
}

/// The user whose home is monitored: HDAS_USER (set by init scripts or
/// `hdas monitor --user`), then SUDO_USER, then the invoking user.
pub fn target_user() -> Option<User> {
    ["HDAS_USER", "SUDO_USER"].iter().find_map(|var| {
        let name = std::env::var(var).ok().filter(|n| !n.is_empty())?;
        User::from_name(&name).ok().flatten()
    })
}

pub fn get_user_info() -> (PathBuf, Option<u32>, Option<u32>) {
    if let Some(user) = target_user() {
        let uid = user.uid.as_raw();
        let gid = user.gid.as_raw();
        return (user.dir, Some(uid), Some(gid));
    }
    match dirs::home_dir() {
        Some(home) => (home, None, None),
        None => {
            eprintln!("Warning: could not determine home directory, using /tmp");
            (PathBuf::from("/tmp"), None, None)
        }
    }
}

pub fn get_user_home() -> PathBuf {
    get_user_info().0
}

pub fn create_dir_all_with_owner(path: &std::path::Path, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    let mut to_create = Vec::new();
    let mut current = path.to_path_buf();

    while !current.exists() {
        to_create.push(current.clone());
        if let Some(parent) = current.parent() {
            current = parent.to_path_buf();
        } else {
            break;
        }
    }

    for dir in to_create.into_iter().rev() {
        std::fs::create_dir(&dir)?;
        if let (Some(u), Some(g)) = (uid, gid) {
            if let Err(e) = chown(&dir, Some(u), Some(g)) {
                eprintln!("Warning: failed to chown {}: {}", dir.display(), e);
            }
        }
    }

    Ok(())
}

/// Where hdas keeps its own database; never monitored or deleted
pub fn data_dir() -> PathBuf {
    get_user_home().join(".local/share/hdas")
}

impl Database {
    pub fn new() -> Result<Self> {
        let (_, uid, gid) = get_user_info();
        let db_dir = data_dir();
        create_dir_all_with_owner(&db_dir, uid, gid)?;

        let db_path = db_dir.join("attributions.db");
        let conn = Connection::open(&db_path)?;
        // The monitor (root) and CLI invocations write concurrently; without
        // a busy timeout, contention surfaces as immediate SQLITE_BUSY errors.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::migrate(&conn)?;

        if let (Some(uid), Some(gid)) = (uid, gid) {
            if let Err(e) = chown(&db_path, Some(uid), Some(gid)) {
                eprintln!("Warning: failed to chown {}: {}", db_path.display(), e);
            }
        }

        Ok(Self { conn })
    }

    fn migrate(conn: &Connection) -> Result<()> {
        let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;

        match version {
            0 => {
                // May be: (a) fresh DB, (b) old schema, (c) current schema but never stamped
                let has_new_schema = conn
                    .prepare("SELECT created_by_package FROM files LIMIT 1")
                    .is_ok();

                if has_new_schema {
                    // Already on the v1 schema — just stamp it
                    conn.execute("PRAGMA user_version = 1", [])?;
                    return Self::migrate(conn);
                }

                let old_table_exists = conn
                    .prepare("SELECT path FROM files LIMIT 1")
                    .is_ok();

                if old_table_exists {
                    conn.execute_batch(
                        "CREATE TABLE files_new (
                            path TEXT PRIMARY KEY,
                            created_by_package TEXT,
                            created_by_process TEXT,
                            created_at INTEGER,
                            last_accessed_by_package TEXT,
                            last_accessed_by_process TEXT,
                            last_accessed_at INTEGER
                        );
                        INSERT INTO files_new (
                            path,
                            created_by_package, created_by_process, created_at,
                            last_accessed_by_package, last_accessed_by_process, last_accessed_at
                        )
                        SELECT
                            path,
                            package, process, first_seen,
                            package, process, last_seen
                        FROM files;
                        DROP TABLE files;
                        ALTER TABLE files_new RENAME TO files;
                        CREATE INDEX idx_package ON files(created_by_package);
                        CREATE INDEX idx_last_package ON files(last_accessed_by_package);"
                    )?;
                } else {
                    conn.execute(
                        "CREATE TABLE IF NOT EXISTS files (
                            path TEXT PRIMARY KEY,
                            created_by_package TEXT,
                            created_by_process TEXT,
                            created_at INTEGER,
                            last_accessed_by_package TEXT,
                            last_accessed_by_process TEXT,
                            last_accessed_at INTEGER
                        )",
                        [],
                    )?;
                    conn.execute(
                        "CREATE INDEX IF NOT EXISTS idx_package ON files(created_by_package)",
                        [],
                    )?;
                    conn.execute(
                        "CREATE INDEX IF NOT EXISTS idx_last_package ON files(last_accessed_by_package)",
                        [],
                    )?;
                }
                conn.execute("PRAGMA user_version = 1", [])?;
                return Self::migrate(conn);
            }
            1 => {
                // Binary paths for packages whose installed state can only be
                // checked on disk (AppImage, local binaries)
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS package_paths (
                        package TEXT PRIMARY KEY,
                        path TEXT NOT NULL,
                        seen_at INTEGER
                    );
                    PRAGMA user_version = 2;"
                )?;
            }
            2 => {} // current version
            v => return Err(anyhow::anyhow!("Unknown database schema version: {}", v)),
        }

        Ok(())
    }

    pub fn record_access(&self, path: &str, package: &str, process: &str, is_ignored: bool) -> Result<()> {
        let now = chrono::Utc::now().timestamp();

        if is_ignored {
            let exists: bool = self.conn.query_row(
                "SELECT 1 FROM files WHERE path = ?1",
                [path],
                |_| Ok(true)
            ).unwrap_or(false);

            if exists {
                self.conn.execute(
                    "UPDATE files SET
                        last_accessed_by_package = ?2,
                        last_accessed_by_process = ?3,
                        last_accessed_at = ?4
                     WHERE path = ?1",
                    params![path, package, process, now],
                )?;
            } else {
                self.conn.execute(
                    "INSERT INTO files (
                        path,
                        created_by_package, created_by_process, created_at,
                        last_accessed_by_package, last_accessed_by_process, last_accessed_at
                    ) VALUES (?1, 'unknown', ?3, ?4, ?2, ?3, ?4)",
                    params![path, package, process, now],
                )?;
            }
        } else {
            self.conn.execute(
                "INSERT INTO files (
                    path,
                    created_by_package, created_by_process, created_at,
                    last_accessed_by_package, last_accessed_by_process, last_accessed_at
                ) VALUES (?1, ?2, ?3, ?4, ?2, ?3, ?4)
                ON CONFLICT(path) DO UPDATE SET
                    last_accessed_by_package = ?2,
                    last_accessed_by_process = ?3,
                    last_accessed_at = ?4,
                    created_by_package = CASE
                        WHEN created_by_package = 'unknown' THEN ?2
                        ELSE created_by_package
                    END,
                    created_by_process = CASE
                        WHEN created_by_package = 'unknown' THEN ?3
                        ELSE created_by_process
                    END,
                    created_at = CASE
                        WHEN created_by_package = 'unknown' THEN ?4
                        ELSE created_at
                    END",
                params![path, package, process, now],
            )?;
        }

        Ok(())
    }

    pub fn prune_deleted(&self) -> Result<usize> {
        let mut stmt = self.conn.prepare("SELECT path FROM files")?;
        let paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let to_delete: Vec<String> = paths
            .into_iter()
            .filter(|p| !std::path::Path::new(p).exists())
            .collect();

        let count = to_delete.len();
        self.batch_delete(&to_delete)?;
        Ok(count)
    }

    fn batch_delete(&self, paths: &[String]) -> Result<()> {
        for chunk in paths.chunks(500) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!("DELETE FROM files WHERE path IN ({})", placeholders.join(", "));
            let params: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
            self.conn.prepare(&sql)?.execute(params.as_slice())?;
        }
        Ok(())
    }

    /// Drop records `is_protected` rejects (malformed paths like "~/.config/.",
    /// monitored roots, hdas's own data). Older monitors recorded these.
    pub fn prune_unsafe(&self, is_protected: impl Fn(&str) -> bool) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT path FROM files")?;
        let paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let pruned: Vec<String> = paths
            .into_iter()
            .filter(|p| is_protected(p))
            .collect();

        self.batch_delete(&pruned)?;
        Ok(pruned)
    }

    pub fn prune_excluded(&self, excluded_paths: &[String]) -> Result<Vec<String>> {
        if excluded_paths.is_empty() {
            return Ok(vec![]);
        }

        let mut stmt = self.conn.prepare("SELECT path FROM files")?;
        let paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let pruned: Vec<String> = paths
            .into_iter()
            .filter(|path| {
                excluded_paths.iter().any(|ex| {
                    let base = ex.trim_end_matches('/');
                    path.starts_with(base)
                        && (path.len() == base.len() || path[base.len()..].starts_with('/'))
                })
            })
            .collect();

        self.batch_delete(&pruned)?;
        Ok(pruned)
    }

    pub fn query_file(&self, pattern: &str) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT path,
                    created_by_package, created_by_process, created_at,
                    last_accessed_by_package, last_accessed_by_process, last_accessed_at
             FROM files WHERE path LIKE ?1"
        )?;

        let pattern = format!("%{}%", pattern);
        let records = stmt.query_map([pattern], |row| {
            Ok(FileRecord {
                path: row.get(0)?,
                created_by_package: row.get(1)?,
                created_by_process: row.get(2)?,
                created_at: row.get(3)?,
                last_accessed_by_package: row.get(4)?,
                last_accessed_by_process: row.get(5)?,
                last_accessed_at: row.get(6)?,
            })
        })?;

        records.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn query_package(&self, package: &str) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT path,
                    created_by_package, created_by_process, created_at,
                    last_accessed_by_package, last_accessed_by_process, last_accessed_at
             FROM files WHERE created_by_package = ?1 ORDER BY last_accessed_at DESC"
        )?;

        let records = stmt.query_map([package], |row| {
            Ok(FileRecord {
                path: row.get(0)?,
                created_by_package: row.get(1)?,
                created_by_process: row.get(2)?,
                created_at: row.get(3)?,
                last_accessed_by_package: row.get(4)?,
                last_accessed_by_process: row.get(5)?,
                last_accessed_at: row.get(6)?,
            })
        })?;

        records.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn query_directory(&self, dir: &str) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT path,
                    created_by_package, created_by_process, created_at,
                    last_accessed_by_package, last_accessed_by_process, last_accessed_at
             FROM files WHERE path LIKE ?1 ORDER BY path"
        )?;

        let pattern = format!("{}%", dir.trim_end_matches('/'));
        let records = stmt.query_map([pattern], |row| {
            Ok(FileRecord {
                path: row.get(0)?,
                created_by_package: row.get(1)?,
                created_by_process: row.get(2)?,
                created_at: row.get(3)?,
                last_accessed_by_package: row.get(4)?,
                last_accessed_by_process: row.get(5)?,
                last_accessed_at: row.get(6)?,
            })
        })?;

        records.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_all(&self) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT path,
                    created_by_package, created_by_process, created_at,
                    last_accessed_by_package, last_accessed_by_process, last_accessed_at
             FROM files ORDER BY last_accessed_at DESC"
        )?;

        let records = stmt.query_map([], |row| {
            Ok(FileRecord {
                path: row.get(0)?,
                created_by_package: row.get(1)?,
                created_by_process: row.get(2)?,
                created_at: row.get(3)?,
                last_accessed_by_package: row.get(4)?,
                last_accessed_by_process: row.get(5)?,
                last_accessed_at: row.get(6)?,
            })
        })?;

        records.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn get_stats(&self) -> Result<(usize, usize, String)> {
        let file_count: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM files", [], |row| row.get(0)
        )?;

        let package_count: usize = self.conn.query_row(
            "SELECT COUNT(DISTINCT created_by_package) FROM files", [], |row| row.get(0)
        )?;

        let db_path = get_user_home().join(".local/share/hdas/attributions.db");
        let db_location = db_path.to_string_lossy().to_string();

        Ok((file_count, package_count, db_location))
    }

    pub fn get_orphans(&self) -> Result<Vec<String>> {
        let config = crate::config::Config::load()?;
        let installed = match crate::pkgmgr::PkgMgr::resolve_optional(&config)? {
            Some(pm) => Some(pm.list_installed()
                .map_err(|e| anyhow::anyhow!("Failed to list installed packages via {}: {}", pm.name(), e))?),
            None => None,
        };

        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT created_by_package FROM files WHERE created_by_package != 'unknown'"
        )?;

        let tracked: Vec<String> = stmt.query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;

        let paths = self.get_package_paths()?;
        let (home, uid, _) = get_user_info();
        let user = uid
            .and_then(|u| User::from_uid(nix::unistd::Uid::from_raw(u)).ok().flatten())
            .map(|u| u.name)
            .or_else(|| std::env::var("USER").ok());
        let check = crate::sources::InstalledCheck::new(&home, user, &paths);

        // Only a source that positively reports a package gone may mark it
        // orphaned; clean-orphans deletes whatever this returns.
        Ok(tracked.into_iter()
            .filter(|p| match crate::sources::Source::parse(p) {
                Some(_) => check.is_installed(p) == Some(false),
                None => installed.as_ref().is_some_and(|set| !set.contains(p)),
            })
            .collect())
    }

    pub fn record_package_path(&self, package: &str, path: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO package_paths (package, path, seen_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(package) DO UPDATE SET path = excluded.path, seen_at = excluded.seen_at",
            params![package, path, chrono::Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn get_package_paths(&self) -> Result<std::collections::HashMap<String, String>> {
        let mut stmt = self.conn.prepare("SELECT package, path FROM package_paths")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Get all file records for a list of packages (used by recheck).
    pub fn get_files_for_packages(&self, packages: &[String]) -> Result<Vec<FileRecord>> {
        if packages.is_empty() {
            return Ok(vec![]);
        }
        let placeholders: Vec<String> = (1..=packages.len()).map(|i| format!("?{}", i)).collect();
        let sql = format!(
            "SELECT path,
                    created_by_package, created_by_process, created_at,
                    last_accessed_by_package, last_accessed_by_process, last_accessed_at
             FROM files WHERE created_by_package IN ({})
             ORDER BY created_by_package, path",
            placeholders.join(", ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = packages.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
        let records = stmt.query_map(params.as_slice(), |row| {
            Ok(FileRecord {
                path: row.get(0)?,
                created_by_package: row.get(1)?,
                created_by_process: row.get(2)?,
                created_at: row.get(3)?,
                last_accessed_by_package: row.get(4)?,
                last_accessed_by_process: row.get(5)?,
                last_accessed_at: row.get(6)?,
            })
        })?;
        records.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Reassign a file's created_by_package to a new owner.
    pub fn reassign_file(&self, path: &str, new_package: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE files SET created_by_package = ?2 WHERE path = ?1",
            params![path, new_package],
        )?;
        Ok(())
    }

    /// Entries ending in '*' match by prefix ("flatpak:*").
    pub fn prune_ignored_packages(&self, ignored_packages: &[String]) -> Result<usize> {
        let mut pruned = 0;
        for pattern in ignored_packages {
            pruned += match pattern.strip_suffix('*') {
                Some(prefix) => self.conn.execute(
                    "DELETE FROM files WHERE substr(created_by_package, 1, length(?1)) = ?1",
                    [prefix],
                )?,
                None => self.conn.execute("DELETE FROM files WHERE created_by_package = ?1", [pattern])?,
            };
        }
        Ok(pruned)
    }

    pub fn delete_file_records(&self, paths: &[String]) -> Result<usize> {
        if paths.is_empty() {
            return Ok(0);
        }
        let mut total = 0;
        for chunk in paths.chunks(500) {
            let placeholders: Vec<String> = (1..=chunk.len()).map(|i| format!("?{}", i)).collect();
            let sql = format!("DELETE FROM files WHERE path IN ({})", placeholders.join(", "));
            let params: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
            total += self.conn.prepare(&sql)?.execute(params.as_slice())?;
        }
        Ok(total)
    }

    pub fn forget_package(&self, package: &str) -> Result<usize> {
        let deleted = self.conn.execute(
            "DELETE FROM files WHERE created_by_package = ?1",
            [package],
        )?;
        Ok(deleted)
    }

    pub fn path_exists(&self, path: &str) -> bool {
        self.conn.query_row(
            "SELECT 1 FROM files WHERE path = ?1",
            [path],
            |_| Ok(true)
        ).unwrap_or(false)
    }

    pub fn get_last_event_time(&self) -> Result<Option<i64>> {
        let result: Option<i64> = self.conn.query_row(
            "SELECT MAX(last_accessed_at) FROM files",
            [],
            |row| row.get(0),
        )?;
        Ok(result)
    }

    pub fn path_has_known_creator(&self, path: &str) -> bool {
        self.conn.query_row(
            "SELECT 1 FROM files WHERE path = ?1 AND created_by_package != 'unknown'",
            [path],
            |_| Ok(true)
        ).unwrap_or(false)
    }
}

#[derive(Debug, Serialize)]
pub struct FileRecord {
    pub path: String,
    pub created_by_package: String,
    pub created_by_process: String,
    pub created_at: i64,
    pub last_accessed_by_package: String,
    pub last_accessed_by_process: String,
    pub last_accessed_at: i64,
}

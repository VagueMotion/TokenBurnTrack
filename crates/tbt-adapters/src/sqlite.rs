use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, ErrorCode, OpenFlags};

pub(crate) fn open_read_only(path: &Path, immutable: bool) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(read_only_uri(path, immutable), flags)
}

pub(crate) fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn read_only_uri(path: &Path, immutable: bool) -> String {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut uri = String::from("file:");
    for c in path.to_string_lossy().chars() {
        match c {
            '\\' => uri.push('/'),
            '?' | '#' | '%' | ' ' => uri.push_str(&format!("%{:02X}", c as u32)),
            c => uri.push(c),
        }
    }
    uri.push_str("?mode=ro");
    if immutable {
        uri.push_str("&immutable=1");
    }
    uri
}

pub(crate) fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

pub(crate) fn is_read_only(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::ReadOnly)
}

pub(crate) fn is_cannot_open(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::CannotOpen)
}

pub(crate) struct Snapshot {
    _dir: TempSnapshotDir,
    pub(crate) db_path: PathBuf,
}

struct TempSnapshotDir(PathBuf);

impl TempSnapshotDir {
    fn create() -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..64 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("tbt-sqlite-{pid}-{n}"));
            match builder.create(&dir) {
                Ok(()) => return Ok(TempSnapshotDir(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create unique temporary directory",
        ))
    }
}

impl Drop for TempSnapshotDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copies a SQLite database and its `-wal` sibling (without `-shm`) into a
/// private temporary directory so SQLite can replay the WAL even when the
/// source directory is read-only.
pub(crate) fn copy_to_snapshot(path: &Path) -> std::io::Result<Snapshot> {
    let dir = TempSnapshotDir::create()?;
    let name = path
        .file_name()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| OsStr::new("db.sqlite"));
    let db_path = dir.0.join(name);
    std::fs::copy(path, &db_path)?;
    match std::fs::copy(wal_path(path), wal_path(&db_path)) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(Snapshot { _dir: dir, db_path })
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |r| r.get(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_escapes_special_characters() {
        assert_eq!(
            read_only_uri(Path::new("/a b/x?y#z%.db"), false),
            "file:/a%20b/x%3Fy%23z%25.db?mode=ro"
        );
        assert_eq!(
            read_only_uri(Path::new("/d/opencode.db"), true),
            "file:/d/opencode.db?mode=ro&immutable=1"
        );
    }
}

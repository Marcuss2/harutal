//! Advisory single-writer session locking.
//!
//! Only one writer may own a session at a time. The `session.lock` file records the holder's
//! `pid` and `host` and is held with a non-blocking exclusive advisory lock for the lifetime of
//! [`SessionLock`]. A second instance detects the held lock and opens the session read-only (or
//! refuses writes) until the lock is released. Read-only viewers never mutate the log and do
//! not need the lock.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::fs::{SessionDir, StoreError, io_error};

/// Identity of the process holding (or last holding) a session writer lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockHolder {
    /// The holder process id.
    pub pid: u32,
    /// The holder host name.
    pub host: String,
}

/// An exclusive advisory writer lock held for the lifetime of the value.
///
/// Dropping the value releases the lock. The lock file itself remains on disk.
#[derive(Debug)]
pub struct SessionLock {
    file: File,
    path: PathBuf,
    holder: LockHolder,
}

impl SessionLock {
    /// Acquires the session writer lock or reports who holds it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Locked`] when another writer holds the lock, or [`StoreError::Io`]
    /// when the lock file cannot be opened or written.
    pub fn acquire_writer(dir: &SessionDir) -> Result<Self, StoreError> {
        if let Some(lock) = Self::try_acquire_writer(dir)? {
            return Ok(lock);
        }
        let holder = Self::read_holder(dir).ok().flatten();
        Err(StoreError::Locked {
            path: dir.lock_path(),
            pid: holder.as_ref().map(|holder| holder.pid),
            host: holder.map(|holder| holder.host),
        })
    }

    /// Attempts to acquire the writer lock, returning `Ok(None)` when it is already held.
    ///
    /// Callers use `None` to open the session read-only instead of failing.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the lock file cannot be opened or written.
    pub fn try_acquire_writer(dir: &SessionDir) -> Result<Option<Self>, StoreError> {
        let path = dir.lock_path();
        if let Some(parent) = path.parent() {
            crate::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|source| io_error(&path, source))?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(io_error(&path, error)),
        }
        let holder = LockHolder {
            pid: std::process::id(),
            host: hostname(),
        };
        file.set_len(0).map_err(|source| io_error(&path, source))?;
        let contents = format!("pid={}\nhost={}\n", holder.pid, holder.host);
        let mut handle = &file;
        handle
            .write_all(contents.as_bytes())
            .map_err(|source| io_error(&path, source))?;
        handle
            .sync_all()
            .map_err(|source| io_error(&path, source))?;
        Ok(Some(Self { file, path, holder }))
    }

    /// Returns `true` when another writer currently holds the session lock.
    ///
    /// A lock file left behind by a crashed process is not considered locked once its advisory
    /// lock is released by the kernel.
    #[must_use]
    pub fn is_locked(dir: &SessionDir) -> bool {
        let path = dir.lock_path();
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            return false;
        };
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                let _unlock_result = fs2::FileExt::unlock(&file);
                false
            }
            Err(error) => error.kind() == std::io::ErrorKind::WouldBlock,
        }
    }

    /// Reads the holder identity recorded in `session.lock`.
    ///
    /// The recorded identity is authoritative only while [`SessionLock::is_locked`] is `true`;
    /// a stale file from a released lock may still carry the previous holder.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the lock file exists but cannot be read.
    pub fn read_holder(dir: &SessionDir) -> Result<Option<LockHolder>, StoreError> {
        let path = dir.lock_path();
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(&path, error)),
        };
        Ok(parse_holder(&contents))
    }

    /// Returns the identity of this lock's holder.
    #[must_use]
    pub fn holder(&self) -> &LockHolder {
        &self.holder
    }

    /// Returns the lock file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _unlock_result = fs2::FileExt::unlock(&self.file);
    }
}

fn parse_holder(contents: &str) -> Option<LockHolder> {
    let mut pid = None;
    let mut host = None;
    for line in contents.lines() {
        if let Some(value) = line.strip_prefix("pid=") {
            pid = value.parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("host=") {
            host = Some(value.to_owned());
        }
    }
    Some(LockHolder {
        pid: pid?,
        host: host?,
    })
}

fn hostname() -> String {
    if let Ok(raw) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(name) = std::env::var("HOSTNAME")
        && !name.is_empty()
    {
        return name;
    }
    "unknown".to_owned()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harutal_core::events::SessionHeader;
    use harutal_core::ids::SessionId;

    use super::*;
    use crate::jsonl::JsonlLog;

    fn session_dir() -> (tempfile::TempDir, SessionDir) {
        let temp = tempfile::tempdir().unwrap();
        let dir = SessionDir::new(temp.path().join("session"));
        dir.ensure_layout().unwrap();
        (temp, dir)
    }

    fn header() -> SessionHeader {
        let session_id: SessionId = "0190f3a0-7c1e-7b2a-9d55-2f7a5f0b6c11".parse().unwrap();
        let timestamp = "2026-01-02T03:04:05.006Z".parse().unwrap();
        SessionHeader::new(session_id, timestamp, PathBuf::from("/workspace"), "0.0.0")
    }

    #[test]
    fn unlocked_directory_reports_not_locked() {
        let (_temp, dir) = session_dir();
        assert!(!SessionLock::is_locked(&dir));
        assert_eq!(SessionLock::read_holder(&dir).unwrap(), None);
    }

    #[test]
    fn acquire_writer_records_pid_and_host_and_blocks_second_writer() {
        let (_temp, dir) = session_dir();
        let lock = SessionLock::acquire_writer(&dir).unwrap();
        assert_eq!(lock.holder().pid, std::process::id());
        assert!(!lock.holder().host.is_empty());
        assert_eq!(lock.path(), dir.lock_path());
        assert!(SessionLock::is_locked(&dir));
        let recorded = SessionLock::read_holder(&dir).unwrap().unwrap();
        assert_eq!(recorded, *lock.holder());
        let contents = fs::read_to_string(dir.lock_path()).unwrap();
        assert!(contents.contains(&format!("pid={}", std::process::id())));
        assert!(contents.contains("host="));

        let error = SessionLock::acquire_writer(&dir).unwrap_err();
        match error {
            StoreError::Locked { path, pid, host } => {
                assert_eq!(path, dir.lock_path());
                assert_eq!(pid, Some(std::process::id()));
                assert_eq!(host, Some(lock.holder().host.clone()));
            }
            other => panic!("expected Locked, got {other:?}"),
        }
        assert!(SessionLock::try_acquire_writer(&dir).unwrap().is_none());

        drop(lock);
        assert!(!SessionLock::is_locked(&dir));
        let reacquired = SessionLock::try_acquire_writer(&dir).unwrap();
        assert!(reacquired.is_some());
    }

    #[test]
    fn read_only_viewer_can_read_while_writer_lock_is_held() {
        let (_temp, dir) = session_dir();
        let log = JsonlLog::for_session(&dir);
        log.create(&header()).unwrap();
        let _lock = SessionLock::acquire_writer(&dir).unwrap();
        assert!(SessionLock::is_locked(&dir));
        let prefix = log.read_valid_prefix().unwrap();
        assert_eq!(prefix.header, header());
        assert!(prefix.events.is_empty());
    }

    #[test]
    fn stale_lock_file_without_held_lock_is_not_locked() {
        let (_temp, dir) = session_dir();
        fs::write(dir.lock_path(), "pid=999999\nhost=stale-host\n").unwrap();
        assert!(!SessionLock::is_locked(&dir));
        assert_eq!(
            SessionLock::read_holder(&dir).unwrap(),
            Some(LockHolder {
                pid: 999_999,
                host: "stale-host".to_owned(),
            })
        );
        let lock = SessionLock::acquire_writer(&dir).unwrap();
        assert_eq!(lock.holder().pid, std::process::id());
        let recorded = SessionLock::read_holder(&dir).unwrap().unwrap();
        assert_eq!(recorded, *lock.holder());
    }

    #[test]
    fn malformed_lock_file_content_has_no_holder() {
        let (_temp, dir) = session_dir();
        fs::write(dir.lock_path(), "garbage without pid\n").unwrap();
        assert_eq!(SessionLock::read_holder(&dir).unwrap(), None);
        assert!(!SessionLock::is_locked(&dir));
    }
}

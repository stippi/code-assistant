//! Filesystem utilities for safe multi-process persistence.
//!
//! Provides:
//! - **Atomic writes** via write-to-temp-then-rename, so a crash mid-write never
//!   leaves a partially-written file.
//! - **Advisory file locking** via `fs2` (`flock` on POSIX, `LockFile` on
//!   Windows) to serialise read-modify-write cycles across processes.
//! - **Per-session agent lock files** to enforce a single active agent loop per
//!   session across independent code-assistant instances.

use anyhow::{Context, Result};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::debug;

// ---------------------------------------------------------------------------
// Atomic write
// ---------------------------------------------------------------------------

/// Write `data` to `path` atomically ([`atomic_file`]): a temporary file in
/// the same directory is renamed over `path`, so a crash mid-write never
/// leaves a partial file. A symlink at `path` stays a symlink with its target
/// replaced.
///
/// The files hold session data, configuration (MCP server headers and
/// environment variables among it) and UI state, so they are readable only
/// by the owner: a new file gets `0600`, an existing one is narrowed to
/// at most that and never widened.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    write_via_temp_file(path, data, File::sync_all)
}

/// Like [`atomic_write`], but the data is only handed to the drive, not
/// flushed from its cache (`F_FULLFSYNC` on macOS, which takes milliseconds
/// per call). For files that a later [`atomic_write`] or synced append
/// refers to: that flush makes both durable, in order.
pub fn atomic_write_unflushed(path: &Path, data: &[u8]) -> Result<()> {
    write_via_temp_file(path, data, hand_to_drive)
}

#[cfg(target_vendor = "apple")]
fn hand_to_drive(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_vendor = "apple"))]
fn hand_to_drive(file: &File) -> std::io::Result<()> {
    file.sync_data()
}

fn write_via_temp_file(
    path: &Path,
    data: &[u8],
    sync: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<()> {
    atomic_file::write_with(path, data, atomic_file::Access::OwnerOnly, sync)
        .with_context(|| format!("atomic_write: failed to write {}", path.display()))
}

/// Convenience wrapper: serialise `data` as pretty JSON and write atomically.
pub fn atomic_write_json<T: serde::Serialize + ?Sized>(path: &Path, data: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(data)?;
    atomic_write(path, json.as_bytes())
}

// ---------------------------------------------------------------------------
// Advisory file locking for metadata operations
// ---------------------------------------------------------------------------

/// A guard that holds an exclusive advisory lock on a file.
///
/// The lock is released when this guard is dropped.  If the process crashes the
/// OS releases the lock automatically (`flock` semantics).
pub struct FileLockGuard {
    _file: File,
}

/// Acquire an exclusive advisory lock on the given lock-file path.
///
/// Creates the lock file if it doesn't exist.  Blocks until the lock is
/// acquired.
pub fn lock_exclusive(lock_path: &Path) -> Result<FileLockGuard> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;

    file.lock_exclusive().with_context(|| {
        format!(
            "failed to acquire exclusive lock on {}",
            lock_path.display()
        )
    })?;

    Ok(FileLockGuard { _file: file })
}

// ---------------------------------------------------------------------------
// Per-session agent lock
// ---------------------------------------------------------------------------

/// An RAII guard for the per-session agent lock.
///
/// While this guard exists, no other process (or the same process) can acquire
/// the agent lock for the same session.  The lock is released on drop or
/// process exit.
pub struct AgentLockGuard {
    _file: File,
    path: PathBuf,
}

impl AgentLockGuard {
    /// Path of the underlying lock file (useful for diagnostics).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgentLockGuard {
    fn drop(&mut self) {
        // The flock is released when the file descriptor is closed (automatic).
        // We also try to delete the lock file for cleanliness, but this is
        // best-effort — the presence of the file alone doesn't indicate a lock.
        let _ = fs::remove_file(&self.path);
        debug!("Released agent lock: {}", self.path.display());
    }
}

/// Try to acquire the agent lock for a session.
///
/// Returns `Ok(Some(guard))` if the lock was acquired, `Ok(None)` if another
/// process already holds it.  The lock file lives in the session's folder
/// (`SessionLayout::agent_lock`).
pub fn try_acquire_agent_lock(lock_path: &Path) -> Result<Option<AgentLockGuard>> {
    let lock_path = lock_path.to_path_buf();
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open agent lock file {}", lock_path.display()))?;

    // Non-blocking try-lock
    match file.try_lock_exclusive() {
        Ok(()) => {
            // Write PID for diagnostics
            let mut f = &file;
            let _ = f.write_all(format!("{}", std::process::id()).as_bytes());
            let _ = f.flush();
            debug!("Acquired agent lock: {}", lock_path.display());
            Ok(Some(AgentLockGuard {
                _file: file,
                path: lock_path,
            }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            debug!("Agent lock already held: {}", lock_path.display());
            Ok(None)
        }

        Err(e) => {
            // On some platforms the error kind for "already locked" may differ
            // from WouldBlock.  Check the raw OS error as a fallback.
            if let Some(raw) = e.raw_os_error() {
                let is_lock_busy = {
                    #[cfg(unix)]
                    {
                        // EAGAIN/EWOULDBLOCK: 11 on Linux, 35 on macOS
                        raw == 11 || raw == 35
                    }
                    #[cfg(windows)]
                    {
                        // ERROR_LOCK_VIOLATION (33) or ERROR_IO_PENDING (997)
                        raw == 33 || raw == 997
                    }
                    #[cfg(not(any(unix, windows)))]
                    {
                        let _ = raw;
                        false
                    }
                };

                if is_lock_busy {
                    debug!(
                        "Agent lock already held: {} (raw os error {raw})",
                        lock_path.display()
                    );
                    return Ok(None);
                }
            }
            Err(anyhow::anyhow!(
                "failed to try-lock agent lock file {}: {}",
                lock_path.display(),
                e
            ))
        }
    }
}

/// Check whether the agent lock at `lock_path` is held by *this* process.
///
/// The lock file contains the PID of the process that acquired the lock (see
/// [`try_acquire_agent_lock`]).  This function reads that PID and compares it
/// to the current process.  It does **not** check whether the lock is
/// actually held (use [`is_agent_locked`] for that); it only answers the
/// question "is the lock file claimed by me?".
///
/// Returns `false` if the file does not exist, cannot be read, or contains a
/// PID that differs from the current process.
pub fn agent_lock_belongs_to_current_process(lock_path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(pid) = content.trim().parse::<u32>() else {
        return false;
    };
    pid == std::process::id()
}

/// Check whether a session's agent lock is currently held by another process.
///
/// Returns `true` if the lock is held (i.e. we cannot acquire it),
/// `false` if it is free.
pub fn is_agent_locked(lock_path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().create(false).write(true).open(lock_path) else {
        return false; // File doesn't exist → not locked
    };

    match file.try_lock_exclusive() {
        Ok(()) => {
            // We acquired the lock → it wasn't held.  Release immediately.
            let _ = file.unlock();
            false
        }
        Err(_) => true, // Cannot acquire → held by another process
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn atomic_write_creates_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.json");

        atomic_write(&path, b"hello").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    }

    #[test]
    fn atomic_write_overwrites_existing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.json");

        fs::write(&path, "old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_a_symlink_and_never_widens_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let target = dir.path().join("dotfiles-tools.json");
        fs::write(&target, "old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).unwrap();
        let link = dir.path().join("tools.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        atomic_write(&link, b"new").unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_owner_only_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("mcp-servers.json");
        atomic_write(&path, b"{}").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn atomic_write_json_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("data.json");

        let data = vec!["alpha", "beta"];
        atomic_write_json(&path, &data).unwrap();

        let loaded: Vec<String> =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded, data);
    }

    #[test]
    fn lock_exclusive_and_release() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");

        let guard = lock_exclusive(&lock_path).unwrap();
        assert!(lock_path.exists());
        drop(guard);
    }

    #[test]
    fn agent_lock_acquire_and_release() {
        let dir = tempdir().unwrap();
        let lock = dir.path().join("sessions/sess1/agent.lock");

        // First acquire should succeed, creating the session folder
        let guard = try_acquire_agent_lock(&lock).unwrap();
        assert!(guard.is_some());

        // Second acquire from same process should fail (already locked)
        let guard2 = try_acquire_agent_lock(&lock).unwrap();
        assert!(guard2.is_none());

        assert!(is_agent_locked(&lock));
        assert!(agent_lock_belongs_to_current_process(&lock));

        drop(guard);
        assert!(!is_agent_locked(&lock));
    }

    #[test]
    fn agent_lock_different_sessions_independent() {
        let dir = tempdir().unwrap();

        let guard1 = try_acquire_agent_lock(&dir.path().join("sess1/agent.lock")).unwrap();
        assert!(guard1.is_some());

        let guard2 = try_acquire_agent_lock(&dir.path().join("sess2/agent.lock")).unwrap();
        assert!(guard2.is_some());

        drop(guard1);
        drop(guard2);
    }

    #[test]
    fn is_agent_locked_returns_false_when_no_file() {
        let dir = tempdir().unwrap();
        assert!(!is_agent_locked(&dir.path().join("nonexistent/agent.lock")));
    }
}

//! Replace a file in one step, for configuration and state files.
//!
//! The new content goes to a temporary file in the same directory as the
//! file it replaces, is flushed, and is then renamed over it: readers see the
//! old content or the new one, never a partial write. On failure the
//! temporary file is removed.
//!
//! - A symlink at the path stays a symlink: the file it points to is replaced
//!   (dotfile repositories link config files like this).
//! - An existing file keeps its permissions; [`Access::OwnerOnly`] narrows
//!   them to the owner but never widens them.
//! - A new file gets the default mode (umask applied), or `0600` with
//!   [`Access::OwnerOnly`].
//!
//! Modes are a Unix notion; on Windows the file gets the attributes of a new
//! file, and `std::fs::rename` replaces an existing target.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Who may read the written file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Access {
    /// A new file gets the default mode; an existing file keeps its mode.
    #[default]
    Default,
    /// Only the owner may read and write (`0600`): for files that can hold
    /// secrets. An existing file keeps no permission beyond `0600` and gains
    /// none it did not have.
    OwnerOnly,
}

/// Replace `path` with `bytes` ([`Access::Default`], flushed to the drive).
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, Access::Default, File::sync_all)
}

/// Replace `path` with `bytes`, readable only by the owner
/// ([`Access::OwnerOnly`], flushed to the drive).
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, Access::OwnerOnly, File::sync_all)
}

/// Replace `path` with `bytes`, calling `sync` on the temporary file before
/// the rename (for callers that flush differently, e.g. without
/// `F_FULLFSYNC` on macOS). Creates missing parent directories.
pub fn write_with(
    path: &Path,
    bytes: &[u8],
    access: Access,
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    let target = resolve_symlinks(path)?;
    let dir = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = target
        .file_name()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a file path: {}", path.display()),
            )
        })?
        .to_string_lossy()
        .into_owned();
    std::fs::create_dir_all(&dir)?;

    let existing = match std::fs::metadata(&target) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    let (temp, file) = create_temp(&dir, &name, access, existing.is_none())?;
    let written = (|| {
        let mut file = file;
        set_mode(&file, access, existing)?;
        file.write_all(bytes)?;
        sync(&file)?;
        drop(file);
        std::fs::rename(&temp, &target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// The file `path` finally names: symlinks followed, also dangling ones (the
/// write then creates their target). A relative link target is taken
/// relative to the link's directory.
fn resolve_symlinks(path: &Path) -> io::Result<PathBuf> {
    // Same limit as Linux's MAXSYMLINKS.
    const MAX_LINKS: usize = 40;
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let link = std::fs::read_link(&current)?;
                current = match current.parent() {
                    Some(parent) if link.is_relative() => parent.join(link),
                    _ => link,
                };
            }
            Ok(_) => return Ok(current),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links: {}",
        path.display()
    )))
}

/// A new, exclusively created temporary file next to the target. It starts
/// as `0600`, except for a new file with default access, which takes the
/// umask's default right away.
fn create_temp(dir: &Path, name: &str, access: Access, new: bool) -> io::Result<(PathBuf, File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let default_new = new && access == Access::Default;
        options.mode(if default_new { 0o666 } else { 0o600 });
    }
    #[cfg(not(unix))]
    let _ = (access, new);

    loop {
        let temp = dir.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            // Left behind by an earlier process with the same id.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
fn set_mode(file: &File, access: Access, existing: Option<std::fs::Permissions>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match (access, existing) {
        (Access::Default, Some(existing)) => existing.mode() & 0o7777,
        (Access::OwnerOnly, Some(existing)) => existing.mode() & 0o600,
        (Access::OwnerOnly, None) => 0o600,
        // Created with the umask's default already.
        (Access::Default, None) => return Ok(()),
    };
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(
    _file: &File,
    _access: Access,
    _existing: Option<std::fs::Permissions>,
) -> io::Result<()> {
    // A read-only attribute copied to the temporary file would make the
    // rename over the target fail on Windows.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_a_new_file_and_its_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/config.json");
        write(&path, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        assert_eq!(names(&dir.path().join("a/b")), ["config.json"]);
    }

    #[test]
    fn replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "old").unwrap();
        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(names(dir.path()), ["config.json"]);
    }

    #[test]
    fn a_relative_path_without_directory_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.json");
        // `resolve_symlinks` keeps a bare name; the parent is then ".".
        assert_eq!(
            resolve_symlinks(Path::new("plain.json")).unwrap(),
            Path::new("plain.json")
        );
        write(&path, b"x").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
    }

    #[test]
    fn a_failed_write_leaves_the_file_and_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "old").unwrap();
        let result = write_with(&path, b"new", Access::Default, |_| {
            Err(io::Error::other("disk full"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(names(dir.path()), ["config.json"]);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
        }

        fn with_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        #[test]
        fn a_new_private_file_is_owner_only() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("tokens.json");
            write_private(&path, b"secret").unwrap();
            assert_eq!(mode(&path), 0o600);
        }

        #[test]
        fn a_new_default_file_is_not_restricted_to_the_owner() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            write(&path, b"{}").unwrap();
            // Whatever the umask leaves, the owner can read and write.
            assert_eq!(mode(&path) & 0o600, 0o600);
            let probe = dir.path().join("probe");
            std::fs::write(&probe, "").unwrap();
            assert_eq!(mode(&path), mode(&probe), "same as an ordinary new file");
        }

        #[test]
        fn an_existing_file_keeps_its_mode() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            std::fs::write(&path, "old").unwrap();
            with_mode(&path, 0o640);
            write(&path, b"new").unwrap();
            assert_eq!(mode(&path), 0o640);
        }

        #[test]
        fn private_narrows_an_open_file_to_the_owner() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("providers.json");
            std::fs::write(&path, "old").unwrap();
            with_mode(&path, 0o644);
            write_private(&path, b"new").unwrap();
            assert_eq!(mode(&path), 0o600);
        }

        #[test]
        fn private_never_widens_a_narrower_file() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("providers.json");
            std::fs::write(&path, "old").unwrap();
            with_mode(&path, 0o400);
            write_private(&path, b"new").unwrap();
            assert_eq!(mode(&path), 0o400);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        }

        #[test]
        fn a_symlink_stays_and_its_target_is_replaced() {
            let dir = tempfile::tempdir().unwrap();
            let dotfiles = dir.path().join("dotfiles");
            std::fs::create_dir(&dotfiles).unwrap();
            let target = dotfiles.join("tools.json");
            std::fs::write(&target, "old").unwrap();
            with_mode(&target, 0o644);
            let link = dir.path().join("tools.json");
            symlink("dotfiles/tools.json", &link).unwrap();

            write(&link, b"new").unwrap();

            assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
            assert_eq!(mode(&target), 0o644);
            assert_eq!(
                names(&dotfiles),
                ["tools.json"],
                "temp file beside the target"
            );
        }

        #[test]
        fn a_chain_of_symlinks_is_followed() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("real.json");
            std::fs::write(&target, "old").unwrap();
            let middle = dir.path().join("middle.json");
            symlink(&target, &middle).unwrap();
            let link = dir.path().join("link.json");
            symlink(&middle, &link).unwrap();

            write_private(&link, b"new").unwrap();

            assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
            assert!(middle.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        }

        #[test]
        fn a_dangling_symlink_gets_its_target_created() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("dotfiles/mcp-servers.json");
            let link = dir.path().join("mcp-servers.json");
            symlink(&target, &link).unwrap();

            write_private(&link, b"{}").unwrap();

            assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
            assert_eq!(mode(&target), 0o600);
        }

        #[test]
        fn a_symlink_loop_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a");
            let b = dir.path().join("b");
            symlink(&b, &a).unwrap();
            symlink(&a, &b).unwrap();
            assert!(write(&a, b"x").is_err());
        }
    }
}

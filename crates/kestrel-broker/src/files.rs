//! Replacing a file that another process may be reading: the password file
//! and the ACL file, from `kestrel admin passwd` and `$CONTROL` (ADR-065,
//! ADR-080).

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Makes temporary file names unique within this process.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `contents` to a new file next to `path` (mode 0600, created
/// exclusively) and renames it over `path`: readers see the old file or the
/// new one, never half of one.
///
/// If `path` is a symlink, the file it points to is replaced and the link
/// stays (the temporary file is made next to the real file, so the rename
/// stays on one file system).
///
/// If `path` exists, the new file gets its owner, group and mode first
/// (`fchown` / `fchmod` on the open file, before the rename), so a
/// `root:kestrel 0640` file stays readable by the broker (ADR-068). The
/// owner is only changed when it differs, and if that isn't allowed (not
/// root, or a seccomp filter such as the shipped systemd unit's) the mode is
/// still kept and the write goes on (ADR-083).
pub fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    // Follow symlinks. A file that doesn't exist yet can't be resolved: use
    // the path as given.
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
    // A counter next to the process id makes the name unique within this
    // process; a stale file from a crashed run can still collide (same pid
    // later), which `create_temp` handles.
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.tmp-{}-{n}", std::process::id()));
    let original = std::fs::metadata(path).ok();
    let mut file = create_temp(&tmp)?;
    let result = (|| {
        if let Some(meta) = &original {
            keep_owner_and_mode(&file, meta)?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        // Only the file we created above; the original is untouched.
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Creates the temporary file exclusively (mode 0600). If a leftover with
/// this name exists (a crashed run), removes it and tries once more, so one
/// stale file can't block every later write.
fn create_temp(tmp: &Path) -> io::Result<std::fs::File> {
    let open = || {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(tmp)
    };
    match open() {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(tmp)?;
            open()
        }
        other => other,
    }
}

/// Gives the open file `meta`'s owner, group and permission bits.
#[cfg(unix)]
fn keep_owner_and_mode(file: &std::fs::File, meta: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // Only call `fchown` when something would change: a service running as
    // the file's own owner needs no privilege (and no `chown` system call,
    // which a seccomp filter may forbid).
    let new = file.metadata()?;
    if (new.uid(), new.gid()) != (meta.uid(), meta.gid())
        && let Err(err) = std::os::unix::fs::fchown(file, Some(meta.uid()), Some(meta.gid()))
    {
        // Not allowed: keep going with our own owner. Say so once.
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                %err,
                "could not keep the owner and group of a file being replaced; \
                 its mode is kept and the new file belongs to this process's user"
            );
        }
    }
    file.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o777))
}

#[cfg(not(unix))]
fn keep_owner_and_mode(_file: &std::fs::File, _meta: &std::fs::Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a panic is a test failure")]

    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kestrel-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn replaces_and_leaves_no_temp_file() {
        let dir = scratch("plain");
        let file = dir.join("passwd");
        std::fs::write(&file, "old").unwrap();
        replace(&file, b"new").unwrap();
        replace(&file, b"newer").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"newer");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_temp_file_does_not_block_writes() {
        let dir = scratch("stale");
        let file = dir.join("passwd");
        // Every name the next writes could pick, taken by leftovers.
        for n in 0..1000 {
            let stale = dir.join(format!(".passwd.tmp-{}-{n}", std::process::id()));
            std::fs::write(stale, "junk").unwrap();
        }
        replace(&file, b"fresh").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"fresh");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_stays_a_symlink_and_its_target_is_replaced() {
        let dir = scratch("link");
        let target = dir.join("real");
        let link = dir.join("link");
        std::fs::write(&target, "old").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        replace(&link, b"new").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_mode_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode");
        let file = dir.join("passwd");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        replace(&file, b"new").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

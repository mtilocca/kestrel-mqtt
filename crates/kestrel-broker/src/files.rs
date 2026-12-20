//! Replacing a file that another process may be reading: the password file
//! and the ACL file, from `kestrel admin passwd` and `$CONTROL` (ADR-065,
//! ADR-080).

use std::io::{self, Write};
use std::path::Path;

/// Writes `contents` to a new file next to `path` (mode 0600, created
/// exclusively) and renames it over `path`: readers see the old file or the
/// new one, never half of one.
///
/// If `path` exists, the new file gets its owner, group and mode first
/// (`fchown` / `fchmod` on the open file, before the rename), so a
/// `root:kestrel 0640` file stays readable by the broker (ADR-068). If that
/// isn't allowed (not root, not the owner), nothing is changed.
pub fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let original = std::fs::metadata(path).ok();
    let mut file = options.open(&tmp)?;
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

/// Gives the open file `meta`'s owner, group and permission bits.
#[cfg(unix)]
fn keep_owner_and_mode(file: &std::fs::File, meta: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::os::unix::fs::fchown(file, Some(meta.uid()), Some(meta.gid()))?;
    file.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o777))
}

#[cfg(not(unix))]
fn keep_owner_and_mode(_file: &std::fs::File, _meta: &std::fs::Metadata) -> io::Result<()> {
    Ok(())
}

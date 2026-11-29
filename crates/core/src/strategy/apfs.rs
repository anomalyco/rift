use super::{Strategy, create_destination};
use crate::usage::{self, DiskUsage};
use crate::{CopyMode, Error, Result, filter::CopyFilter};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

pub(super) struct ApfsStrategy;

impl Strategy for ApfsStrategy {
    fn copy_directory(&self, from: &Path, to: &Path, mode: CopyMode) -> Result<()> {
        match mode {
            CopyMode::All => clone_path_apfs(from, to),
            CopyMode::Filtered => clone_filtered_directory_apfs(from, to),
        }
    }

    fn disk_usage(&self, path: &Path) -> Result<DiskUsage> {
        usage::measure_entries(path, |path, metadata| {
            Ok(match private_size_apfs(path)? {
                Some(bytes) => DiskUsage::exact(bytes),
                None => DiskUsage::estimate(usage::allocated_bytes(metadata)),
            })
        })
    }
}

/// Bytes of `path` that APFS does not share with any clone, from
/// `ATTR_CMNEXT_PRIVATESIZE` (macOS 10.15+). Returns `None` when the volume
/// does not report it. Blocks shared only between files of the same
/// workspace count as shared.
fn private_size_apfs(path: &Path) -> Result<Option<u64>> {
    #[repr(C, packed(4))]
    struct Buffer {
        length: u32,
        returned: libc::attribute_set_t,
        private_size: libc::off_t,
    }

    let c_path = c_path(path)?;
    // SAFETY: `attrlist` and `Buffer` are plain C structs; all-zero is valid.
    let mut request: libc::attrlist = unsafe { std::mem::zeroed() };
    request.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    request.commonattr = libc::ATTR_CMN_RETURNED_ATTRS;
    request.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE;
    // SAFETY: see above.
    let mut buffer: Buffer = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid C string, `request` is initialized, and
    // `buffer` is writable for the size passed to the kernel.
    let result = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&mut request as *mut libc::attrlist).cast(),
            (&mut buffer as *mut Buffer).cast(),
            std::mem::size_of::<Buffer>(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(Some(0)),
            Some(libc::EINVAL | libc::ENOTSUP) => Ok(None),
            _ => Err(io_at("getattrlist", path, error)),
        };
    }
    let returned = buffer.returned;
    if returned.forkattr & libc::ATTR_CMNEXT_PRIVATESIZE == 0 {
        return Ok(None);
    }
    let private_size = buffer.private_size;
    Ok(Some(u64::try_from(private_size).unwrap_or(0)))
}

fn clone_filtered_directory_apfs(from: &Path, to: &Path) -> Result<()> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;

    let filter = CopyFilter;
    let mut hard_links = HashMap::new();
    let mut directories = Vec::new();
    create_destination(to)?;
    for entry in WalkDir::new(from)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry
                .path()
                .strip_prefix(from)
                .map_or(true, |path| !filter.excludes(path))
        })
    {
        let entry = entry?;
        let source = entry.path();
        let destination = to.join(
            source
                .strip_prefix(from)
                .map_err(|error| Error::Path(error.to_string()))?,
        );
        let metadata = fs::symlink_metadata(source)?;
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            fs::create_dir(&destination)?;
            directories.push((source.to_path_buf(), destination));
        } else if file_type.is_file() {
            let key = (metadata.dev(), metadata.ino());
            if metadata.nlink() > 1 {
                if let Some(existing) = hard_links.get(&key) {
                    fs::hard_link(existing, &destination)?;
                } else {
                    clone_path_apfs(source, &destination)?;
                    hard_links.insert(key, destination.clone());
                }
            } else {
                clone_path_apfs(source, &destination)?;
            }
            // `clonefile` reproduces ownership, timestamps, and extended
            // attributes but drops setuid and setgid, so only the mode needs
            // reapplying. Replaying the rest fails on entries the caller
            // cannot rewrite.
            fs::set_permissions(&destination, metadata.permissions())
                .map_err(|error| io_at("set permissions", &destination, error))?;
        } else if file_type.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(source)?, &destination)?;
            copy_metadata_apfs(source, &destination)?;
        } else {
            return Err(Error::UnsupportedEntry(source.to_path_buf()));
        }
    }
    for (source, destination) in directories.into_iter().rev() {
        copy_metadata_apfs(&source, &destination)?;
    }
    copy_metadata_apfs(from, to)?;
    Ok(())
}

fn clone_path_apfs(from: &Path, to: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", from.display())))?;
    let destination = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", to.display())))?;
    // SAFETY: `source` and `destination` are null-terminated C strings
    // built above, and both live for the duration of the call.
    let result = unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), 0) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return Err(Error::AlreadyExists(to.to_path_buf()));
    }
    Err(Error::CowUnavailable(format!(
        "failed to clone {}: {}",
        from.display(),
        error
    )))
}

/// Replays metadata onto a directory or symlink created fresh at `to`. Cloned
/// files never come through here; `clonefile` already carries their metadata.
fn copy_metadata_apfs(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let metadata =
        fs::symlink_metadata(from).map_err(|error| io_at("read metadata", from, error))?;
    let destination = c_path(to)?;

    // Ownership is preserved on a best-effort basis. Only a privileged caller
    // can assign a uid it does not own or a gid it does not belong to, and a
    // copy owned by the caller is still a correct copy.
    // SAFETY: `destination` is a valid null-terminated path, and uid/gid come
    // from filesystem metadata for `from`.
    if unsafe { libc::lchown(destination.as_ptr(), metadata.uid(), metadata.gid()) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EPERM) {
            return Err(io_at("change ownership", to, error));
        }
    }
    // Extended attributes must be copied before the mode is applied. `setxattr`
    // requires write access, so a read-only entry would otherwise lock its own
    // copy.
    copy_xattrs_apfs(from, to)?;
    if !metadata.file_type().is_symlink() {
        fs::set_permissions(to, metadata.permissions())
            .map_err(|error| io_at("set permissions", to, error))?;
    }
    let times = [
        libc::timespec {
            tv_sec: metadata.atime(),
            tv_nsec: metadata.atime_nsec(),
        },
        libc::timespec {
            tv_sec: metadata.mtime(),
            tv_nsec: metadata.mtime_nsec(),
        },
    ];
    // SAFETY: `destination` is a live C string and `times` contains exactly the
    // two timestamps expected by `utimensat`.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            destination.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io_at("set timestamps", to, std::io::Error::last_os_error()));
    }
    Ok(())
}

fn copy_xattrs_apfs(from: &Path, to: &Path) -> Result<()> {
    let source = c_path(from)?;
    let destination = c_path(to)?;
    let read_failed = || {
        io_at(
            "read extended attribute",
            from,
            std::io::Error::last_os_error(),
        )
    };
    let write_failed = || {
        io_at(
            "set extended attribute",
            to,
            std::io::Error::last_os_error(),
        )
    };
    // SAFETY: `source` is a valid C path. A null buffer with size 0 asks the
    // kernel for the required list size.
    let size = unsafe {
        libc::listxattr(
            source.as_ptr(),
            std::ptr::null_mut(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if size < 0 {
        return Err(read_failed());
    }
    let mut names = vec![0_u8; size as usize];
    // SAFETY: `names` was allocated with the size reported by the previous
    // `listxattr` call, and its pointer is valid for writes of that length.
    if size > 0
        && unsafe {
            libc::listxattr(
                source.as_ptr(),
                names.as_mut_ptr().cast(),
                names.len(),
                libc::XATTR_NOFOLLOW,
            )
        } < 0
    {
        return Err(read_failed());
    }
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::ffi::CString::new(name)
            .map_err(|_| Error::Path("extended attribute name contains a null byte".into()))?;
        // SAFETY: `source` and `name` are valid C strings. A null buffer with
        // size 0 asks the kernel for this attribute's value length.
        let size = unsafe {
            libc::getxattr(
                source.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if size < 0 {
            return Err(read_failed());
        }
        let mut value = vec![0_u8; size as usize];
        // SAFETY: `value` was allocated with the exact size reported by
        // `getxattr`, and the path and attribute name are valid C strings.
        if size > 0
            && unsafe {
                libc::getxattr(
                    source.as_ptr(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    libc::XATTR_NOFOLLOW,
                )
            } < 0
        {
            return Err(read_failed());
        }
        // SAFETY: `destination`, `name`, and `value` are valid for the duration
        // of the call. `XATTR_NOFOLLOW` keeps symlink behavior consistent.
        if unsafe {
            libc::setxattr(
                destination.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        } != 0
        {
            return Err(write_failed());
        }
    }
    Ok(())
}

fn io_at(operation: &'static str, path: &Path, source: std::io::Error) -> Error {
    Error::IoAt {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

fn c_path(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    #[test]
    fn strategy_clones_and_removes_a_workspace() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(source.join("nested")).unwrap();
        fs::write(source.join("nested/file.txt"), "hello").unwrap();
        let strategy = ApfsStrategy;

        strategy
            .copy_directory(&source, &destination, CopyMode::All)
            .unwrap();
        assert_eq!(
            fs::read_to_string(destination.join("nested/file.txt")).unwrap(),
            "hello"
        );
        strategy.remove_directory(&destination).unwrap();
        assert!(!destination.exists());
    }

    #[test]
    fn integration_environment_is_required_by_ci() {
        if std::env::var_os("RIFT_REQUIRE_APFS_TESTS").is_some() {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("source");
            let destination = temp.path().join("destination");
            fs::create_dir(&source).unwrap();
            assert!(
                ApfsStrategy
                    .copy_directory(&source, &destination, CopyMode::All)
                    .is_ok()
            );
        }
    }

    fn caller_groups() -> Vec<u32> {
        let mut groups = vec![0_u32; 64];
        // SAFETY: the buffer is sized by `groups.len()` and valid for writes.
        let count = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
        if count < 0 {
            return Vec::new();
        }
        groups.truncate(count as usize);
        groups
    }

    fn read_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
        let path = c_path(path).unwrap();
        let name = std::ffi::CString::new(name).unwrap();
        // SAFETY: both C strings are live, and a null buffer asks for the size.
        let size = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if size < 0 {
            return None;
        }
        let mut value = vec![0_u8; size as usize];
        // SAFETY: `value` is sized by the probe above and valid for writes.
        let read = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if read < 0 { None } else { Some(value) }
    }

    fn write_xattr(path: &Path, name: &str, value: &[u8]) {
        let path = c_path(path).unwrap();
        let name = std::ffi::CString::new(name).unwrap();
        // SAFETY: all three pointers are live for the duration of the call.
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert_eq!(result, 0, "failed to seed an extended attribute");
    }

    /// Regression: Git object files are `0444`, and every file on recent macOS
    /// carries `com.apple.provenance`. Applying the mode before the extended
    /// attributes made `setxattr` fail with `EACCES`, so `rift create` could not
    /// copy any Git repository.
    #[test]
    fn filtered_strategy_copies_read_only_files() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let objects = source.join(".git/objects/0d");
        fs::create_dir_all(&objects).unwrap();
        let object = objects.join("8a474f");
        fs::write(&object, "object").unwrap();
        write_xattr(&object, "user.rift", b"marked");
        fs::set_permissions(&object, fs::Permissions::from_mode(0o444)).unwrap();

        ApfsStrategy
            .copy_directory(&source, &destination, CopyMode::Filtered)
            .unwrap();

        let copied = destination.join(".git/objects/0d/8a474f");
        assert_eq!(fs::read_to_string(&copied).unwrap(), "object");
        assert_eq!(
            fs::metadata(&copied).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert_eq!(
            read_xattr(&copied, "user.rift").as_deref(),
            Some(&b"marked"[..])
        );
    }

    /// Regression: a source file may belong to a group the caller is not a
    /// member of, such as `wheel`. An unprivileged `lchown` then fails with
    /// `EPERM`, which must not abort the copy: preserving ownership is a
    /// privileged operation, and a copy owned by the caller is still correct.
    #[test]
    fn filtered_strategy_copies_entries_owned_by_another_group() {
        // `/private/tmp` belongs to `wheel`, and a new entry inherits its
        // parent's group, so this yields a source the caller does not share a
        // group with — without needing privilege to set it up.
        let Ok(source_root) = TempDir::new_in("/private/tmp") else {
            return;
        };
        let source = source_root.path().join("source");
        let nested = source.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("file.txt"), "hello").unwrap();

        let foreign = fs::metadata(&nested).unwrap().gid();
        if caller_groups().contains(&foreign) {
            // The caller shares the group after all; nothing to prove.
            assert!(
                std::env::var_os("RIFT_REQUIRE_APFS_TESTS").is_none(),
                "the environment cannot produce an entry owned by a foreign group"
            );
            return;
        }

        // The destination inherits a different group, so reproducing the source
        // group here is the privileged operation that must not be fatal.
        let destination_root = TempDir::new().unwrap();
        let destination = destination_root.path().join("destination");
        ApfsStrategy
            .copy_directory(&source, &destination, CopyMode::Filtered)
            .unwrap();

        assert_eq!(
            fs::read_to_string(destination.join("nested/file.txt")).unwrap(),
            "hello"
        );
    }

    /// Regression: a directory that the owner cannot write must still receive
    /// its extended attributes, which requires copying them before the mode.
    #[test]
    fn filtered_strategy_copies_read_only_directories() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let locked = source.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("file.txt"), "hello").unwrap();
        write_xattr(&locked, "user.rift", b"dir");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

        let result = ApfsStrategy.copy_directory(&source, &destination, CopyMode::Filtered);

        // Restore write access so the temporary directory can be cleaned up.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();

        let copied = destination.join("locked");
        assert_eq!(
            fs::metadata(&copied).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            read_xattr(&copied, "user.rift").as_deref(),
            Some(&b"dir"[..])
        );
        fs::set_permissions(&copied, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn filtered_strategy_preserves_included_metadata_and_hard_links() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let nested = source.join("nested");
        fs::create_dir(&source).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
        fs::create_dir(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o710)).unwrap();
        let file = nested.join("file.txt");
        fs::write(&file, "hello").unwrap();
        write_xattr(&file, "com.rift.test", b"preserved");
        // `clonefile` drops setuid and setgid, so the special bits verify that
        // the mode is reapplied.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o6555)).unwrap();
        fs::hard_link(&file, nested.join("hard.txt")).unwrap();
        std::os::unix::fs::symlink("file.txt", nested.join("link.txt")).unwrap();
        fs::create_dir_all(source.join("node_modules/pkg")).unwrap();
        fs::write(source.join("node_modules/pkg/index.js"), "module").unwrap();

        ApfsStrategy
            .copy_directory(&source, &destination, CopyMode::Filtered)
            .unwrap();

        assert!(!destination.join("node_modules").exists());
        assert_eq!(
            fs::read_to_string(destination.join("nested/file.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_link(destination.join("nested/link.txt")).unwrap(),
            Path::new("file.txt")
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .unwrap()
                .ino(),
            fs::metadata(destination.join("nested/hard.txt"))
                .unwrap()
                .ino()
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o6555
        );
        assert_eq!(
            read_xattr(&destination.join("nested/file.txt"), "com.rift.test").as_deref(),
            Some(&b"preserved"[..])
        );
        assert_eq!(
            fs::metadata(destination.join("nested"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o710
        );
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn disk_usage_counts_only_bytes_not_shared_with_clones() {
        let temp = TempDir::new().unwrap();
        crate::strategy::tests::assert_disk_usage_tracks_divergence(
            &ApfsStrategy,
            temp.path(),
            true,
            &|path| fs::create_dir(path).unwrap(),
        );
    }
}
